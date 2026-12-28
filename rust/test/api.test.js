// Runs the same requests as the frontend against the whole API server, with and without the sidecar.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const { psql, connection: postgresConnection, mysqlServers, mssql, sqlite, childEnv, root } = require('./harness');

const database = `sidecar_api_test_${process.pid}`;

const postgres = {
  name: 'postgres',
  connection: postgresConnection,
  schemaName: 'public',
  sessionSql: 'SELECT generate_series(1, 1000) AS x',
  async create() {
    psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
    psql(database, ['-f', path.join(__dirname, 'schema.sql')]);
  },
  run: async sql => psql(database, ['-c', sql]),
  drop: async () => psql('postgres', ['-c', `DROP DATABASE ${database} WITH (FORCE)`]),
};

function mysqlDatabase({ name, connection, connectClient }) {
  let client;
  return {
    name,
    connection,
    sessionSql: `WITH RECURSIVE numbers AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM numbers WHERE x < 1000)
      SELECT x FROM numbers`,
    async create() {
      client = await connectClient();
      await client.query(`CREATE DATABASE ${database} CHARACTER SET utf8mb4; USE ${database}`);
      await client.query(fs.readFileSync(path.join(__dirname, 'schema-mysql.sql'), 'utf-8'));
      await client.query('ANALYZE TABLE departments, all_types, child, no_key, `Employees ``x```');
    },
    run: sql => client.query(sql),
    async drop() {
      await client.query(`DROP DATABASE ${database}`);
      await client.end();
    },
  };
}

const sqliteDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-sqlite-'));
const sqliteFile = path.join(sqliteDirectory, 'test.db');
let sqliteClient;
const sqliteDatabase = {
  name: 'sqlite',
  connection: sqlite.connection,
  env: { FILE_db: sqliteFile },
  // database created by the driver from the file name
  databaseName: 'test.db',
  sessionSql: `WITH RECURSIVE numbers AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM numbers WHERE x < 1000)
    SELECT x FROM numbers`,
  async create() {
    sqliteClient = sqlite.openClient(sqliteFile);
    sqliteClient.exec(fs.readFileSync(path.join(__dirname, 'schema-sqlite.sql'), 'utf-8'));
  },
  run: async sql => sqliteClient.exec(sql),
  async drop() {
    sqliteClient.close();
    fs.rmSync(sqliteDirectory, { recursive: true });
  },
};

let mssqlClient;
const mssqlDatabase = {
  name: 'mssql',
  connection: mssql?.connection,
  schemaName: 'dbo',
  sessionSql: 'SELECT TOP 1000 row_number() OVER (ORDER BY object_id, column_id) AS x FROM sys.all_columns ORDER BY 1',
  async create() {
    const master = await mssql.connectClient();
    await master.run(`CREATE DATABASE ${database}`);
    master.close();
    mssqlClient = await mssql.connectClient(database);
    await mssqlClient.run(fs.readFileSync(path.join(__dirname, 'schema-mssql.sql'), 'utf-8'));
  },
  run: sql => mssqlClient.run(sql),
  async drop() {
    mssqlClient.close();
    const master = await mssql.connectClient();
    await master.run(`ALTER DATABASE ${database} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE ${database}`);
    master.close();
  },
};

async function retry(callback, isReady, timeout = 20000) {
  const started = Date.now();
  for (;;) {
    const res = await callback().catch(err => ({ error: err }));
    if (isReady(res)) return res;
    if (Date.now() - started > timeout) throw new Error(`Timeout, last result ${JSON.stringify(res).slice(0, 300)}`);
    await new Promise(resolve => setTimeout(resolve, 50));
  }
}

const childProcesses = pid =>
  fs
    .readdirSync('/proc')
    .filter(x => /^\d+$/.test(x))
    .filter(x => {
      try {
        return fs.readFileSync(`/proc/${x}/stat`, 'utf-8').split(') ')[1].split(' ')[1] == pid;
      } catch {
        return false;
      }
    })
    .map(x => fs.readFileSync(`/proc/${x}/cmdline`, 'utf-8').split('\0').join(' '));

