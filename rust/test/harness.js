// Runs connection processes in the same way as controllers do, without the API server.
const os = require('os');
const path = require('path');
const fs = require('fs');
const assert = require('node:assert/strict');
const crypto = require('crypto');
const { fork, execFileSync } = require('child_process');

const root = path.resolve(__dirname, '../..');
process.env.DBGATE_RUST_SIDECAR ||= path.join(root, 'rust/target/release/dbgate-sidecar');
process.env.WORKSPACE_DIR ||= fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-sidecar-test-'));
process.env.DEVMODE = '1';

const connection = {
  engine: 'postgres@dbgate-plugin-postgres',
  server: process.env.PGHOST || 'localhost',
  port: process.env.PGPORT || '5432',
  user: process.env.PGUSER || 'postgres',
  password: process.env.PGPASSWORD,
};

// the same initialization as in packages/api/src/index.js
const apiRequire = name => require(path.join(root, 'packages/api/src', name));
const packageRequire = name => require(require.resolve(name, { paths: [path.join(root, 'packages/api')] }));
packageRequire('dbgate-tools').setLogConfig?.({ base: null, targets: [{ type: 'console', level: 'error' }] });
global.DBGATE_PACKAGES = Object.fromEntries(
  ['dbgate-tools', 'dbgate-sqltree', 'dbgate-datalib'].map(name => [name, packageRequire(name)])
);
const { startConnectionProcess } = apiRequire('utility/rustSidecar');

const jsldir = () => path.join(process.env.WORKSPACE_DIR, 'jsl');
// parent process cleans the directory, when it is used for the first time
apiRequire('utility/directories').jsldir();

function psql(database, args) {
  const env = { ...process.env, PGPASSWORD: connection.password };
  const base = ['-h', connection.server, '-p', connection.port, '-U', connection.user, '-d', database];
  return execFileSync('psql', [...base, '-qAt', '-v', 'ON_ERROR_STOP=1', ...args], { env, encoding: 'utf-8' });
}

/** Servers which are configured by environment variables, eg. MYSQL_HOST, MYSQL_PORT, MYSQL_USER, MYSQL_PASSWORD */
const mysqlServers = ['mysql', 'mariadb']
  .map(name => {
    const variable = suffix => process.env[`${name.toUpperCase()}_${suffix}`];
    const connection = {
      engine: `${name}@dbgate-plugin-mysql`,
      server: variable('HOST'),
      port: variable('PORT') || '3306',
      user: variable('USER') || 'root',
      password: variable('PASSWORD') || '',
    };
    const connectClient = () =>
      packageRequire('mysql2/promise').createConnection({
        host: connection.server,
        port: Number(connection.port),
        user: connection.user,
        password: connection.password,
        multipleStatements: true,
        charset: 'utf8mb4',
        dateStrings: true,
      });
    return { name, connection, connectClient };
  })
  .filter(x => x.connection.server);

/** ClickHouse configured by environment variables CLICKHOUSE_HOST, CLICKHOUSE_PORT, CLICKHOUSE_USER, CLICKHOUSE_PASSWORD */
const clickhouse = process.env.CLICKHOUSE_HOST && {
  connection: {
    engine: 'clickhouse@dbgate-plugin-clickhouse',
    useDatabaseUrl: 1,
    databaseUrl: `http://${process.env.CLICKHOUSE_HOST}:${process.env.CLICKHOUSE_PORT || '8123'}`,
    user: process.env.CLICKHOUSE_USER || 'default',
    password: process.env.CLICKHOUSE_PASSWORD || '',
    server: undefined,
    port: undefined,
  },
  /** Runs commands separated by semicolons at the ends of lines, returns text of the last result */
  async run(sql, database = 'default') {
    const { databaseUrl, user, password } = clickhouse.connection;
    let text = '';
    for (const body of sql.split(/;\s*$/m).filter(x => x.trim())) {
      const response = await fetch(`${databaseUrl}/?${new URLSearchParams({ database })}`, {
        method: 'POST',
        headers: { Authorization: `Basic ${Buffer.from(`${user}:${password}`).toString('base64')}` },
        body,
      });
      text = await response.text();
      if (!response.ok) throw new Error(text);
    }
    return text;
  },
};

