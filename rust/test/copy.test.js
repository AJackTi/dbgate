// Import and export: files and tables created by the sidecar must be the same as from the JS implementation.
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { fork } = require('child_process');
const { psql, connection: postgresConnection, mysqlServers, sqlite, clickhouse, childEnv } = require('./harness');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-copy-'));
const file = name => path.join(directory, name);

class Runner {
  constructor(implementation, name = implementation) {
    this.implementation = implementation;
    const env = {
      ...childEnv,
      WORKSPACE_DIR: file(`workspace-${name}`),
      ALLOW_CONNECTION_FROM_ENV_VARIABLES: '1',
    };
    fs.mkdirSync(env.WORKSPACE_DIR);
    if (implementation == 'js') delete env.DBGATE_RUST_SIDECAR;
    this.child = fork(
      path.join(__dirname, 'copyRunner.js'),
      ['--is-forked-api', '--plugins-dir', path.resolve(__dirname, '../../plugins')],
      {
        env,
        stdio: ['ignore', 'ignore', process.env.TEST_VERBOSE ? 'inherit' : 'ignore', 'ipc'],
      }
    );
    this.waiting = {};
    this.lastId = 0;
    this.child.on('message', ({ id, result }) => this.waiting[id]?.resolve(result));
    this.child.on('exit', code => {
      for (const { reject } of Object.values(this.waiting)) reject(new Error(`Runner exited with code ${code}`));
    });
    this.ready = this.wait('ready');
  }

  wait(id) {
    return new Promise((resolve, reject) => {
      this.waiting[id] = { resolve, reject };
    });
  }

  async run(job) {
    await this.ready;
    const id = ++this.lastId;
    this.child.send({ id, job });
    const timer = setTimeout(
      () =>
        this.waiting[id].reject(new Error(`Timeout (${this.implementation}): ${JSON.stringify(job).slice(0, 500)}`)),
      15000
    );
    return this.wait(id).finally(() => clearTimeout(timer));
  }
}

const runners = {};
before(() => {
  runners.js = new Runner('js');
  runners.rust = new Runner('rust');
});
after(() => {
  runners.js.child.kill();
  runners.rust.child.kill();
  fs.rmSync(directory, { recursive: true });
});

/** Counts can be reported more times during copying, only the last ones are important. They are not sent after an error. */
function summarizeMessages(messages) {
  const res = { statuses: [], counts: {}, errors: [] };
  for (const { msgtype, status, errorMessage, copyStreamError, ...counts } of messages) {
    if (status) res.statuses.push([status, errorMessage]);
    if (copyStreamError) res.errors.push(copyStreamError.message);
    const { progressName, readRowCount, writtenRowCount } = counts;
    if (readRowCount != null) res.counts[`${progressName} read`] = readRowCount;
    if (writtenRowCount != null) res.counts[`${progressName} written`] = writtenRowCount;
  }
  if (res.errors.length > 0) res.counts = {};
  return res;
}

let lastFile = 0;
/** `sidecars` is the number of expected sidecar processes. */
async function compareFiles(job, extension, { sidecars = 1 } = {}) {
  lastFile += 1;
  const run = async name => {
    // sqlDataWriter uses the name of the file
    fs.mkdirSync(file(`${name}-${lastFile}`));
    const fileName = file(`${name}-${lastFile}/output.${extension}`);
    const [functionName, props] = job.writer;
    const result = await runners[name].run({ ...job, writer: [functionName, { fileName, ...props }] });
    return { result, content: fs.existsSync(fileName) ? fs.readFileSync(fileName) : null };
  };
  const [js, rust] = await Promise.all([run('js'), run('rust')]);
  if (js.result.error?.isCrash) {
    assert.equal(rust.result.error?.message, js.result.error.message);
    assert.deepEqual(summarizeMessages(rust.result.messages).errors, [js.result.error.message]);
  } else {
    assert.deepEqual(rust.result.error, js.result.error);
    assert.deepEqual(summarizeMessages(rust.result.messages), summarizeMessages(js.result.messages));
  }
  assert.equal(rust.result.sidecars, sidecars);
  // content is not flushed in the same moment when copying fails
  if (js.result.error) return { error: js.result.error };
  if (!rust.content.equals(js.content)) assert.equal(rust.content.toString(), js.content.toString());
  return { content: js.content.toString() };
}

function writeFile(name, content) {
  fs.writeFileSync(file(name), content);
  return file(name);
}

