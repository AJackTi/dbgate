// Compares JS processes with the Rust sidecar, see rust/README.md. Usage:
// node benchmark.js [postgres|mysql|mariadb|sqlite|mssql|oracle] [copy]
// Import and export are measured with the parameter `copy`.
const fs = require('fs');
const os = require('os');
const path = require('path');
const { fork } = require('child_process');
const {
  TestProcess,
  psql,
  connection: postgresConnection,
  mysqlServers,
  mssql,
  sqlite,
  oracle,
  childEnv,
} = require('./harness');

const COPY_ROWS = 200000;

const engineName = process.argv[2] || 'postgres';
const isOracle = engineName == 'oracle';
// names in Oracle are in upper case
const database = isOracle ? `SIDECAR_BENCH_${process.pid}` : `sidecar_bench_${process.pid}`;
const RUNS = Number(process.env.RUNS || 5);
const SESSION_ROWS = Number(process.env.SESSION_ROWS || 500000);
const QUERY_ROWS = 50000;

const mysqlServer = mysqlServers.find(x => x.name == engineName);
const isMssql = engineName == 'mssql' && mssql;
if (!['postgres', 'sqlite'].includes(engineName) && !mysqlServer && !isMssql && !(isOracle && oracle))
  throw new Error(`Server ${engineName} is not configured`);
const sqliteFile = path.join(os.tmpdir(), `${database}.db`);
let connection =
  engineName == 'sqlite'
    ? { ...sqlite.connection, databaseFile: sqliteFile }
    : isMssql
      ? mssql.connection
      : (mysqlServer?.connection ?? postgresConnection);
const selectRows = count => {
  if (isMssql) return `SELECT TOP ${count} * FROM bench`;
  return `SELECT * FROM bench ${isOracle ? `FETCH FIRST ${count} ROWS ONLY` : `LIMIT ${count}`}`;
};
const COPY_TABLE_SQL = `CREATE TABLE bench_copy AS SELECT * FROM bench WHERE id <= ${COPY_ROWS}`;

async function createPostgresDatabase() {
  psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
  psql(database, [
    '-c',
    `CREATE TABLE bench AS SELECT x AS id, 'name ' || x AS name, md5(x::text) AS hash, x * 1.25 AS price,
         x::bigint * 1000 AS big, x % 3 = 0 AS flag, timestamp '2024-01-01' + x * interval '1 minute' AS created,
         CASE WHEN x % 5 = 0 THEN NULL ELSE x / 7.0::float8 END AS ratio
       FROM generate_series(1, ${SESSION_ROWS}) x`,
    '-c',
    COPY_TABLE_SQL,
    '-c',
    `DO $$ BEGIN FOR i IN 1..200 LOOP
         EXECUTE format('CREATE TABLE t_%s (id serial PRIMARY KEY, a int, b varchar(20), c timestamp, d numeric(10,2))', i);
       END LOOP; END $$`,
    '-c',
    'VACUUM ANALYZE bench',
  ]);
  return () => psql('postgres', ['-c', `DROP DATABASE ${database} WITH (FORCE)`]);
}

async function createMysqlDatabase() {
  const client = await mysqlServer.connectClient();
  await client.query(`CREATE DATABASE ${database}; USE ${database}`);
  // the same data as in PostgreSQL, flag is a number
  await client.query('CREATE TABLE digits (d int); INSERT INTO digits VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)');
  await client.query(
    `CREATE TABLE bench AS SELECT x AS id, concat('name ', x) AS name, md5(x) AS hash, x * 1.25 AS price,
       cast(x * 1000 AS signed) AS big, x % 3 = 0 AS flag, timestamp('2024-01-01') + INTERVAL x MINUTE AS created,
       CASE WHEN x % 5 = 0 THEN NULL ELSE x / 7.0e0 END AS ratio
     FROM (SELECT 1 + a.d + b.d * 10 + c.d * 100 + d.d * 1000 + e.d * 10000 + f.d * 100000 AS x
       FROM digits a, digits b, digits c, digits d, digits e, digits f) numbers WHERE x <= ${SESSION_ROWS}`
  );
  await client.query(COPY_TABLE_SQL);
  for (let i = 1; i <= 200; i++) {
    await client.query(
      `CREATE TABLE t_${i} (id int AUTO_INCREMENT PRIMARY KEY, a int, b varchar(20), c timestamp NULL, d numeric(10,2))`
    );
  }
  return async () => {
    await client.query(`DROP DATABASE ${database}`);
    await client.end();
  };
}

async function createSqliteDatabase() {
  const client = sqlite.openClient(sqliteFile);
  client.exec(
    `CREATE TABLE bench AS
       WITH RECURSIVE numbers AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM numbers WHERE x < ${SESSION_ROWS})
       SELECT x AS id, 'name ' || x AS name, hex(x * 1234567890123) AS hash, x * 1.25 AS price, x * 1000 AS big,
         x % 3 = 0 AS flag, datetime('2024-01-01', x || ' minutes') AS created,
         CASE WHEN x % 5 = 0 THEN NULL ELSE x / 7.0 END AS ratio
       FROM numbers`
  );
  client.exec(COPY_TABLE_SQL);
  for (let i = 1; i <= 200; i++) {
    client.exec(`CREATE TABLE t_${i} (id integer PRIMARY KEY, a int, b varchar(20), c timestamp, d numeric(10,2))`);
  }
  client.close();
  return async () => fs.unlinkSync(sqliteFile);
}

