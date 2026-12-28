// Compares the Rust sidecar with JS processes. Needs Oracle Database, see rust/README.md
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const net = require('net');
const tls = require('tls');
const { execFileSync } = require('child_process');
const { TestProcess, readJsl, implementations, compare, normalizeSessionMessages, oracle } = require('./harness');
const { sampleSelects } = require('./selects');

const DATABASE_NAME = `SIDECAR_TEST_${process.pid}`;

if (oracle) describe('Oracle', testServer);
else test('Oracle', t => t.skip('ORACLE_HOST is not set'));

function testServer() {
  let user;
  const run = sql => user.run(sql);
  const create = (implementation, processName, override = {}) =>
    new TestProcess(implementation, processName, { ...user.connection, ...override });

  before(async () => {
    user = await oracle.createUser(DATABASE_NAME);
    await run(fs.readFileSync(path.join(__dirname, 'schema-oracle.sql'), 'utf-8'));
  });
  after(() => user.drop());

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
      assert.ok(messages.find(x => x.version).version.versionMajor);
    });

    test('structure', async () => {
      const structure = await compare(getStructure);
      const names = field => structure[field].map(x => x.pureName).sort();
      assert.deepEqual(names('views'), ['V_DEP', 'V_QUOTED']);
      assert.deepEqual(names('procedures'), ['DO_IT', 'NO_PARAMS']);
      assert.deepEqual(names('functions'), ['ADD_NUMS', 'FAIL_AFTER']);
      assert.deepEqual(names('triggers'), ['T_DEP', 'T_EMP']);
      const employees = structure.tables.find(x => x.pureName.startsWith('Employees'));
      assert.ok(employees.primaryKey && employees.foreignKeys.length == 2 && employees.indexes.length);
      assert.ok(employees.identitySequenceName);
      assert.ok(structure.tables.some(x => x.uniques.length));
    });

    test('schemas', () => compare(x => processes[x].request({ msgtype: 'schemaList' })));

    const queries = {
      'all types': 'SELECT * FROM all_types ORDER BY id',
      'all types without LOBs': `SELECT id, c_number, c_float, c_varchar, c_nvarchar, c_date, c_ts9, c_tz, c_ltz, c_ym,
        c_ds, c_raw, c_rowid, c_urowid FROM all_types ORDER BY id`,
      'empty result': 'SELECT * FROM all_types WHERE 1=0',
      'long columns': 'SELECT * FROM no_columns_filled',
      'row IDs': 'SELECT rowid AS r, id FROM departments ORDER BY id',
      'row IDs with a LOB': 'SELECT rowid AS r, t.c_urowid, t.c_clob FROM all_types t ORDER BY id',
      'logical row IDs': 'SELECT rowid AS r, v FROM iot',
      'logical row IDs with a LOB': `SELECT rowid AS r, to_clob('x') AS c FROM iot`,
      'duplicate columns':
        'SELECT 1 AS a, 2 AS a, 3 AS a_1, 4 AS a, 5 AS "A2", d.id, e.id FROM departments d, all_types e',
      'columns without a name': 'SELECT d.id AS x, upper(name), 1.50, 1e2, NULL FROM departments d ORDER BY 1',
      join: `SELECT * FROM departments d LEFT JOIN "Employees 's" e ON e.dep_id = d.id ORDER BY d.id`,
      'many nulls': 'SELECT * FROM (SELECT 1 AS one FROM dual) x LEFT JOIN all_types ON c_integer = 77',
      view: 'SELECT * FROM v_dep ORDER BY id',
      'empty query': '',
      'blank query': ' \n ',
      'only a comment': '-- comment',
      semicolon: 'SELECT 1 AS x FROM dual;\n',
      'more semicolons': 'SELECT 1 AS x FROM dual;; ',
      'syntax error': 'SELEC 1',
      'error position': 'SELECT id,\n  missing\nFROM departments',
      'missing table': 'SELECT * FROM missing',
      'division by zero': 'SELECT 1/0 FROM dual',
      'error in a later row': 'SELECT fail_after(level) AS x FROM dual CONNECT BY level < 1000',
      'failed block': "BEGIN raise_application_error(-20001, 'first ě\nsecond'); END;",
      block: 'BEGIN NULL; END;',
      'bind variables': 'SELECT :a, :b FROM dual',
      'bind variables in a block': 'BEGIN :a := :a; END;',
      'not bind variables': `SELECT ':a' || q'[it's :b]' AS x /* :c */ FROM dual -- :d`,
      update: 'UPDATE departments SET budget = budget WHERE 1=0',
      commit: 'COMMIT',
      call: 'CALL no_params()',
      explain: 'EXPLAIN PLAN FOR SELECT * FROM departments',
      with: 'WITH x AS (SELECT level AS l FROM dual CONNECT BY level < 5) SELECT l, l * l AS m FROM x',
      parentheses: '(SELECT 1 AS a FROM dual) UNION ALL (SELECT 2 FROM dual)',
      numbers: `SELECT 0 AS a, -0.05 AS b, 1/3 AS c, 1e-130 AS d, -1e125 AS e, 123456789012345678901234567890 AS f, 1e21 AS g,
        1e20 AS h, 123456789012345 AS i, 1234567890123456 AS j, 0.000001 AS k, 0.0000001 AS l, -100 AS m, 0.1 + 0.2 AS n,
        9007199254740993 AS o, 12345.678901234567 AS p, 1000000000000000000000.5 AS q FROM dual`,
      'binary numbers': `SELECT 0.1f AS a, 0.1d AS b, -1e-40f AS c, -0d AS d, binary_double_nan AS e,
        -binary_float_infinity AS f, 16777217f AS g, 1e300d AS h FROM dual`,
      booleans: 'SELECT true AS a, false AS b, cast(NULL AS boolean) AS c, 1 = 1 AS d FROM dual',
      dates: `SELECT DATE '0050-01-02' AS a, DATE '-4712-01-01' AS b, DATE '0999-12-31' AS c, DATE '1500-02-28' + 1 AS d,
        TIMESTAMP '2024-03-31 02:30:00' AS e, TIMESTAMP '2024-10-27 02:30:00' AS f, DATE '1582-10-04' + 1 AS g,
        TIMESTAMP '0050-01-01 00:00:00 +00:00' AS h, TIMESTAMP '2024-03-31 01:30:00 +00:00' AS i,
        TIMESTAMP '9999-12-31 23:59:59 -10:00' AS j, DATE '2050-07-01' AS k FROM dual`,
      JSON: `SELECT json('{"b":1,"a":[1.50,null,true,"x",1e100,-0.5,[],{}],"2":{"x":{"x":"é"}},"1":"${'y'.repeat(300)}"}') AS a,
        json('"text"') AS b, json('null') AS c, json('5') AS d, cast(NULL AS json) AS e,
        json_object('d' VALUE DATE '2024-01-02', 't' VALUE TIMESTAMP '2024-01-02 03:04:05.678',
          'z' VALUE TIMESTAMP '2024-07-02 03:04:05.678 +02:00', 'r' VALUE hextoraw('00FF'), 'f' VALUE 1.5f, 'g' VALUE 0.1d,
          'i' VALUE INTERVAL '1-2' YEAR TO MONTH, 'j' VALUE INTERVAL '1 2:3:4.5' DAY TO SECOND, 'l' VALUE to_clob('clob')
          RETURNING json) AS f,
        json_scalar(DATE '2024-01-02') AS g, json_scalar(hextoraw('00FF')) AS h FROM dual`,
      'JSON arrays': `SELECT json_arrayagg(json_object('id' VALUE level, 'name' VALUE 'n' || level) RETURNING json) AS a
        FROM dual CONNECT BY level <= 500`,
      'JSON with long names': `SELECT json('{"${'k'.repeat(300)}":1,"a":"${'z'.repeat(70000)}"}') AS a FROM dual`,
      vectors: `SELECT to_vector('[1,2.5]') AS a, to_vector('[-1,2]', 2, int8) AS b, to_vector('[0.1,2]', 2, float64) AS c,
        to_vector('[1,255]', 16, binary) AS d, to_vector('[10,[1,5],[1.5,2.5]]', 10, float32, sparse) AS e FROM dual`,
      XML: `SELECT xmltype('<a>ě 1</a>') AS a, cast(NULL AS xmltype) AS b, xmlelement("x", rpad('y', 3990, 'y')) AS c FROM dual`,
      unicode: `SELECT N'é😀' AS "sloupec é", 'ě😀' AS b, unistr('\\D83D') AS lone, chr(0) || 'x' AS zero FROM dual`,
      collection: 'SELECT id, sys.odcinumberlist(1, 2) AS a FROM departments ORDER BY id',
      'nested cursor': 'SELECT d.id, CURSOR(SELECT level AS x FROM dual CONNECT BY level < 3) AS c FROM departments d',
    };
    for (const [name, sql] of Object.entries(queries)) {
      test(`queryData: ${name}`, () => compare(x => query(x, sql)));
    }

    test('only results with objects are loaded by JS', () => assert.equal(processes.rust.jsForks, 1));

    test('queryData: long values', async () => {
      const text = 'ab'.repeat(500 * 1024);
      const requests = [
        `SELECT 1 AS b, xmlagg(xmlelement("x", rpad('y', 3990, 'y'))).getclobval() AS a FROM dual CONNECT BY level <= 1500`,
        `SELECT /* ${text} */ 5 AS a FROM dual`,
        'SELECT level AS a, rpad(level, mod(level, 700), level) AS b, mod(level, 2) AS c FROM dual CONNECT BY level <= 20000',
        `SELECT rpad('x', 4000, 'y') AS a, level FROM dual CONNECT BY level <= 3000`,
      ];
      const res = await compare(async x => {
        const results = [];
        for (const sql of requests) {
          const { rows, errorMessage } = await query(x, sql);
          const content = require('crypto')
            .createHash('sha256')
            .update(JSON.stringify(rows ?? null));
          results.push({ errorMessage, count: rows?.length, hash: content.digest('hex') });
        }
        return results;
      });
      assert.deepEqual(
        res.map(x => x.count),
        [1, 1, 20000, 3000]
      );
    });

    test('queryData: timeout', async () => {
      const sql = 'SELECT count(*) AS c FROM all_objects a, all_objects b, all_objects c';
      const res = await compare(async x => [
        await query(x, sql, { commandTimeout: 500 }),
        await query(x, 'SELECT 7 AS x FROM dual', { commandTimeout: 5000 }),
        await query(x, 'SELECT 8 AS x FROM dual'),
      ]);
      assert.match(res[0].errorMessage, /call timeout of 500 ms exceeded/);
      assert.equal(res[1].rows[0].X, 7);
      assert.equal(res[2].rows[0].X, 8);
    });

    test('sqlSelect', async () => {
      const translate = value =>
        JSON.parse(
          JSON.stringify(value, (key, x) => {
            if (key == 'schemaName') return DATABASE_NAME;
            if (key == 'columnName' || key == 'pureName')
              return x == 'Employees "x"' ? "Employees 's" : x.toUpperCase();
            return x;
          })
        );
      const { topRecords, ...withoutTop } = sampleSelects[1];
      for (const select of translate([...sampleSelects, withoutTop])) {
        const { rows, errorMessage } = await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
        assert.ok(rows || errorMessage);
      }
    });

    test('loadFieldValues', async () => {
      const requests = [
        { pureName: 'DEPARTMENTS', field: 'NAME' },
        { pureName: 'DEPARTMENTS', field: 'NAME', search: ' D  e ' },
        { pureName: 'DEPARTMENTS', field: 'missing' },
        { schemaName: DATABASE_NAME, pureName: 'ALL_TYPES', field: 'C_DATE', dataType: 'DATE' },
        { pureName: 'ALL_TYPES', field: 'C_CLOB', dataType: 'CLOB' },
      ];
      for (const request of requests) {
        await compare(x => processes[x].request({ msgtype: 'loadFieldValues', ...request }));
      }
    });

    test('runScript', async () => {
      const { rows } = await compare(async x => {
        const script = (sql, options) => processes[x].request({ msgtype: 'runScript', sql, ...options });
        await run('CREATE TABLE s (id int)');
        const results = [
          await script('INSERT INTO s VALUES (1);\nSELEC;', { useTransaction: true }),
          await script('INSERT INTO s VALUES (2);\nINSERT INTO s VALUES (3);', { useTransaction: true }),
          await script('INSERT INTO s VALUES (4);\nSELEC 1;\nINSERT INTO s VALUES (5);'),
          await query(x, 'SELECT count(*) AS x FROM s'),
          await script('ROLLBACK'),
          await script('CREATE OR REPLACE PROCEDURE pp AS\nBEGIN\n  NULL;\nEND;\n/\nBEGIN pp; END;\n/'),
          await script('DROP PROCEDURE pp;'),
        ];
        const rows = await run('SELECT * FROM s ORDER BY id');
        await run('DROP TABLE s');
        return { results, rows };
      });
      assert.deepEqual(rows, [[2], [3]]);
    });

    describe('saving data', () => {
      const editable = { pureName: 'EDITABLE' };
      const save = (x, changes) =>
        processes[x].request({
          msgtype: 'saveTableData',
          changeSet: { inserts: [], updates: [], deletes: [], ...changes },
        });
      const compareChanges = callback =>
        compare(async x => {
          await run(`CREATE TABLE editable (
              id integer GENERATED BY DEFAULT ON NULL AS IDENTITY PRIMARY KEY, name nvarchar2(30) NOT NULL, num number(20,4),
              bin raw(20), js varchar2(100), flag number(1), created timestamp, f binary_double, d date,
              dep_id int CONSTRAINT fk_editable REFERENCES departments(id)
            )
/
INSERT INTO editable (name, num) VALUES ('first', 1.5)
/
INSERT INTO editable (name, num) VALUES ('second', NULL)
/
INSERT INTO editable (name, num) VALUES ('third', 3)`);
          await refresh(x);
          try {
            const response = await callback(x);
            // rows are read in another session, so only committed changes are found
            return {
              response,
              rows: await run(
                `SELECT id, name, num, rawtohex(bin), js, flag, to_char(created), f, to_char(d), dep_id FROM editable ORDER BY id`
              ),
            };
          } finally {
            await query(x, 'ROLLBACK');
            await run('DROP TABLE editable');
          }
        });

      test('insert, update and delete', async () => {
        const { response, rows } = await compareChanges(x =>
          save(x, {
            inserts: [
              {
                ...editable,
                insertedRowIndex: 0,
                fields: {
                  NAME: `it's; "x" \\ $$ é`,
                  NUM: { $decimal: '1234567890.1234' },
                  BIN: { $binary: { base64: 'AP8Q' } },
                  JS: { a: [1, "b'c", null] },
                  FLAG: true,
                  F: 1e-7,
                  D: '2024-02-29T00:00:00',
                  DEP_ID: 1,
                },
              },
              { ...editable, insertedRowIndex: 1, fields: { ID: 100, NAME: 'line 1;\nline 2', NUM: null } },
            ],
            updates: [{ ...editable, condition: { ID: 1 }, fields: { NAME: 'changed', FLAG: false, NUM: null } }],
            deletes: [{ ...editable, condition: { ID: 2 } }],
          })
        );
        assert.deepEqual(response, {});
        assert.equal(rows.length, 4);
      });

      test('all changes are rolled back after an error', async () => {
        const { response, rows } = await compareChanges(async x => [
          await save(x, {
            inserts: [{ ...editable, insertedRowIndex: 0, fields: { NAME: 'new' } }],
            updates: [{ ...editable, condition: { ID: 1 }, fields: { DEP_ID: 12345 } }],
          }),
          await save(x, { updates: [{ ...editable, condition: { ID: 3 }, fields: { NAME: 'after' } }] }),
        ]);
        assert.match(response[0].errorMessage, /ORA-02291/);
        assert.deepEqual(response[1], {});
        assert.deepEqual(
          rows.map(x => x[1]),
          ['first', 'second', 'after']
        );
      });

      test('query result', async () => {
        const { response } = await compareChanges(async x => {
          const saveResult = (changeSet, sql) =>
            processes[x].request({ msgtype: 'saveQueryResultData', changeSet, sql });
          const update = { ...editable, condition: { ID: 1 }, fields: { NAME: "it's" } };
          return [
            await saveResult({ inserts: [], updates: [update], deletes: [] }),
            await saveResult({ updates: [update] }, 'UPDATE editable SET num = 77 WHERE id = 3'),
            await saveResult({ updates: [{ ...update, fields: { missing: 1 } }] }),
          ];
        });
        assert.deepEqual(response[0], { result: { state: 'ok' } });
        assert.ok(response[2].errorMessage);
      });
    });

    test('refresh', async () => {
      await run('CREATE TABLE added (id int PRIMARY KEY, dep_id int REFERENCES departments(id))');
      const names = await compare(async x => ({ names: await refresh(x), structure: await getStructure(x) }));
      assert.ok(names.structure.tables.some(x => x.pureName == 'ADDED'));
      await run('DROP TABLE added');
    });

    test('messages not implemented in Rust', async () => {
      const objects = [{ pureName: 'DEPARTMENTS', objectTypeField: 'tables' }];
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
      return process.messages.find(x => x.status?.name == 'error')?.status.message;
    };

    test('refused connections', async () => {
      const { password, ...login } = user.connection;
      const { errorMessage } = await oracle
        .connectClient({ user: login.user, password: 'wrong' })
        .catch(err => ({ errorMessage: err.message }));
      assert.match(errorMessage, /ORA-01017/);
      assert.equal(await connectionError({ password: 'wrong' }), errorMessage);
      assert.match(await connectionError({ database: 'MISSING_DATABASE' }), /ORA-01435/);
    });

    const usedForks = async (processName, override) => {
      const process = create('rust', processName, override);
      if (processName == 'sessionProcess') {
        process.connectSession(DATABASE_NAME);
        await process.execute({ msgtype: 'executeQuery', sql: 'SELECT 1 FROM dual' });
      } else {
        await process.connectDatabase(DATABASE_NAME);
      }
      await process.close();
      return process.jsForks;
    };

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

    test('encrypted connection', async () => {
      const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-oracle-'));
      const file = name => path.join(directory, name);
      const openssl = (...args) => execFileSync('openssl', args, { stdio: 'pipe' });
      const key = ['-newkey', 'rsa:2048', '-nodes'];
      openssl(
        'req',
        '-x509',
        ...key,
        '-days',
        '2',
        '-keyout',
        file('ca.key'),
        '-out',
        file('ca.pem'),
        '-subj',
        '/CN=CA'
      );
      openssl('req', ...key, '-keyout', file('key.pem'), '-out', file('csr.pem'), '-subj', '/CN=test');
      fs.writeFileSync(file('ext'), 'subjectAltName=DNS:localhost');
      const signing = ['-CA', file('ca.pem'), '-CAkey', file('ca.key'), '-CAcreateserial', '-extfile', file('ext')];
      openssl('x509', '-req', '-in', file('csr.pem'), ...signing, '-days', '2', '-out', file('cert.pem'));

      const { server, port } = user.connection;
      const options = { key: fs.readFileSync(file('key.pem')), cert: fs.readFileSync(file('cert.pem')) };
      let connected = 0;
      const proxy = tls.createServer(options, socket => {
        connected += 1;
        const target = net.connect(port, server);
        socket.on('error', () => target.destroy());
        target.on('error', () => socket.destroy());
        socket.pipe(target).pipe(socket);
      });
      proxy.on('tlsClientError', () => {});
      await new Promise(resolve => proxy.listen(0, resolve));

      const connect = async override => {
        const connection = { server: 'localhost', port: String(proxy.address().port), useSsl: true, ...override };
        const process = create('rust', 'databaseConnectionProcess', connection);
        process.connectDatabase(DATABASE_NAME).catch(() => {});
        const { status, msgtype } = await process.waitFor(x => x.status?.name == 'error' || x.msgtype == 'version', 0);
        assert.equal(process.jsForks, 1);
        await process.close();
        return msgtype == 'version' ? 'connected' : status.message;
      };
      try {
        const sslCaFile = file('ca.pem');
        assert.equal(await connect({ sslCaFile }), 'connected');
        assert.equal(await connect({ sslCaFile, sslRejectUnauthorized: true }), 'connected');
        const client = { sslCertFile: file('cert.pem'), sslKeyFile: file('key.pem') };
        assert.equal(await connect({ sslCaFile, ...client }), 'connected');
        assert.equal(connected, 3);
        const address = { server: '127.0.0.1', sslCaFile };
        assert.equal(await connect(address), 'connected');
        assert.match(await connect({ ...address, sslRejectUnauthorized: true }), /invalid certificate/);
        assert.match(await connect({}), /TLS handshake failure/);
      } finally {
        proxy.close();
        fs.rmSync(directory, { recursive: true });
      }
    });

    test('unsupported connections use JS process', async () => {
      const { server, port, serviceName } = user.connection;
      assert.equal(await usedForks('databaseConnectionProcess', { authType: 'thin' }), 0);
      const useDatabaseUrl = { useDatabaseUrl: true, databaseUrl: `${server}:${port}/${serviceName}` };
      assert.equal(await usedForks('databaseConnectionProcess', useDatabaseUrl), 1);
      assert.equal(await usedForks('sessionProcess', useDatabaseUrl), 1);
    });

    test('login with other characters', async () => {
      const name = `${DATABASE_NAME}_B`;
      const other = await oracle.createUser(name, "Pw  é😀'{};1 long password");
      try {
        await compare(async x => {
          const process = create(x, 'databaseConnectionProcess', other.connection);
          await process.connectDatabase(name);
          const res = await process.request({
            msgtype: 'queryData',
            sql: `SELECT user AS a, sys_context('userenv', 'current_schema') AS b, sessiontimezone AS c FROM dual`,
          });
          await process.close();
          assert.equal(process.jsForks, x == 'js' ? 1 : 0);
          return res;
        });
      } finally {
        await other.drop();
      }
    });

    test('connection terminated by the server', async () => {
      const process = create('rust', 'databaseConnectionProcess');
      await process.connectDatabase(DATABASE_NAME);
      const sql = `SELECT sys_context('userenv', 'sid') AS id FROM dual`;
      const { rows } = await process.request({ msgtype: 'queryData', sql });
      const admin = await oracle.connectClient();
      const [[serial]] = await admin.run(`SELECT serial# FROM v$session WHERE sid = ${rows[0].ID}`);
      // the session can be only marked for kill
      await admin.run(`ALTER SYSTEM KILL SESSION '${rows[0].ID},${serial}' IMMEDIATE`).catch(() => {});
      await process.exited;
      await admin.close().catch(() => {});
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
      'more queries': `SELECT * FROM all_types ORDER BY id;\n\nSELECT id, name FROM departments ORDER BY id;`,
      'duplicate columns': 'SELECT 2 AS a, 3 AS a FROM dual',
      'empty recordset': 'SELECT * FROM departments WHERE 1=0',
      DML: `CREATE TABLE tmp_x (id int, v varchar2(10));
        INSERT INTO tmp_x SELECT 1, 'a' FROM dual UNION ALL SELECT 2, 'b' FROM dual;
        UPDATE tmp_x SET v = 'a';
        UPDATE tmp_x SET v = 'a' WHERE id = 7;
        SELECT * FROM tmp_x ORDER BY id;
        DELETE FROM tmp_x WHERE id > 1;
        COMMIT;
        DROP TABLE tmp_x`,
      with: 'WITH x AS (SELECT level AS l FROM dual CONNECT BY level < 300) SELECT l FROM x',
      'failed with': 'WITH x AS (SELECT level AS l FROM dual CONNECT BY level < 300) SELECT fail_after(l) FROM x',
      parentheses: '(SELECT 1 AS a FROM dual) UNION ALL (SELECT 2 FROM dual)',
      comment: '/* comment */ SELECT 1 AS a FROM dual',
      blocks: `BEGIN\n  dbms_output.put_line('x');\nEND;\n/\nDECLARE x number; BEGIN do_it(1, :y); END;\n/`,
      'compilation error': 'CREATE OR REPLACE PROCEDURE px AS BEGIN xxx; END;\n/\nDROP PROCEDURE px;',
      'error on a line': `SELECT 1 AS x FROM dual;\n\n  SELECT id,\n   missing\nFROM departments;\nSELECT 2 AS y FROM dual`,
      'error after ě😀': `SELECT 'ě😀\n' AS x,\n\n   missing\nFROM departments`,
      'error without a position': 'SELECT 1,\n\n:a\nFROM dual',
      'error in the first row': 'SELECT fail_after(level + 250) FROM dual CONNECT BY level < 5',
      'error in the second row': 'SELECT fail_after(level + 249) FROM dual CONNECT BY level < 5',
      'error in the third row': 'SELECT fail_after(level + 248) FROM dual CONNECT BY level < 5',
      'error in a later row': 'SELECT fail_after(level) FROM dual CONNECT BY level < 500',
      'error with LOBs': `SELECT fail_after(level + 249), to_clob('x') FROM dual CONNECT BY level < 500`,
      'later error with LOBs': `SELECT fail_after(level), to_clob('x') FROM dual CONNECT BY level < 500`,
      'syntax error': 'SELECT 1 FROM dual;\nSELEC 2;\nSELECT 3 FROM dual',
      'uncommitted changes':
        'UPDATE departments SET budget = 5 WHERE id = 1; ROLLBACK; SELECT * FROM departments ORDER BY id',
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
      const sql = `SELECT d.id, d.name AS n, e.email, 1 AS one FROM departments d, "Employees 's" e ORDER BY 1, 3`;
      const messages = await compare(x => executeWith(x, { msgtype: 'executeQuery', sql, dbinfo: structure }));
      assert.equal(messages.find(x => x.content).content[0].columns.length, 4);
    });

    test('transactions', () =>
      compare(async x => {
        await run('CREATE TABLE tr (id int)');
        const execute = sql => executeWith(x, { msgtype: 'executeQuery', sql });
        const control = command => executeWith(x, { msgtype: 'executeControlCommand', command });
        const count = async () => await run('SELECT count(*) FROM tr');
        const results = [
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1)'),
          await count(),
          await control('rollbackTransaction'),
          await execute('SELECT count(*) AS x FROM tr'),
          await control('beginTransaction'),
          await execute('INSERT INTO tr VALUES (1)'),
          await control('commitTransaction'),
          await count(),
          await control('commitTransaction'),
          await executeWith(x, { msgtype: 'setIsolationLevel', level: 'SERIALIZABLE' }),
        ];
        await run('DROP TABLE tr');
        return results;
      }));

    test('saveQueryResultData', async () => {
      const [, , committed] = await compare(async x => {
        const save = (pureName, autoCommit) =>
          processes[x].request({
            msgtype: 'saveQueryResultData',
            autoCommit,
            changeSet: { updates: [{ pureName, condition: { ID: 1 }, fields: { V: "it's š" } }] },
          });
        await run('CREATE TABLE sv (id int, v varchar2(20))\n/\nINSERT INTO sv VALUES (1, NULL)');
        const results = [
          await save('MISSING', true),
          await save('SV', true),
          await run('SELECT * FROM sv'),
          await save('SV', false),
        ];
        await executeWith(x, { msgtype: 'executeQuery', sql: 'ROLLBACK' });
        await run('DROP TABLE sv');
        return results;
      });
      assert.deepEqual(committed, [[1, "it's š"]]);
    });

    test('executeReader', async () => {
      const fileName = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-reader-')), 'q.sql');
      fs.writeFileSync(fileName, 'SELECT * FROM all_types ORDER BY id');
      const messages = [
        { sql: 'SELECT * FROM departments ORDER BY id' },
        { fileName },
        { sql: 'SELECT 1 AS x FROM dual WHERE 1=0' },
        { sql: 'SELECT fail_after(level) AS x FROM dual CONNECT BY level < 500' },
        { sql: 'WITH x AS (SELECT 1 AS a FROM dual) SELECT * FROM x' },
      ];
      const { results } = await compare(async x => {
        const results = [];
        for (const message of messages) {
          const jslid = `reader-oracle-${x}-${results.length}`;
          await processes[x].execute({ msgtype: 'executeReader', jslid, ...message });
          results.push(readJsl(jslid));
        }
        return { results };
      });
      assert.equal(results[0].length, 4);
      assert.equal(results[3].length, 201);
    });

    test('rows are published before the query ends', async () => {
      const session = processes.rust;
      await run(`CREATE FUNCTION slow(p_id number) RETURN number AS
BEGIN
  IF p_id > 1000 THEN dbms_session.sleep(0.4); END IF;
  RETURN p_id;
END;`);
      const from = session.messages.length;
      const sql = `SELECT slow(level) AS x, rpad('x', 1000) AS y FROM dual CONNECT BY level <= 1005`;
      session.send({ msgtype: 'executeQuery', sql });
      const { jslid } = await session.waitFor(x => x.msgtype == 'recordset', from, 1500);
      await session.waitFor(x => x.msgtype == 'stats' && x.rowCount >= 100, from, 1500);
      assert.ok(readJsl(jslid).length > 100);
      await session.waitFor(x => x.msgtype == 'done', from);
      assert.equal(readJsl(jslid).length, 1006);
    });

    test('rows limit', async () => {
      const infos = await compare(async x => {
        const session = create(x, 'sessionProcess');
        session.connectSession(DATABASE_NAME);
        session.send({ msgtype: 'executeQuery', sql: 'SELECT object_name FROM all_objects', limitRows: 10 });
        await session.exited;
        return normalizeSessionMessages(session.messages).filter(m => m.info);
      });
      assert.match(infos[0].info.message, /Rows limit overflow, loaded 10 rows/);
    });

    test('objects', async () => {
      const sql = 'SELECT sys.odcinumberlist(1, 2) AS a FROM dual; SELECT 1 AS b FROM dual';
      // the first query is repeated by the JS process
      await compare(async x => {
        const session = create(x, 'sessionProcess');
        session.connectSession(DATABASE_NAME);
        const results = [
          normalizeSessionMessages(await session.execute({ msgtype: 'executeQuery', sql })),
          normalizeSessionMessages(await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 5 AS x FROM dual' })),
        ];
        assert.equal(session.jsForks, 1);
        await session.close();
        return results;
      });
      const messages = await executeWith('rust', { msgtype: 'executeQuery', sql });
      assert.match(messages[0].info.message, /Not supported by the Rust sidecar: data type of column A/);
    });

    test('wrong password', async () => {
      const session = create('rust', 'sessionProcess', { password: 'wrong' });
      session.connectSession(DATABASE_NAME);
      const messages = await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1' });
      assert.match(messages[0].info.message, /ORA-01017/);
      await session.close();
    });

    test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
  });
}