const FILE_WRITERS = [
  ['jsonLinesWriter', {}, 'jsonl'],
  ['jsonLinesWriter', { header: false }, 'jsonl'],
  ['jsonWriter', {}, 'json'],
  ['jsonWriter', { jsonStyle: 'object', rootField: 'data' }, 'json'],
  ['jsonWriter', { jsonStyle: 'object', keyField: 'id' }, 'json'],
  ['jsonWriter', { rootField: 'data' }, 'json'],
  ['sqlDataWriter', {}, 'sql'],
  ['sqlDataWriter', { dataName: 'my "table"' }, 'sql'],
  ['csv.writer', {}, 'csv'],
  ['csv.writer', { delimiter: ';', quoted: true, writeBom: true, booleanFormat: '1_0' }, 'csv'],
  ['csv.writer', { delimiter: '\t', header: false, recordDelimiter: '\r\n', booleanFormat: 'true_false_upper' }, 'csv'],
  ['csv.writer', { delimiter: '|', recordDelimiter: '\r', writeSepHeader: true }, 'csv'],
];
const options = { progressName: 'job' };
const columns = [
  { src: 'name', dst: 'renamed' },
  { src: 'missing', dst: 'empty' },
  { src: 'id', dst: '2' },
  { src: 'id', dst: '1' },
  { src: 'missing', dst: 'renamed2' },
  { src: 'name', dst: 'empty' },
];

const ROWS = [
  { id: 1, name: 'simple', price: 1.5, flag: true },
  { id: 2, name: 'quote " and \' and \\ and , ; | \t', price: null, flag: false },
  { id: 3, name: 'line\nbreak\r\nand \u0001 \u007f \u2028 é 😀', price: { $decimal: '10.50' } },
  { id: { $bigint: '9223372036854775807' }, name: '', price: 1e21, flag: 0 },
  { id: -0.0000001, name: { nested: [1, { a: null }], text: 'x"y' }, price: [1, 'a', null, [2]] },
  { id: 5, extra: { $binary: { base64: 'AAH/' } }, name: { $binary: { base64: '' } } },
  { id: 6, name: { type: 'Buffer', data: [1, 2, 255] }, price: { $decimal: true }, _key: 'key' },
  { 20: 'x', 3: 'y', name: '2024-01-02T03:04:05Z', _key: null },
];
const jsonLines = rows => rows.map(x => JSON.stringify(x) + '\n').join('');
const header = (properties = {}) => ({ __isStreamHeader: true, ...properties });

describe('JSON lines', () => {
  const sources = {
    plain: () => jsonLines(ROWS),
    'many rows': () => jsonLines(Array.from({ length: 250 }, (_, id) => ({ id, [`c${id % 130}`]: id }))),
    'with header': () =>
      jsonLines([
        header({
          pureName: 'my table',
          columns: [{ columnName: 'id' }, { columnName: 'name' }, { columnName: 'none' }],
        }),
        ...ROWS,
      ]),
    'with engine': () => jsonLines([header({ engine: 'mysql@dbgate-plugin-mysql', pureName: 'x`y' }), ...ROWS]),
    'dynamic header': () => jsonLines([header({ __isDynamicStructure: true }), ...ROWS]),
    'kept dynamic header': () =>
      jsonLines([header({ __isDynamicStructure: true, __keepDynamicStreamHeader: true }), ...ROWS]),
    'only header': () => jsonLines([header({ pureName: 'x', columns: [{ columnName: 'id' }] })]),
    'more headers': () => jsonLines([ROWS[0], header({ columns: [{ columnName: 'id' }] }), ROWS[1]]),
    empty: () => '',
    'empty rows': () => '{}\n{}\n',
    'not normalized': () =>
      '\r\n{ "id" : 1.0, "name":"\\u0041\\/\\ud800", "price": 12345678901234567890 }\r{"id":1e2,"id":3,"b":-0}\n\n' +
      '{"name":"é\\u00e9\\ud83d\\ude00","x":{"b":1,"1":2,"b":3},"y":1E400}',
    'invalid UTF-8': () =>
      Buffer.concat([Buffer.from('{"name":"'), Buffer.from([0xff, 0xe2, 0x82]), Buffer.from('"}')]),
  };
  for (const [name, getContent] of Object.entries(sources)) {
    test(name, async () => {
      const fileName = writeFile(`source-${name}.jsonl`, getContent());
      const reader = ['jsonLinesReader', { fileName }];
      for (const [functionName, props, extension] of FILE_WRITERS) {
        const writer = [functionName, props];
        await compareFiles({ reader, writer, options }, extension);
        const mappedOptions = { ...options, columns };
        const sidecars = props.jsonStyle == 'object' ? 0 : 1;
        await compareFiles({ reader, writer, options: mappedOptions }, extension, { sidecars });
      }
      const limited = ['jsonLinesReader', { fileName, limitRows: 3 }];
      await compareFiles({ reader: limited, writer: ['jsonLinesWriter', {}] }, 'jsonl');
    });
  }

  test('errors', async () => {
    const lines = [
      '{"a":1',
      '{"a":01}',
      '{a:1}',
      '\ufeff{"a":1}',
      '{"a":1} x',
      '{"a":"\t"}',
      '   ',
      '{"a":tru}',
      '["\\x"]',
    ];
    for (const [index, line] of lines.entries()) {
      const fileName = writeFile(`invalid-${index}.jsonl`, `{"a":1}\n${line}\n`);
      const job = { reader: ['jsonLinesReader', { fileName }], writer: ['jsonLinesWriter', {}], options };
      const { error } = await compareFiles(job, 'jsonl');
      assert.ok(error, line);
    }
    const reader = ['jsonLinesReader', { fileName: file('not-existing.jsonl') }];
    await compareFiles({ reader, writer: ['jsonLinesWriter', {}], options }, 'jsonl', { sidecars: 0 });
    const existing = ['jsonLinesReader', { fileName: writeFile('one.jsonl', '{}\n') }];
    const writer = ['jsonLinesWriter', { fileName: file('no-directory/x.jsonl') }];
    await compareFiles({ reader: existing, writer, options }, 'jsonl', { sidecars: 0 });
  });

  test('JS implementation is used for the rest', async () => {
    const run = (props, writer, sidecars, content = jsonLines(ROWS), extra = {}) => {
      const fileName = writeFile(`rest.jsonl`, content);
      return compareFiles({ reader: ['jsonLinesReader', { fileName, ...props }], writer, ...extra }, 'txt', {
        sidecars,
      });
    };
    await run({ encoding: 'latin1' }, ['jsonLinesWriter', {}], 0);
    await run({}, ['csv.writer', { encoding: 'utf16le' }], 0);
    await run({}, ['csv.writer', { delimiter: '::' }], 0);
    await run({}, ['csv.writer', { delimiter: '' }], 0);
    await run({}, ['jsonWriter', { jsonStyle: 'object', keyField: 'a.b' }], 0);
    await run({}, ['jsonLinesWriter', {}], 0, undefined, { options: { columns: [{ src: 'name.nested', dst: 'x' }] } });
    // found when the header is read
    const mssql = jsonLines([header({ engine: 'mssql@dbgate-plugin-mssql', pureName: 'x' }), ROWS[0], ROWS[1]]);
    await run({}, ['sqlDataWriter', {}], 1, mssql);
  });

  test('stream used directly', async () => {
    const reader = ['jsonLinesReader', { fileName: writeFile('direct.jsonl', jsonLines(ROWS)) }];
    const { rows, error, sidecars } = await runners.rust.run({ reader });
    assert.equal(error, null);
    assert.equal(sidecars, 0);
    assert.deepEqual(rows.slice(1), JSON.parse(JSON.stringify(ROWS)));
  });
});

