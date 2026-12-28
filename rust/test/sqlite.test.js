// Compares the Rust sidecar with JS processes, no server is needed.
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const { TestProcess, readJsl, implementations, compare, normalizeSessionMessages, sqlite } = require('./harness');
const { sampleSelects } = require('./selects');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), "dbgate-sqlite-é'"));
const databaseFile = path.join(directory, 'test.db');
const table = { pureName: 'departments' };

const client = sqlite.openClient(databaseFile);
client.exec(fs.readFileSync(path.join(__dirname, 'schema-sqlite.sql'), 'utf-8'));
after(() => {
  client.close();
  fs.rmSync(directory, { recursive: true });
});

const create = (implementation, processName, override = {}) =>
  new TestProcess(implementation, processName, { ...sqlite.connection, databaseFile, ...override });

/** Opens a connection, which is refused */
async function connectWithError(implementation, override) {
  const process = create(implementation, 'databaseConnectionProcess', override);
  process.connectDatabase('test.db').catch(() => {});
  await process.exited;
  return process.messages.filter(x => x.status?.name == 'error' || x.msgtype == 'error').map(({ counter, ...x }) => x);
}

describe('database process', () => {
  const processes = {};
  before(async () => {
    for (const x of implementations) {
      processes[x] = create(x, 'databaseConnectionProcess');
      await processes[x].connectDatabase('test.db');
    }
  });
  after(() => Promise.all(Object.values(processes).map(x => x.close())));

  const query = (x, sql) => processes[x].request({ msgtype: 'queryData', sql });
  const refresh = async (x, isFullRefresh = false) => {
    const from = processes[x].messages.length;
    processes[x].send({ msgtype: 'syncModel', isFullRefresh });
    await processes[x].waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
    return processes[x].messages.slice(from).map(m => m.status?.name ?? m.msgtype);
  };
  const getStructure = async x => (await processes[x].request({ msgtype: 'getStructure' })).structure;

  test('messages sent when connecting', async () => {
    const messages = await compare(async x =>
      processes[x].messages.map(({ msgtype, status, version }) => ({ msgtype, status, version }))
    );
    assert.ok(messages.length > 5);
    assert.match(messages[1].version.versionText, /^SQLite 3/);
  });

  test('structure', async () => {
    const structure = await compare(getStructure);
    assert.equal(structure.views.length, 1);
    assert.equal(structure.triggers.length, 2);
    const employees = structure.tables.find(x => x.pureName.startsWith('Employees'));
    assert.equal(employees.foreignKeys.length, 2);
    assert.equal(employees.indexes.length, 3);
    assert.equal(employees.primaryKey.columns.length, 2);
    const departments = structure.tables.find(x => x.pureName == 'departments');
    assert.equal(departments.uniques.length, 1);
    assert.ok(departments.columns[0].autoIncrement);
  });

  test('schemas', () => compare(x => processes[x].request({ msgtype: 'schemaList' })));

  const queries = {
    'all types': 'SELECT * FROM all_types',
    'empty result': 'SELECT * FROM all_types WHERE false',
    'duplicate columns': 'SELECT 1 AS a, 2 AS a, 3 AS "", x\'01\' AS b, 4 AS b, 5 AS "2", id FROM departments',
    'columns without a table': 'SELECT d.id AS x, upper(name) AS u, 1.50, 1e2, NULL, true, d.rowid FROM departments d',
    join: 'SELECT * FROM departments d LEFT JOIN "Employees ""x""" e ON e.dep_id = d.id',
    view: 'SELECT * FROM v_dep',
    'no result': 'CREATE TABLE IF NOT EXISTS no_key (a)',
    pragma: 'PRAGMA table_info(departments)',
    explain: 'EXPLAIN QUERY PLAN SELECT * FROM departments',
    returning: 'INSERT INTO no_key VALUES (1), (2) RETURNING a, a + 1',
    'empty query': '',
    comment: '-- nothing',
    'trailing comment': 'SELECT 1; -- x\n/* y */ ;',
    'syntax error': 'SELEC 1',
    'multiple statements': 'SELECT 1; SELECT 2',
    'missing table': 'SELECT * FROM missing',
    'double quoted string': 'SELECT "text"',
    'error in a row': 'SELECT abs(c_int) FROM all_types',
    'compile options': "SELECT * FROM pragma_compile_options WHERE compile_options NOT LIKE 'COMPILER=%'",
    'full text': `SELECT highlight(docs, 1, '<', '>') AS h FROM docs WHERE docs MATCH 'text'`,
    json: `SELECT json_extract('{"a": [1, 2]}', '$.a') AS a, '[1]' ->> 0 AS b`,
    functions: `SELECT sqrt(2), percentile(id, 50), soundex('x'), date('2024-02-30'), -0.0, 1/3.0 FROM departments`,
    'delete with limit': 'DELETE FROM no_key ORDER BY a LIMIT 1',
    'protected table': 'DELETE FROM sqlite_master',
    'not allowed function': "SELECT load_extension('x')",
    'zero byte in SQL': 'SELECT 1 AS a\0, 2 AS b',
    unicode: `SELECT 'é😀' AS "sloupec é😀"`,
  };
  for (const [name, sql] of Object.entries(queries)) {
    test(`queryData: ${name}`, () => compare(x => query(x, sql)));
  }

  test('sqlSelect', async () => {
    const removeSchema = value => JSON.parse(JSON.stringify(value, (key, x) => (key == 'schemaName' ? undefined : x)));
    for (const select of removeSchema(sampleSelects)) {
      await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
    }
    const expr = { exprType: 'column', columnName: 'created' };
    const columns = ['YEAR', 'MONTH', 'WEEK', 'DAY', 'HOUR', 'MINUTE'].map(x => ({
      exprType: 'transform',
      transform: `TRUNC:${x}`,
      expr,
      alias: x,
    }));
    const { rows } = await compare(x =>
      processes[x].request({
        msgtype: 'sqlSelect',
        select: { commandType: 'select', from: { name: table }, columns },
      })
    );
    assert.equal(rows[2].DAY, '2024-01-02 00:00:00');
  });

  test('loadFieldValues', async () => {
    const requests = [
      { ...table, field: 'name' },
      { ...table, field: 'name', search: ' d  e ' },
      { ...table, field: 'missing' },
      { pureName: 'all_types', field: 'c_any' },
    ];
    for (const request of requests) {
      await compare(x => processes[x].request({ msgtype: 'loadFieldValues', ...request }));
    }
  });

  test('runScript', async () => {
    const { rows } = await compare(async x => {
      const script = (sql, options) => processes[x].request({ msgtype: 'runScript', sql, ...options });
      client.exec('DROP TABLE IF EXISTS s; CREATE TABLE s (id int)');
      const results = [
        await script('INSERT INTO s VALUES (1); SELEC', { useTransaction: true }),
        await script('INSERT INTO s VALUES (2); SELECT 1; INSERT INTO s VALUES (3);', { useTransaction: true }),
        await script('INSERT INTO s VALUES (4); SELEC; INSERT INTO s VALUES (5)'),
        await script('INSERT INTO s VALUES (6); COMMIT'),
        await script('ROLLBACK; INSERT INTO s VALUES (7)'),
        await script('CREATE TRIGGER ts AFTER INSERT ON s BEGIN SELECT 1; SELECT 2; END; DROP TRIGGER ts'),
        await script(''),
      ];
      const rows = client.prepare('SELECT * FROM s').all();
      client.exec('DROP TABLE s');
      return { results, rows };
    });
    assert.deepEqual(
      rows.map(x => x.id),
      [2, 3, 6, 7]
    );
  });

  describe('saving data', () => {
    const editable = { pureName: 'editable' };
    const save = (x, changes) =>
      processes[x].request({
        msgtype: 'saveTableData',
        changeSet: { inserts: [], updates: [], deletes: [], ...changes },
      });
    const compareChanges = callback =>
      compare(async x => {
        client.exec(`DROP TABLE IF EXISTS editable;
          CREATE TABLE editable (
            id integer PRIMARY KEY AUTOINCREMENT NOT NULL, name text NOT NULL, num decimal, big integer, bin blob,
            flag boolean, created datetime, js json, dep_id int REFERENCES departments(id)
          );
          INSERT INTO editable (name, num) VALUES ('first', 1.5), ('second', NULL), ('third', 3)`);
        await refresh(x);
        const response = await callback(x);
        return { response, rows: client.prepare('SELECT *, hex(bin) AS bin FROM editable ORDER BY id').all() };
      });

    test('insert, update and delete', async () => {
      const { response, rows } = await compareChanges(x =>
        save(x, {
          inserts: [
            {
              ...editable,
              insertedRowIndex: 0,
              fields: {
                name: `it's; "x" \\ $$ é😀`,
                num: { $decimal: '1234567890.1234' },
                big: { $bigint: '9223372036854775807' },
                bin: { $binary: { base64: 'AP8Q' } },
                flag: true,
                created: '2024-01-02T03:04:05.678Z',
                js: { a: [1, "b'c", null] },
                dep_id: 1,
              },
            },
            { ...editable, insertedRowIndex: 1, fields: { id: 100, name: 'line 1;\nline 2', num: null } },
          ],
          updates: [{ ...editable, condition: { id: 1 }, fields: { name: 'changed', flag: false, num: null } }],
          deletes: [{ ...editable, condition: { id: 2 } }],
        })
      );
      assert.deepEqual(response, {});
      assert.deepEqual(
        rows.map(x => x.id),
        [1, 3, 4, 100]
      );
      assert.equal(rows[2].bin, '00FF10');
    });

    test('all changes are rolled back after an error', async () => {
      const { response, rows } = await compareChanges(async x => [
        await save(x, {
          inserts: [{ ...editable, insertedRowIndex: 0, fields: { name: 'new' } }],
          updates: [{ ...editable, condition: { id: 1 }, fields: { dep_id: 12345 } }],
        }),
        await save(x, { updates: [{ ...editable, condition: { id: 3 }, fields: { name: 'after' } }] }),
      ]);
      assert.match(response[0].errorMessage, /FOREIGN KEY constraint/);
      assert.deepEqual(response[1], {});
      assert.deepEqual(
        rows.map(x => x.name),
        ['first', 'second', 'after']
      );
    });

    test('query result', async () => {
      const { response, rows } = await compareChanges(async x => {
        const saveResult = (changeSet, sql) => processes[x].request({ msgtype: 'saveQueryResultData', changeSet, sql });
        const update = { ...editable, condition: { id: 1 }, fields: { name: "it's" } };
        return [
          await saveResult({ inserts: [], updates: [update], deletes: [] }),
          await saveResult({ updates: [update] }, 'UPDATE editable SET num = 77 WHERE id = 3'),
          await saveResult({ updates: [{ ...update, fields: { missing: 1 } }] }),
        ];
      });
      assert.deepEqual(response[0], { result: { state: 'ok' } });
      assert.ok(response[2].errorMessage);
      assert.equal(rows[0].name, "it's");
    });

    test('read only connection', async () => {
      const { response } = await compareChanges(async x => {
        const process = create(x, 'databaseConnectionProcess', { isReadOnly: true });
        await process.connectDatabase('test.db');
        const changeSet = { inserts: [], updates: [], deletes: [{ ...editable, condition: { id: 1 } }] };
        const res = [
          await process.request({ msgtype: 'saveTableData', changeSet }),
          await process.request({ msgtype: 'queryData', sql: 'DELETE FROM editable' }),
          await process.request({ msgtype: 'queryData', sql: 'SELECT count(*) AS c FROM editable' }),
        ];
        await process.close();
        return res;
      });
      assert.match(response[0].errorMessage, /readonly database/);
      assert.equal(response[2].rows[0].c, 3);
    });

    after(async () => {
      client.exec('DROP TABLE IF EXISTS editable');
      for (const x of implementations) await refresh(x);
    });
  });

  test('locked database', async () => {
    client.exec('BEGIN EXCLUSIVE');
    try {
      const { errorMessage } = await compare(x => query(x, 'SELECT * FROM departments'));
      assert.equal(errorMessage, 'database is locked');
    } finally {
      client.exec('ROLLBACK');
    }
  });

  test('incremental refresh', async () => {
    const steps = [
      '',
      'CREATE TABLE added (id int PRIMARY KEY, dep_id int REFERENCES departments(id))',
      'ALTER TABLE added ADD COLUMN x varchar(7)',
      'CREATE INDEX ix_added ON added (x)',
      'DROP INDEX ix_added; CREATE VIEW v2 AS SELECT id FROM added',
      'CREATE TRIGGER a_first AFTER DELETE ON departments BEGIN SELECT 1; END; DROP TRIGGER t_view',
      'DROP VIEW v2; DROP TABLE added; CREATE VIEW added AS SELECT 1 AS x',
      'DROP VIEW added',
    ];
    for (const step of steps) {
      client.exec(step);
      await compare(async x => ({ names: await refresh(x), structure: await getStructure(x) }));
    }
    const structure = await compare(async x => ({ names: await refresh(x, true), ...(await getStructure(x)) }));
    assert.deepEqual(structure.triggers.map(x => x.pureName).sort(), ['a_first', 't_dep']);
  });

  test('messages not implemented in Rust', async () => {
    assert.equal(processes.rust.jsForks, 0, 'JS process should not be used until now');
    const objects = [{ ...table, objectTypeField: 'tables' }];
    const { sql } = await compare(x =>
      processes[x].request({ msgtype: 'sqlPreview', objects, options: { createTables: true, createIndexes: true } })
    );
    assert.match(sql, /CREATE TABLE/);
    assert.equal(processes.rust.jsForks, 1);
  });

  test('files which cannot be opened', async () => {
    const missingDirectory = await compare(x => connectWithError(x, { databaseFile: '/missing/x.db' }));
    assert.match(missingDirectory[0].status.message, /directory does not exist/);
    await compare(x => connectWithError(x, { databaseFile: path.join(directory, 'missing.db'), isReadOnly: true }));
    const text = path.join(directory, 'text.txt');
    fs.writeFileSync(text, 'This is not a database, it is only a text file.\n'.repeat(100));
    const [{ status }] = await compare(x => connectWithError(x, { databaseFile: text }));
    assert.equal(status.message, 'file is not a database');
  });

  test('new file', async () => {
    await compare(async x => {
      const process = create(x, 'databaseConnectionProcess', { databaseFile: path.join(directory, `new-${x}.db`) });
      await process.connectDatabase('new.db');
      const res = await process.request({ msgtype: 'getStructure' });
      await process.close();
      return res;
    });
  });

  test('invalid view', async () => {
    const file = path.join(directory, 'invalid.db');
    const other = sqlite.openClient(file);
    other.exec('CREATE TABLE t (a); CREATE VIEW v AS SELECT * FROM missing');
    other.close();
    const { tables, views } = await compare(async x => {
      const process = create(x, 'databaseConnectionProcess', { databaseFile: file });
      await process.connectDatabase('invalid.db');
      const { structure } = await process.request({ msgtype: 'getStructure' });
      await process.close();
      return structure;
    });
    assert.equal(tables.length, 1);
    assert.deepEqual(views[0].columns, []);
  });
});

