// Runs the same requests as the frontend against the whole API server, with and without the sidecar.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn } = require('child_process');
const { psql, connection, childEnv, root } = require('./harness');

const database = `sidecar_api_test_${process.pid}`;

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

async function runScenario(port, useSidecar) {
  const env = {
    ...childEnv,
    DEVMODE: '1',
    WORKSPACE_DIR: fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-api-test-')),
    PORT: String(port),
    CONNECTIONS: 'pg',
    ENGINE_pg: connection.engine,
    SERVER_pg: connection.server,
    PORT_pg: connection.port,
    USER_pg: connection.user,
    PASSWORD_pg: connection.password,
  };
  if (!useSidecar) delete env.DBGATE_RUST_SIDECAR;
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
    const db = { conid: 'pg', database };

    const structure = await retry(
      () => call('database-connections/structure', db),
      x => x.tables?.length > 0
    );
    const query = await call('database-connections/query-data', { ...db, sql: 'SELECT * FROM all_types' });
    const select = {
      commandType: 'select',
      from: { name: { schemaName: 'public', pureName: 'departments' } },
      selectAll: true,
      orderBy: [{ exprType: 'column', columnName: 'id', direction: 'DESC' }],
    };
    const selected = await call('database-connections/sql-select', { ...db, select });
    const preview = await call('database-connections/sql-preview', {
      ...db,
      objects: [{ schemaName: 'public', pureName: 'departments', objectTypeField: 'tables' }],
      options: { createTables: true },
    });

    const session = await call('sessions/create', db);
    await call('sessions/execute-query', { sesid: session.sesid, sql: 'SELECT generate_series(1, 1000) AS x' });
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
    const processes = childProcesses(server.pid).filter(x => /databaseConnectionProcess|sessionProcess/.test(x));
    return { results: { structure, query, selected, preview, rows, info }, processes };
  } finally {
    server.kill();
  }
}

test('API server gives the same results with the sidecar', async () => {
  psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
  try {
    psql(database, ['-f', path.join(__dirname, 'schema.sql')]);
    const port = 20000 + (process.pid % 10000);
    const [js, rust] = await Promise.all([runScenario(port, false), runScenario(port + 1, true)]);
    assert.deepEqual(rust.results, js.results);
    assert.equal(js.results.query.rows.length, 5);
    assert.deepEqual(js.results.rows, [{ x: 501 }, { x: 502 }, { x: 503 }]);
    const sidecars = rust.processes.filter(x => x.startsWith(process.env.DBGATE_RUST_SIDECAR));
    assert.equal(sidecars.length, 2, `Processes: ${rust.processes.join('\n')}`);
    assert.ok(js.processes.length >= 2 && js.processes.every(x => x.includes('--is-forked-api')));
  } finally {
    psql('postgres', ['-c', `DROP DATABASE ${database} WITH (FORCE)`]);
  }
});