describe('CSV', () => {
  const run = async (content, props = {}, extra = {}) => {
    const fileName = writeFile(`source.csv`, content);
    const reader = ['csv.reader', { fileName, ...props }];
    return compareFiles({ reader, writer: ['jsonLinesWriter', {}], options, ...extra }, 'jsonl');
  };

  test('formats', async () => {
    const sources = [
      'a,b\n1,2\n3,4\n',
      'a;b,c\r\n1;"x;""y"" \r\n z"\r\n',
      '\ufeffa|b|c\r  1|\u00a0\u3000x |""\r"","",""',
      '"a b","2","1","a b"\n1,2,3,4\n',
      'a\n\n1\n\n',
      'a',
      '',
      '\n',
      '\ufeff',
      'é,😀\n\u2003ž, "q"\n',
      'a,b\n1,"x"\u0000,2\n',
    ];
    for (const source of sources) {
      await run(source);
      await run(source, { header: false });
      await run(
        source,
        { delimiter: ',' },
        {
          options: {
            columns: [
              { src: 'b', dst: 'x' },
              { src: 'a', dst: 'y' },
            ],
          },
        }
      );
      await run(source, {}, { writer: ['csv.writer', { delimiter: ',' }] });
      await run(source, {}, { writer: ['sqlDataWriter', {}] });
    }
    await run(Buffer.from([0x61, 0x0a, 0xff, 0xe2, 0x82, 0x0a]));
  });

  test('errors', async () => {
    for (const source of [
      'a,b\n1\n',
      'a,b\n1,2,3',
      'a\nx"y"\n',
      'a\n\n\n"x"y\n',
      'a\n"x',
      'a,b\r\n"1\r\n\r\n",2\r\n3\r\n',
    ]) {
      const { error } = await run(source);
      assert.ok(error, source);
    }
  });

  test('values longer than buffers', async () => {
    const long = 'x\r\n"\u3000,'.repeat(60000);
    const quoted = `"${long.replaceAll('"', '""')}"`;
    const lines = Array.from({ length: 20000 }, (_, x) => `${x},  é${'y'.repeat(x % 50)},"a""${x}\r\n"\r\n`);
    await run(`a,b,c\r\n${quoted},1,${quoted}\r\n${lines.join('')}`);
  });

  test('random files', async () => {
    const characters = [
      'a',
      'b',
      ',',
      ',',
      '"',
      '"',
      '"',
      '\n',
      '\n',
      '\r\n',
      '\r',
      ' ',
      '\t',
      '\u00a0',
      'é',
      ';',
      '\0',
    ];
    // the same files in each run
    let seed = 1;
    const random = limit => {
      seed = (seed * 48271) % 2147483647;
      return seed % limit;
    };
    let errors = 0;
    for (let i = 0; i < 1500; i += 1) {
      const source = Array.from({ length: 1 + random(12) }, () => characters[random(characters.length)]).join('');
      const props = { delimiter: ',', header: random(2) == 0 };
      const res = await run(source, props).catch(err => {
        throw new Error(`${JSON.stringify(source)}: ${err.message}`);
      });
      if (res.error) errors += 1;
    }
    assert.ok(errors > 100 && errors < 1400, `${errors} errors`);
  });
});