/** SQL Server configured by environment variables MSSQL_HOST, MSSQL_PORT, MSSQL_USER, MSSQL_PASSWORD */
const mssql = process.env.MSSQL_HOST && {
  connection: {
    engine: 'mssql@dbgate-plugin-mssql',
    server: process.env.MSSQL_HOST,
    port: process.env.MSSQL_PORT || '1433',
    user: process.env.MSSQL_USER || 'sa',
    password: process.env.MSSQL_PASSWORD,
    trustServerCertificate: true,
  },
  /** Client with the function `run`, which executes batches separated by GO and returns rows of the last one */
  async connectClient(database = 'master') {
    const { Connection, Request } = packageRequire('tedious');
    const { server, user: userName, password } = mssql.connection;
    const client = new Connection({
      server,
      authentication: { type: 'default', options: { userName, password } },
      options: { port: Number(mssql.connection.port), database, trustServerCertificate: true, requestTimeout: 60000 },
    });
    await new Promise((resolve, reject) => client.connect(err => (err ? reject(err) : resolve())));
    const runBatch = sql =>
      new Promise((resolve, reject) => {
        const rows = [];
        const request = new Request(sql, err => (err ? reject(err) : resolve(rows)));
        request.on('row', row => rows.push(Object.fromEntries(row.map(x => [x.metadata.colName, x.value]))));
        client.execSqlBatch(request);
      });
    const run = async sql => {
      let rows = [];
      for (const batch of sql.split(/^GO$/m)) rows = await runBatch(batch);
      return rows;
    };
    return { run, close: () => client.close() };
  },
};

/**
 * Oracle configured by environment variables ORACLE_HOST, ORACLE_PORT, ORACLE_SERVICE, ORACLE_USER, ORACLE_PASSWORD.
 * The user has to be allowed to create users.
 */
const oracle = process.env.ORACLE_HOST && {
  connection: {
    engine: 'oracle@dbgate-plugin-oracle',
    server: process.env.ORACLE_HOST,
    port: process.env.ORACLE_PORT || '1521',
    serviceName: process.env.ORACLE_SERVICE || 'FREEPDB1',
    user: process.env.ORACLE_USER || 'system',
    password: process.env.ORACLE_PASSWORD,
  },
  /** Client with the function `run`, which executes statements separated by lines with a slash */
  async connectClient(login = {}) {
    const { server, port, serviceName, user, password } = oracle.connection;
    const connectString = `${server}:${port}/${serviceName}`;
    const client = await packageRequire('oracledb').getConnection({ user, password, connectString, ...login });
    const run = async sql => {
      let rows;
      for (const statement of sql.split(/^\/$/m)) {
        if (statement.trim()) ({ rows } = await client.execute(statement.trim(), [], { autoCommit: true }));
      }
      return rows;
    };
    return { run, client, close: () => client.close() };
  },
  /** Creates a user, whose name is also the name of the database */
  async createUser(name, password = 'Sidecar1Test') {
    const admin = await oracle.connectClient();
    await admin.run(`CREATE USER "${name}" IDENTIFIED BY "${password}" QUOTA UNLIMITED ON users
/
GRANT CONNECT, RESOURCE, CREATE VIEW, CREATE MATERIALIZED VIEW TO "${name}"`);
    const login = { user: name, password };
    return {
      connection: { ...oracle.connection, ...login },
      ...(await oracle.connectClient(login)),
      async drop() {
        await this.close();
        // processes which have been just killed are still connected
        for (let attempt = 0; ; attempt++) {
          try {
            await admin.run(`DROP USER "${name}" CASCADE`);
            break;
          } catch (err) {
            if (err.errorNum != 1940 || attempt >= 20) throw err;
            await new Promise(resolve => setTimeout(resolve, 500));
          }
        }
        await admin.close();
      },
    };
  },
};

/** Uses the same library as the JS driver */
const sqlite = {
  connection: { engine: 'sqlite@dbgate-plugin-sqlite' },
  openClient: file => new (require('better-sqlite3'))(file),
};

// API fails when it finds an unknown variable *_FILE, which are common in CI
const childEnv = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.endsWith('_FILE')));

// API_BUNDLE is a path to packages/api/dist/bundle.js, it is much faster to start than development sources
const apiScript = process.env.API_BUNDLE || path.join(root, 'packages/api/src/index.js');
const apiArgs = process.env.API_BUNDLE ? ['--plugins-dir', path.join(root, 'plugins')] : [];
if (process.env.API_BUNDLE) delete childEnv.DEVMODE;

function forkJs(processName) {
  return fork(apiScript, ['--is-forked-api', '--start-process', processName, ...apiArgs], {
    env: childEnv,
    stdio: ['ignore', 'pipe', 'pipe', 'ipc'],
  });
}

