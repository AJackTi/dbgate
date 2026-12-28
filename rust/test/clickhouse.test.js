// Compares the Rust sidecar with JS processes. Needs ClickHouse, see rust/README.md
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const path = require('path');
const fs = require('fs');
const os = require('os');
const http = require('http');
const https = require('https');
const { execFileSync } = require('child_process');

// used by child processes, which copy the environment when the harness is loaded
const certificates = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-ca-'));
process.env.NODE_EXTRA_CA_CERTS = path.join(certificates, 'ca.pem');
// HTTPS connections with other sources of certificates are opened by the JS driver
process.env.NODE_OPTIONS = '';
process.execArgv = process.execArgv.filter(x => !/^--(use|tls)-/.test(x));

const { TestProcess, readJsl, implementations, compare, normalizeSessionMessages, clickhouse } = require('./harness');
const { apiRequire } = require('./harness');
const { sampleSelects } = require('./selects');

const DATABASE_NAME = `sidecar_test's_${process.pid}`;
const quotedDatabase = `"${DATABASE_NAME}"`;

if (clickhouse) describe('ClickHouse', testServer);
else test('ClickHouse', t => t.skip('CLICKHOUSE_HOST is not set'));

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

function testServer() {
  const serverUrl = clickhouse.connection.databaseUrl;
  let hasExceptionTag;
  const run = sql => clickhouse.run(sql, DATABASE_NAME);
  const create = (implementation, processName, override = {}) =>
    new TestProcess(implementation, processName, { ...clickhouse.connection, ...override });

  before(async () => {
    await clickhouse.run(`CREATE DATABASE ${quotedDatabase}`);
    await run(fs.readFileSync(path.join(__dirname, 'schema-clickhouse.sql'), 'utf-8'));
    const [major, minor] = (await run('SELECT version()')).split('.').map(Number);
    hasExceptionTag = major > 25 || (major == 25 && minor >= 11);
  });
  after(async () => {
    await clickhouse.run(`DROP DATABASE ${quotedDatabase}`);
    fs.rmSync(certificates, { recursive: true });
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
      assert.match(messages.find(x => x.version).version.version, /^\d+\./);
    });

    test('structure', async () => {
      const structure = await compare(getStructure);
      assert.ok(structure.tables.length >= 5);
      // materialized views are also tables
      assert.equal(structure.views.length, 2);
      const view = structure.views.find(x => x.pureName == 'v_dep');
      assert.match(view.createSql, /^CREATE VIEW "v_dep"\nAS\nSELECT/);
      const departments = structure.tables.find(x => x.pureName == 'departments');
      assert.deepEqual(departments.primaryKey, { columns: [{ columnName: 'id' }] });
      assert.equal(departments.sortingKey.columns.length, 2);
      assert.equal(departments.columns[2].displayedDataType, 'String');
      assert.ok(departments.columns[2].defaultValue && departments.columns[2].columnComment);
      assert.ok(structure.tables.some(x => x.pureName == 'Employees "x" \\ y'));
    });

    test('other databases', async () => {
      // all IDs are the same in the system database
      for (const database of ['system', 'missing database', '', undefined]) {
        await compare(async x => {
          const subprocess = create(x, 'databaseConnectionProcess');
          await subprocess.connectDatabase(database);
          const from = subprocess.messages.length;
          const { structure } = await subprocess.request({ msgtype: 'getStructure' });
          subprocess.send({ msgtype: 'syncModel' });
          await subprocess.waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
          const { rows } = await subprocess.request({ msgtype: 'queryData', sql: 'SELECT currentDatabase() AS x' });
          await subprocess.close();
          for (const item of structure.tables) delete item.tableRowCount;
          return { rows, structure };
        });
      }
    });

    test('schemas', () => compare(x => processes[x].request({ msgtype: 'schemaList' })));

    const queries = {
      'all types': 'SELECT * FROM all_types ORDER BY id',
      'floating point numbers': 'SELECT * FROM no_key',
      'quoted special numbers': 'SELECT x FROM no_key SETTINGS output_format_json_quote_denormals = 1',
      'empty result': 'SELECT * FROM all_types WHERE 1=0',
      'duplicate columns':
        'SELECT 1 AS "a", 2 AS "2", 3 AS "01", 4 AS "1", d.id, e.id FROM departments d, departments e',
      'same names': `SELECT * FROM (SELECT 1 AS a, 2 AS b) x JOIN (SELECT 1 AS a, 3 AS b) y ON x.a = y.a`,
      'columns without a name': `SELECT 1, 'a"b\\n', NULL, now() > 0`,
      view: 'SELECT * FROM v_dep ORDER BY id',
      'comments and semicolons': ' -- comment\n SELECT 1 AS x -- end ;; \n ;; ',
      'empty query': '',
      semicolons: ';;',
      'syntax error': 'SELECT 1 FROM\n WHERE',
      'missing table': 'SELECT * FROM missing',
      'not a query': 'CREATE TABLE IF NOT EXISTS created (id Int32) ENGINE = Log',
      'other format': 'SELECT 1 FORMAT CSV',
      show: 'SHOW TABLES',
      describe: 'DESCRIBE TABLE departments',
      explain: 'EXPLAIN SELECT 1',
      unicode: `SELECT 'é😀' AS "sloupec é😀", char(255, 65, 226, 130) AS invalid, '</script>' AS html`,
      'nested values': `SELECT CAST('{"b": 1, "a": {"10": [1.0, null], "2": "x"}}' AS JSON) AS x, tuple() AS y, map(1, 2) AS z`,
      variants: `SELECT arrayJoin([1::Variant(UInt8, String), 'a']) AS x, 5::Dynamic AS y`,
      'intervals and times': `SELECT INTERVAL 5 DAY AS a, toDateTime64('2024-01-01 00:00:00', 9, 'UTC') AS b, today() - today() AS c`,
    };
    for (const [name, sql] of Object.entries(queries)) {
      test(`queryData: ${name}`, () => compare(x => query(x, sql)));
    }

    test('queryData: big results', async () => {
      const res = await compare(async x => {
        const { rows } = await query(x, `SELECT number, repeat('é"', number % 300) AS s FROM numbers(50000)`);
        const long = await query(
          x,
          `SELECT repeat(repeat('ab\\n', 1000), 5000) AS a, length('${'x'.repeat(200000)}') AS b`
        );
        return { count: rows.length, last: rows.at(-1), sum: rows.map(r => r.s).join('').length, long };
      });
      assert.equal(res.count, 50000);
      assert.equal(res.long.rows[0].a.length, 15000000);
    });

    test('queryData: numbers which are not exact in JS', async () => {
      const sql = `SELECT toUInt64('18446744073709551615') AS a, toInt64('-9007199254740993') AS b, toInt64(5) AS c,
        toDecimal128('12345678901234567890.12', 2) AS d, [toUInt64('18446744073709551615')] AS e
        SETTINGS output_format_json_quote_64bit_integers = 0`;
      const { rows } = await query('rust', sql);
      const [{ e, ...exact }] = rows;
      assert.deepEqual(exact, {
        a: { $bigint: '18446744073709551615' },
        b: { $bigint: '-9007199254740993' },
        c: 5,
        d: { $decimal: '12345678901234567890.12' },
      });
      // nested values are the same as in JS
      assert.deepEqual(e, (await query('js', sql)).rows[0].e);
      await compare(x => query(x, sql.replace('integers = 0', 'integers = 1').replace(/toDecimal.* AS d,/, '')));
    });

    test('queryData: timeout has no effect', async () => {
      const sql = 'SELECT sum(sleepEachRow(0.1)) AS x FROM numbers(15) SETTINGS max_block_size = 1';
      const { rows } = await compare(x => query(x, sql, { commandTimeout: 200 }));
      assert.deepEqual(rows, [{ x: 0 }]);
    });

    test('sqlSelect', async () => {
      const text = JSON.stringify(sampleSelects, (key, x) => (key == 'schemaName' ? undefined : x));
      const selects = JSON.parse(text.replace(/Employees \\"x\\"/g, 'Employees \\"x\\" \\\\ y'));
      let succeeded = 0;
      for (const select of selects) {
        const { rows } = await compare(x => processes[x].request({ msgtype: 'sqlSelect', select }));
        if (rows) succeeded += 1;
      }
      assert.ok(succeeded >= 2, `${succeeded} selects succeeded`);
    });

    test('loadFieldValues', async () => {
      const requests = [
        { pureName: 'departments', field: 'name' },
        { pureName: 'departments', field: 'name', search: ' H  R ' },
        { pureName: 'departments', field: 'name', search: "'s \\" },
        { pureName: 'departments', field: 'missing' },
        { pureName: 'all_types', field: 'c_datetime', dataType: 'DateTime' },
      ];
      for (const request of requests) {
        await compare(x => processes[x].request({ msgtype: 'loadFieldValues', ...request }));
      }
    });

    test('runScript', async () => {
      const { results } = await compare(async x => {
        const script = (sql, options) => processes[x].request({ msgtype: 'runScript', sql, ...options });
        await run('DROP TABLE IF EXISTS s;\nCREATE TABLE s (id Int32, x String) ENGINE = Log');
        const results = [
          await script("INSERT INTO s VALUES (1, 'a;b');\nSELEC 1;\nINSERT INTO s VALUES (2, '')", {
            useTransaction: true,
          }),
          await script("INSERT INTO s VALUES (3, 'é\\';'); INSERT INTO s SELECT 4, 'x'; SELECT 1", {
            useTransaction: true,
          }),
          await script('INSERT INTO s VALUES (5)'),
          await script(''),
        ];
        const rows = await run('SELECT * FROM s ORDER BY id');
        await run('DROP TABLE s');
        return { results, rows };
      });
      assert.ok(results[0].errorMessage && !results[1].errorMessage && results[2].errorMessage);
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
          await run(`DROP TABLE IF EXISTS editable;
            CREATE TABLE editable (id Int32, name String, num Nullable(Decimal(20, 4)), big UInt64, flag Bool, d Date)
            ENGINE = MergeTree ORDER BY id SETTINGS enable_block_number_column = 1, enable_block_offset_column = 1;
            INSERT INTO editable (id, name, num) VALUES (1, 'first', 1.5), (2, 'second', NULL), (3, 'third', 3)`);
          await refresh(x);
          const response = await callback(x);
          // changes are applied asynchronously
          for (let i = 0; i < 100; i += 1) {
            const count = await run(`SELECT count() FROM system.mutations
              WHERE database = currentDatabase() AND NOT is_done AND latest_fail_reason = ''`);
            if (Number(count) == 0) break;
            await sleep(50);
          }
          await run(`KILL MUTATION WHERE database = currentDatabase() AND NOT is_done`);
          return { response, rows: await run('SELECT * FROM editable ORDER BY id') };
        });

      test('insert, update and delete', async () => {
        const { response, rows } = await compareChanges(x =>
          save(x, {
            inserts: [
              {
                ...editable,
                insertedRowIndex: 0,
                fields: {
                  id: 10,
                  name: `it's; "x" \\ $$ é😀`,
                  num: { $decimal: '1234567890.1234' },
                  big: { $bigint: '18446744073709551615' },
                  flag: true,
                  d: '2024-02-29',
                },
              },
              { ...editable, insertedRowIndex: 1, fields: { id: 100, name: 'line 1;\nline 2', num: null } },
            ],
            updates: [{ ...editable, condition: { id: 1 }, fields: { name: 'changed', flag: true, num: null } }],
            deletes: [{ ...editable, condition: { id: 2 } }],
          })
        );
        assert.deepEqual(response, {});
        assert.match(rows, /^1\tchanged\t\\N.*\n3\t.*\n10\t.*18446744073709551615.*\n100\t/);
      });

      test('errors', async () => {
        const { response } = await compareChanges(async x => [
          await save(x, {
            inserts: [{ ...editable, insertedRowIndex: 0, fields: { id: 4 } }],
            updates: [{ ...editable, condition: { id: 1 }, fields: { missing: 5 } }],
          }),
          await save(x, { updates: [{ ...editable, condition: { id: 3 }, fields: { name: 'after' } }] }),
        ]);
        assert.ok(response[0].errorMessage);
        assert.deepEqual(response[1], {});
      });

      test('query result', async () => {
        const update = { ...editable, condition: { id: 1 }, fields: { name: "it's" } };
        await compareChanges(async x => [
          await processes[x].request({ msgtype: 'saveQueryResultData', changeSet: { updates: [update] } }),
          await processes[x].request({
            msgtype: 'saveQueryResultData',
            changeSet: { updates: [update] },
            sql: 'SELECT * FROM editable',
          }),
        ]);
      });

      after(async () => {
        await run('DROP TABLE IF EXISTS editable');
        for (const x of implementations) await refresh(x);
      });
    });

    test('incremental refresh', async () => {
      const steps = [
        'CREATE TABLE added (id Int32, x String) ENGINE = MergeTree ORDER BY id',
        'ALTER TABLE added ADD COLUMN y Nullable(Int64) DEFAULT 5',
        'CREATE VIEW v_dep2 AS SELECT id FROM departments',
        'CREATE OR REPLACE VIEW v_dep2 AS SELECT name FROM departments',
        "INSERT INTO added VALUES (1, 'x', 1)",
        'RENAME TABLE added TO "added \' 2"',
        'DROP TABLE "added \' 2";\nDROP VIEW v_dep2',
        'SELECT 1 AS nothing',
      ];
      for (const step of steps) {
        await run(step);
        await compare(async x => ({ names: await refresh(x), structure: await getStructure(x) }));
        // changes are detected by time in seconds
        await sleep(1100);
      }
      // materialized views are lost by the first refresh, they are missing in the list of modifications
      assert.equal((await getStructure('rust')).views.length, 1);
    });

    test('messages not implemented in Rust', async () => {
      assert.equal(processes.rust.jsForks, 0, 'JS process should not be used until now');
      const objects = [{ pureName: 'departments', objectTypeField: 'tables' }];
      const { sql } = await compare(x =>
        processes[x].request({ msgtype: 'sqlPreview', objects, options: { createTables: true } })
      );
      assert.match(sql, /CREATE TABLE/);
      assert.equal(processes.rust.jsForks, 1);
    });

    test('user without permissions', async () => {
      const user = `sidecar_${process.pid}`;
      const password = `P4ss "é😀':@/`;
      await run(`CREATE USER ${user} IDENTIFIED WITH plaintext_password BY '${password.replace(/'/g, "\\'")}';
        GRANT SELECT ON ${quotedDatabase}.departments TO ${user}`);
      try {
        const res = await compare(async x => {
          const results = [];
          const url = new URL(serverUrl);
          url.username = user;
          url.password = encodeURIComponent(password);
          for (const override of [{ user, password }, { databaseUrl: url.href }]) {
            const subprocess = create(x, 'databaseConnectionProcess', override);
            await subprocess.connectDatabase(DATABASE_NAME);
            results.push(
              await subprocess.request({ msgtype: 'getStructure' }),
              await subprocess.request({
                msgtype: 'queryData',
                sql: 'SELECT count() AS x, currentUser() FROM departments',
              }),
              await subprocess.request({ msgtype: 'queryData', sql: 'SELECT * FROM all_types' })
            );
            await subprocess.close();
          }
          return results;
        });
        assert.equal(res[1].rows[0].x, 3);
        assert.match(res[2].errorMessage, /Not enough privileges/);
        assert.deepEqual(res.slice(3), res.slice(0, 3));
      } finally {
        await run(`DROP USER ${user}`);
      }
    });

    /** Results of the same requests with different connections */
    const compareConnections = (override, implementationsUsed = compare, sql = 'SELECT 1 AS x') =>
      implementationsUsed(async x => {
        const subprocess = create(x, 'databaseConnectionProcess', override);
        await subprocess.connectDatabase(DATABASE_NAME);
        const from = subprocess.messages.findIndex(m => m.version);
        const { version } = subprocess.messages[from];
        const { structure } = await subprocess.request({ msgtype: 'getStructure' });
        const { rows, errorMessage } = await subprocess.request({ msgtype: 'queryData', sql });
        const { jsForks } = subprocess;
        await subprocess.close();
        // contains ID of the query
        const message = errorMessage?.replace(/^(There is no handle) .*/s, '$1');
        return {
          version,
          rows,
          errorMessage: message,
          tables: structure.tables.length,
          jsForks: x == 'rust' ? jsForks : 0,
        };
      });

    test('refused connections', async () => {
      const wrong = await compareConnections({ password: 'wrong' });
      assert.match(wrong.errorMessage, /Authentication failed/);
      assert.equal(wrong.version.version, 'Unknown');
      const refused = await compareConnections({ databaseUrl: 'http://127.0.0.1:1' });
      assert.equal(refused.errorMessage, 'connect ECONNREFUSED 127.0.0.1:1');
    });

    test('parameters of URL', async () => {
      const sql = `SELECT currentDatabase() AS a, getSetting('max_threads') AS b, getSetting('max_block_size') AS c`;
      const parameters = 'ch_max_threads=3&clickhouse_setting_max_block_size=1234&request_timeout=5000';
      const res = await compareConnections({ databaseUrl: `${serverUrl}/system?${parameters}` }, undefined, sql);
      assert.deepEqual(res.rows, [{ a: 'system', b: 3, c: 1234 }]);
      const session = await compareConnections({ databaseUrl: `${serverUrl}?session_id=sidecar${process.pid}` });
      assert.deepEqual(session.rows, [{ x: 1 }]);
      const missing = await compareConnections({ databaseUrl: `${serverUrl}?pathname=/not/existing` });
      assert.equal(missing.errorMessage, 'There is no handle');
      const setting = await compareConnections({ databaseUrl: `${serverUrl}?ch_unknown_setting=1` });
      assert.match(setting.errorMessage, /unknown_setting/);
    });

    test('unsupported connections use JS process', async () => {
      for (const parameter of ['compression_response=1', 'http_header_x=1', 'application=x']) {
        const subprocess = create('rust', 'databaseConnectionProcess', { databaseUrl: `${serverUrl}?${parameter}` });
        await subprocess.connectDatabase(DATABASE_NAME);
        assert.equal(subprocess.jsForks, 1, parameter);
        await subprocess.close();
      }
      const { isSupportedConnection } = apiRequire('utility/rustSidecar');
      const isSupported = props =>
        isSupportedConnection('databaseConnectionProcess', { ...clickhouse.connection, ...props });
      assert.ok(isSupported({}));
      for (const props of [
        { databaseUrl: 'localhost:8123' },
        { databaseUrl: 'ftp://localhost' },
        { databaseUrl: '' },
        { databaseUrl: 'http://a%ff@localhost' },
        { databaseUrl: 'http://localhost?unknown=1' },
        { databaseUrl: 'http://localhost?access_token=1' },
        { isReadOnly: 1 },
        { useSshTunnel: true },
      ]) {
        assert.ok(!isSupported(props), JSON.stringify(props));
      }
    });

    describe('behind a proxy', () => {
      let mode;
      let requests = 0;
      /** Passes requests to the server and changes responses */
      const handleRequest = (request, response) => {
        requests += 1;
        const { mode: currentMode } = { mode };
        if (currentMode == 'bad gateway') {
          response.writeHead(502, { 'Content-Type': 'text/html' });
          response.end('<html>Bad gateway</html>');
          return;
        }
        const target = http.request(
          `${serverUrl}${request.url}`,
          { method: request.method, headers: request.headers },
          async source => {
            const chunks = [];
            for await (const chunk of source) chunks.push(chunk);
            const body = Buffer.concat(chunks);
            const headers = { ...source.headers };
            delete headers['transfer-encoding'];
            delete headers['keep-alive'];
            const isLong = body.length > 1000;
            if (currentMode == 'length') headers['content-length'] = body.length;
            if (currentMode == 'close') {
              response.useChunkedEncodingByDefault = false;
              headers.connection = 'close';
            }
            response.writeHead(source.statusCode, headers);
            if (!isLong || ['length', 'close'].includes(currentMode)) {
              response.end(body);
              return;
            }
            const half = body.length / 2;
            response.write(body.subarray(0, half));
            if (currentMode == 'cut') setTimeout(() => response.destroy(), 100);
            if (currentMode == 'chunks') {
              await sleep(50);
              for (let i = half; i < body.length; i += 7) response.write(body.subarray(i, i + 7));
              response.end();
            }
          }
        );
        request.pipe(target);
      };
      const listen = async server => {
        await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
        return server.address().port;
      };
      const server = http.createServer(handleRequest);
      let databaseUrl;
      before(async () => {
        databaseUrl = `http://127.0.0.1:${await listen(server)}`;
      });
      after(() => {
        server.close();
        server.closeAllConnections();
      });
      const sql = 'SELECT number AS x FROM numbers(1000)';

      for (const name of ['length', 'close', 'chunks']) {
        test(`response: ${name}`, async () => {
          mode = name;
          requests = 0;
          const res = await compareConnections({ databaseUrl }, undefined, sql);
          assert.equal(res.rows.length, 1000);
          assert.ok(res.tables > 3);
          assert.ok(requests > 6);
        });
      }

      test('bad gateway', async () => {
        mode = 'bad gateway';
        const res = await compareConnections({ databaseUrl });
        assert.equal(res.errorMessage, '<html>Bad gateway</html>');
      });

      test('interrupted responses', async () => {
        for (const name of ['cut', 'stall']) {
          mode = name;
          const url = `${databaseUrl}?request_timeout=1000`;
          const res = await compareConnections({ databaseUrl: url }, callback => callback('rust'), sql);
          assert.match(res.errorMessage, name == 'cut' ? /^aborted$/ : /^Timeout error.$/);
          assert.equal(res.jsForks, 0);
        }
      });

      test('HTTPS', async () => {
        const file = name => path.join(certificates, name);
        const openssl = (...args) => execFileSync('openssl', args, { stdio: 'pipe' });
        const key = ['-newkey', 'rsa:2048', '-nodes', '-days', '2'];
        openssl('req', '-x509', ...key, '-keyout', file('ca.key'), '-out', file('ca.pem'), '-subj', '/CN=Test CA');
        openssl('req', ...key.slice(0, 3), '-keyout', file('key.pem'), '-out', file('csr.pem'), '-subj', '/CN=test');
        fs.writeFileSync(file('ext'), 'subjectAltName=DNS:localhost');
        const signing = ['-CA', file('ca.pem'), '-CAkey', file('ca.key'), '-CAcreateserial', '-extfile', file('ext')];
        openssl('x509', '-req', '-in', file('csr.pem'), ...signing, '-days', '2', '-out', file('cert.pem'));

        mode = 'length';
        const options = { key: fs.readFileSync(file('key.pem')), cert: fs.readFileSync(file('cert.pem')) };
        const secureServer = https.createServer(options, handleRequest);
        const port = await listen(secureServer);
        try {
          const res = await compareConnections({ databaseUrl: `https://localhost:${port}` }, undefined, sql);
          assert.equal(res.rows.length, 1000);
          assert.equal(res.jsForks, 0);

          // the certificate is not valid for the address
          const onlyRust = callback => callback('rust');
          const wrongName = await compareConnections({ databaseUrl: `https://127.0.0.1:${port}` }, onlyRust);
          assert.match(wrongName.errorMessage, /certificate/i);
          fs.writeFileSync(file('ca.pem'), '');
          const unknownIssuer = await compareConnections({ databaseUrl: `https://localhost:${port}` }, onlyRust);
          assert.match(unknownIssuer.errorMessage, /certificate/i);
        } finally {
          secureServer.close();
          secureServer.closeAllConnections();
        }
      });
    });

    test('exception in the middle of a result', async () => {
      const settings = 'SETTINGS max_block_size = 1';
      for (const columns of ['throwIf(number = 2) AS x', 'number, throwIf(number = 2) AS x']) {
        const { errorMessage, rows } = await query('rust', `SELECT ${columns} FROM numbers(5) ${settings}`);
        assert.match(errorMessage, /^Value passed to 'throwIf' function is non-zero/);
        assert.equal(rows, undefined);
      }
      const { rows } = await query('rust', 'SELECT 1 AS x');
      assert.deepEqual(rows, [{ x: 1 }]);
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

    const normalizeReader = messages =>
      messages.filter(x => x.msgtype != 'stats').map(({ jslid, durationMs, ...message }) => message);

    const scripts = {
      select: 'SELECT * FROM departments ORDER BY id',
      'more queries': 'SELECT 1 AS a;\nselect 2 AS b, 3 AS b;\n WITH 5 AS x SELECT x',
      'all types': 'SELECT * FROM all_types ORDER BY id',
      commands: `CREATE TABLE tmp1 (id Int32) ENGINE = Log;INSERT INTO tmp1 VALUES (1), (2);\nSELECT * FROM tmp1;DROP TABLE tmp1`,
      'not selects': 'SHOW TABLES; DESCRIBE TABLE departments; /* comment */ SELECT 1; EXPLAIN SELECT 1',
      'syntax error': 'SELECT 1 AS a;\n\nSELECT 2 AS a\n FROM WHERE;\nSELECT 3',
      'error in a command': 'SELECT 1;\n  DROP TABLE missing;\nSELECT 2',
      'missing column': 'SELECT\n missing FROM departments',
      empty: '',
      'only comment': '-- x',
      'empty result': 'SELECT * FROM departments WHERE id = 77',
      'changed database': "USE system; SELECT currentDatabase() != 'system' AS x",
    };
    for (const [name, sql] of Object.entries(scripts)) {
      test(`executeQuery: ${name}`, () =>
        compare(async x => normalizeSessionMessages(await processes[x].execute({ msgtype: 'executeQuery', sql }))));
    }

    test('executeQuery: big result', async () => {
      const sql = `SELECT number AS id, toString(number) AS s, number / 7 AS f, number % 3 = 0 ? NULL : 'é' AS n FROM numbers(200000)`;
      const messages = await compare(async x => {
        const res = normalizeSessionMessages(await processes[x].execute({ msgtype: 'executeQuery', sql }));
        for (const message of res) {
          if (message.content) message.content = [message.content.length, message.content[0], message.content.at(-1)];
        }
        return res;
      });
      assert.equal(messages.find(x => x.content).content[0], 200001);
    });

    test('exception in the middle of a result', async () => {
      const sql = 'SELECT number, throwIf(number = 100000) AS x FROM numbers(200000) SETTINGS max_block_size = 1000';
      const messages = normalizeSessionMessages(
        await processes.rust.execute({ msgtype: 'executeQuery', sql: `${sql};\nSELECT 1` })
      );
      const [{ info }] = messages;
      assert.match(info.message, /^Error: Value passed to 'throwIf' function is non-zero/);
      assert.equal(info.severity, 'error');
      const recordsets = messages.filter(x => x.content);
      assert.equal(recordsets.length, 1);
      // the server doesn't send the last blocks before the exception
      const { number, ...rest } = recordsets[0].content.at(-1);
      assert.deepEqual(rest, { x: 0 });
      assert.equal(recordsets[0].content.length, number + 2);

      // it was already reported by the JS driver only when the server marks it
      const jsMessages = normalizeSessionMessages(await processes.js.execute({ msgtype: 'executeQuery', sql }));
      assert.equal(jsMessages.filter(x => x.info?.severity == 'error').length, hasExceptionTag ? 1 : 0);
      if (hasExceptionTag) assert.equal(jsMessages[0].info.message, info.message);
    });

    test('executeReader', async () => {
      for (const sql of [
        'SELECT * FROM all_types ORDER BY id',
        'SELECT 1 AS a, 2 AS "5"',
        'SELECT * FROM departments WHERE id > 77',
      ]) {
        await compare(async x => {
          const jslid = `clickhouse-reader-${x}`;
          const messages = await processes[x].execute({ msgtype: 'executeReader', jslid, sql });
          return { messages: normalizeReader(messages), rows: readJsl(jslid) };
        });
      }
      const messages = await processes.rust.execute({
        msgtype: 'executeReader',
        jslid: 'failed',
        sql: 'SELECT missing',
      });
      assert.match(messages[0].info.message, /Unknown expression identifier/);
    });

    test('transactions and isolation level', () =>
      compare(async x => {
        const results = [];
        for (const command of ['beginTransaction', 'commitTransaction', 'rollbackTransaction']) {
          const from = processes[x].messages.length;
          processes[x].send({ msgtype: 'executeControlCommand', command });
          const message = await processes[x].waitFor(m => ['info', 'done'].includes(m.msgtype), from);
          results.push(message.info?.message ?? message);
        }
        results.push(await processes[x].execute({ msgtype: 'setIsolationLevel', level: 'SERIALIZABLE' }));
        return results;
      }));

    test('rows are shown before the query ends', async () => {
      const session = processes.rust;
      const from = session.messages.length;
      const sql = `SELECT number, sleepEachRow(0.2) FROM numbers(10) SETTINGS max_block_size = 1, output_format_parallel_formatting = 0`;
      session.send({ msgtype: 'executeQuery', sql });
      const { jslid } = await session.waitFor(x => x.msgtype == 'recordset', from, 1500);
      assert.ok(readJsl(jslid).length >= 1);
      await session.waitFor(x => x.msgtype == 'done', from);
      assert.equal(readJsl(jslid).length, 11);
    });

    test('rows limit', async () => {
      const infos = await compare(async x => {
        const session = create(x, 'sessionProcess');
        session.connectSession(DATABASE_NAME);
        session.send({ msgtype: 'executeQuery', sql: 'SELECT * FROM numbers(1000000)', limitRows: 10 });
        await session.exited;
        return normalizeSessionMessages(session.messages).filter(m => m.info);
      });
      assert.match(infos[0].info.message, /Rows limit overflow, loaded 10 rows/);
    });

    test('refused connections', async () => {
      for (const override of [{ password: 'wrong' }, { databaseUrl: 'http://127.0.0.1:1' }]) {
        const messages = await compare(async x => {
          const session = create(x, 'sessionProcess', override);
          session.connectSession(DATABASE_NAME);
          const res = await session.execute({ msgtype: 'executeQuery', sql: 'SELECT 1' });
          await session.close();
          return normalizeSessionMessages(res);
        });
        assert.match(messages[0].info.message, /Authentication failed|ECONNREFUSED/);
      }
    });

    test('JS process is not used', () => assert.equal(processes.rust.jsForks, 0));
  });
}
