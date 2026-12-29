// Import and export: files and tables created by the sidecar must be the same as from the JS implementation.
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { fork } = require('child_process');
const {
  psql,
  connection: postgresConnection,
  mysqlServers,
  mssql,
  sqlite,
  oracle,
  clickhouse,
  childEnv,
} = require('./harness');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-copy-'));
const file = name => path.join(directory, name);

class Runner {
  constructor(implementation, name = implementation, extraEnv = {}) {
    this.implementation = implementation;
    const env = {
      ...childEnv,
      ...extraEnv,
      WORKSPACE_DIR: file(`workspace-${name}`),
      ALLOW_CONNECTION_FROM_ENV_VARIABLES: '1',
      TEST_PLUGINS: 'excel',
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

  async run({ timeout = 15000, ...job }) {
    await this.ready;
    const id = ++this.lastId;
    this.child.send({ id, job });
    const timer = setTimeout(
      () =>
        this.waiting[id].reject(new Error(`Timeout (${this.implementation}): ${JSON.stringify(job).slice(0, 500)}`)),
      timeout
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

let mssqlClient;
const mssqlDatabase = {
  name: 'mssql',
  connection: mssql?.connection,
  schemaName: 'dbo',
  async create() {
    const master = await mssql.connectClient();
    await master.run(`CREATE DATABASE ${database}`);
    master.close();
    mssqlClient = await mssql.connectClient(database);
    await mssqlClient.run(fs.readFileSync(path.join(__dirname, 'schema-mssql.sql'), 'utf-8'));
    await mssqlClient.run(`CREATE TABLE numbers (id int, name nvarchar(50), ratio float, price decimal(10,2), flag bit, created datetime);
      WITH n AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM n WHERE x < 5000)
      INSERT INTO numbers SELECT x, concat('name ', x), x / 7e0, x * 1.1, x % 2, dateadd(ms, x * 412347, '2024-01-02') FROM n OPTION (MAXRECURSION 0);
      CREATE TABLE strict_numbers (id int, name nvarchar(50), unused int);
      CREATE TABLE floats (x float);
      INSERT INTO floats VALUES (1), (1e30), (1e-10), (-0e0);
GO
      CREATE VIEW unique_numbers WITH SCHEMABINDING AS SELECT CASE id WHEN 3333 THEN 1 ELSE id END AS id FROM dbo.strict_numbers;
GO
      CREATE UNIQUE CLUSTERED INDEX ux_numbers ON unique_numbers (id);`);
  },
  run: sql => mssqlClient.run(sql),
  // the client has only milliseconds, JSON has less digits of floats
  async rows(table) {
    const rows = await mssqlClient.run(`SELECT * FROM ${table}`);
    const json = await mssqlClient
      .run(`SELECT (SELECT * FROM ${table} FOR JSON PATH, INCLUDE_NULL_VALUES) AS json`)
      .catch(err => [{ json: err.message }]);
    const text = json[0].json?.replace(/^\[|\]$/g, '') ?? '';
    const lines = [...rows.map(x => JSON.stringify(x)), ...text.split(/(?<=\}),(?=\{)/)];
    // pages can be allocated in a different order
    return lines.sort().join('\n');
  },
  typeOf: async table =>
    JSON.stringify(
      await mssqlClient.run(`SELECT name, type_name(user_type_id) AS type, max_length, precision, scale, is_nullable, is_identity
        FROM sys.columns WHERE object_id = object_id('${table}') ORDER BY column_id`)
    ),
  async drop() {
    mssqlClient.close();
    const master = await mssql.connectClient();
    await master.run(`ALTER DATABASE ${database} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE ${database}`);
    master.close();
  },
  extraTables: ['floats'],
};

const NUMBERS = ['0', '-1', ' 7 ', '0x1F', 1, true, false, [7]];
const FLOATS = [...NUMBERS, '1.5', '12abc', '.5e1', '1.005', 1.005, 2.675, -0.00005, 1e-7];
const TEXTS = ['', ' ', 'é😀ž日本€', '\ud800x', 'line\n"q" \u0001', 'a\u0000b', '2024-01-02', 'null'];
const CONVERTED = [0, 1.5, 1e21, NaN, true, false, [], [7, null, ['x']], {}, { $bigint: '1' }];
const DATES = [
  '2024-01-02',
  '2024-01-02T03:04:05.678Z',
  '2024-01-02 03:04:05',
  '2024-01-02 03:04',
  '2024-07-02 03:04:05.1239',
  // changes of daylight saving time in New York
  '2024-03-10 02:30:00',
  '2024-11-03 01:30:00',
  '2024-07-02T03:04:05+05:30',
  '2024-07-02 03:04:05 +0200',
  'Jan 2, 2024',
  '1/2/2024',
  '2024-02-30',
  '1920-07-01 10:00:00',
  '2024-01-02T23:59:59.999Z',
];
/**
 * Values which are accepted by the JS implementation, and values which are not. Validity of `other` depends on the time
 * zone. NaN is saved as null in JSON.
 */
const MSSQL_VALUES = {
  bit: { valid: [...NUMBERS, '', 'x', {}], invalid: [] },
  tinyint: { valid: ['255', 254.5, ''], invalid: ['256', 255.5, -1, 'x', {}] },
  smallint: { valid: [...NUMBERS, '-32768'], invalid: ['32768'] },
  int: { valid: [...NUMBERS, '2147483647', -1.9, '1e3'], invalid: ['2147483648', '1,5', 2147483647.5] },
  bigint: {
    valid: [...NUMBERS, '9223372036854775807', '-9223372036854775808', 9007199254740993, { $bigint: '1' }],
    invalid: ['9223372036854775808', 'long'.repeat(300), '1.5', 1.5, 1e21, 'x', {}],
  },
  real: { valid: [...FLOATS.filter(x => typeof x != 'boolean'), 3.4e38], invalid: [true, 'x', '', 'Infinity'] },
  float: { valid: [...FLOATS.filter(x => typeof x != 'boolean'), 1e300, { $decimal: '1' }], invalid: [false, {}] },
  money: { valid: ['1.005', '922337203685477.5', -1.5, 214748.36475], invalid: ['922337203685477.7', 'x', ''] },
  smallmoney: { valid: ['214748.3647', '-214748.3648', 1.005], invalid: ['214748.3648', 'x'] },
  'decimal(38,10)': {
    valid: ['1234567890.0123456789', 1e27, -1.5, { $decimal: '12345678901234567890' }],
    invalid: [1e30, 'x'],
  },
  'numeric(9,2)': { valid: ['1234567.89', 1.005, 2.675, -1.005], invalid: ['42949672.96', '10000000', '-'] },
  'decimal(28,28)': { valid: ['0.1', -0.5], invalid: ['x'], other: ['1'] },
  date: { valid: [...DATES, '0001-01-03', '9999-12-30'], invalid: ['x', '', '+010000-01-02T00:00:00Z', '20240102x'] },
  'time(7)': { valid: DATES, invalid: ['03:04:05', 'x'] },
  'time(0)': { valid: DATES.filter(x => !`${x}`.includes('23:59')), invalid: ['x'] },
  datetime: {
    valid: [...DATES, '1753-01-02', '9999-12-30'],
    invalid: ['1752-12-30', 'x', true, {}],
    other: ['1753-01-01', '1752-12-31T23:30:00Z', '9999-12-31T23:59:59.999Z'],
  },
  smalldatetime: {
    valid: [...DATES, '1900-01-02', '2079-06-05'],
    invalid: ['1899-12-30', '2079-06-08', 'x'],
    other: [
      '2079-06-07T01:00:00Z',
      '1900-01-01',
      '1900-01-01T04:30:00Z',
      '1899-12-31T23:00:00Z',
      '2079-06-06T20:00:00Z',
    ],
  },
  'datetime2(7)': {
    valid: DATES,
    invalid: ['-000001-01-01T00:00:00Z', 'x', 1704164645678],
    other: ['0001-01-01', '9999-12-31T23:30:00Z', '9999-12-31T23:30:00-05:00', '0000-12-31T23:00:00Z'],
  },
  'datetime2(2)': { valid: DATES.filter(x => !`${x}`.includes('23:59')), invalid: [] },
  'datetimeoffset(3)': {
    valid: [...DATES, '1850-06-01 12:00:00'],
    invalid: ['x'],
    other: ['9999-12-31T23:30:00-05:00'],
  },
  'char(5)': { valid: ['', 'ab ', 'é😀', 1.5, 0, false, true, [7]], invalid: ['abcdef'] },
  'varchar(20)': { valid: [...TEXTS, ...CONVERTED], invalid: ['x'.repeat(21)] },
  'varchar(max)': { valid: [...TEXTS, ...CONVERTED, 'long é'.repeat(9000)], invalid: [] },
  'nchar(5)': { valid: ['', 'é😀', 1.5, 0, {}.x, true, {}], invalid: ['abcdef'] },
  'nvarchar(20)': { valid: [...TEXTS, ...CONVERTED], invalid: ['x'.repeat(21)] },
  // sent as nvarchar(max), because tedious uses the length in bytes
  'nvarchar(3000)': { valid: [...TEXTS, ...CONVERTED, '😀'.repeat(1500)], invalid: ['x'.repeat(3001)] },
  'nvarchar(max)': { valid: [...TEXTS, ...CONVERTED, 'long š😀'.repeat(9000)], invalid: [] },
  text: { valid: [...TEXTS, ...CONVERTED, 'long é'.repeat(9000)], invalid: [] },
  ntext: { valid: [...TEXTS, ...CONVERTED, 'long š😀'.repeat(9000)], invalid: [] },
  uniqueidentifier: {
    valid: ['00112233-4455-6677-8899-AABBccddeeff'],
    invalid: ['', 1, '{00112233-4455-6677-8899-aabbccddeeff}', '00112233445566778899aabbccddeeff'],
  },
  'varchar(30) COLLATE Czech_CI_AS': { valid: TEXTS, invalid: [] },
  'varchar(30) COLLATE Japanese_CI_AS': { valid: TEXTS, invalid: [] },
  'varchar(30) COLLATE Latin1_General_100_CI_AS_SC_UTF8': { valid: TEXTS, invalid: [] },
  'nvarchar(30) COLLATE Czech_CI_AS': { valid: TEXTS, invalid: [] },
  xml: { valid: [], invalid: [null, '<a/>'] },
  sql_variant: { valid: [], invalid: [null, 'x'] },
  hierarchyid: { valid: [], invalid: [null, '/'] },
  geography: { valid: [], invalid: [null] },
  rowversion: { valid: [], invalid: [null, 'x'] },
};

/** Each type is a column, unsupported types have their own tables. */
const mssqlValueTables = Object.entries(MSSQL_VALUES).map(([type, { valid }], index) => ({
  type,
  column: `c${index}`,
  table: valid.length > 0 ? 'all_values' : `values_${index}`,
}));

async function createMssqlValueTables() {
  const tables = new Set(mssqlValueTables.map(x => x.table));
  for (const table of tables) {
    const columns = mssqlValueTables.filter(x => x.table == table).map(x => `${x.column} ${x.type}`);
    for (const name of ['js', 'rust']) {
      await mssqlClient.run(`CREATE TABLE ${table}_${name} (id int, ${columns.join(', ')})`);
    }
  }
}

async function compareMssqlValues(compareTables, pair, isTested = () => true) {
  for (const { type, column, table } of mssqlValueTables.filter(x => isTested(x.type))) {
    const { valid, invalid, other = [] } = MSSQL_VALUES[type];
    const importValues = async values => {
      const fileName = writeFile('values.jsonl', jsonLines(values.map((value, id) => ({ id, [column]: value }))));
      const job = { reader: ['jsonLinesReader', { fileName }], options };
      return compareTables(job, { truncate: true }, { table, pair }).catch(err => {
        err.message = `${type} ${JSON.stringify(values).slice(0, 100)}: ${err.message}`;
        throw err;
      });
    };
    if (valid.length > 0) {
      const { error } = await importValues([null, undefined, ...valid]);
      assert.equal(error, undefined, type);
    }
    for (const value of [...invalid, ...other]) {
      // the row before is refused too
      const { error } = await importValues([valid[0], value]);
      assert.ok(error || other.includes(value), `${type} ${JSON.stringify(value)}`);
    }
  }
}

function testMssql({ connection, tableReader, compareTables }) {
  const isDate = type => /^(date|time|smalldate)/.test(type);
  const jsonReader = (name, rows) => ['jsonLinesReader', { fileName: writeFile(`${name}.jsonl`, jsonLines(rows)) }];
  const create = { createIfNotExists: true, progressName: 'job' };

  before(createMssqlValueTables);

  test('values of all types', () => compareMssqlValues(compareTables, runners));

  test('dates in other time zones', async () => {
    const dateQuery = `SELECT c_date, c_time, c_time0, c_datetime, c_smalldatetime, c_datetime2, c_datetime23, c_offset
      FROM all_types`;
    for (const TZ of ['America/New_York', 'Europe/Berlin', 'Asia/Kolkata']) {
      const name = TZ.replace('/', '-');
      // time zones are not always installed, dates are then converted in JS
      const wrapper = writeFile(
        `sidecar-${name}.sh`,
        `#!/bin/sh\nexec env TZ=UTC '${process.env.DBGATE_RUST_SIDECAR}' "$@"\n`
      );
      fs.chmodSync(wrapper, 0o755);
      const js = new Runner('js', `js-${name}`, { TZ });
      const rust = new Runner('rust', `rust-${name}`, { TZ });
      const converted = new Runner('rust', `converted-${name}`, { TZ, DBGATE_RUST_SIDECAR: wrapper });
      try {
        await compareMssqlValues(compareTables, { js, rust }, isDate);
        await compareMssqlValues(compareTables, { js, rust: converted }, isDate);
        // Date.toString depends on the time zone
        const job = { reader: ['queryReader', { connection, query: 'SELECT id, created AS value FROM numbers' }] };
        const texts = table => `CREATE TABLE ${table} (id int, value nvarchar(100))`;
        const { content } = await compareTables(job, {}, { create: texts, pair: { js, rust } });
        assert.match(content, /GMT[+-]\d{4} \(/);
        for (const fileWriter of [
          ['csv.writer', {}],
          ['sqlDataWriter', {}],
          ['jsonLinesWriter', {}],
          ['excel.writer', { sheetName: 'S' }],
        ]) {
          const isExcel = fileWriter[0] == 'excel.writer';
          // other columns have too long texts for Excel
          const reader = isExcel ? ['queryReader', { connection, query: dateQuery }] : tableReader('all_types');
          const contents = [];
          for (const runner of [js, rust]) {
            const fileName = file(isExcel ? 'zone.xlsx' : 'zone.txt');
            const writer = [fileWriter[0], { fileName, ...fileWriter[1] }];
            const { error, sidecars, refusals } = await runner.run({ reader, writer });
            assert.equal(error, null);
            assert.deepEqual([sidecars, refusals], [runner == js ? 0 : 1, 0]);
            contents.push(fs.readFileSync(fileName, 'latin1'));
          }
          assert.equal(contents[1], contents[0]);
        }
      } finally {
        for (const runner of [js, rust, converted]) runner.child.kill();
      }
    }
  });

  test('exported tables can be imported again', async () => {
    // the target has the same types, but some of them cannot be loaded in bulk
    const names = (
      await mssqlClient.run(
        "SELECT TOP 0 * INTO all_types_names FROM all_types; SELECT name FROM sys.columns WHERE object_id = object_id('all_types')"
      )
    )
      .map(x => x.name)
      .filter(x => !/c_(xml|variant|geo|geom|hier|row)$/.test(x));
    const targetSql = table => `SELECT TOP 0 ${names.join(', ')} INTO ${table} FROM all_types`;
    const query = `SELECT ${names.join(', ')} FROM all_types`;
    const readers = [['queryReader', { connection, query }], tableReader('all_types')];
    for (const functionName of ['jsonLinesWriter', 'csv.writer']) {
      const fileName = file(`all_types.${functionName}`);
      const writer = [functionName, { fileName }];
      const { error } = await runners.js.run({ reader: readers[0], writer });
      assert.equal(error, null);
      readers.push([functionName.replace('Writer', 'Reader').replace('writer', 'reader'), { fileName }]);
    }
    for (const reader of readers) await compareTables({ reader, options }, {}, { create: targetSql });
    // the biggest numbers are rounded, so they are out of the range
    const smaller = `${query} WHERE c_int > 0`;
    const { error, content } = await compareTables(
      { reader: ['queryReader', { connection, query: smaller }], options },
      {},
      { create: targetSql }
    );
    assert.equal(error, undefined);
    assert.ok(content.length > 1000);
  });

  test('binary columns', async () => {
    const columnNames = ['c_binary', 'c_varbinary', 'c_varbinmax', 'c_image'];
    for (const [index, column] of columnNames.entries()) {
      const target = `binary_${index}`;
      const createSql = `DROP TABLE IF EXISTS ${target}; SELECT TOP 0 c_int, ${column} AS value INTO ${target} FROM all_types`;
      const job = {
        reader: ['queryReader', { connection, query: `SELECT c_int, ${column} AS value FROM all_types` }],
        writer: ['tableWriter', { connection, schemaName: 'dbo', pureName: target }],
      };
      const expected = await mssqlClient.run(`SELECT c_int, ${column} AS value FROM all_types ORDER BY c_int`);
      for (const runner of Object.values(runners)) {
        await mssqlClient.run(createSql);
        assert.equal((await runner.run(job)).error, null);
        assert.deepEqual(await mssqlClient.run(`SELECT c_int, value FROM ${target} ORDER BY c_int`), expected);
        await mssqlClient.run(createSql);
        const invalid = await runner.run({ ...job, reader: jsonReader('binary', [{ c_int: 1, value: 'x' }]) });
        assert.equal(invalid.error.message, 'Invalid buffer.');
      }
    }
    const long = [{ c_int: 1, value: { $binary: { base64: 'AAECAwQF' } } }];
    const writer = ['tableWriter', { connection, schemaName: 'dbo', pureName: 'binary_0' }];
    const { error } = await runners.rust.run({ reader: jsonReader('binary', long), writer });
    assert.ok(error);
    assert.deepEqual(await mssqlClient.run('SELECT * FROM binary_0'), []);
  });

  test('more results of a query', async () => {
    const queries = [
      'SELECT id, name FROM departments; SELECT id AS x, name, budget FROM departments WHERE id < 3',
      'SELECT 1 AS id WHERE 1 = 0; SELECT id, name FROM departments',
      'SELECT id INTO #ids FROM numbers WHERE id < 5; SELECT * FROM #ids',
      "PRINT 'x'; UPDATE departments SET name = name WHERE id = 0",
    ];
    for (const query of queries) {
      const reader = ['queryReader', { connection, query }];
      for (const [functionName, props, extension] of FILE_WRITERS) {
        await compareFiles({ reader, writer: [functionName, props], options }, extension);
        await compareFiles({ reader, writer: [functionName, props], options: { ...options, columns } }, extension, {
          sidecars: props.jsonStyle == 'object' ? 0 : 1,
        });
      }
      // nothing is known about the target without any result
      if (query.startsWith('SELECT')) await compareTables({ reader, options }, create);
    }
  });

  test('empty sources and existing tables', async () => {
    const existing = table => `CREATE TABLE ${table} (id int, name nvarchar(10))`;
    const onlyHeader = {
      reader: jsonReader('header', [header({ columns: [{ columnName: 'id', dataType: 'int' }] })]),
      options,
    };
    const noRows = { reader: ['queryReader', { connection, query: 'SELECT * FROM numbers WHERE id < 0' }], options };
    for (const job of [onlyHeader, noRows]) {
      await compareTables(job, create);
      await compareTables(job, {}, { create: existing });
      await compareTables(job, { ...create, dropIfExists: true }, { create: existing });
      await compareTables(job, { ...create, truncate: true }, { create: existing });
    }
    await mssqlClient.run(existing('without_columns'));
    for (const reader of [
      jsonReader('empty', []),
      ['csv.reader', { fileName: writeFile('empty.csv', '') }],
      ['queryReader', { connection, query: 'UPDATE departments SET name = name WHERE id = 0' }],
    ]) {
      const writer = ['tableWriter', { connection, schemaName: 'dbo', pureName: 'without_columns', ...create }];
      assert.equal((await runners.js.run({ reader, writer })).error, null);
      const { error, sidecars } = await runners.rust.run({ reader, writer });
      assert.equal(error, null);
      assert.equal(sidecars, 1);
    }
    // no common column
    const unknown = { reader: jsonReader('unknown', [{ x: 1 }]), options };
    assert.ok((await compareTables(unknown, {}, { create: existing })).content);
    // exact multiple of the rows inserted at once
    for (const count of [101, 202, 203]) {
      const rows = Array.from({ length: count }, (_, id) => ({ id, name: `x${id}` }));
      const { error } = await compareTables({ reader: jsonReader('exact', rows), options }, {}, { create: existing });
      assert.equal(error, undefined);
    }
  });

  test('columns of the target', async () => {
    const rows = Array.from({ length: 150 }, (_, x) => ({ id: x * 10, name: `name ${x}`, x: x % 2 ? null : x }));
    const reader = jsonReader('columns', rows);
    const targets = [
      ['id int IDENTITY(5, 5) PRIMARY KEY, name nvarchar(50)', true],
      ['id bigint IDENTITY, x int DEFAULT 7, other int DEFAULT 8', true],
      ['id int, x int NOT NULL DEFAULT 7', false],
      ['id int, name nvarchar(50) NOT NULL, missing int NOT NULL', false],
      ['id int, x AS id * 2', false],
      ['id int, name nvarchar(50), len AS len(name) PERSISTED', false],
      ['id int CHECK (id < 100), name sysname', true],
      ['id int, name nvarchar(5)', false],
      ['name nvarchar(50) COLLATE Czech_CI_AS, id decimal(5, 0), x nvarchar(max)', true],
      ['id int, x bit NOT NULL', false],
    ];
    for (const [definition, isValid] of targets) {
      const createSql = table => `CREATE TABLE ${table} (${definition})`;
      const { error, content } = await compareTables({ reader, options }, {}, { create: createSql });
      if (isValid) {
        assert.equal(error, undefined, definition);
        assert.ok(content.length > 1000);
      } else {
        assert.ok(error || content.startsWith('Column'), definition);
      }
    }
    const names = jsonReader('names', [{ é: 1, "it's": 1, 'a b': 'x', 'c]d': 2, 'e"f': 3 }]);
    const mapped = { ...options, columns: ['é', 'a b', 'e"f'].map(x => ({ src: x, dst: x })) };
    assert.equal((await compareTables({ reader: names, options: mapped }, create)).error, undefined);
    await compareTables({ reader: names, options }, create);
    await mssqlClient.run(`CREATE TABLE identities (id int IDENTITY(3, 2) PRIMARY KEY, name nvarchar(50) NOT NULL);
      INSERT INTO identities (name) VALUES ('a'), ('b'), ('c'); DELETE FROM identities WHERE id = 5`);
    const { error } = await compareTables({ reader: tableReader('identities'), options }, create);
    assert.equal(error, undefined);
    for (const table of ['departments', 'Employees [x]', 'child', 'no_key', 'v_dep']) {
      await compareTables({ reader: tableReader(table), options }, create);
    }
  });

  test('failed row of a big load', async () => {
    const rows = Array.from({ length: 30000 }, (_, id) => ({ id, name: `name ${id}` }));
    const unique = table => `CREATE TABLE ${table} (id int CONSTRAINT uq_${table} UNIQUE, name nvarchar(12))`;
    const run = async (failed, position, message) => {
      const changed = [...rows];
      changed[position] = failed;
      const { error, content } = await compareTables(
        { reader: jsonReader('failed', changed), options },
        {},
        { create: unique }
      );
      assert.match(error, message);
      const lastRow = Math.floor(position / 101) * 101 - 1;
      assert.ok(content.includes(`name ${lastRow}"`) && !content.includes(`name ${lastRow + 1}"`));
    };
    await run({ id: 5, name: 'x' }, 25000, /duplicate key/);
    await run({ id: 1, name: 'longer than 12' }, 12345, /./);
    await run({ id: 'x', name: 'y' }, 29999, /Invalid number/);
    // error of the server is before an invalid value
    rows[15000] = { id: 'x' };
    await run({ id: 5, name: 'x' }, 14000, /duplicate key/);
  });

  test('more than 100000 rows', async () => {
    const lines = Array.from({ length: 120000 }, (_, id) => `${id},name ${id},${id / 7},2024-01-02 03:04:05\n`);
    const fileName = writeFile('big.csv', `id,name,ratio,created\n${lines.join('')}`);
    const createSql = table => `CREATE TABLE ${table} (id int, name nvarchar(50), ratio float, created datetime2(3))`;
    const job = { reader: ['csv.reader', { fileName }], options, timeout: 60000 };
    const { error, content } = await compareTables(job, {}, { create: createSql });
    assert.equal(error, undefined);
    assert.ok(content.includes('name 119999"'));
  });

  describe('with other databases', () => {
    const others = [postgres, ...mysqlServers.map(mysqlDatabase), sqliteDatabase];
    for (const other of others) {
      test(other.name, async () => {
        // databases created by the tests above were already dropped
        if (other == sqliteDatabase) for (const x of [sqliteFile, sqliteTargetFile]) fs.rmSync(x, { force: true });
        await other.create();
        try {
          const source = { ...other.connection, database, defaultDatabase: database };
          // decimals of PostgreSQL and dates written to MySQL are not supported by the JS implementation
          const query = 'SELECT id, name, ratio, flag FROM numbers';
          const numbers = table => `SELECT TOP 0 id, name, ratio, flag INTO ${table} FROM numbers`;
          const numbersReader = ['queryReader', { connection: source, query }];
          const { error, content } = await compareTables({ reader: numbersReader, options }, {}, { create: numbers });
          assert.equal(error, undefined);
          assert.ok(content.includes('name 5000"'));
          for (const pureName of ['numbers', 'departments', 'all_types']) {
            const reader = ['tableReader', { connection: source, schemaName: other.schemaName, pureName }];
            await compareTables({ reader, options }, create);
          }
          const target = { ...source, ...other.targetConnection };
          const sources = {
            mapped: tableReader('numbers'),
            ...Object.fromEntries(['numbers', 'departments', 'all_types'].map(x => [x, tableReader(x)])),
          };
          for (const [table, reader] of Object.entries(sources)) {
            const results = {};
            for (const name of ['js', 'rust']) {
              const pureName = `mssql_${table}_${name}`;
              const writer = [
                'tableWriter',
                { connection: target, schemaName: other.schemaName, pureName, createIfNotExists: true },
              ];
              const { error, sidecars } = await runners[name].run({
                reader,
                writer,
                options:
                  table == 'mapped'
                    ? { columns: ['id', 'name', 'ratio', 'flag'].map(x => ({ src: x, dst: x })) }
                    : undefined,
              });
              const clean = text => text?.replaceAll(pureName, 'target');
              results[name] = {
                error: clean(error?.message),
                rows: await other.rows(pureName).catch(err => clean(err.message)),
                types: clean(await other.typeOf(pureName).catch(err => err.message)),
              };
              if (name == 'rust') assert.equal(sidecars, 1);
              if (table == 'mapped') assert.ok(!error && results[name].rows.includes('name 5000'), error?.message);
            }
            assert.deepEqual(results.rust, results.js);
          }
        } finally {
          await other.drop();
        }
      });
    }
  });
}

const databases = [postgres, ...mysqlServers.map(mysqlDatabase), sqliteDatabase];
for (const db of [...databases, ...(mssql ? [mssqlDatabase] : [])]) {
  describe(db.name, () => {
    const connection = { ...db.connection, database, defaultDatabase: database };
    const targetConnection = { ...connection, ...db.targetConnection };
    const { schemaName } = db;
    const tableReader = pureName => ['tableReader', { connection, schemaName, pureName }];
    let lastTable = 0;

    before(() => db.create());
    after(() => db.drop());

    /** Runs the same job into two tables. */
    async function compareTables(job, writerProps, { create, sidecars = 1, pair = runners, table = null } = {}) {
      lastTable += 1;
      const results = {};
      for (const name of ['js', 'rust']) {
        const pureName = table ? `${table}_${name}` : `target_${name}_${lastTable}`;
        if (create) await db.run(create(pureName));
        const writer = ['tableWriter', { connection: targetConnection, schemaName, pureName, ...writerProps }];
        const { error, messages, sidecars: used } = await pair[name].run({ ...job, writer });
        if (name == 'rust') assert.equal(used, sidecars);
        const content = await db.rows(pureName).catch(err => err.message.replaceAll(pureName, 'target'));
        const types = await db.typeOf(pureName).catch(err => err.message.replaceAll(pureName, 'target'));
        // errors of psql contain the command
        // SQL Server returns random memory instead of the truncated value
        const clean = text =>
          text?.replaceAll(pureName, 'target').replaceAll(/Truncated value: '(?:(?!'\.).)*'\./gs, 'Truncated value');
        const summary = summarizeMessages(messages);
        results[name] = {
          // more errors of SQL Server are an AggregateError without a message
          error: clean(error && (error.message || summary.errors[0])),
          messages: JSON.parse(clean(JSON.stringify(summary))),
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
        'SELECT 1 AS id, 2 AS id, 3 AS "5"'.replaceAll('"', ['postgres', 'mssql'].includes(db.name) ? '"' : '`'),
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
      const create = name =>
        db.name == 'mssql'
          ? `SELECT id, name, ratio INTO ${name} FROM numbers WHERE id < 10`
          : `CREATE TABLE ${name} AS SELECT id, name, ratio FROM numbers WHERE id < 10`;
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
          await db.run(['sqlite', 'mssql'].includes(db.name) ? `DELETE FROM ${table}` : `TRUNCATE TABLE ${table}`);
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
      if (db.name == 'sqlite') queries.push('SELECT abs(-9223372036854775807 - (id = 4500)) FROM numbers');
      for (const query of queries) {
        for (const runner of Object.values(runners)) {
          const { error, messages } = await runner.run({
            reader: ['queryReader', { connection, query }],
            writer: ['jsonLinesWriter', { fileName: file(`${db.name}-failed.jsonl`) }],
            options,
          });
          assert.match(error.message, /missing_table|division by zero|integer overflow/);
          // the JS driver can fail before copying is started
          const { errors } = summarizeMessages(messages);
          if (errors.length > 0 || runner == runners.rust) assert.deepEqual(errors, [error.message]);
        }
      }
    });

    test('failed connection', async () => {
      const props = {
        connection: { ...connection, port: '1', databaseFile: '/not/existing.db' },
        schemaName,
        pureName: 'x',
      };
      await compareFiles({ reader: ['tableReader', props], writer: ['jsonLinesWriter', {}] }, 'jsonl', { sidecars: 0 });
    });

    if (db.name == 'mssql') testMssql({ connection, tableReader, compareTables });
  });
}

describe('Oracle', { skip: !oracle && 'ORACLE_HOST is not set' }, () => {
  const name = `SIDECAR_COPY_${process.pid}`;
  let user;
  let connection;
  before(async () => {
    user = await oracle.createUser(name);
    connection = { ...user.connection, database: name, defaultDatabase: name };
    await user.run(fs.readFileSync(path.join(__dirname, 'schema-oracle.sql'), 'utf-8'));
  });
  after(() => user.drop());

  test('export', async () => {
    const readers = [
      ...['DEPARTMENTS', 'ALL_TYPES', "Employees 's"].map(pureName => [
        'tableReader',
        { connection, schemaName: name, pureName },
      ]),
      ...[
        'SELECT level AS id, rpad(level, mod(level, 50)) AS name FROM dual CONNECT BY level <= 12000',
        'SELECT 1 AS id, 2 AS id, 3 AS "5" FROM dual',
        'SELECT * FROM departments WHERE 1=0',
        'WITH x AS (SELECT 1 AS a FROM dual) SELECT * FROM x',
      ].map(query => ['queryReader', { connection, query }]),
    ];
    for (const reader of readers) {
      for (const [functionName, props, extension] of FILE_WRITERS) {
        const { error } = await compareFiles({ reader, writer: [functionName, props], options }, extension);
        assert.equal(error, undefined);
      }
    }
  });

  test('JS is used for objects', async () => {
    const reader = ['queryReader', { connection, query: 'SELECT 1 AS a, sys.odcinumberlist(1, 2) AS b FROM dual' }];
    // the JS driver cannot read objects from streams
    const { error } = await compareFiles({ reader, writer: ['jsonLinesWriter', {}], options }, 'jsonl');
    assert.ok(error);
  });

  test('failed query is reported', async () => {
    const query = 'SELECT fail_after(level) AS x FROM dual CONNECT BY level < 1000';
    for (const runner of Object.values(runners)) {
      const { error } = await runner.run({
        reader: ['queryReader', { connection, query }],
        writer: ['jsonLinesWriter', { fileName: file('oracle-failed.jsonl') }],
        options,
      });
      assert.match(error.message, /ORA-20001/);
    }
  });

  test('import is done by JS', async () => {
    const source = file('oracle-import.jsonl');
    fs.writeFileSync(source, '{"ID":1,"NAME":"it\'s ě"}\n{"ID":2,"NAME":null}\n');
    const rows = [];
    for (const implementation of ['js', 'rust']) {
      const pureName = `IMPORT_${implementation.toUpperCase()}`;
      await user.run(`CREATE TABLE ${pureName} (id number, name varchar2(20))`);
      const { error, sidecars } = await runners[implementation].run({
        reader: ['jsonLinesReader', { fileName: source }],
        writer: ['tableWriter', { connection, schemaName: name, pureName }],
        options,
      });
      assert.equal(error, null);
      assert.equal(sidecars, 0);
      rows.push(await user.run(`SELECT * FROM ${pureName} ORDER BY id`));
    }
    assert.deepEqual(rows[1], rows[0]);
    assert.equal(rows[0].length, 2);
  });
});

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
    for (const name of ['js', 'rust']) {
      // positions in errors depend on the length of the name
      const usedName = `target_${name.slice(0, 2)}_${lastTable}`;
      if (create) await run(create(usedName));
      const writer = ['tableWriter', { connection, pureName: usedName, ...writerProps }];
      const { error, messages, sidecars: used } = await runners[name].run({ ...job, writer });
      if (name == 'rust') assert.equal(used, sidecars);
      const clean = text => text?.replaceAll(usedName, 'target').replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, 'uuid');
      results[name] = {
        error: clean(error?.message),
        messages: JSON.parse(clean(JSON.stringify(summarizeMessages(messages)))),
        content: await run(`SELECT * FROM ${usedName} ORDER BY ALL`).catch(err => clean(err.message)),
        types: await run(
          `SELECT name, type FROM system.columns WHERE database = currentDatabase() AND table = '${usedName}'`
        ),
      };
    }
    assert.deepEqual(results.rust, results.js);
    return { ...results.js, writtenRows: results.js.messages.counts['job written'] };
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
    for (const [name, runner] of Object.entries(runners)) {
      const { error } = await runner.run({
        reader: tableReader('big_numbers'),
        writer: ['csv.writer', { fileName }],
        options,
      });
      assert.equal(error, null);
      const lines = fs.readFileSync(fileName, 'utf-8').split('\n');
      assert.equal(lines[1], '18446744073709550000,12345678901234567890.12');
      const { error: copyError, sidecars } = await runner.run({
        reader: tableReader('big_numbers'),
        writer: ['tableWriter', { connection, pureName: `big "${name}"`, createIfNotExists: true }],
        options,
      });
      assert.equal(copyError, null);
      assert.equal(sidecars, name == 'js' ? 0 : 1);
      const copy = `"big \\"${name}\\""`;
      assert.equal(await run(`SELECT * FROM ${copy} EXCEPT SELECT * FROM big_numbers`), '');
      assert.equal(await run(`SELECT count() FROM ${copy}`), '300\n');
    }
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
      for (const runner of Object.values(runners)) {
        const { error, messages } = await runner.run({
          reader: ['queryReader', { connection, query: sql }],
          writer: ['jsonLinesWriter', { fileName: file('clickhouse-failed.jsonl') }],
          options,
        });
        assert.match(
          `${runner == runners.js && error.message.startsWith('Value') ? 'Error: ' : ''}${error.message}`,
          expected
        );
        const { errors } = summarizeMessages(messages);
        if (errors.length > 0 || runner == runners.rust) assert.deepEqual(errors, [error.message]);
      }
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
    for (const name of ['js', 'rust']) {
      const { error, sidecars } = await runners[name].run({
        reader: ['tableReader', { connection, pureName: 'source' }],
        writer: ['tableWriter', { connection, pureName: `target_${name}`, createIfNotExists: true }],
      });
      assert.equal(error, null);
      assert.equal(sidecars, name == 'js' ? 0 : 1);
      const { count } = client
        .prepare(`SELECT count(*) AS count FROM source s JOIN target_${name} t ON t.name = s.name AND t.x = s.x`)
        .get();
      assert.equal(count, 50000);
    }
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
