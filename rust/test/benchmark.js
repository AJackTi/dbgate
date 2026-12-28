// Compares JS processes with the Rust sidecar, see rust/README.md. Usage: node benchmark.js [postgres|mysql|mariadb|sqlite|oracle]
const fs = require('fs');
const os = require('os');
const path = require('path');
const { TestProcess, psql, connection: postgresConnection, mysqlServers, sqlite, oracle } = require('./harness');

const engineName = process.argv[2] || 'postgres';
const isOracle = engineName == 'oracle';
// names in Oracle are in upper case
const database = isOracle ? `SIDECAR_BENCH_${process.pid}` : `sidecar_bench_${process.pid}`;
const RUNS = Number(process.env.RUNS || 5);
const SESSION_ROWS = Number(process.env.SESSION_ROWS || 500000);
const QUERY_ROWS = 50000;

const mysqlServer = mysqlServers.find(x => x.name == engineName);
if (!['postgres', 'sqlite'].includes(engineName) && !mysqlServer && !(isOracle && oracle))
  throw new Error(`Server ${engineName} is not configured`);
const sqliteFile = path.join(os.tmpdir(), `${database}.db`);
let connection =
  engineName == 'sqlite'
    ? { ...sqlite.connection, databaseFile: sqliteFile }
    : (mysqlServer?.connection ?? postgresConnection);
const limitRows = count => (isOracle ? `FETCH FIRST ${count} ROWS ONLY` : `LIMIT ${count}`);

async function createPostgresDatabase() {
  psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
  psql(database, [
    '-c',
    `CREATE TABLE bench AS SELECT x AS id, 'name ' || x AS name, md5(x::text) AS hash, x * 1.25 AS price,
         x::bigint * 1000 AS big, x % 3 = 0 AS flag, timestamp '2024-01-01' + x * interval '1 minute' AS created,
         CASE WHEN x % 5 = 0 THEN NULL ELSE x / 7.0::float8 END AS ratio
       FROM generate_series(1, ${SESSION_ROWS}) x`,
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
  for (let i = 1; i <= 200; i++) {
    client.exec(`CREATE TABLE t_${i} (id integer PRIMARY KEY, a int, b varchar(20), c timestamp, d numeric(10,2))`);
  }
  client.close();
  return async () => fs.unlinkSync(sqliteFile);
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
  const query = await measure(() =>
    process.request({ msgtype: 'queryData', sql: `SELECT * FROM bench ${limitRows(QUERY_ROWS)}` })
  );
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
    session.send({ msgtype: 'executeQuery', sql: `SELECT * FROM bench ${limitRows(SESSION_ROWS)}` });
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

async function main() {
  const dropDatabase = await (engineName == 'sqlite'
    ? createSqliteDatabase()
    : mysqlServer
      ? createMysqlDatabase()
      : isOracle
        ? createOracleDatabase()
        : createPostgresDatabase());
  try {
    const results = { js: [], rust: [] };
    for (let run = 0; run < RUNS; run++) {
      // implementations are alternated, so they are influenced by the state of the machine in the same way
      for (const implementation of run % 2 ? ['rust', 'js'] : ['js', 'rust']) {
        results[implementation].push({ ...(await runDatabase(implementation)), ...(await runSession(implementation)) });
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