const database = `sidecar_copy_test_${process.pid}`;

const postgres = {
  name: 'postgres',
  connection: postgresConnection,
  schemaName: 'public',
  async create() {
    psql('postgres', ['-c', `CREATE DATABASE ${database}`]);
    psql(database, ['-f', path.join(__dirname, 'schema.sql')]);
    psql(database, [
      '-c',
      `CREATE TABLE numbers AS SELECT x AS id, 'name ' || x AS name, x / 7.0::float8 AS ratio, x * 1.10 AS price,
        x % 2 = 0 AS flag, now()::timestamp(0) AS created FROM generate_series(1, 5000) x;
      CREATE TABLE strict_numbers (id int, name text CHECK (name <> 'name 3333'));
      CREATE TABLE floats AS SELECT x::float8 AS x FROM unnest('{1,1e30,1e-10,-0}'::float8[]) x;
      CREATE TABLE specials AS SELECT unnest('{NaN,Infinity,-Infinity}'::float8[]) AS x, '{NaN,1}'::float8[] AS list;`,
    ]);
  },
  run: async sql => {
    psql(database, ['-c', sql]);
  },
  rows: async table => psql(database, ['-c', `SELECT to_json(t)::text FROM ${table} t`]),
  typeOf: async table =>
    psql(database, [
      '-c',
      `SELECT column_name, data_type FROM information_schema.columns WHERE table_name = '${table}' ORDER BY 1`,
    ]),
  drop: async () => psql('postgres', ['-c', `DROP DATABASE ${database} WITH (FORCE)`]),
  extraTables: ['floats', 'specials'],
};

const NUMBERS_SQL = `WITH RECURSIVE n AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM n WHERE x < 5000)`;

function mysqlDatabase({ name, connection, connectClient }) {
  let client;
  const rows = async sql => JSON.stringify((await client.query(sql))[0]).replaceAll('},{', '},\n{');
  return {
    name,
    connection,
    async create() {
      client = await connectClient();
      await client.query(`CREATE DATABASE ${database} CHARACTER SET utf8mb4; USE ${database}`);
      await client.query(fs.readFileSync(path.join(__dirname, 'schema-mysql.sql'), 'utf-8'));
      await client
        .query(`SET cte_max_recursion_depth = 10000`)
        .catch(() => client.query('SET max_recursive_iterations = 10000'));
      await client.query(`CREATE TABLE numbers (id int, name varchar(50), ratio double, price decimal(10,2), flag bit(1), created datetime);
        INSERT INTO numbers ${NUMBERS_SQL} SELECT x, concat('name ', x), x / 7, x * 1.1, x % 2 = 0, '2024-01-02 03:04:05' FROM n;
        CREATE TABLE strict_numbers (id int, name varchar(50) CHECK (name <> 'name 3333'));
        CREATE TABLE myisam_numbers (id int, name varchar(50), CHECK (name <> 'name 3333')) ENGINE = MyISAM;`);
    },
    run: sql => client.query(sql),
    rows: table => rows(`SELECT * FROM ${table}`),
    typeOf: table => rows(`SHOW COLUMNS FROM ${table}`),
    async drop() {
      await client.query(`DROP DATABASE ${database}`);
      await client.end();
    },
    extraTables: [],
    strictTables: ['strict_numbers', 'myisam_numbers'],
  };
}