async function runScenario({ connection, schemaName, sessionSql, databaseName, env: connectionEnv }, port, useSidecar) {
  const departments = { schemaName, pureName: 'departments' };
  const env = {
    ...childEnv,
    DEVMODE: '1',
    WORKSPACE_DIR: fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-api-test-')),
    PORT: String(port),
    CONNECTIONS: 'db',
    ENGINE_db: connection.engine,
    ...(connectionEnv ?? {
      SERVER_db: connection.server,
      PORT_db: connection.port,
      USER_db: connection.user,
      PASSWORD_db: connection.password,
    }),
  };
  const sidecarLog = path.join(env.WORKSPACE_DIR, 'sidecar.log');
  fs.writeFileSync(sidecarLog, '');
  if (useSidecar) {
    // import and export are finished too quickly to be found between processes
    const wrapper = path.join(env.WORKSPACE_DIR, 'sidecar.sh');
    const script = `#!/bin/sh\necho "$1" >> '${sidecarLog}'\nexec '${process.env.DBGATE_RUST_SIDECAR}' "$@"\n`;
    fs.writeFileSync(wrapper, script, { mode: 0o755 });
    env.DBGATE_RUST_SIDECAR = wrapper;
  } else {
    delete env.DBGATE_RUST_SIDECAR;
  }
  const server = spawn(process.execPath, [path.join(root, 'packages/api/src/index.js'), '--listen-api'], {
    env,
    stdio: 'ignore',
  });
  let headers = { 'Content-Type': 'application/json' };
  const call = async (url, body = {}) => {
    const response = await fetch(`http://localhost:${port}/${url}`, {
      method: 'POST',
      headers,
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(`${url}: ${response.status} ${await response.text()}`);
    return response.json();
  };
  try {
    const { accessToken } = await retry(
      () => call('auth/login', { amoid: 'none' }),
      x => x.accessToken
    );
    headers = { ...headers, Authorization: `Bearer ${accessToken}` };
    const db = { conid: 'db', database: databaseName ?? database };

    const structure = await retry(
      () => call('database-connections/structure', db),
      x => x.tables?.length > 0
    );
    // MariaDB returns indexes in random order
    for (const { indexes } of structure.tables)
      indexes.sort((a, b) => a.constraintName.localeCompare(b.constraintName));
    const query = await call('database-connections/query-data', { ...db, sql: 'SELECT * FROM all_types' });
    const select = {
      commandType: 'select',
      from: { name: departments },
      selectAll: true,
      orderBy: [{ exprType: 'column', columnName: 'id', direction: 'DESC' }],
    };
    const selected = await call('database-connections/sql-select', { ...db, select });
    const changeSet = {
      inserts: [],
      updates: [{ ...departments, condition: { id: 2 }, fields: { budget: 20 } }],
      deletes: [],
    };
    const saved = [
      // endpoint save-table-data needs permissions defined for tables, without them the frontend saves tables in this way
      await call('database-connections/run-script', {
        ...db,
        sql: "UPDATE departments SET name = 'Ops;2' WHERE id = 2;",
        useTransaction: true,
      }),
      await call('database-connections/save-query-result-data', { ...db, changeSet }),
      await call('database-connections/query-data', {
        ...db,
        sql: 'SELECT name, budget FROM departments WHERE id = 2',
      }),
    ];
    const connectionProcesses = () =>
      childProcesses(server.pid).filter(x => /databaseConnectionProcess|sessionProcess/.test(x));
    const processesAfterSave = connectionProcesses();
    const preview = await call('database-connections/sql-preview', {
      ...db,
      objects: [{ ...departments, objectTypeField: 'tables' }],
      options: { createTables: true },
    });

    const session = await call('sessions/create', db);
    await call('sessions/execute-query', { sesid: session.sesid, sql: sessionSql });
    // names of result files are sent by server events, tests looks for them directly
    const directory = path.join(env.WORKSPACE_DIR, 'jsl');
    const file = await retry(
      async () =>
        fs
          .readdirSync(directory)
          .filter(x => x.endsWith('.stats'))
          .find(x => JSON.parse(fs.readFileSync(path.join(directory, x), 'utf-8')).isFinished),
      x => typeof x == 'string'
    );
    const jslid = file.replace('.jsonl.stats', '');
    const rows = await call('jsldata/get-rows', { jslid, offset: 500, limit: 3 });
    const info = await call('jsldata/get-info', { jslid });
    const processes = connectionProcesses();

    // the same script as from the import/export tab
    const scriptConnection = { _id: 'db', engine: connection.engine, database: db.database };
    const imported = { schemaName, pureName: 'departments_imported' };
    const assign = (variableName, functionName, props) => ({ type: 'assign', variableName, functionName, props });
    const copyStream = (sourceVar, targetVar) => ({
      type: 'copyStream',
      sourceVar,
      targetVar,
      progressName: { name: targetVar, runid: { $runid: true } },
    });
    const { runid } = await call('runners/start', {
      script: {
        type: 'json',
        packageNames: ['dbgate-plugin-csv'],
        commands: [
          assign('table1', 'tableReader', { connection: scriptConnection, ...departments }),
          assign('file1', 'writer@dbgate-plugin-csv', { fileName: 'departments.csv' }),
          copyStream('table1', 'file1'),
          assign('file2', 'reader@dbgate-plugin-csv', { fileName: 'departments.csv' }),
          assign('table2', 'tableWriter', { connection: scriptConnection, ...imported, createIfNotExists: true }),
          copyStream('file2', 'table2'),
        ],
      },
    });
    await retry(
      async () => childProcesses(server.pid).filter(x => x.includes(runid)),
      x => x.length === 0
    );
    const exportedFile = path.join(env.WORKSPACE_DIR, 'run', runid, 'departments.csv');
    const exported = fs.readFileSync(exportedFile, 'utf-8');
    // columns contain an ID of the new table
    const { rows: importedRows } = await call('database-connections/query-data', {
      ...db,
      sql: 'SELECT * FROM departments_imported ORDER BY id',
    });
    const copyProcesses = fs
      .readFileSync(sidecarLog, 'utf-8')
      .split('\n')
      .filter(x => x === 'copyProcess').length;
    return {
      results: { structure, query, selected, saved, preview, rows, info, exported, importedRows },
      processes,
      processesAfterSave,
      copyProcesses,
    };
  } finally {
    server.kill();
  }
}

const databases = [postgres, ...mysqlServers.map(mysqlDatabase), sqliteDatabase, ...(mssql ? [mssqlDatabase] : [])];
databases.forEach((server, index) => {
  test(`API server gives the same results with the sidecar: ${server.name}`, async () => {
    await server.create();
    try {
      const port = 20000 + ((process.pid * 10) % 10000) + index * 2;
      const js = await runScenario(server, port, false);
      // both scenarios change the same row
      await server.run("UPDATE departments SET name = 'Ops', budget = NULL WHERE id = 2");
      await server.run('DROP TABLE departments_imported');
      const rust = await runScenario(server, port + 1, true);
      assert.deepEqual(rust.results, js.results);
      assert.ok(js.results.query.rows.length >= 4);
      assert.deepEqual(
        js.results.rows.map(x => Number(x.x)),
        [501, 502, 503]
      );
      const [saved] = js.results.saved[2].rows;
      assert.equal(saved.name, 'Ops;2');
      assert.equal(Number(saved.budget.$decimal ?? saved.budget), 20);
      assert.match(js.results.exported, /Ops;2/);
      assert.ok(js.results.importedRows.length >= 2);
      assert.equal(js.copyProcesses, 0);
      assert.equal(rust.copyProcesses, 2, 'export and import');
      assert.equal(rust.processesAfterSave.length, 1, 'JS process is not needed for saving');
      const sidecars = rust.processes.filter(x => x.startsWith(process.env.DBGATE_RUST_SIDECAR));
      assert.equal(sidecars.length, 2, `Processes: ${rust.processes.join('\n')}`);
      assert.ok(js.processes.length >= 2 && js.processes.every(x => x.includes('--is-forked-api')));
    } finally {
      await server.drop();
    }
  });
});
