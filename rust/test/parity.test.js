// Compares the Rust sidecar with JS processes. Needs a PostgreSQL server, see rust/README.md
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { spawnSync } = require('child_process');
const { TestProcess, psql, readJsl, packageRequire, apiRequire } = require('./harness');

const database = `sidecar_test_${process.pid}`;
const implementations = ['js', 'rust'];

before(() => {
  psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
  psql(database, ['-f', path.join(__dirname, 'schema.sql')]);
});
after(() => {
  psql('postgres', ['-c', `DROP DATABASE ${database} WITH (FORCE)`]);
});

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

const countStructure = structure => structure.tables.length + structure.views.length + structure.functions.length;

describe('database process', () => {
  const processes = {};
  before(async () => {
    for (const implementation of implementations) {
      processes[implementation] = new TestProcess(implementation, 'databaseConnectionProcess');
      await processes[implementation].connectDatabase(database);
    }
  });
  after(() => Promise.all(Object.values(processes).map(x => x.close())));

  test('messages sent when connecting', async () => {
    const messages = await compare(async x =>
      processes[x].messages.map(({ msgtype, status, version }) => ({ msgtype, status, version }))
    );
    assert.ok(messages.length > 5);
  });

  test('structure', async () => {
    const { structure } = await compare(x => processes[x].request({ msgtype: 'getStructure' }));
    assert.ok(countStructure(structure) >= 11);
    assert.ok(structure.tables.some(x => x.foreignKeys.length && x.indexes.length));
  });

  test('schemas', async () => {
    const { result } = await compare(x => processes[x].request({ msgtype: 'schemaList' }));
    assert.ok(result.some(x => x.isDefault));
  });

  const queries = {
    'all types': 'SELECT * FROM all_types',
    'empty result': 'SELECT * FROM all_types WHERE false',
    'duplicate columns': 'SELECT 1 AS a, 2 AS a, 3 AS a2, 4 AS a, id FROM departments',
    'columns without a table': 'SELECT d.id AS x, upper(name) AS u, count(*) OVER () FROM departments d',
    join: 'SELECT * FROM departments d LEFT JOIN "Employees ""x""" e ON e.dep_id = d.id',
    view: 'SELECT * FROM v_dep',
    'no result': 'SET search_path = public',
    'multiple statements': 'SELECT 1; SELECT 2',
    'empty query': '',
    'no columns': 'SELECT FROM departments',
    'syntax error': 'SELEC 1',
    'runtime error': 'SELECT 1 / (id - 1) FROM departments ORDER BY id DESC',
    copy: 'COPY departments FROM STDIN',
  };
  for (const [name, sql] of Object.entries(queries)) {
    test(`queryData: ${name}`, () => compare(x => processes[x].request({ msgtype: 'queryData', sql })));
  }

  test('queryData: timeout', async () => {
    const res = await compare(x =>
      processes[x].request({ msgtype: 'queryData', sql: 'SELECT pg_sleep(5)', commandTimeout: 100 })
    );
    assert.match(res.errorMessage, /statement timeout/);
  });

  test('sqlSelect', async () => {
    for (const select of sampleSelects) {
      await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
    }
  });

  test('loadFieldValues', async () => {
    const name = { schemaName: 'public', pureName: 'departments' };
    const requests = [
      { ...name, field: 'name' },
      { ...name, field: 'name', search: ' d  e ' },
      { ...name, field: 'missing' },
      { schemaName: 'other', pureName: 'child', field: 'c', dataType: 'uuid' },
    ];
    for (const request of requests) {
      await compare(x => processes[x].request({ msgtype: 'loadFieldValues', ...request }));
    }
  });

  test('runScript', () =>
    compare(async x => {
      const results = [
        await processes[x].request({
          msgtype: 'runScript',
          useTransaction: true,
          sql: `CREATE TABLE s_${x} (id int); INSERT INTO s_${x} VALUES (1); SELEC`,
        }),
        await processes[x].request({
          msgtype: 'runScript',
          sql: `CREATE FUNCTION f_${x}() RETURNS int AS $$ BEGIN; RETURN 1; END; $$ LANGUAGE plpgsql;`,
        }),
        await processes[x].request({
          msgtype: 'runScript',
          sql: `CREATE FUNCTION f_${x}() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql; DROP FUNCTION f_${x}();`,
        }),
      ];
      return { results, table: psql(database, ['-c', `SELECT to_regclass('s_${x}')`]) };
    }));

  describe('saving data', () => {
    const table = { schemaName: 'public', pureName: 'editable' };
    const dump = () => psql(database, ['-c', 'SELECT * FROM editable ORDER BY id']);
    const save = (x, changes) =>
      processes[x].request({
        msgtype: 'saveTableData',
        changeSet: { inserts: [], updates: [], deletes: [], ...changes },
      });
    const refresh = async x => {
      const from = processes[x].messages.length;
      processes[x].send({ msgtype: 'syncModel', isFullRefresh: false });
      await processes[x].waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
    };
    // both implementations change the same data, the table is created again for each of them
    const compareChanges = callback =>
      compare(async x => {
        psql(database, [
          '-c',
          `DROP TABLE IF EXISTS editable;
           CREATE TABLE editable (
             id serial PRIMARY KEY, name varchar(20) NOT NULL, num numeric(20,4), big int8, bin bytea, js jsonb, js_text json,
             arr int[], uid uuid, flag bool, created timestamp, created_tz timestamptz, f float8, d date, dep_id int,
             FOREIGN KEY (dep_id) REFERENCES departments(id) DEFERRABLE INITIALLY DEFERRED
           );
           INSERT INTO editable (name, num) VALUES ('first', 1.5), ('second', NULL), ('third', 3)`,
        ]);
        await refresh(x);
        const response = await callback(x);
        return { response, rows: dump() };
      });

    test('insert, update and delete', async () => {
      const { response, rows } = await compareChanges(x =>
        save(x, {
          inserts: [
            {
              ...table,
              insertedRowIndex: 0,
              fields: {
                name: `it's; "x" \\ $$ é😀`,
                num: { $decimal: '1234567890.1234' },
                big: { $bigint: '9223372036854775807' },
                bin: { $binary: { base64: 'AP8Q' } },
                js: { a: [1, "b'c", null] },
                js_text: '{"x": 1}',
                arr: '{1,2}',
                uid: 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
                flag: true,
                created: '2024-01-02T03:04:05.678Z',
                created_tz: '2024-01-02 03:04:05+02',
                f: 1e-7,
                d: '2024-02-29',
                dep_id: 1,
              },
            },
            { ...table, insertedRowIndex: 1, fields: { id: 100, name: 'line 1;\nline 2', num: null } },
          ],
          updates: [{ ...table, condition: { id: 1 }, fields: { name: 'changed', flag: false, num: null } }],
          deletes: [{ ...table, condition: { id: 2 } }],
        })
      );
      assert.deepEqual(response, {});
      assert.match(rows, /changed/);
      assert.match(rows, /9223372036854775807/);
      assert.doesNotMatch(rows, /second/);
    });

    test('row without a primary key value', () =>
      compareChanges(x =>
        save(x, { updates: [{ ...table, condition: { name: 'second', num: null }, fields: { f: 1 } }] })
      ));

    test('no changes', () => compareChanges(x => save(x, {})));

    test('all changes are rolled back after an error', async () => {
      const { response, rows } = await compareChanges(async x => [
        await save(x, {
          inserts: [{ ...table, insertedRowIndex: 0, fields: { name: 'new' } }],
          updates: [{ ...table, condition: { id: 1 }, fields: { name: null } }],
        }),
        // connection is not left in the aborted transaction
        await save(x, { updates: [{ ...table, condition: { id: 3 }, fields: { name: 'after' } }] }),
      ]);
      assert.match(response[0].errorMessage, /not-null constraint/);
      assert.deepEqual(response[1], {});
      assert.doesNotMatch(rows, /new/);
      assert.match(rows, /after/);
    });

    test('error in COMMIT is reported', async () => {
      // not compared, JS process doesn't wait for COMMIT and reports success
      const { errorMessage } = await save('rust', {
        updates: [{ ...table, condition: { id: 1 }, fields: { dep_id: 12345 } }],
      });
      assert.match(errorMessage, /foreign key constraint/);
      assert.doesNotMatch(dump(), /12345/);
      const { rows } = await processes.rust.request({ msgtype: 'queryData', sql: 'SELECT 1 AS x' });
      assert.deepEqual(rows, [{ x: 1 }]);
    });

    test('query result', async () => {
      // the same checks have different codes in database and session process
      const withoutCode = ({ errorMessage, ...rest }) => ({
        ...rest,
        errorMessage: errorMessage?.replace(/^DBGM-\d+/, ''),
      });
      const { response, rows } = await compareChanges(async x => {
        const saveResult = async (changeSet, sql) =>
          withoutCode(await processes[x].request({ msgtype: 'saveQueryResultData', changeSet, sql }));
        const update = { ...table, condition: { id: 1 }, fields: { name: "it's" } };
        return [
          await saveResult({ inserts: [], updates: [update], deletes: [] }),
          await saveResult({ updates: [update] }, 'UPDATE editable SET num = 77 WHERE id = 3'),
          await saveResult({ inserts: [], updates: [], deletes: [update] }),
          await saveResult({ updates: [{ ...update, condition: { id: null } }] }),
          await saveResult({ updates: [{ ...update, fields: { missing: 1 } }] }),
        ];
      });
      assert.deepEqual(response[0], { result: { state: 'ok' } });
      assert.ok(response.slice(2).every(x => x.errorMessage));
      assert.match(rows, /it's/);
      assert.match(rows, /77/);
    });

    test('sent before the structure is loaded', () =>
      compareChanges(async x => {
        const process = new TestProcess(x, 'databaseConnectionProcess');
        const connected = process.connectDatabase(database);
        const updates = [{ ...table, condition: { id: 1 }, fields: { name: 'early' } }];
        const response = await process.request({
          msgtype: 'saveTableData',
          changeSet: { inserts: [], updates, deletes: [] },
        });
        await connected;
        await process.close();
        return response;
      }));

    test('read only connection', async () => {
      const { response } = await compareChanges(async x => {
        const process = new TestProcess(x, 'databaseConnectionProcess', { isReadOnly: true });
        await process.connectDatabase(database);
        const deletes = [{ ...table, condition: { id: 1 } }];
        const res = await process.request({
          msgtype: 'saveTableData',
          changeSet: { inserts: [], updates: [], deletes },
        });
        await process.close();
        return res;
      });
      assert.match(response.errorMessage, /read-only transaction/);
    });

    after(async () => {
      psql(database, ['-c', 'DROP TABLE IF EXISTS editable']);
      for (const x of implementations) await refresh(x);
    });
  });

  test('incremental refresh', async () => {
    const steps = [
      'CREATE TABLE added (id int PRIMARY KEY, dep_id int REFERENCES departments(id))',
      'ALTER TABLE added ADD COLUMN x varchar(7) UNIQUE',
      'CREATE OR REPLACE VIEW v_dep AS SELECT d.id, d.name, count(*) AS cnt, 1 AS extra FROM departments d GROUP BY d.id, d.name',
      'CREATE OR REPLACE FUNCTION no_params() RETURNS void AS $$ SELECT 2 $$ LANGUAGE sql',
      'DROP TABLE added; DROP MATERIALIZED VIEW mv_dep',
      '',
    ];
    for (const sql of steps) {
      psql(database, ['-c', sql]);
      await compare(async x => {
        const from = processes[x].messages.length;
        processes[x].send({ msgtype: 'syncModel', isFullRefresh: false });
        await processes[x].waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
        const names = processes[x].messages.slice(from).map(m => m.status?.name ?? m.msgtype);
        const { structure } = await processes[x].request({ msgtype: 'getStructure' });
        return { names, structure };
      });
    }
  });

  test('messages not implemented in Rust', async () => {
    assert.equal(processes.rust.jsForks, 0, 'JS process should not be used until now');
    const objects = [{ schemaName: 'public', pureName: 'departments', objectTypeField: 'tables' }];
    const { sql } = await compare(x =>
      processes[x].request({ msgtype: 'sqlPreview', objects, options: { createTables: true, createIndexes: true } })
    );
    assert.match(sql, /CREATE TABLE/);
    assert.equal(processes.rust.jsForks, 1);
  });

  test('reconnect with a known structure', async () => {
    const { structure } = await processes.js.request({ msgtype: 'getStructure' });
    await compare(async x => {
      const reconnected = new TestProcess(x, 'databaseConnectionProcess');
      await reconnected.connectDatabase(database, structure);
      await reconnected.close();
      return reconnected.messages.map(m => (m.msgtype == 'structureTime' ? 'time' : m));
    });
  });

  test('separate schemas', () =>
    compare(async x => {
      const process = new TestProcess(x, 'databaseConnectionProcess', { useSeparateSchemas: true });
      await process.connectDatabase(`${database}::other`);
      const { structure } = await process.request({ msgtype: 'getStructure' });
      await process.close();
      return structure;
    }));

  test('read only connection', async () => {
    const res = await compare(async x => {
      const process = new TestProcess(x, 'databaseConnectionProcess', { isReadOnly: true });
      await process.connectDatabase(database);
      const response = await process.request({ msgtype: 'queryData', sql: 'DELETE FROM departments' });
      await process.close();
      return response;
    });
    assert.match(res.errorMessage, /read-only transaction/);
  });

  test('wrong password', async () => {
    const messages = await compare(async x => {
      const process = new TestProcess(x, 'databaseConnectionProcess', { password: 'wrong' });
      process.connectDatabase(database).catch(() => {});
      await process.exited;
      return process.messages;
    });
    assert.ok(messages.some(x => x.status?.name == 'error'));
  });

  test('SSL', async t => {
    if (psql('postgres', ['-c', 'SHOW ssl']).trim() != 'on') return t.skip('SSL is not enabled on the server');
    const caFile = process.env.TEST_SSL_CA_FILE;
    const variants = [{ useSsl: true }, { useSsl: true, sslRejectUnauthorized: true }];
    if (caFile) {
      variants.push({ useSsl: true, sslCaFile: caFile, sslRejectUnauthorized: true });
      variants.push({ useSsl: true, sslCaFile: caFile, sslRejectUnauthorized: true, server: '127.0.0.1' });
    }
    const results = await compare(async x => {
      const states = [];
      for (const variant of variants) {
        const process = new TestProcess(x, 'databaseConnectionProcess', variant);
        process.connectDatabase(database).catch(() => {});
        const { status } = await process.waitFor(m => m.status?.name == 'ok' || m.status?.name == 'error');
        const isConnected = status.name == 'ok';
        const query = { msgtype: 'queryData', sql: 'SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()' };
        states.push(isConnected ? (await process.request(query)).rows : status.name);
        await process.close();
      }
      return states;
    });
    assert.deepEqual(results[0], [{ ssl: true }]);
  });

  test('connection terminated by the server', async () => {
    for (const implementation of implementations) {
      const process = new TestProcess(implementation, 'databaseConnectionProcess');
      await process.connectDatabase(database);
      const { rows } = await process.request({ msgtype: 'queryData', sql: 'SELECT pg_backend_pid() AS pid' });
      psql(database, ['-c', `SELECT pg_terminate_backend(${rows[0].pid})`]);
      await process.exited;
    }
  });

  test('sidecar binary is missing', async () => {
    const saved = process.env.DBGATE_RUST_SIDECAR;
    process.env.DBGATE_RUST_SIDECAR = '/missing/sidecar';
    try {
      const process = new TestProcess('rust', 'databaseConnectionProcess');
      await process.connectDatabase(database);
      const { rows } = await process.request({ msgtype: 'queryData', sql: 'SELECT 1 AS x' });
      assert.deepEqual(rows, [{ x: 1 }]);
      assert.equal(process.jsForks, 1);
      await process.close();
    } finally {
      process.env.DBGATE_RUST_SIDECAR = saved;
    }
  });
});

test('database refused by the sidecar is opened in JS', async () => {
  psql(database, ['-c', 'CREATE DOMAIN geography AS text']);
  try {
    const process = new TestProcess('rust', 'databaseConnectionProcess');
    const connected = process.connectDatabase(database);
    const { rows } = await process.request({ msgtype: 'queryData', sql: 'SELECT 1 AS x' });
    const updates = [{ schemaName: 'public', pureName: 'departments', condition: { id: 2 }, fields: { budget: 5 } }];
    const saved = await process.request({ msgtype: 'saveTableData', changeSet: { inserts: [], updates, deletes: [] } });
    assert.deepEqual(saved, {});
    await connected;
    assert.deepEqual(rows, [{ x: 1 }]);
    assert.equal(process.jsForks, 1);
    await process.close();

    const session = new TestProcess('rust', 'sessionProcess');
    session.connectSession(database);
    const messages = await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1 AS x' });
    assert.ok(messages.some(x => x.msgtype == 'recordset'));
    assert.equal(session.jsForks, 1);
    await session.close();
  } finally {
    psql(database, ['-c', 'DROP DOMAIN geography']);
  }
});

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
      for (const column of content[0].columns ?? []) column.tableId = !!column.tableId;
      return { ...message, content };
    });
  return [...normalized.filter(x => x.info), ...normalized.filter(x => !x.info)];
}