const sqliteFile = file('test.db');
// table cannot be copied inside of one database in the JS implementation
const sqliteTargetFile = file('target.db');
let sqliteClient;
let sqliteTarget;
const sqliteDatabase = {
  name: 'sqlite',
  connection: { ...sqlite.connection, databaseFile: sqliteFile },
  targetConnection: { ...sqlite.connection, databaseFile: sqliteTargetFile },
  async create() {
    sqliteTarget = sqlite.openClient(sqliteTargetFile);
    sqliteTarget.exec(`CREATE TABLE strict_numbers (id int, name text CHECK (name <> 'name 3333'));
      CREATE TABLE numbers (id int, name text, ratio real);`);
    sqliteClient = sqlite.openClient(sqliteFile);
    sqliteClient.exec(fs.readFileSync(path.join(__dirname, 'schema-sqlite.sql'), 'utf-8'));
    sqliteClient.exec(`CREATE TABLE numbers AS ${NUMBERS_SQL} SELECT x AS id, 'name ' || x AS name, x / 7.0 AS ratio, x % 2 AS flag FROM n;
      CREATE TABLE floats AS SELECT 9e999 AS x UNION ALL SELECT -9e999 UNION ALL SELECT 1e30 UNION ALL SELECT 1.0;`);
  },
  run: async sql => sqliteTarget.exec(sql),
  rows: async table =>
    JSON.stringify(sqliteTarget.prepare(`SELECT * FROM ${table}`).safeIntegers().all(), (key, value) =>
      typeof value == 'bigint' ? `${value}n` : value
    ).replaceAll('},{', '},\n{'),
  typeOf: async table => JSON.stringify(sqliteTarget.pragma(`table_info(${table})`)),
  drop: async () => [sqliteClient, sqliteTarget].forEach(x => x.close()),
  extraTables: ['floats'],
};

for (const db of [postgres, ...mysqlServers.map(mysqlDatabase), sqliteDatabase]) {
  describe(db.name, () => {
    const connection = { ...db.connection, database, defaultDatabase: database };
    const targetConnection = { ...connection, ...db.targetConnection };
    const { schemaName } = db;
    const tableReader = pureName => ['tableReader', { connection, schemaName, pureName }];
    let lastTable = 0;

    before(() => db.create());
    after(() => db.drop());

    /** Runs the same job into two tables. */
    async function compareTables(job, writerProps, { create, sidecars = 1 } = {}) {
      lastTable += 1;
      const results = {};
      for (const name of ['js', 'rust']) {
        const pureName = `target_${name}_${lastTable}`;
        if (create) await db.run(create(pureName));
        const writer = ['tableWriter', { connection: targetConnection, schemaName, pureName, ...writerProps }];
        const { error, messages, sidecars: used } = await runners[name].run({ ...job, writer });
        if (name == 'rust') assert.equal(used, sidecars);
        const content = await db.rows(pureName).catch(err => err.message.replaceAll(pureName, 'target'));
        const types = await db.typeOf(pureName).catch(err => err.message.replaceAll(pureName, 'target'));
        // errors of psql contain the command
        const clean = text => text?.replaceAll(pureName, 'target');
        results[name] = {
          error: clean(error?.message),
          messages: JSON.parse(clean(JSON.stringify(summarizeMessages(messages)))),
          content: clean(content),
          types: clean(types),
        };
      }
      assert.deepEqual(results.rust, results.js);
      return results.js;
    }

    test('export of tables', async () => {
      for (const table of ['departments', 'all_types', 'numbers', ...db.extraTables]) {
        for (const [functionName, props, extension] of FILE_WRITERS) {
          const { error, content } = await compareFiles(
            { reader: tableReader(table), writer: [functionName, props], options },
            extension
          );
          assert.equal(error, undefined);
          assert.ok(content.length > 10);
        }
      }
    });

    test('export of queries', async () => {
      const queries = [
        'SELECT 1 AS id, 2 AS id, 3 AS "5"'.replaceAll('"', db.name == 'postgres' ? '"' : '`'),
        'SELECT * FROM numbers WHERE id < 0',
        `SELECT * FROM all_types`,
      ];
      for (const query of queries) {
        for (const [functionName, props, extension] of FILE_WRITERS) {
          const reader = ['queryReader', { connection, query }];
          await compareFiles({ reader, writer: [functionName, props], options }, extension);
        }
      }
    });

    test('import into a new table', async () => {
      const create = { createIfNotExists: true, progressName: 'job' };
      const csvFile = writeFile(
        `${db.name}.csv`,
        'id,name,note\n1,x,"a ""quoted"" \\ \'text\'"\n2,,\n3, é😀,"line\nbreak"\n'
      );
      await compareTables({ reader: ['csv.reader', { fileName: csvFile }], options }, create);
      await compareTables({ reader: tableReader('numbers'), options }, create);
      await compareTables(
        { reader: ['queryReader', { connection, query: 'SELECT id, name FROM numbers' }], options },
        create
      );
      await compareTables({ reader: tableReader('all_types'), options }, create);
      const rows = ROWS.map((row, index) => ({ index, ...row }));
      const jsonFile = writeFile(`${db.name}.jsonl`, jsonLines(rows));
      await compareTables({ reader: ['jsonLinesReader', { fileName: jsonFile }], options }, create);
      const mapped = {
        ...options,
        columns: [
          { src: 'name', dst: 'x' },
          { src: 'missing', dst: 'y' },
          { src: 'id', dst: 'z' },
        ],
      };
      await compareTables({ reader: ['csv.reader', { fileName: csvFile }], options: mapped }, create);
      const empty = writeFile('empty.csv', '');
      const res = await compareTables({ reader: ['csv.reader', { fileName: empty }], options }, create);
      assert.equal(res.error, undefined);
    });

    test('import into an existing table', async () => {
      const rows = Array.from({ length: 250 }, (_, id) => ({ name: `new ${id}`, unknown: 1, id }));
      const reader = ['jsonLinesReader', { fileName: writeFile(`${db.name}-existing.jsonl`, jsonLines(rows)) }];
      const create = name => `CREATE TABLE ${name} AS SELECT id, name, ratio FROM numbers WHERE id < 10`;
      await compareTables({ reader, options }, {}, { create });
      await compareTables({ reader, options }, { dropIfExists: true, createIfNotExists: true }, { create });
      // SQLite has no TRUNCATE
      const { error } = await compareTables(
        { reader, options },
        { truncate: true, createIfNotExists: true },
        { create }
      );
      assert.equal(!!error, db.name == 'sqlite');
      const missing = await compareTables({ reader, options }, { progressName: 'job' });
      assert.ok(missing.error);
    });

    test('rows before a failed one are kept', async () => {
      for (const table of db.strictTables ?? ['strict_numbers']) {
        const name = `${table}_job`;
        const results = {};
        for (const implementation of ['js', 'rust']) {
          // MyISAM would write rows to the places of deleted ones in a different order
          await db.run(db.name == 'sqlite' ? `DELETE FROM ${table}` : `TRUNCATE TABLE ${table}`);
          const writer = [
            'tableWriter',
            { connection: targetConnection, schemaName, pureName: table, progressName: name },
          ];
          const { error, messages } = await runners[implementation].run({
            reader: tableReader('numbers'),
            writer,
            options,
          });
          assert.ok(error);
          const { errors, statuses } = summarizeMessages(messages);
          results[implementation] = { error: error.message, errors, statuses, rows: await db.rows(table) };
        }
        assert.deepEqual(results.rust, results.js);
        // 101 rows are inserted at once, MyISAM keeps also the first rows of the failed statement
        const lastRow = table == 'myisam_numbers' ? 3332 : 3232;
        assert.ok(results.js.rows.includes(`name ${lastRow}"`) && !results.js.rows.includes(`name ${lastRow + 1}"`));
      }
    });

    test('failed query', async () => {
      const queries = ['SELECT * FROM missing_table'];
      // fails after some rows were already sent
      if (db.name == 'postgres') queries.push('SELECT id / (id - 4500) FROM numbers');
      for (const query of queries) {
        const { error, messages } = await runners.rust.run({
          reader: ['queryReader', { connection, query }],
          writer: ['jsonLinesWriter', { fileName: file(`${db.name}-failed.jsonl`) }],
          options,
        });
        assert.match(error.message, /missing_table|division by zero/);
        assert.deepEqual(summarizeMessages(messages).errors, [error.message]);
      }
    });

    test('failed connection', async () => {
      // the JS driver of MySQL doesn't wait for the connection, so its error depends on timing
      if (schemaName == null && db.name != 'sqlite') return;
      const props = {
        connection: { ...connection, port: '1', databaseFile: '/not/existing.db' },
        schemaName,
        pureName: 'x',
      };
      await compareFiles({ reader: ['tableReader', props], writer: ['jsonLinesWriter', {}] }, 'jsonl', { sidecars: 0 });
    });
  });
}