class TestProcess {
  constructor(implementation, processName, connectionOverride = {}) {
    this.connection = { ...connection, ...connectionOverride };
    this.jsForks = 0;
    // the first queries of the Oracle catalog take several seconds on the server
    this.timeout = this.connection.engine.startsWith('oracle') ? 60000 : 8000;
    const forkCounted = () => {
      this.jsForks += 1;
      return forkJs(processName);
    };
    this.subprocess =
      implementation == 'rust' ? startConnectionProcess(processName, this.connection, forkCounted) : forkCounted();
    this.messages = [];
    this.listeners = [];
    this.subprocess.on('message', message => {
      if (message.msgtype == 'ping') return;
      this.messages.push(message);
      for (const listener of [...this.listeners]) listener();
    });
    this.pingTimer = setInterval(() => this.subprocess.send({ msgtype: 'ping' }), 10000);
    this.exited = new Promise(resolve => this.subprocess.on('exit', resolve)).finally(() =>
      clearInterval(this.pingTimer)
    );
  }

  send(message) {
    this.subprocess.send(message);
  }

  /** Waits for a message received after the `from` position. */
  waitFor(condition, from = 0, timeout = this.timeout) {
    return new Promise((resolve, reject) => {
      const check = () => {
        const found = this.messages.slice(from).find(condition);
        if (!found) return;
        this.listeners = this.listeners.filter(x => x != check);
        clearTimeout(timer);
        resolve(found);
      };
      const timer = setTimeout(
        () => reject(new Error(`Timeout, last messages: ${JSON.stringify(this.messages.slice(-3)).slice(0, 500)}`)),
        timeout
      );
      this.listeners.push(check);
      check();
    });
  }

  async request(message) {
    const msgid = crypto.randomUUID();
    this.send({ ...message, msgid });
    const {
      msgtype,
      msgid: _msgid,
      ...response
    } = await this.waitFor(x => x.msgid == msgid && ['response', 'error'].includes(x.msgtype));
    return response;
  }

  connectDatabase(database, structure = null, globalSettings = {}) {
    this.send({ msgtype: 'connect', connection: { ...this.connection, database }, structure, globalSettings });
    return this.waitFor(x => x.msgtype == 'status' && x.status.name == 'ok');
  }

  connectSession(database) {
    this.send({ msgtype: 'connect', ...this.connection, database, globalSettings: {} });
  }

  /** Returns all messages of the execution */
  async execute(message) {
    const from = this.messages.length;
    this.send(message);
    await this.waitFor(x => x.msgtype == 'done', from);
    return this.messages.slice(from);
  }

  close() {
    this.subprocess.kill();
    return this.exited;
  }
}

const readJsl = jslid =>
  fs
    .readFileSync(path.join(jsldir(), `${jslid}.jsonl`), 'utf-8')
    .split('\n')
    .filter(Boolean)
    .map(x => JSON.parse(x));

const implementations = ['js', 'rust'];

/** Runs the same scenario with both implementations and compares results */
async function compare(scenario) {
  const results = [];
  for (const implementation of implementations) {
    // results are always sent to the frontend as JSON
    results.push(JSON.parse(JSON.stringify(await scenario(implementation))));
  }
  assert.deepEqual(results[1], results[0]);
  return results[0];
}

/**
 * Replaces values which differ in each run by content of result files.
 * Info messages are compared separately, JS delays recordset messages, so their mutual order is random.
 */
function normalizeSessionMessages(messages) {
  const normalized = messages
    .filter(x => x.msgtype != 'stats')
    .map(({ jslid, durationMs, ...message }) => {
      if (message.info?.time) message.info = { ...message.info, time: 'time' };
      if (message.info?.detail) message.info = { ...message.info, detail: { ...message.info.detail, length: 0 } };
      if (message.msgtype != 'recordset') return message;
      const content = readJsl(jslid);
      // user tables are identified by name, temporary tables have different ID in each session
      for (const column of content[0].columns ?? []) {
        if ('tableId' in column) column.tableId = !!column.tableId;
      }
      return { ...message, content };
    });
  return [...normalized.filter(x => x.info), ...normalized.filter(x => !x.info)];
}

module.exports = {
  TestProcess,
  psql,
  readJsl,
  implementations,
  compare,
  normalizeSessionMessages,
  mysqlServers,
  mssql,
  oracle,
  clickhouse,
  sqlite,
  connection,
  childEnv,
  root,
  packageRequire,
  apiRequire,
};
