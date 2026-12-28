// Compares the Rust sidecar with JS processes. Needs MySQL and MariaDB servers, see rust/README.md
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const tls = require('tls');
const { setTimeout: delay } = require('timers/promises');
const { TestProcess, readJsl, implementations, compare, normalizeSessionMessages, mysqlServers } = require('./harness');
const { sampleSelects } = require('./selects');

const DATABASE_NAME = "sidecar_test's";
const quotedDatabase = `\`${DATABASE_NAME}\``;
const table = { pureName: 'departments' };

for (const server of mysqlServers) {
  describe(server.name, () => testServer(server));
}
if (!mysqlServers.length) test('MySQL', t => t.skip('MYSQL_HOST and MARIADB_HOST are not set'));

function testServer({ name: serverName, connection, connectClient }) {
  const isMaria = serverName == 'mariadb';
  let client;
  const run = async sql => (await client.query(sql))[0];
  const create = (implementation, processName, override = {}) =>
    new TestProcess(implementation, processName, { ...connection, ...override });

  before(async () => {
    client = await connectClient();
    await run(`DROP DATABASE IF EXISTS ${quotedDatabase}`);
    await run(`CREATE DATABASE ${quotedDatabase} CHARACTER SET utf8mb4; USE ${quotedDatabase}`);
    await run(fs.readFileSync(path.join(__dirname, 'schema-mysql.sql'), 'utf-8'));
    // row counts are estimated, they would differ between runs
    await run('ANALYZE TABLE departments, all_types, child, no_key, `Employees ``x```');
  });
  after(async () => {
    await run(`DROP DATABASE ${quotedDatabase}`);
    await client.end();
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
    const getStructure = async x => {
      const { structure } = await processes[x].request({ msgtype: 'getStructure' });
      // MariaDB returns indexes in random order
      for (const { indexes } of structure.tables) {
        indexes.sort((a, b) => a.constraintName.localeCompare(b.constraintName));
      }
      return structure;
    };

    test('messages sent when connecting', async () => {
      const messages = await compare(async x =>
        processes[x].messages.map(({ msgtype, status, version }) => ({ msgtype, status, version }))
      );
      assert.ok(messages.length > 5);
    });

    test('structure', async () => {
      const structure = await compare(getStructure);
      assert.equal(structure.tables.length, 5);
      assert.equal(structure.views.length, 1);
      assert.equal(structure.procedures.length, 2);
      assert.equal(structure.functions.length, 2);
      assert.equal(structure.triggers.length, 1);
      assert.equal(structure.schedulerEvents.length, 2);
      const employees = structure.tables.find(x => x.pureName.startsWith('Employees'));
      assert.ok(employees.foreignKeys.length && employees.indexes.length && employees.uniques.length);
      assert.ok(employees.columns.some(x => x.generationExpression));
    });

    test('schemas', () => compare(x => processes[x].request({ msgtype: 'schemaList' })));

    const queries = {
      'all types': 'SELECT * FROM all_types',
      'empty result': 'SELECT * FROM all_types WHERE false',
      'duplicate columns': 'SELECT 1 AS a, 2 AS a, 3 AS a2, 4 AS a, id FROM departments',
      'columns without a table': 'SELECT d.id AS x, upper(name) AS u, 1.50, 1e2, NULL, true FROM departments d',
      join: 'SELECT * FROM departments d LEFT JOIN `Employees ``x``` e ON e.dep_id = d.id',
      view: 'SELECT * FROM v_dep',
      'no result': 'SET @x = 1',
      'show statement': "SHOW COLUMNS FROM departments LIKE 'n%'",
      explain: 'EXPLAIN SELECT 1',
      'empty query': '',
      'syntax error': 'SELEC 1',
      'multiple statements': 'SELECT 1; SELECT 2',
      'missing table': 'SELECT * FROM missing',
      'float expressions': 'SELECT 1/3, 1e0/3, -0e0, 1e300*1e5, 123456789012345678e0, 0.1e0+0.2e0, cast(1/3 as float)',
      'json functions': `SELECT JSON_OBJECT('a', 12345678901234567, 'b', 1.0) AS a, JSON_EXTRACT(c_json, '$.z') FROM all_types`,
      'binary expressions': "SELECT x'00ff', cast('a' as binary), char(65), md5('a'), bit_or(1)",
      unicode: `SELECT 'é😀' AS \`sloupec é😀\`, _latin1'x', _utf16 x'00e9' AS u`,
    };
    for (const [name, sql] of Object.entries(queries)) {
      test(`queryData: ${name}`, () => compare(x => query(x, sql)));
    }

    test('queryData: procedure', async () => {
      const { rows, columns } = await compare(async x => {
        await query(x, "SET @y = '1'");
        return await query(x, 'CALL do_it(1, @y, @z)');
      });
      assert.deepEqual(rows, [{ first_col: rows[0].first_col, b: 'a' }]);
      assert.equal(columns.length, 2);
      const { rows: variables } = await compare(x => query(x, 'SELECT @y AS y'));
      assert.deepEqual(variables, [{ y: '1;' }]);
    });

    test('queryData: packets over 16 MB', async () => {
      const [{ Value: saved }] = await run("SHOW GLOBAL VARIABLES LIKE 'max_allowed_packet'");
      await run('SET GLOBAL max_allowed_packet = 64 * 1024 * 1024');
      try {
        await compare(async x => {
          const process = create(x, 'databaseConnectionProcess');
          await process.connectDatabase(DATABASE_NAME);
          const text = 'ab'.repeat(8.5 * 1024 * 1024);
          const requests = [
            "SELECT repeat('x', 17000000) AS a, 1 AS b",
            // exactly the maximal length of one packet: length of the value (4 bytes) and the value
            `SELECT repeat('x', ${0xffffff - 4}) AS a`,
            `SELECT length('${text}') AS a`,
            'SELECT 1 AS c',
          ];
          const res = [];
          for (const sql of requests) {
            const { rows, errorMessage } = await process.request({ msgtype: 'queryData', sql });
            res.push({ errorMessage, rows: rows?.map(y => ({ ...y, a: y.a?.length ?? y.a })) });
          }
          await process.close();
          assert.equal(res[0].rows[0].a, 17000000);
          return res;
        });
      } finally {
        await run(`SET GLOBAL max_allowed_packet = ${saved}`);
      }
    });

    test('queryData: timeout', async () => {
      const res = await compare(async x => [
        await query(x, 'SELECT sleep(0.5)', { commandTimeout: 100 }),
        await query(x, 'SELECT 7 AS x'),
      ]);
      assert.match(res[0].errorMessage, /timeout/);
      assert.equal(res[1].rows[0].x, isMaria ? 7 : '7');
    });

    test('sqlSelect', async () => {
      const removeSchema = value =>
        JSON.parse(
          JSON.stringify(value, (key, x) => (key == 'schemaName' ? undefined : x)).replace(
            /Employees \\"x\\"/g,
            'Employees `x`'
          )
        );
      for (const select of removeSchema(sampleSelects)) {
        await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
      }
    });

    test('loadFieldValues', async () => {
      const requests = [
        { ...table, field: 'name' },
        { ...table, field: 'name', search: ' d  e ' },
        { ...table, field: 'missing' },
        { pureName: 'all_types', field: 'c_geo', dataType: 'geometry' },
        { pureName: 'all_types', field: 'c_point', dataType: 'point', search: '1.5' },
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
          await script('INSERT INTO s VALUES (1); SELEC', { useTransaction: true }),
          await script('INSERT INTO s VALUES (2); INSERT INTO s VALUES (3);', { useTransaction: true }),
          await script('INSERT INTO s VALUES (4); SELEC; INSERT INTO s VALUES (5)'),
          await script(
            'DELIMITER //\nCREATE PROCEDURE pp() BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nDROP PROCEDURE pp'
          ),
        ];
        const rows = await run('SELECT * FROM s');
        await run('DROP TABLE s');
        return { results, rows };
      }));

    describe('saving data', () => {
      const editable = { pureName: 'editable' };
      const dump = () => run('SELECT *, hex(bin) AS bin_hex FROM editable ORDER BY id');
      const save = (x, changes) =>
        processes[x].request({
          msgtype: 'saveTableData',
          changeSet: { inserts: [], updates: [], deletes: [], ...changes },
        });
      const compareChanges = callback =>
        compare(async x => {
          await run(`DROP TABLE IF EXISTS editable;
            CREATE TABLE editable (
              id int AUTO_INCREMENT PRIMARY KEY, name varchar(20) NOT NULL, num decimal(20,4), big bigint, bin varbinary(20), js json,
              flag bool, bits bit(4), created datetime(3), ts timestamp NULL, f double, d date, dep_id int,
              FOREIGN KEY (dep_id) REFERENCES departments(id)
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
                  ts: '2024-01-02 03:04:05',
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
        assert.deepEqual(rows.map(x => x.id).sort(), [1, 100, 3, 4]);
        assert.equal(rows.find(x => x.id == 4).bin_hex, '00FF10');
      });

      test('row without a primary key value', () =>
        compareChanges(x =>
          save(x, { updates: [{ ...editable, condition: { name: 'second', num: null }, fields: { f: 1 } }] })
        ));

      test('all changes are rolled back after an error', async () => {
        const { response, rows } = await compareChanges(async x => [
          await save(x, {
            inserts: [{ ...editable, insertedRowIndex: 0, fields: { name: 'new' } }],
            updates: [{ ...editable, condition: { id: 1 }, fields: { dep_id: 12345 } }],
          }),
          await save(x, { updates: [{ ...editable, condition: { id: 3 }, fields: { name: 'after' } }] }),
        ]);
        assert.match(response[0].errorMessage, /foreign key constraint/);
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

      test('read only connection', async () => {
        const { response } = await compareChanges(async x => {
          const process = create(x, 'databaseConnectionProcess', { isReadOnly: true });
          await process.connectDatabase(DATABASE_NAME);
          const deletes = [{ ...editable, condition: { id: 1 } }];
          const changeSet = { inserts: [], updates: [], deletes };
          const res = await process.request({ msgtype: 'saveTableData', changeSet });
          await process.close();
          return res;
        });
        assert.match(response.errorMessage, /READ ONLY transaction/);
      });

      after(async () => {
        await run('DROP TABLE IF EXISTS editable');
        for (const x of implementations) await refresh(x);
      });
    });

    test('incremental refresh', async () => {
      const steps = [
        'CREATE TABLE added (id int PRIMARY KEY, dep_id int, FOREIGN KEY (dep_id) REFERENCES departments(id))',
        // modification times are in seconds
        async () => {
          await delay(1100);
          await run('ALTER TABLE added ADD COLUMN x varchar(7) UNIQUE');
        },
        'CREATE OR REPLACE VIEW v_dep2 AS SELECT id FROM departments',
        'INSERT INTO added VALUES (1, 1, 1), (2, 1, 2); ANALYZE TABLE added',
        'DROP FUNCTION add_nums; CREATE FUNCTION add_nums2(a int) RETURNS int DETERMINISTIC RETURN a',
        'DROP TRIGGER t_dep; DROP EVENT ev_once; CREATE TRIGGER t2 AFTER DELETE ON departments FOR EACH ROW SET @x = 1',
        'DROP TABLE added; DROP VIEW v_dep2; DROP PROCEDURE no_params',
        '',
      ];
      for (const step of steps) {
        if (typeof step == 'function') await step();
        else if (step) await run(step);
        await compare(async x => ({ names: await refresh(x), structure: await getStructure(x) }));
      }
      const structure = await getStructure('rust');
      assert.deepEqual(
        structure.triggers.map(x => x.pureName),
        ['t2']
      );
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

    test('read only connection', async () => {
      const res = await compare(async x => {
        const process = create(x, 'databaseConnectionProcess', { isReadOnly: true });
        await process.connectDatabase(DATABASE_NAME);
        const response = await process.request({ msgtype: 'queryData', sql: 'DELETE FROM departments' });
        await process.close();
        return response;
      });
      assert.match(res.errorMessage, /READ ONLY transaction/);
    });

    test('wrong password', async () => {
      const process = create('rust', 'databaseConnectionProcess', { password: 'wrong' });
      process.connectDatabase(DATABASE_NAME).catch(() => {});
      await process.exited;
      const { status } = process.messages.find(x => x.status?.name == 'error');
      assert.match(status.message, /Access denied for user/);

      // this message is changed to the status in the parent process
      const js = create('js', 'databaseConnectionProcess', { password: 'wrong' });
      js.connectDatabase(DATABASE_NAME).catch(() => {});
      const message = await js.waitFor(x => x.msgtype == 'error', 0);
      assert.equal(message.error, status.message);
      await js.close();
    });

    test('authentication', async t => {
      const plugins = isMaria
        ? ['mysql_native_password']
        : ['mysql_native_password', 'caching_sha2_password', 'sha256_password'];
      const useSsl = !isMaria;
      let index = 0;
      for (const plugin of plugins) {
        for (const password of ['pass "é', '']) {
          for (const override of [{}, ...(useSsl ? [{ useSsl: true }] : [])]) {
            await t.test(`${plugin} ${password ? '' : 'empty password '}${JSON.stringify(override)}`, async () => {
              const scenario = async x => {
                // passwords are cached by the server, each connection needs a new user
                const user = `sidecar_${process.pid}_${index++}`;
                await run(
                  isMaria
                    ? `CREATE USER ${user} IDENTIFIED BY '${password}'`
                    : `CREATE USER ${user} IDENTIFIED WITH ${plugin} BY '${password}'`
                );
                await run(`GRANT ALL ON *.* TO ${user}`);
                try {
                  const results = [];
                  for (let attempt = 0; attempt < 2; attempt++) {
                    const subprocess = create(x, 'databaseConnectionProcess', { user, password, ...override });
                    await subprocess.connectDatabase(DATABASE_NAME);
                    const sql = "SELECT substring_index(user(), '_', 1) AS u, database() AS d";
                    results.push(await subprocess.request({ msgtype: 'queryData', sql }));
                    await subprocess.close();
                  }
                  return results;
                } finally {
                  await run(`DROP USER ${user}`);
                }
              };
              assert.equal((await compare(scenario))[1].rows[0].u, 'sidecar');
            });
          }
        }
      }
    });

    test('SSL', async t => {
      const [{ Value: caFile }] = await run("SHOW VARIABLES LIKE 'ssl_ca'").then(x => (x.length ? x : [{}]));
      const status = async options => {
        const res = await compare(async x => {
          const process = create(x, 'databaseConnectionProcess', { useSsl: true, ...options });
          await process.connectDatabase(DATABASE_NAME);
          const { rows } = await process.request({ msgtype: 'queryData', sql: "SHOW STATUS LIKE 'Ssl_version'" });
          await process.close();
          return rows[0].Value;
        });
        return res;
      };
      if (!caFile) {
        t.diagnostic('server without SSL');
        const process = create('rust', 'databaseConnectionProcess', { useSsl: true });
        process.connectDatabase(DATABASE_NAME).catch(() => {});
        await process.exited;
        assert.match(process.messages.find(x => x.status?.name == 'error').status.message, /secure connection/);
        return;
      }
      assert.match(await status({}), /^TLS/);

      const [{ directory }] = await run('SELECT @@datadir AS directory');
      const sslCaFile = path.resolve(directory, caFile);
      if (!fs.existsSync(sslCaFile)) return t.diagnostic('CA of the server is not available');
      // generated certificate is not issued for the host name
      assert.match(await status({ sslCaFile, sslRejectUnauthorized: true }), /^TLS/);

      // not compared, JS process crashes without any status
      const otherCaFile = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-ca-')), 'ca.pem');
      fs.writeFileSync(otherCaFile, tls.rootCertificates[0]);
      const untrusted = create('rust', 'databaseConnectionProcess', {
        useSsl: true,
        sslCaFile: otherCaFile,
        sslRejectUnauthorized: true,
      });
      untrusted.connectDatabase(DATABASE_NAME).catch(() => {});
      await untrusted.exited;
      assert.match(untrusted.messages.find(x => x.status?.name == 'error').status.message, /certificate/);
    });

    test('socket', async t => {
      const [{ Value: socketPath }] = await run("SHOW VARIABLES LIKE 'socket'");
      if (!fs.existsSync(socketPath)) return t.skip('Server socket is not available');
      const { rows } = await compare(async x => {
        const process = create(x, 'databaseConnectionProcess', { authType: 'socket', socketPath, server: 'unused' });
        await process.connectDatabase(DATABASE_NAME);
        const res = await process.request({ msgtype: 'queryData', sql: 'SELECT database() AS d' });
        await process.close();
        return res;
      });
      assert.deepEqual(rows, [{ d: DATABASE_NAME }]);
    });

    test('connection terminated by the server', async () => {
      const process = create('rust', 'databaseConnectionProcess');
      await process.connectDatabase(DATABASE_NAME);
      const { rows } = await process.request({ msgtype: 'queryData', sql: 'SELECT connection_id() AS id' });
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
      'multiple statements': `SELECT * FROM all_types;\n\nSELECT id, name FROM departments ORDER BY id;`,
      'empty recordset': 'SELECT * FROM departments WHERE false',
      DML: `CREATE TEMPORARY TABLE tmp_x (id int, v text);
        INSERT INTO tmp_x VALUES (1, 'a'), (2, 'b'), (3, 'c');
        UPDATE tmp_x SET v = 'a';
        SELECT * FROM tmp_x;
        DELETE FROM tmp_x WHERE id > 1;
        DROP TABLE tmp_x`,
      procedure: "SET @y = 'x'; CALL do_it(1, @y, @z); SELECT @y, @z",
      'error on a line': `SELECT 1 AS x;\n\n  SELECT id,\n   missing\nFROM departments;\nSELECT 2 AS y`,
      'syntax error': 'SELECT 1;\nSELEC 2;\nSELECT 3',
      'changed database': `USE information_schema; SELECT database(); USE ${quotedDatabase}; SELECT database()`,
      'changed character set':
        "SET NAMES latin1; SELECT 'é' AS e, c_latin FROM all_types; SET NAMES utf8mb4; SELECT 'é' AS e",
      delimiter:
        'DELIMITER //\nCREATE PROCEDURE pd() BEGIN SELECT 1; END//\nDELIMITER ;\nCALL pd();\nDROP PROCEDURE pd',
      empty: '-- nothing',
    };
    for (const [name, sql] of Object.entries(scripts)) {
      test(`executeQuery: ${name}`, async () => {
        const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, autoCommit: false }));
        assert.ok(messages.length > 0);
      });
    }

    test('load data from a file', async () => {
      const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-load-'));
      const fileName = path.join(directory, 'data.csv');
      fs.writeFileSync(fileName, Array.from({ length: 50000 }, (_, x) => `${x}\tname ${x}\n`).join(''));
      const load = file => `LOAD DATA LOCAL INFILE '${file}' INTO TABLE loaded`;
      const messages = await compare(x =>
        executeWith(x, {
          msgtype: 'executeQuery',
          sql: `CREATE TEMPORARY TABLE loaded (id int, name varchar(20)); ${load(fileName)};
            SELECT count(*) AS cnt, sum(id) AS total FROM loaded; DROP TABLE loaded`,
        })
      );
      assert.equal(messages.find(x => x.content).content[1].cnt, '50000');
      const missing = await compare(x =>
        executeWith(x, {
          msgtype: 'executeQuery',
          sql: `CREATE TEMPORARY TABLE IF NOT EXISTS loaded (id int, name varchar(20)); ${load('/missing/file')}`,
        })
      );
      assert.match(missing.find(x => x.info?.severity == 'error').info.message, /ENOENT/);
      await compare(x => executeWith(x, { msgtype: 'executeQuery', sql: 'SELECT count(*) FROM loaded' }));
    });

    test('columns are connected with tables from the structure', async () => {
      const connected = create('js', 'databaseConnectionProcess');
      await connected.connectDatabase(DATABASE_NAME);
      const { structure } = await connected.request({ msgtype: 'getStructure' });
      await connected.close();
      const sql =
        'SELECT d.id, d.name AS n, e.email, 1 AS one, v.id AS vid FROM departments d, `Employees ``x``` e, v_dep v';
      const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, dbinfo: structure }));
      const { columns } = messages.find(x => x.content).content[0];
      assert.equal(columns[0].isPrimaryKey, true);
      assert.equal(columns[1].sourceColumnName, 'name');
    });

    test('transactions', () =>
      compare(async x => {
        await run('DROP TABLE IF EXISTS tr; CREATE TABLE tr (id int)');
        const execute = sql => executeWith(x, { msgtype: 'executeQuery', sql });
        const control = command => executeWith(x, { msgtype: 'executeControlCommand', command });
        const results = [
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1)'),
          await control('rollbackTransaction'),
          await execute('SELECT count(*) FROM tr'),
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1)'),
          await control('commitTransaction'),
          await execute('SELECT count(*) FROM tr'),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'READ UNCOMMITTED' }),
          await execute(`SELECT @@${isMaria ? 'tx_isolation' : 'transaction_isolation'} AS level`),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'WRONG' }),
        ];
        await run('DROP TABLE tr');
        return results;
      }));

    test('saveQueryResultData', () =>
      compare(async x => {
        const execute = sql => executeWith(x, { msgtype: 'executeQuery', sql });
        await execute('CREATE TEMPORARY TABLE sv (id int, v text); INSERT INTO sv VALUES (1, NULL)');
        const save = pureName =>
          processes[x].request({
            msgtype: 'saveQueryResultData',
            changeSet: { updates: [{ pureName, condition: { id: 1 }, fields: { v: "it's \\" } }] },
          });
        return [await save('sv'), await save('missing'), await execute('SELECT * FROM sv')];
      }));

    test('executeReader', async () => {
      const fileName = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-reader-')), 'q.sql');
      fs.writeFileSync(fileName, 'SELECT * FROM all_types');
      const messages = [{ sql: 'SELECT * FROM departments' }, { fileName }, { sql: 'SELECT 1 AS x WHERE false' }];
      await compare(async x => {
        const results = [];
        for (const message of messages) {
          const jslid = `reader-${serverName}-${x}-${results.length}`;
          await processes[x].execute({ msgtype: 'executeReader', jslid, ...message });
          results.push(readJsl(jslid));
        }
        const failed = await executeWith(x, { msgtype: 'executeReader', jslid: 'failed', sql: 'SELEC' });
        return { results, failed };
      });
      for (const x of implementations) {
        const finished = await processes[x].execute({ msgtype: 'executeReader', jslid: 'nothing', sql: 'DO 1' });
        assert.equal(finished.at(-1).msgtype, 'done');
      }
    });

    test('rows are published before the query ends', async () => {
      const session = processes.rust;
      const from = session.messages.length;
      const rows =
        'SELECT a.c_big, b.c_text FROM all_types a, all_types b, all_types c, all_types d, all_types e, all_types f';
      session.send({ msgtype: 'executeQuery', sql: `SELECT * FROM (${rows}) x UNION ALL SELECT sleep(2), 'end'` });
      const stats = await session.waitFor(x => x.msgtype == 'recordset', from, 6000);
      assert.ok(readJsl(stats.jslid).length >= 1);
      await session.waitFor(x => x.msgtype == 'done', from);
    });

    test('rows limit', async () => {
      const execute = async x => {
        const session = create(x, 'sessionProcess');
        session.connectSession(DATABASE_NAME);
        const sql = 'SELECT 1 AS x FROM all_types a, all_types b, all_types c, all_types d';
        session.send({ msgtype: 'executeQuery', sql, limitRows: 10 });
        await session.exited;
        return normalizeSessionMessages(session.messages);
      };
      const infos = await compare(async x => (await execute(x)).filter(m => m.info));
      assert.match(infos[0].info.message, /Rows limit overflow, loaded 10 rows/);
    });

    test('wrong password', async () => {
      const session = create('rust', 'sessionProcess', { password: 'wrong' });
      session.connectSession(DATABASE_NAME);
      const messages = await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1' });
      assert.match(messages[0].info.message, /Access denied/);
      await session.close();
    });

    test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
  });
}