describe('session process', () => {
  const processes = {};
  before(() => {
    for (const x of implementations) {
      processes[x] = create(x, 'sessionProcess', { defaultIsolationLevel: 'ignored' });
      processes[x].connectSession('test.db');
    }
  });
  after(() => Promise.all(Object.values(processes).map(x => x.close())));

  const execute = async (x, sql, options = {}) =>
    normalizeSessionMessages(await processes[x].execute({ msgtype: 'executeQuery', sql, ...options }));

  const queries = {
    'more results': 'SELECT * FROM all_types; SELECT 1 AS a, 2 AS a; SELECT * FROM departments WHERE false',
    'changes and results': `CREATE TABLE s1 (a); INSERT INTO s1 VALUES (1), (2); SELECT * FROM s1; UPDATE s1 SET a = 3;
      INSERT INTO s1 VALUES (5) RETURNING a; DROP TABLE s1`,
    'without changes': 'CREATE TABLE IF NOT EXISTS departments (a)',
    empty: '',
    comment: '-- x',
    'trailing comment': 'SELECT 1 AS a; -- x',
    trigger:
      'CREATE TRIGGER ts AFTER INSERT ON departments BEGIN SELECT 1; SELECT 2; END; DROP TRIGGER ts; SELECT 5 AS a',
    'syntax error': 'SELECT 1 AS a;\nSELEC;\nSELECT 2',
    'error in a row': 'SELECT 1 AS a; SELECT abs(c_int) FROM all_types; SELECT 2',
    'own transaction': 'BEGIN; SELECT 1; COMMIT',
    'commit inside': 'INSERT INTO no_key VALUES (1); COMMIT; SELECT 2 AS a',
    'rollback inside': 'INSERT INTO no_key VALUES (1); ROLLBACK',
    'rollback after conflict': `CREATE TABLE s2 (a UNIQUE ON CONFLICT ROLLBACK); INSERT INTO s2 VALUES (1), (1)`,
  };
  for (const [name, sql] of Object.entries(queries)) {
    test(`executeQuery: ${name}`, () => compare(x => execute(x, sql)));
  }

  test('failed query is rolled back', async () => {
    const res = await compare(async x => [
      await execute(x, "INSERT INTO no_key VALUES ('rolled back'); SELEC"),
      await execute(x, "SELECT count(*) AS c FROM no_key WHERE a = 'rolled back'"),
    ]);
    assert.equal(res[1].find(x => x.content).content[1].c, 0);
  });

  test('transactions', async () => {
    const count = 'SELECT count(*) AS c FROM no_key';
    await compare(async x => {
      client.exec('DELETE FROM no_key');
      const control = async command =>
        normalizeSessionMessages(await processes[x].execute({ msgtype: 'executeControlCommand', command }));
      return [
        await control('beginTransaction'),
        await execute(x, `INSERT INTO no_key VALUES (1); ${count}`),
        await execute(x, 'INSERT INTO no_key VALUES (1); SELEC'),
        await execute(x, count),
        await control('rollbackTransaction'),
        await execute(x, count),
        await control('beginTransaction'),
        await execute(x, 'INSERT INTO no_key VALUES (1); DELETE FROM no_key WHERE a = 1'),
        await control('commitTransaction'),
        await execute(x, count, { autoCommit: true }),
        await processes[x].execute({ msgtype: 'setIsolationLevel', level: 'SERIALIZABLE' }),
      ];
    });
  });

  test('saving of a query result', () =>
    compare(async x => {
      client.exec(
        "DROP TABLE IF EXISTS s3; CREATE TABLE s3 (id integer PRIMARY KEY, a); INSERT INTO s3 VALUES (1, 'x')"
      );
      const changeSet = {
        inserts: [],
        updates: [{ pureName: 's3', condition: { id: 1 }, fields: { a: 'y' } }],
        deletes: [],
      };
      const responses = [
        await processes[x].request({ msgtype: 'saveQueryResultData', changeSet }),
        await processes[x].request({ msgtype: 'saveQueryResultData', changeSet, autoCommit: true }),
      ];
      return { responses, rows: client.prepare('SELECT * FROM s3').all() };
    }));

  test('executeReader', async () => {
    const fileName = path.join(directory, 'query.sql');
    fs.writeFileSync(fileName, 'SELECT 5 AS a');
    let index = 0;
    for (const message of [{ sql: 'SELECT * FROM all_types' }, { fileName }]) {
      const content = await compare(async x => {
        const jslid = `reader-${x}-${index}`;
        await processes[x].execute({ msgtype: 'executeReader', jslid, ...message });
        return readJsl(jslid);
      });
      assert.ok(content.length > 1);
      index += 1;
    }
    for (const sql of ['SELEC', 'CREATE TABLE s4 (a)']) {
      for (const x of implementations) {
        const messages = await processes[x].execute({ msgtype: 'executeReader', jslid: 'reader-error', sql });
        assert.equal(messages[0].info.severity, 'error');
        assert.equal(messages.at(-1).msgtype, 'done');
      }
    }
  });

  test('rows limit', async () => {
    const sql = 'SELECT 1 AS a; WITH RECURSIVE n AS (SELECT 1 x UNION ALL SELECT x + 1 FROM n) SELECT x FROM n';
    const messages = {};
    await compare(async x => {
      const process = create(x, 'sessionProcess');
      process.connectSession('test.db');
      process.send({ msgtype: 'executeQuery', sql, limitRows: 10 });
      await process.exited;
      messages[x] = normalizeSessionMessages(process.messages);
      return messages[x].filter(m => m.info);
    });
    // JS process exits before it sends any result
    assert.deepEqual(
      messages.rust.filter(x => x.msgtype == 'endrecordset').map(x => x.rowCount),
      [1, 10]
    );
  });

  test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
});
