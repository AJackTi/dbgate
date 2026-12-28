// Compares the Rust sidecar with JS processes. Needs SQL Server, see rust/README.md
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const tls = require('tls');
const { TestProcess, readJsl, implementations, compare, normalizeSessionMessages, mssql } = require('./harness');
const { sampleSelects } = require('./selects');

const DATABASE_NAME = "sidecar_test's";
const quotedDatabase = `[${DATABASE_NAME}]`;
const table = { schemaName: 'dbo', pureName: 'departments' };

if (mssql) describe('SQL Server', testServer);
else test('SQL Server', t => t.skip('MSSQL_HOST is not set'));

function testServer() {
  let client;
  const run = sql => client.run(sql);
  const create = (implementation, processName, override = {}) =>
    new TestProcess(implementation, processName, { ...mssql.connection, ...override });

  before(async () => {
    const master = await mssql.connectClient();
    await master.run(`IF DB_ID('sidecar_test''s') IS NOT NULL
      ALTER DATABASE ${quotedDatabase} SET SINGLE_USER WITH ROLLBACK IMMEDIATE`);
    await master.run(`DROP DATABASE IF EXISTS ${quotedDatabase}`);
    await master.run(`CREATE DATABASE ${quotedDatabase}`);
    master.close();
    client = await mssql.connectClient(DATABASE_NAME);
    await run(fs.readFileSync(path.join(__dirname, 'schema-mssql.sql'), 'utf-8'));
  });
  after(async () => {
    await run(`USE master; ALTER DATABASE ${quotedDatabase} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
      DROP DATABASE ${quotedDatabase}`);
    client.close();
  });

  describe('database process', () => {
    const processes = {};
    before(async () => {
      for (const x of implementations) {
        processes[x] = create(x, 'databaseConnectionProcess');
        await processes[x].connectDatabase(DATABASE_NAME);
      }
    });
    after(() => Promise.all(Object.values(processes).map(x => x.close())));

    const query = (x, sql, options = {}) => processes[x].request({ msgtype: 'queryData', sql, ...options });
    const refresh = async x => {
      const from = processes[x].messages.length;
      processes[x].send({ msgtype: 'syncModel', isFullRefresh: false });
      await processes[x].waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
      return processes[x].messages.slice(from).map(m => m.status?.name ?? m.msgtype);
    };
    const getStructure = async x => (await processes[x].request({ msgtype: 'getStructure' })).structure;

    test('messages sent when connecting', async () => {
      const messages = await compare(async x =>
        processes[x].messages.map(({ msgtype, status, version }) => ({ msgtype, status, version }))
      );
      assert.ok(messages.length > 5);
    });

    test('structure', async () => {
      const structure = await compare(getStructure);
      assert.equal(structure.tables.length, 6);
      assert.equal(structure.views.length, 2);
      assert.equal(structure.procedures.length, 3);
      assert.equal(structure.functions.length, 3);
      assert.equal(structure.triggers.length, 1);
      const employees = structure.tables.find(x => x.pureName.startsWith('Employees'));
      assert.ok(employees.primaryKey && employees.foreignKeys.length && employees.indexes.length);
      assert.ok(employees.uniques.length);
      assert.ok(employees.columns.some(x => x.computedExpression));
      assert.ok(structure.views.find(x => x.pureName == 'v_long').createSql.length > 4000);
    });

    test('one schema', async () => {
      const structure = await compare(async x => {
        const process = create(x, 'databaseConnectionProcess', { useSeparateSchemas: true });
        await process.connectDatabase(`${DATABASE_NAME}::other`);
        const res = await process.request({ msgtype: 'getStructure' });
        const version = process.messages.find(m => m.version)?.version;
        await process.close();
        return { ...res, version };
      });
      assert.equal(structure.structure.tables.length, 1);
    });

    test('schemas', () => compare(x => processes[x].request({ msgtype: 'schemaList' })));

    const queries = {
      'all types': 'SELECT * FROM all_types',
      'empty result': 'SELECT * FROM all_types WHERE 1=0',
      'duplicate columns': 'SELECT 1 AS a, 2 AS a, 3 AS a2, 4 AS a, id FROM departments',
      'columns without a name': 'SELECT d.id AS x, upper(name), 1.50, 1e2, NULL FROM departments d',
      join: 'SELECT * FROM departments d LEFT JOIN [Employees [x]]] e ON e.dep_id = d.id',
      'many nulls': 'SELECT * FROM (SELECT 1 AS one) x LEFT JOIN all_types ON c_int = 77',
      view: 'SELECT * FROM v_dep',
      'no result': 'DECLARE @x int = 1',
      'empty query': '',
      'syntax error': 'SELEC 1',
      'more errors': 'SELECT missing1, missing2 FROM departments',
      'more results': 'SELECT 1 AS a; SELECT 2 AS b, 3 AS c',
      'error after a result': 'SELECT 1 AS a; SELECT 1/0 AS b',
      'missing table': 'SELECT * FROM missing',
      procedure: 'DECLARE @y nvarchar(20); EXEC do_it 1, @y OUTPUT, 2; SELECT @y AS y',
      'failed procedure': 'EXEC fails',
      'returned rows': "UPDATE departments SET name = name OUTPUT inserted.* WHERE id = 1; PRINT 'x'",
      'float expressions':
        'SELECT 1e0/3 AS a, 1e300*1e5 AS b, 0.1e0+0.2e0 AS c, cast(16777217 as real) AS d, -0e0 AS e',
      'decimal expressions':
        'SELECT 0.1+0.2 AS a, cast(1 as decimal(38,37))/3 AS b, 99999999999999999999.99 AS c, cast(1e-7 as decimal(10,8)) AS d, cast(-12345678901234.5678 as money) AS e',
      variants: `SELECT cast(cast(1 as bit) as sql_variant) AS a, cast(cast(1e0 as float) as sql_variant) AS b, cast(cast('2024-01-02 03:04' as datetime2(3)) as sql_variant) AS c,
        cast(cast('žx' as varchar(5)) as sql_variant) AS d, cast(cast(5 as bigint) as sql_variant) AS e, cast(cast(1.5 as money) as sql_variant) AS f,
        cast(cast('12:00' as time(2)) as sql_variant) AS g, cast(cast('2024-01-02' as date) as sql_variant) AS h, cast(cast('2024-01-02 +01:00' as datetimeoffset(0)) as sql_variant) AS i,
        cast(cast('a' as char(3)) as sql_variant) AS j, cast(cast(0x01 as binary(3)) as sql_variant) AS k, cast(cast('2024-01-02' as smalldatetime) as sql_variant) AS l,
        cast(cast(7 as tinyint) as sql_variant) AS m, cast(cast(7 as smallint) as sql_variant) AS n, cast(cast(1.5 as real) as sql_variant) AS o, cast(cast(1.5 as smallmoney) as sql_variant) AS p`,
      'json and xml': `SELECT * FROM departments FOR JSON PATH; SELECT * FROM departments FOR XML AUTO`,
      unicode: `SELECT N'é😀' AS [sloupec é😀], nchar(55357) AS lone, N'\u2028' AS separator`,
      'computed by': 'SELECT @@SPID - @@SPID AS x, @@LANGUAGE AS y, DB_NAME() AS z',
    };
    for (const [name, sql] of Object.entries(queries)) {
      test(`queryData: ${name}`, () => compare(x => query(x, sql)));
    }

    test('queryData: long values', async () => {
      const text = 'ab'.repeat(3 * 1024 * 1024);
      const requests = [
        "SELECT replicate(cast('x' as varchar(max)), 17000000) AS a, 1 AS b",
        `SELECT len('${text}') AS a`,
        'SELECT TOP 20000 a.c_int AS a, a.c_nvarchar FROM all_types a, sys.all_columns b, sys.all_columns c',
      ];
      const res = await compare(async x => {
        const results = [];
        for (const sql of requests) {
          const { rows, errorMessage } = await query(x, sql);
          results.push({
            errorMessage,
            count: rows?.length,
            a: rows?.[0].a?.length > 100 ? rows[0].a.length : rows?.[0].a,
          });
        }
        return results;
      });
      assert.equal(res[0].a, 17000000);
      assert.equal(res[1].a, String(text.length));
      assert.equal(res[2].count, 20000);
    });

    test('queryData: timeout', async () => {
      const res = await compare(async x => [
        await query(x, "WAITFOR DELAY '00:00:03'", { commandTimeout: 200 }),
        await query(x, 'SELECT 7 AS x'),
      ]);
      assert.match(res[0].errorMessage, /Timeout/i);
      assert.equal(res[1].rows[0].x, 7);
    });

    test('sqlSelect', async () => {
      const translate = value =>
        JSON.parse(
          JSON.stringify(value, (key, x) => (key == 'schemaName' ? 'dbo' : x)).replace(
            /Employees \\"x\\"/g,
            'Employees [x]'
          )
        );
      const selects = translate(sampleSelects);
      const { commandType, from } = selects[0];
      const column = (columnName, dataType) => ({ exprType: 'column', columnName, dataType, source: { alias: 'd' } });
      for (const conditionType of ['isEmpty', 'isNotEmpty']) {
        const types = { ...from, name: { schemaName: 'dbo', pureName: 'all_types' } };
        for (const expr of [column('c_ntext', 'ntext'), column('c_varchar', 'varchar(300)')]) {
          selects.push({ commandType, from: types, columns: [expr], where: { conditionType, expr } });
        }
      }
      for (const select of selects) {
        await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
      }
    });

    test('loadFieldValues', async () => {
      const requests = [
        { ...table, field: 'name' },
        { ...table, field: 'name', search: ' d  e ' },
        { ...table, field: 'missing' },
        { schemaName: 'dbo', pureName: 'no_key', field: 'g', dataType: 'geography' },
        { schemaName: 'dbo', pureName: 'no_key', field: 'x2', dataType: 'xml', search: 'a' },
      ];
      for (const request of requests) {
        await compare(x => processes[x].request({ msgtype: 'loadFieldValues', ...request }));
      }
    });

    test('runScript', () =>
      compare(async x => {
        const script = (sql, options) => processes[x].request({ msgtype: 'runScript', sql, ...options });
        await run('DROP TABLE IF EXISTS s; CREATE TABLE s (id int)');
        const results = [
          await script('INSERT INTO s VALUES (1)\nGO\nSELEC', { useTransaction: true }),
          await script('INSERT INTO s VALUES (2)\nGO\nINSERT INTO s VALUES (3);', { useTransaction: true }),
          await script('INSERT INTO s VALUES (4)\nGO\nSELEC\nGO\nINSERT INTO s VALUES (5)'),
          await script('CREATE PROCEDURE pp AS SELECT 1; SELECT 2;\nGO\nDROP PROCEDURE pp'),
        ];
        const rows = await run('SELECT * FROM s');
        await run('DROP TABLE s');
        return { results, rows };
      }));

    describe('saving data', () => {
      const editable = { schemaName: 'dbo', pureName: 'editable' };
      const dump = () => run('SELECT *, convert(varchar(50), bin, 2) AS bin_hex FROM editable ORDER BY id');
      const save = (x, changes) =>
        processes[x].request({
          msgtype: 'saveTableData',
          changeSet: { inserts: [], updates: [], deletes: [], ...changes },
        });
      const compareChanges = callback =>
        compare(async x => {
          await run(`DROP TABLE IF EXISTS editable;
            CREATE TABLE editable (
              id int IDENTITY PRIMARY KEY, name nvarchar(20) NOT NULL, num decimal(20,4), big bigint, bin varbinary(20), js nvarchar(max),
              flag bit, created datetime2(3), f float, d date, dep_id int CONSTRAINT fk_editable REFERENCES departments(id)
            );
            INSERT INTO editable (name, num) VALUES ('first', 1.5), ('second', NULL), ('third', 3)`);
          await refresh(x);
          const response = await callback(x);
          return { response, rows: await dump() };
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
                  js: { a: [1, "b'c", null] },
                  flag: true,
                  created: '2024-01-02T03:04:05.678Z',
                  f: 1e-7,
                  d: '2024-02-29',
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
        assert.equal(rows[2].bin_hex, '00FF10');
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
          const saveResult = (changeSet, sql) =>
            processes[x].request({ msgtype: 'saveQueryResultData', changeSet, sql });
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

      after(async () => {
        await run('DROP TABLE IF EXISTS editable');
        for (const x of implementations) await refresh(x);
      });
    });

    test('incremental refresh', async () => {
      const steps = [
        'CREATE TABLE added (id int PRIMARY KEY, dep_id int REFERENCES departments(id))',
        'ALTER TABLE added ADD x varchar(7) CONSTRAINT uq_x UNIQUE',
        'CREATE VIEW v_dep2 AS SELECT id FROM departments',
        'ALTER VIEW v_dep2 AS SELECT name FROM departments',
        'INSERT INTO added VALUES (1, 1, 1), (2, 1, 2)',
        `EXEC sp_addextendedproperty 'MS_Description', 'new', 'SCHEMA', 'dbo', 'TABLE', 'added', 'COLUMN', 'x'`,
        'DROP FUNCTION add_nums\nGO\nCREATE FUNCTION add_nums2(@a int) RETURNS int AS BEGIN RETURN @a END',
        'DROP TRIGGER t_dep\nGO\nCREATE TRIGGER t2 ON added AFTER DELETE AS SET NOCOUNT ON',
        'DROP TABLE added; DROP VIEW v_dep2; DROP PROCEDURE no_params',
        'SELECT 1 AS nothing',
      ];
      for (const step of steps) {
        await run(step);
        await compare(async x => ({ names: await refresh(x), structure: await getStructure(x) }));
      }
      assert.deepEqual((await getStructure('rust')).triggers, []);
      // nothing is loaded again without changes, also with commented columns and triggers
      await run(`CREATE TABLE commented (id int, name varchar(10))
GO
CREATE TRIGGER t3 ON commented AFTER DELETE AS SET NOCOUNT ON
GO
EXEC sp_addextendedproperty 'MS_Description', 'table', 'SCHEMA', 'dbo', 'TABLE', 'commented'
GO
EXEC sp_addextendedproperty 'MS_Description', 'column', 'SCHEMA', 'dbo', 'TABLE', 'commented', 'COLUMN', 'name'`);
      for (const x of implementations) {
        await refresh(x);
        assert.equal((await getStructure(x)).triggers.length, 1);
        const from = processes[x].messages.length;
        await refresh(x);
        assert.ok(!processes[x].messages.slice(from).some(m => m.msgtype == 'structure'), x);
      }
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

    const connectionError = async override => {
      // not compared, JS process crashes without any status
      const process = create('rust', 'databaseConnectionProcess', override);
      process.connectDatabase(override.database ?? DATABASE_NAME).catch(() => {});
      await process.exited;
      return process.messages.find(x => x.status?.name == 'error').status.message;
    };

    test('refused connections', async () => {
      assert.match(await connectionError({ password: 'wrong' }), /Login failed for user/);
      assert.match(await connectionError({ database: 'missing_database' }), /Cannot open database|Login failed/);
      assert.match(await connectionError({ port: '1' }), /ECONNREFUSED|refused/);
    });

    test('login with another user', async () => {
      const login = `sidecar_${process.pid}`;
      const password = 'P4ss "é😀\'{}';
      await run(`CREATE LOGIN ${login} WITH PASSWORD = N'${password.replace(/'/g, "''")}', CHECK_POLICY = OFF;
        CREATE USER ${login} FOR LOGIN ${login} WITH DEFAULT_SCHEMA = other; GRANT SELECT TO ${login}`);
      try {
        const res = await compare(async x => {
          const subprocess = create(x, 'databaseConnectionProcess', { user: login, password });
          await subprocess.connectDatabase(DATABASE_NAME);
          const results = [
            await subprocess.request({ msgtype: 'schemaList' }),
            await subprocess.request({ msgtype: 'queryData', sql: 'DELETE FROM dbo.departments' }),
          ];
          await subprocess.close();
          return results;
        });
        assert.equal(res[0].find?.(x => x.isDefault)?.schemaName ?? 'other', 'other');
        assert.match(res[1].errorMessage, /permission was denied/);
      } finally {
        await run(`DROP USER ${login}; DROP LOGIN ${login}`);
      }
    });

    test('SSL', async () => {
      const sql = 'SELECT encrypt_option AS x FROM sys.dm_exec_connections WHERE session_id = @@SPID';
      const status = override =>
        compare(async x => {
          const process = create(x, 'databaseConnectionProcess', override);
          await process.connectDatabase(DATABASE_NAME);
          const { rows } = await process.request({ msgtype: 'queryData', sql });
          const long = await process.request({
            msgtype: 'queryData',
            sql: `SELECT len('${'x'.repeat(100000)}') AS a, replicate(cast('y' as varchar(max)), 100000) AS b`,
          });
          await process.close();
          return { x: rows[0].x, long };
        });
      assert.equal((await status({})).x, 'FALSE');
      assert.equal((await status({ useSsl: true })).x, 'TRUE');

      const sslCaFile = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-ca-')), 'ca.pem');
      fs.writeFileSync(sslCaFile, tls.rootCertificates[0]);
      for (const override of [{}, { sslCaFile }]) {
        const message = await connectionError({ useSsl: true, trustServerCertificate: false, ...override });
        assert.match(message, /certificate|self.signed/i);
      }
    });

    test('read only connection', async () => {
      const res = await compare(async x => {
        const process = create(x, 'databaseConnectionProcess', { isReadOnly: true });
        await process.connectDatabase(DATABASE_NAME);
        const deletes = [{ pureName: 'departments', condition: { id: 1 } }];
        const responses = [
          await process.request({ msgtype: 'queryData', sql: 'DELETE FROM departments' }),
          await process.request({ msgtype: 'runScript', sql: 'DELETE FROM departments' }),
          await process.request({ msgtype: 'saveTableData', changeSet: { inserts: [], updates: [], deletes } }),
        ];
        await process.close();

        const session = create(x, 'sessionProcess', { isReadOnly: true });
        session.connectSession(DATABASE_NAME);
        const messages = await session.execute({ msgtype: 'executeQuery', sql: 'DELETE FROM departments' });
        await session.close();
        return { responses, messages: normalizeSessionMessages(messages) };
      });
      for (const { errorMessage } of res.responses) assert.equal(errorMessage, 'Connection is read only');
      assert.match(JSON.stringify(res.messages), /Connection is read-only/);
    });

    test('unsupported connection uses JS process', async () => {
      const process = create('rust', 'databaseConnectionProcess', { authType: 'sql' });
      await process.connectDatabase(DATABASE_NAME);
      assert.equal(process.jsForks, 1);
      await process.close();
    });

    test('connection terminated by the server', async () => {
      const process = create('rust', 'databaseConnectionProcess');
      await process.connectDatabase(DATABASE_NAME);
      const { rows } = await process.request({ msgtype: 'queryData', sql: 'SELECT @@SPID AS id' });
      await run(`KILL ${rows[0].id}`);
      await process.exited;
    });
  });

  describe('session process', () => {
    const processes = {};
    before(() => {
      for (const x of implementations) {
        processes[x] = create(x, 'sessionProcess');
        processes[x].connectSession(DATABASE_NAME);
      }
    });
    after(() => Promise.all(Object.values(processes).map(x => x.close())));

    const executeWith = async (x, message) => normalizeSessionMessages(await processes[x].execute(message));

    const scripts = {
      batches: `SELECT * FROM all_types;\nGO\n\nSELECT id, name FROM departments ORDER BY id;`,
      'more results': 'SELECT 1 AS a; SELECT 2 AS a, 3 AS a; SELECT * FROM departments WHERE 1=0',
      'empty recordset': 'SELECT * FROM departments WHERE 1=0',
      DML: `CREATE TABLE #tmp_x (id int, v text);
        INSERT INTO #tmp_x VALUES (1, 'a'), (2, 'b'), (3, 'c');
        UPDATE #tmp_x SET v = 'a';
        SELECT * FROM #tmp_x;
        DELETE FROM #tmp_x WHERE id > 1;
        DROP TABLE #tmp_x`,
      'rows affected':
        'UPDATE departments SET budget = budget\nGO\nSET NOCOUNT ON; UPDATE departments SET budget = budget; SET NOCOUNT OFF',
      procedure: 'DECLARE @y nvarchar(20), @r int; EXEC @r = do_it 1, @y OUTPUT;\n\nSELECT @y AS y, @r AS r',
      messages:
        "PRINT 'first';\n\n  PRINT N'second é😀';\nRAISERROR('info', 5, 1);\nRAISERROR('warning', 10, 1) WITH NOWAIT; SELECT 1 AS x",
      'error on a line': `SELECT 1 AS x;\nGO\n\n  SELECT id,\n   missing\nFROM departments;\nGO\nSELECT 2 AS y`,
      'syntax error': 'SELECT 1;\nGO\nSELEC 2;\nGO\nSELECT 3',
      'error in a batch': "SELECT 1 AS a;\nRAISERROR('failed', 16, 1);\nSELECT 2 AS b\nGO\nSELECT 3 AS c",
      'error in a procedure': 'SELECT 1 AS a;\nEXEC fails',
      'changed database': `USE master; SELECT DB_NAME() AS a\nGO\nUSE ${quotedDatabase}\nGO\nSELECT DB_NAME() AS b`,
      'changed language': 'SET LANGUAGE German; SELECT 1/0 AS x',
      'original language': 'SET LANGUAGE us_english; SELECT 1/0 AS x',
      empty: '-- nothing',
    };
    for (const [name, sql] of Object.entries(scripts)) {
      test(`executeQuery: ${name}`, async () => {
        const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, autoCommit: false }));
        assert.ok(messages.length > 0);
      });
    }

    test('columns are connected with tables from the structure', async () => {
      const connected = create('js', 'databaseConnectionProcess');
      await connected.connectDatabase(DATABASE_NAME);
      const { structure } = await connected.request({ msgtype: 'getStructure' });
      await connected.close();
      const sql = 'SELECT d.id, d.name AS n, e.email, 1 AS one FROM departments d, [Employees [x]]] e';
      const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, dbinfo: structure }));
      assert.equal(messages.find(x => x.content).content[0].columns.length, 4);
    });

    test('transactions', () =>
      compare(async x => {
        await run('DROP TABLE IF EXISTS tr; CREATE TABLE tr (id int)');
        const execute = sql => executeWith(x, { msgtype: 'executeQuery', sql });
        const control = command => executeWith(x, { msgtype: 'executeControlCommand', command });
        const level = 'SELECT transaction_isolation_level AS x FROM sys.dm_exec_sessions WHERE session_id = @@SPID';
        const results = [
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1)'),
          await control('rollbackTransaction'),
          await execute('SELECT count(*) AS x FROM tr'),
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1); SELECT @@TRANCOUNT AS x'),
          await control('commitTransaction'),
          await execute('SELECT count(*) AS x FROM tr'),
          await control('commitTransaction'),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'SERIALIZABLE' }),
          await execute(level),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'WRONG' }),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'READ COMMITTED' }),
        ];
        await run('DROP TABLE tr');
        return results;
      }));

    test('saveQueryResultData', () =>
      compare(async x => {
        const execute = sql => executeWith(x, { msgtype: 'executeQuery', sql });
        await execute('CREATE TABLE #sv (id int, v nvarchar(20)); INSERT INTO #sv VALUES (1, NULL)');
        const save = pureName =>
          processes[x].request({
            msgtype: 'saveQueryResultData',
            changeSet: { updates: [{ pureName, condition: { id: 1 }, fields: { v: "it's š" } }] },
          });
        return [await save('#sv'), await save('missing'), await execute('SELECT * FROM #sv; DROP TABLE #sv')];
      }));

    test('executeReader', async () => {
      const fileName = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-reader-')), 'q.sql');
      fs.writeFileSync(fileName, 'SELECT * FROM all_types');
      const messages = [
        { sql: 'SELECT * FROM departments' },
        { fileName },
        { sql: 'SELECT 1 AS x WHERE 1=0' },
        { sql: 'SELECT 1 AS x; SELECT 2 AS y, 3 AS z' },
        { sql: 'SELECT 1 AS x UNION ALL SELECT 1/0' },
      ];
      const { results } = await compare(async x => {
        const results = [];
        for (const message of messages) {
          const jslid = `reader-mssql-${x}-${results.length}`;
          await processes[x].execute({ msgtype: 'executeReader', jslid, ...message });
          results.push(readJsl(jslid));
        }
        return { results };
      });
      assert.equal(results[3].length, 4);
      for (const x of implementations) {
        const message = { msgtype: 'executeReader', jslid: 'nothing', sql: 'DECLARE @x int' };
        assert.equal((await processes[x].execute(message)).at(-1).msgtype, 'done');
      }
    });

    test('rows are published before the query ends', async () => {
      const session = processes.rust;
      const from = session.messages.length;
      const sql = "SELECT TOP 5000 a.name FROM sys.all_columns a; WAITFOR DELAY '00:00:02'; SELECT 1 AS x";
      session.send({ msgtype: 'executeQuery', sql });
      const stats = await session.waitFor(x => x.msgtype == 'recordset', from, 1500);
      assert.ok(readJsl(stats.jslid).length >= 1);
      await session.waitFor(x => x.msgtype == 'done', from);
    });

    test('rows limit', async () => {
      const infos = await compare(async x => {
        const session = create(x, 'sessionProcess');
        session.connectSession(DATABASE_NAME);
        session.send({ msgtype: 'executeQuery', sql: 'SELECT name FROM sys.all_columns', limitRows: 10 });
        await session.exited;
        return normalizeSessionMessages(session.messages).filter(m => m.info);
      });
      assert.match(infos[0].info.message, /Rows limit overflow, loaded 10 rows/);
    });

    test('wrong password', async () => {
      const session = create('rust', 'sessionProcess', { password: 'wrong' });
      session.connectSession(DATABASE_NAME);
      const messages = await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1' });
      assert.match(messages[0].info.message, /Login failed/);
      await session.close();
    });

    test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
  });
}