describe('clickhouse', { skip: !clickhouse && 'CLICKHOUSE_HOST is not set' }, () => {
  const run = sql => clickhouse.run(sql, database);
  const connection = { ...clickhouse?.connection, database, defaultDatabase: database };
  const tableReader = pureName => ['tableReader', { connection, pureName }];
  let lastTable = 0;

  before(async () => {
    await clickhouse.run(`CREATE DATABASE ${database}`);
    await run(fs.readFileSync(path.join(__dirname, 'schema-clickhouse.sql'), 'utf-8'));
    await run(`CREATE TABLE numbers ENGINE = MergeTree ORDER BY id AS SELECT toInt32(number + 1) AS id, concat('name ', toString(id)) AS name,
        id / 7 AS ratio, toDecimal64(id * 1.1, 2) AS price, id % 2 = 0 AS flag, toDateTime('2024-01-02 03:04:05', 'UTC') AS created
        FROM numbers(5000);
      CREATE TABLE big_numbers ENGINE = MergeTree ORDER BY id AS SELECT toUInt64('18446744073709550000') + number AS id,
        toDecimal128('12345678901234567890.12', 2) AS price FROM numbers(300);`);
  });
  after(() => clickhouse.run(`DROP DATABASE ${database}`));

  /** Runs the same job into two tables. */
  async function compareTables(job, writerProps, { create, sidecars = 1 } = {}) {
    lastTable += 1;
    const results = {};
    let writtenRows;
    for (const name of ['js', 'rust']) {
      // positions in errors depend on the length of the name
      const usedName = `target_${name.slice(0, 2)}_${lastTable}`;
      if (create) await run(create(usedName));
      const writer = ['tableWriter', { connection, pureName: usedName, ...writerProps }];
      const { error, messages, sidecars: used } = await runners[name].run({ ...job, writer });
      if (name == 'rust') assert.equal(used, sidecars);
      const clean = text => text?.replaceAll(usedName, 'target').replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, 'uuid');
      const { counts, ...summary } = summarizeMessages(messages);
      if (name == 'rust') writtenRows = counts['job written'];
      // the JS driver doesn't count written rows
      delete counts['job written'];
      results[name] = {
        error: clean(error?.message),
        // failed insert crashes the script in the JS driver, so only the message is the same
        messages: error ? null : JSON.parse(clean(JSON.stringify({ counts, ...summary }))),
        content: await run(`SELECT * FROM ${usedName} ORDER BY ALL`).catch(err => clean(err.message)),
        types: await run(
          `SELECT name, type FROM system.columns WHERE database = currentDatabase() AND table = '${usedName}'`
        ),
      };
    }
    assert.deepEqual(results.rust, results.js);
    return { ...results.js, writtenRows };
  }

  test('export of tables', async () => {
    for (const table of ['departments', 'all_types', 'numbers', 'no_key', 'v_dep']) {
      for (const [functionName, props, extension] of FILE_WRITERS) {
        const { error, content } = await compareFiles(
          { reader: tableReader(table), writer: [functionName, props], options },
          extension
        );
        assert.equal(error, undefined);
        assert.ok(content.length > 10);
      }
    }
  });

  test('export of queries', async () => {
    for (const query of [
      'SELECT 1 AS id, id AS "2", 3 AS "5", \'a\\\'b\\\\\' AS name',
      'SELECT * FROM numbers WHERE id < 0',
      'SELECT * FROM all_types ORDER BY id',
      'SELECT a.id, b.id FROM departments a CROSS JOIN departments b ORDER BY a.id, b.id',
    ]) {
      for (const [functionName, props, extension] of FILE_WRITERS) {
        const reader = ['queryReader', { connection, query }];
        await compareFiles({ reader, writer: [functionName, props], options }, extension);
      }
    }
  });

  test('numbers which are not exact in JS', async () => {
    const fileName = file('exact.csv');
    const { error } = await runners.rust.run({
      reader: tableReader('big_numbers'),
      writer: ['csv.writer', { fileName }],
      options,
    });
    assert.equal(error, null);
    const lines = fs.readFileSync(fileName, 'utf-8').split('\n');
    assert.equal(lines[1], '18446744073709550000,12345678901234567890.12');
    const { error: copyError, sidecars } = await runners.rust.run({
      reader: tableReader('big_numbers'),
      writer: ['tableWriter', { connection, pureName: 'big "copy"', createIfNotExists: true }],
      options,
    });
    assert.equal(copyError, null);
    assert.equal(sidecars, 1);
    assert.equal(await run('SELECT * FROM "big \\"copy\\"" EXCEPT SELECT * FROM big_numbers'), '');
    assert.equal(await run('SELECT count() FROM "big \\"copy\\""'), '300\n');
  });

  test('import into a new table', async () => {
    const create = { createIfNotExists: true, progressName: 'job' };
    const csvContent = 'id,name,note\n1,x,"a ""quoted"" \\ \'text\'"\n2,,\n3, é😀,"line\nbreak"\n';
    const reader = ['csv.reader', { fileName: writeFile('clickhouse.csv', csvContent) }];
    const { content, writtenRows } = await compareTables({ reader, options }, create);
    assert.ok(content.includes('é😀'));
    assert.equal(writtenRows, 3);
    await compareTables({ reader: tableReader('numbers'), options }, create);
    await compareTables({ reader: tableReader('departments'), options }, create);
    const { error: sizeError } = await compareTables({ reader: tableReader('all_types'), options }, create);
    assert.match(sizeError, /^Too large value for FixedString/);
    const typesQuery = 'SELECT * EXCEPT c_fixed FROM all_types';
    const types = await compareTables({ reader: ['queryReader', { connection, query: typesQuery }], options }, create);
    assert.equal(types.writtenRows, 2);
    const query = 'SELECT id, name FROM numbers';
    await compareTables({ reader: ['queryReader', { connection, query }], options }, create);
    const texts = [{ id: 1, name: 'x\u2028"', other: { a: [1, null] } }, { name: null, missing: 5 }, {}];
    const jsonFile = writeFile('clickhouse.jsonl', jsonLines(texts));
    await compareTables({ reader: ['jsonLinesReader', { fileName: jsonFile }], options }, create);
    const mapped = {
      ...options,
      columns: [
        { src: 'name', dst: 'x' },
        { src: 'missing', dst: 'y' },
        { src: 'id', dst: 'z' },
      ],
    };
    await compareTables({ reader, options: mapped }, create);
    const empty = ['csv.reader', { fileName: writeFile('empty.csv', 'a,b\n') }];
    const { error } = await compareTables({ reader: empty, options }, create);
    assert.equal(error, undefined);
  });

  test('import into an existing table', async () => {
    const rows = Array.from({ length: 250 }, (_, id) => ({ name: `new ${id}`, unknown: 1, id }));
    const reader = ['jsonLinesReader', { fileName: writeFile('clickhouse-existing.jsonl', jsonLines(rows)) }];
    const create = name =>
      `CREATE TABLE ${name} ENGINE = MergeTree ORDER BY id AS SELECT id, name, ratio FROM numbers WHERE id < 10`;
    assert.equal((await compareTables({ reader, options }, {}, { create })).content.split('\n').length, 260);
    await compareTables({ reader, options }, { dropIfExists: true, createIfNotExists: true }, { create });
    await compareTables({ reader, options }, { truncate: true }, { create });
    const missing = await compareTables({ reader, options }, { progressName: 'job' });
    assert.ok(missing.error);
  });

  test('rows before a failed one are kept', async () => {
    const reader = tableReader('numbers');
    const errors = [];
    for (const definition of [
      "id Int32, name String, CONSTRAINT c CHECK name != 'name 3333'",
      "id Int32, name Enum16('name 1' = 1)",
      // value which cannot be parsed
      `id Int32, name Enum16(${Array.from({ length: 3332 }, (_, x) => `'name ${x + 1}' = ${x + 1}`).join()})`,
    ]) {
      const create = name => `CREATE TABLE ${name} (${definition}) ENGINE = MergeTree ORDER BY id`;
      const { error, content } = await compareTables({ reader, options }, { progressName: 'job' }, { create });
      errors.push(error);
      if (!definition.includes("('name 1' = 1)")) {
        // 101 rows are inserted at once
        assert.ok(content.includes('name 3232\n') && !content.includes('name 3233\n'));
      }
    }
    assert.match(errors[0], /^Constraint/);
    assert.match(errors[1], /name 2/);
    assert.match(errors[2], /name 3333/);
  });

  test('failed query', async () => {
    const query = 'SELECT number, throwIf(number = 100000) FROM numbers(200000) SETTINGS max_block_size = 1000';
    for (const [sql, expected] of [
      ['SELECT * FROM missing_table', /^Unknown table expression/],
      [query, /^Error: Value passed to 'throwIf' function/],
    ]) {
      const { error, messages, sidecars } = await runners.rust.run({
        reader: ['queryReader', { connection, query: sql }],
        writer: ['jsonLinesWriter', { fileName: file('clickhouse-failed.jsonl') }],
        options,
      });
      assert.equal(sidecars, 1);
      assert.match(error.message, expected);
      assert.deepEqual(summarizeMessages(messages).errors, [error.message]);
    }
  });
});