describe('session process', () => {
  const processes = {};
  before(async () => {
    for (const implementation of implementations) {
      processes[implementation] = new TestProcess(implementation, 'sessionProcess');
      processes[implementation].connectSession(database);
    }
  });
  after(() => Promise.all(Object.values(processes).map(x => x.close())));

  const executeWith = async (x, message) => normalizeSessionMessages(await processes[x].execute(message));

  const scripts = {
    'multiple statements': `SELECT * FROM all_types;\n\nSELECT id, name FROM departments ORDER BY id;`,
    'empty recordset': 'SELECT * FROM departments WHERE false',
    'DML and notices': `CREATE TEMP TABLE tmp_x (id int, v text);
      INSERT INTO tmp_x SELECT x, 'v' || x FROM generate_series(1, 5) x;
      UPDATE tmp_x SET v = 'y' WHERE id > 3;
      SELECT add_nums(1);
      DELETE FROM tmp_x RETURNING id;
      DROP TABLE tmp_x`,
    'error on a line': `SELECT 1 AS x;\n\n  SELECT id,\n   missing\nFROM departments;\nSELECT 2 AS y`,
    'error without position': `SELECT 1;\nSELECT 1/0;\nSELECT 2`,
    'function body': `DO $$ BEGIN RAISE WARNING 'a;b'; END; $$; SELECT 3`,
    'rows and error': 'SELECT 10 / (3 - x) AS y FROM generate_series(1, 5) x',
    show: 'SHOW server_version',
    empty: '-- nothing',
  };
  for (const [name, sql] of Object.entries(scripts)) {
    test(`executeQuery: ${name}`, async () => {
      const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, autoCommit: false }));
      assert.ok(messages.length > 0);
    });
  }

  test('columns are connected with tables from the structure', async () => {
    const connected = new TestProcess('js', 'databaseConnectionProcess');
    await connected.connectDatabase(database);
    const { structure } = await connected.request({ msgtype: 'getStructure' });
    await connected.close();
    const sql = 'SELECT d.id, d.name AS n, e.email, 1 AS one FROM departments d, "Employees ""x""" e';
    const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, dbinfo: structure }));
    const { columns } = messages.find(x => x.content).content[0];
    assert.equal(columns[0].isPrimaryKey, true);
    assert.equal(columns[1].sourceColumnName, 'name');
  });

  test('transactions', () =>
    compare(async x => {
      const run = sql => executeWith(x, { msgtype: 'executeQuery', sql });
      const control = command => executeWith(x, { msgtype: 'executeControlCommand', command });
      return [
        await run('CREATE TEMP TABLE tr (id int)'),
        await control('beginTransaction'),
        await run('INSERT INTO tr VALUES (1)'),
        await control('rollbackTransaction'),
        await run('SELECT count(*) FROM tr'),
        await control('beginTransaction'),
        await run('INSERT INTO tr VALUES (1)'),
        await control('commitTransaction'),
        await run('SELECT count(*) FROM tr'),
        await executeWith(x, { msgtype: 'setIsolationLevel', level: 'SERIALIZABLE' }),
        await run('SHOW transaction_isolation'),
        await executeWith(x, { msgtype: 'setIsolationLevel', level: 'WRONG' }),
      ];
    }));

  test('saveQueryResultData', () =>
    compare(async x => {
      await executeWith(x, {
        msgtype: 'executeQuery',
        sql: 'CREATE TEMP TABLE sv (id int, v text); INSERT INTO sv VALUES (1)',
      });
      const changeSet = { updates: [{ pureName: 'sv', condition: { id: 1 }, fields: { v: "it's" } }] };
      return [
        await processes[x].request({ msgtype: 'saveQueryResultData', changeSet }),
        await processes[x].request({ msgtype: 'saveQueryResultData', changeSet: { inserts: [{}] } }),
        await processes[x].request({
          msgtype: 'saveQueryResultData',
          changeSet: { updates: [{ pureName: 'missing', condition: { id: 1 }, fields: { v: 1 } }] },
        }),
        await executeWith(x, { msgtype: 'executeQuery', sql: 'SELECT * FROM sv' }),
      ];
    }));

  test('executeReader', async () => {
    const fileName = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-reader-')), 'q.sql');
    fs.writeFileSync(fileName, 'SELECT * FROM all_types');
    await compare(async x => {
      const results = [];
      for (const message of [{ sql: 'SELECT * FROM departments' }, { fileName }]) {
        const jslid = `reader-${x}-${results.length}`;
        const messages = await processes[x].execute({ msgtype: 'executeReader', jslid, ...message });
        assert.ok(messages.some(m => m.msgtype == 'initializeFile'));
        results.push(readJsl(jslid));
      }
      return results;
    });
  });

  test('rows are published before the query ends', async () => {
    const session = processes.rust;
    const from = session.messages.length;
    session.send({
      msgtype: 'executeQuery',
      sql: 'SELECT x, pg_sleep(CASE x WHEN 5000 THEN 2 ELSE 0 END) FROM generate_series(1, 5000) x',
    });
    const stats = await session.waitFor(x => x.msgtype == 'stats' && x.rowCount > 1000, from, 1500);
    assert.equal(stats.isFinished, false);
    assert.ok(readJsl(stats.jslid).length > 1000);
    await session.waitFor(x => x.msgtype == 'done', from);
  });

  test('rows limit', async () => {
    const run = async x => {
      const process = new TestProcess(x, 'sessionProcess');
      process.connectSession(database);
      process.send({ msgtype: 'executeQuery', sql: 'SELECT generate_series(1, 100000) AS x', limitRows: 10 });
      await process.exited;
      return normalizeSessionMessages(process.messages);
    };
    // JS process usually exits before it sends the recordset, so only the info message can be compared
    const infos = await compare(async x => (await run(x)).filter(m => m.info));
    assert.match(infos[0].info.message, /Rows limit overflow, loaded 10 rows/);
    const recordset = (await run('rust')).find(m => m.msgtype == 'recordset');
    assert.equal(recordset.content.length, 11);
  });

  test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
});