async function createMssqlDatabase() {
  const master = await mssql.connectClient();
  await master.run(`CREATE DATABASE ${database}; ALTER DATABASE ${database} SET RECOVERY SIMPLE`);
  const client = await mssql.connectClient(database);
  await client.run(
    `WITH digits AS (SELECT d FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(d)),
       numbers AS (SELECT 1 + a.d + b.d * 10 + c.d * 100 + d.d * 1000 + e.d * 10000 + f.d * 100000 AS x
         FROM digits a, digits b, digits c, digits d, digits e, digits f)
     SELECT x AS id, cast(concat('name ', x) AS nvarchar(100)) AS name,
       convert(varchar(32), hashbytes('MD5', cast(x AS varchar(10))), 2) AS hash, cast(x * 1.25 AS decimal(12, 2)) AS price,
       cast(x AS bigint) * 1000 AS big, cast(CASE WHEN x % 3 = 0 THEN 1 ELSE 0 END AS bit) AS flag,
       cast(dateadd(minute, x, '2024-01-01') AS datetime2(3)) AS created, CASE WHEN x % 5 = 0 THEN NULL ELSE x / 7e0 END AS ratio
     INTO bench FROM numbers WHERE x <= ${SESSION_ROWS}`
  );
  await client.run(`SELECT * INTO bench_copy FROM bench WHERE id <= ${COPY_ROWS}`);
  for (let i = 1; i <= 200; i++) {
    await client.run(
      `CREATE TABLE t_${i} (id int IDENTITY PRIMARY KEY, a int, b varchar(20), c datetime, d numeric(10,2))`
    );
  }
  client.close();
  return async () => {
    await master.run(`ALTER DATABASE ${database} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE ${database}`);
    master.close();
  };
}

async function createOracleDatabase() {
  const user = await oracle.createUser(database);
  connection = user.connection;
  await user.run(
    `CREATE TABLE bench AS SELECT x AS id, 'name ' || x AS name, rawtohex(standard_hash(x, 'MD5')) AS hash,
       x * 1.25 AS price, x * 1000 AS big, mod(x, 3) AS flag, TIMESTAMP '2024-01-01 00:00:00' + x / 1440 AS created,
       CASE WHEN mod(x, 5) = 0 THEN NULL ELSE x / 7 END AS ratio
     FROM (SELECT (a.l - 1) * 1000 + b.l AS x FROM (SELECT level l FROM dual CONNECT BY level <= ${SESSION_ROWS / 1000}) a,
       (SELECT level l FROM dual CONNECT BY level <= 1000) b)`
  );
  await user.run(
    `BEGIN FOR i IN 1..200 LOOP
       EXECUTE IMMEDIATE 'CREATE TABLE t_' || i || ' (id integer PRIMARY KEY, a int, b varchar2(20), c timestamp, d number(10,2))';
     END LOOP; END;`
  );
  return () => user.drop();
}

const median = values => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

/** Private memory: pages shared between Node processes are not included */
function memory(pid) {
  const read = (file, name) => Number(fs.readFileSync(`/proc/${pid}/${file}`, 'utf-8').match(`${name}:\\s+(\\d+)`)[1]);
  return {
    private: (read('smaps_rollup', 'Private_Dirty') + read('smaps_rollup', 'Private_Clean')) / 1024,
    peak: read('status', 'VmHWM') / 1024,
  };
}

const cpuSeconds = pid => {
  const fields = fs.readFileSync(`/proc/${pid}/stat`, 'utf-8').split(') ')[1].split(' ');
  return (Number(fields[11]) + Number(fields[12])) / 100;
};

async function measure(callback) {
  const started = performance.now();
  await callback();
  return performance.now() - started;
}

async function runDatabase(implementation) {
  const started = performance.now();
  const process = new TestProcess(implementation, 'databaseConnectionProcess', connection);
  const connected = process.connectDatabase(database);
  await process.request({ msgtype: 'queryData', sql: 'SELECT 1' });
  const firstQuery = performance.now() - started;
  await connected;
  const structure = performance.now() - started;
  const { pid } = process.subprocess;
  const idle = memory(pid).private;
  const query = await measure(() => process.request({ msgtype: 'queryData', sql: selectRows(QUERY_ROWS) }));
  await process.close();
  return {
    'DB: start to first query [ms]': firstQuery,
    'DB: start to loaded structure, 200 tables [ms]': structure,
    'DB: private memory after connect [MB]': idle,
    [`DB: queryData ${QUERY_ROWS} rows [ms]`]: query,
  };
}