test('copying of a table inside of one SQLite database', async () => {
  for (const mode of ['delete', 'wal']) {
    const databaseFile = file(`one-${mode}.db`);
    const client = sqlite.openClient(databaseFile);
    client.pragma(`journal_mode = ${mode}`);
    client.exec(`CREATE TABLE source (x int, name text);
      INSERT INTO source WITH RECURSIVE n AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM n WHERE x < 50000)
      SELECT x, 'some longer text of the row ' || x AS name FROM n`);
    const connection = { ...sqlite.connection, databaseFile };
    const { error, sidecars } = await runners.rust.run({
      reader: ['tableReader', { connection, pureName: 'source' }],
      writer: ['tableWriter', { connection, pureName: 'target', createIfNotExists: true }],
    });
    assert.equal(error, null);
    assert.equal(sidecars, 1);
    const { count } = client
      .prepare('SELECT count(*) AS count FROM source JOIN target ON target.name = source.name AND target.x = source.x')
      .get();
    assert.equal(count, 50000);
    client.close();
  }
});

test('sidecar is finished together with the script', { skip: process.platform != 'linux' }, async () => {
  const runner = new Runner('rust', 'killed');
  const query = 'SELECT pg_sleep(20)';
  const reader = ['queryReader', { connection: { ...postgresConnection, defaultDatabase: 'postgres' }, query }];
  const job = runner.run({ reader, writer: ['jsonLinesWriter', { fileName: file('killed.jsonl') }] });
  job.catch(() => {});
  const findSidecar = () =>
    fs.readdirSync('/proc').find(pid => {
      try {
        const parent = fs.readFileSync(`/proc/${pid}/stat`, 'utf-8').split(') ')[1].split(' ')[1];
        return parent == runner.child.pid;
      } catch {
        return false;
      }
    });
  const waitFor = async condition => {
    for (let i = 0; i < 200 && !condition(); i += 1) await new Promise(resolve => setTimeout(resolve, 50));
    return condition();
  };
  const pid = await waitFor(findSidecar);
  assert.ok(pid);
  runner.child.kill('SIGKILL');
  await assert.rejects(job, /Runner exited/);
  assert.ok(await waitFor(() => !fs.existsSync(`/proc/${pid}`)));
});