const column = (columnName, alias) => ({ exprType: 'column', columnName, source: { alias: alias ?? 'd' } });
const value = x => ({ exprType: 'value', value: x });
const from = { name: { schemaName: 'public', pureName: 'departments' }, alias: 'd' };
const binary = (left, operator, right) => ({ conditionType: 'binary', left, operator, right });

/** Valid for the test database */
const sampleSelects = [
  {
    commandType: 'select',
    from,
    selectAll: true,
    range: { offset: 0, limit: 2 },
    orderBy: [{ ...column('id'), direction: 'desc' }],
  },
  {
    commandType: 'select',
    from: {
      ...from,
      relations: [
        {
          joinType: 'LEFT JOIN',
          name: { pureName: 'Employees "x"' },
          alias: 'e',
          conditions: [
            binary(column('id'), '=', column('dep_id', 'e')),
            { conditionType: 'isNotNull', expr: column('id') },
          ],
        },
      ],
    },
    columns: [
      { ...column('name'), alias: 'my "alias"' },
      { exprType: 'call', func: 'COUNT', args: [column('id', 'e')], argsPrefix: 'DISTINCT', alias: 'cnt' },
    ],
    where: {
      conditionType: 'or',
      conditions: [
        { conditionType: 'like', left: column('name'), right: value("%e'%") },
        { conditionType: 'not', condition: { conditionType: 'in', expr: column('id'), values: [1, 2.5, null] } },
        { conditionType: 'between', expr: column('id'), left: value(1), right: value(5) },
      ],
    },
    groupBy: [column('name')],
    having: binary({ exprType: 'call', func: 'COUNT', args: [{ exprType: 'raw', sql: '*' }] }, '>', value(0)),
    orderBy: [{ ...column('name'), direction: 'ASC' }],
    topRecords: 10,
  },
  { commandType: 'select', from: { subQueryString: 'SELECT 1 AS a', alias: 'q' }, columns: [column('a', 'q')] },
  { commandType: 'select', from: { name: { pureName: 'missing' } }, selectAll: true },
];