async function runSession(implementation) {
  let session;
  const start = await measure(async () => {
    session = new TestProcess(implementation, 'sessionProcess', connection);
    session.connectSession(database);
    await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1' });
  });
  const { pid } = session.subprocess;
  const idle = memory(pid).private;
  const cpu = cpuSeconds(pid);
  const time = await measure(async () => {
    session.send({ msgtype: 'executeQuery', sql: selectRows(SESSION_ROWS) });
    const { rowCount } = await session.waitFor(x => x.msgtype == 'endrecordset' && x.rowCount > 1, 0, 900000);
    if (rowCount != SESSION_ROWS) throw new Error(`Unexpected row count ${rowCount}`);
  });
  const result = {
    'Session: start to first result [ms]': start,
    'Session: private memory after connect [MB]': idle,
    [`Session: ${SESSION_ROWS} rows to file [ms]`]: time,
    [`Session: ${SESSION_ROWS} rows, CPU time [ms]`]: (cpuSeconds(pid) - cpu) * 1000,
    [`Session: ${SESSION_ROWS} rows, peak RSS [MB]`]: memory(pid).peak,
  };
  await session.close();
  for (const file of fs.readdirSync(path.join(process.env.WORKSPACE_DIR, 'jsl'))) {
    fs.unlinkSync(path.join(process.env.WORKSPACE_DIR, 'jsl', file));
  }
  return result;
}

let lastCopy = 0;
/** Each implementation runs in a new process, like scripts of import and export */
async function runCopy(implementation) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-bench-'));
  const env = { ...childEnv, WORKSPACE_DIR: directory };
  if (implementation == 'js') delete env.DBGATE_RUST_SIDECAR;
  const args = ['--is-forked-api', '--plugins-dir', path.resolve(__dirname, '../../plugins')];
  const child = fork(path.join(__dirname, 'copyRunner.js'), args, {
    env,
    stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  });
  const receive = () => new Promise(resolve => child.once('message', resolve));
  await receive();
  const target = { ...connection, database, defaultDatabase: database };
  const schemaName = { postgres: 'public', mssql: 'dbo' }[engineName];
  const table = (pureName, props) => ({ connection: target, schemaName, pureName, ...props });
  const newTable = () => ['tableWriter', table(`copy_${++lastCopy}`, { createIfNotExists: true })];
  const csv = { fileName: path.join(directory, 'bench.csv') };
  const jsonl = { fileName: path.join(directory, 'bench.jsonl') };
  const jobs = {
    'export to CSV': { reader: ['tableReader', table('bench_copy')], writer: ['csv.writer', csv] },
    'export to JSONL': { reader: ['tableReader', table('bench_copy')], writer: ['jsonLinesWriter', jsonl] },
    'import from CSV': { reader: ['csv.reader', csv], writer: newTable() },
    'import from JSONL': { reader: ['jsonLinesReader', jsonl], writer: newTable() },
  };
  const result = {};
  for (const [name, job] of Object.entries(jobs)) {
    result[`${COPY_ROWS} rows: ${name} [ms]`] = await measure(async () => {
      const finished = receive();
      child.send({ id: name, job });
      const { error, sidecars } = (await finished).result;
      if (error) throw new Error(`${name}: ${error.message}`);
      if (sidecars != (implementation == 'rust' ? 1 : 0)) throw new Error(`${name}: ${sidecars} sidecars`);
    });
  }
  child.kill();
  fs.rmSync(directory, { recursive: true });
  return result;
}

const runConnections = async x => ({ ...(await runDatabase(x)), ...(await runSession(x)) });

async function main() {
  const runBenchmark = process.argv[3] == 'copy' ? runCopy : runConnections;
  const createDatabase = {
    postgres: createPostgresDatabase,
    sqlite: createSqliteDatabase,
    mssql: createMssqlDatabase,
    oracle: createOracleDatabase,
  };
  const dropDatabase = await (createDatabase[engineName] ?? createMysqlDatabase)();
  try {
    const results = { js: [], rust: [] };
    for (let run = 0; run < RUNS; run++) {
      // implementations are alternated, so they are influenced by the state of the machine in the same way
      for (const implementation of run % 2 ? ['rust', 'js'] : ['js', 'rust']) {
        results[implementation].push(await runBenchmark(implementation));
      }
    }
    const table = {};
    for (const name of Object.keys(results.js[0])) {
      const [js, rust] = ['js', 'rust'].map(x => median(results[x].map(y => y[name])));
      const range = x => {
        const values = results[x].map(y => y[name]);
        return `${Math.min(...values).toFixed(0)}-${Math.max(...values).toFixed(0)}`;
      };
      table[name] = {
        js: +js.toFixed(1),
        rust: +rust.toFixed(1),
        ratio: +(js / rust).toFixed(1),
        'js range': range('js'),
        'rust range': range('rust'),
      };
    }
    console.table(table);
  } finally {
    await dropDatabase();
  }
}

main().then(
  () => process.exit(0),
  err => {
    console.error(err);
    process.exit(1);
  }
);