test('SQL generated from sqltree', () => {
  const { dumpSqlSelect } = packageRequire('dbgate-sqltree');
  const driver = apiRequire('utility/requireEngineDriver')('postgres@dbgate-plugin-postgres');
  const id = column('id');
  const expressions = [
    { exprType: 'column', columnName: 'noSource' },
    { exprType: 'column', columnName: 'x', source: { name: { schemaName: 's"', pureName: 't' } } },
    { exprType: 'placeholder' },
    ...[
      null,
      true,
      false,
      "a'b\\",
      1,
      1.5,
      1e21,
      1e-7,
      -0.1,
      { $bigint: '12345678901234567890' },
      { $decimal: '1.10' },
      { $binary: { base64: 'AP8Q' } },
      { type: 'Buffer', data: [0, 255] },
      { b: 1, a: ["x'", null, 1.5] },
      [1, 2],
      {},
    ].map(value),
    { exprType: 'value', value: 5, dataType: 'int' },
    { exprType: 'raw', sql: "^x %s 'raw'" },
    { exprType: 'unaryRaw', expr: id, beforeSql: '(', afterSql: ')::text' },
    { exprType: 'unaryRaw', expr: id },
    { exprType: 'methodCall', method: 'm', args: [id, value(1)], thisObject: id },
    {
      exprType: 'rowNumber',
      orderBy: [
        { ...id, direction: 'desc' },
        { ...id, direction: 'ASC' },
      ],
    },
    { exprType: 'select', select: { commandType: 'select', from, columns: [id], distinct: true } },
    ...[
      'YEAR',
      'MONTH',
      'DAY',
      'GROUP:YEAR',
      'GROUP:MONTH',
      'GROUP:DAY',
      'TRUNC:YEAR',
      'TRUNC:MONTH',
      'TRUNC:WEEK',
      'TRUNC:DAY',
      'TRUNC:HOUR',
      'TRUNC:MINUTE',
      'other',
    ].map(transform => ({ exprType: 'transform', transform, expr: id })),
  ];
  const conditions = [
    ...['isNull', 'isNotNull', 'isEmpty', 'isNotEmpty', 'expression'].map(conditionType => ({
      conditionType,
      expr: id,
    })),
    { conditionType: 'like', left: id, right: value('%x%') },
    { conditionType: 'notLike', left: id, right: value('%x%') },
    { conditionType: 'notIn', expr: id, values: ['a', 1] },
    { conditionType: 'in', expr: id, values: [] },
    { conditionType: 'and', conditions: [] },
    { conditionType: 'exists', subQuery: { commandType: 'select', from, selectAll: true } },
    { conditionType: 'notExists', subQuery: { commandType: 'select', from, selectAll: true, columns: [id] } },
    { conditionType: 'rawTemplate', templateSql: "$$ ~ 'x' OR $$ = 1", expr: id },
  ];
  const selects = [
    ...sampleSelects,
    ...expressions.map(expr => ({ commandType: 'select', from, columns: [expr, { ...expr, alias: 'a' }] })),
    ...conditions.map(where => ({ commandType: 'select', from, selectAll: true, where })),
    {
      commandType: 'select',
      from: { subQuery: sampleSelects[1], alias: 'q' },
      selectAll: true,
      groupBy: [],
      orderBy: [],
    },
  ];
  const { stdout } = spawnSync(process.env.DBGATE_RUST_SIDECAR, ['dumpSqlSelect'], {
    input: selects.map(x => JSON.stringify(x) + '\n').join(''),
    encoding: 'utf-8',
  });
  const rustResults = stdout
    .trimEnd()
    .split('\n')
    .map(x => JSON.parse(x));
  assert.equal(rustResults.length, selects.length);
  selects.forEach((select, index) => {
    const dmp = driver.createDumper();
    dumpSqlSelect(dmp, select);
    assert.deepEqual(rustResults[index], { sql: dmp.s });
  });
});
