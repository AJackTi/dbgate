// Compares reading of JSONL files for the data grid with the JS implementation, no database is needed.
const { test, after } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const { apiRequire, packageRequire } = require('./harness');

const JsonLinesDatastore = apiRequire('utility/JsonLinesDatastore');
const { requestJsl } = apiRequire('utility/rustJsl');
const { modifyJslFile } = apiRequire('utility/rustJslModify');
const shell = apiRequire('shell/index');
const { evaluateCondition } = packageRequire('dbgate-sqltree');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'jsl-test-'));
after(() => fs.rmSync(directory, { recursive: true }));

class JsDatastore extends JsonLinesDatastore {
  _canUseNative() {
    return false;
  }
}

/** Counts requests which were not processed by the sidecar */
class RustDatastore extends JsonLinesDatastore {
  nativeRequests = 0;
  fallbacks = 0;
  async _requestNative(message) {
    const rows = await super._requestNative(message);
    if (rows) this.nativeRequests += 1;
    else this.fallbacks += 1;
    return rows;
  }
}

let fileIndex = 0;
function createFile(content) {
  const file = path.join(directory, `file${(fileIndex += 1)}.jsonl`);
  fs.writeFileSync(file, Array.isArray(content) ? content.map(x => JSON.stringify(x) + '\n').join('') : content);
  // the sidecar doesn't trust a file which was changed right now
  const time = new Date(Date.now() - 10000);
  fs.utimesSync(file, time, time);
  return file;
}

async function capture(callback) {
  try {
    return { value: await callback() };
  } catch (err) {
    return { error: err.message };
  }
}

/** Runs the same requests in both implementations, `fallbacks` is the expected number of requests processed by JS */
async function compareRequests(file, requests, { fallbacks = 0, formatter = undefined } = {}) {
  const js = new JsDatastore(file);
  const rust = new RustDatastore(file);
  js.rowFormatter = rust.rowFormatter = formatter;
  try {
    for (const [method, ...args] of requests) {
      const expected = await capture(() => js[method](...args));
      const before = rust.fallbacks;
      const actual = await capture(() => rust[method](...args));
      const description = `${method} ${JSON.stringify(args)}`;
      // the same text of the response, including order of keys
      assert.ok(JSON.stringify(actual) == JSON.stringify(expected), description);
      if (!fallbacks) assert.equal(rust.fallbacks, before, `fallback in ${description}`);
    }
    assert.equal(rust.fallbacks, fallbacks);
  } finally {
    await js.dispose();
    await rust.dispose();
  }
}

const header = { __isStreamHeader: true, columns: [{ columnName: 'id' }] };
const column = columnName => ({ exprType: 'column', columnName });
const value = x => ({ exprType: 'value', value: x });
const binary = (operator, left, right) => ({ conditionType: 'binary', operator, left, right });
const like = (left, right) => ({ conditionType: 'like', left, right });

// values with unusual conversions in JS
const VALUES = [
  null,
  true,
  false,
  0,
  1,
  -1,
  1.5,
  10,
  9,
  1e21,
  1e-7,
  123456789012345680000,
  0.1,
  '',
  ' ',
  '0',
  '1',
  '10',
  '9',
  '1.0',
  ' 1 ',
  '1e1',
  '+1',
  '-1',
  '0x10',
  '0b11',
  '0o7',
  'Infinity',
  '-Infinity',
  'NaN',
  'inf',
  '1_0',
  '.5',
  '5.',
  '.',
  'null',
  'true',
  'abc',
  'ABC',
  'abd',
  'aBc def',
  'a',
  'žluť',
  'ŽLUŤ',
  'é',
  'e\u0301',
  '\ue000',
  '\u{1f600}',
  '\uffff',
  'ß',
  'ss',
  'ı',
  'ſ',
  'K',
  '\u212a',
  'µ',
  'μ',
  'ς',
  'σ',
  'a\nb',
  'a\u2028b',
  '\u00a0',
  '\ufeff',
  '\u0085',
  '[object Object]',
  '1,2',
  '%',
  '100%',
  'a.b*c',
  '2024-01-01T00:00:00Z',
  '\u0000',
  'quo"te\\',
  [],
  [1, 2],
  [null],
  [[1], 'x', { a: 1 }],
  {},
  { a: 1 },
  { $bigint: '10' },
  { $bigint: '' },
  { $decimal: '1.5' },
  { $oid: 'abc' },
  { $bigint: '9007199254740993' },
  { $decimal: '10.0', $bigint: null },
];

test('comparison of all values', async () => {
  const rows = VALUES.map((x, id) => ({ id, x, y: VALUES[(id * 7 + 3) % VALUES.length] }));
  rows.push({ id: rows.length });
  const file = createFile([header, ...rows]);
  const isObject = x => x != null && typeof x == 'object' && !x.$bigint && !x.$oid && !x.$decimal;
  const requests = [];
  for (const operator of ['=', '!=', '<>', '<', '<=', '>', '>=']) {
    for (const constant of VALUES) {
      // objects are compared by references
      if (isObject(constant) && ['=', '!=', '<>'].includes(operator)) continue;
      requests.push(['getRows', 0, 1000, binary(operator, column('x'), value(constant))]);
    }
  }
  for (const constant of VALUES.filter(x => !x || ['string', 'number'].includes(typeof x) || x.$oid)) {
    for (const pattern of [constant, `%${constant}%`, `${constant}%`, `%${constant}`]) {
      requests.push(['getRows', 0, 1000, like(column('x'), value(pattern))]);
    }
  }
  for (const pattern of ['a%b', '%a%c%', '%%', 'a%a', '%.%*%', '\u2028%', '%\n%', 'a\n%', '%\u{1f600}']) {
    requests.push(['getRows', 0, 1000, like(column('x'), value(pattern))]);
    requests.push(['getRows', 0, 1000, { ...like(column('x'), value(pattern)), conditionType: 'notLike' }]);
  }
  for (const conditionType of ['isNull', 'isNotNull', 'isEmpty', 'isNotEmpty']) {
    requests.push(['getRows', 0, 1000, { conditionType, expr: column('x') }]);
    requests.push(['getRows', 0, 1000, { conditionType, expr: column('missing') }]);
    requests.push(['getRows', 0, 1000, { conditionType, expr: { exprType: 'call' } }]);
  }
  requests.push(['getRows', 0, 1000, { conditionType: 'in', expr: column('x'), values: [1, 'abc', null, '1.5'] }]);
  requests.push(['getRows', 0, 1000, { conditionType: 'in', expr: column('x'), values: [] }]);
  requests.push(['getRows', 0, 1000, binary('<', column('x'), column('y'))]);
  requests.push(['getRows', 0, 1000, binary('>=', column('x'), column('y'))]);
  requests.push(['getRows', 0, 1000, binary('=', { exprType: 'raw', sql: 'abc' }, column('x'))]);
  assert.ok(requests.length > 700);
  await compareRequests(file, requests);
});

test('case insensitive comparison of all characters', async () => {
  // whole BMP without surrogates, each row contains a character together with its variants
  const rows = [];
  for (let code = 1; code < 0x10000; code++) {
    if (code >= 0xd800 && code < 0xe000) continue;
    const x = String.fromCharCode(code);
    if (x.toUpperCase() != x || x.toLowerCase() != x) rows.push({ x });
  }
  const file = createFile(rows);
  const requests = rows
    .filter(({ x }) => x > '\u007f' && x.toUpperCase() != x)
    .filter((_x, index) => index % 7 == 0 || index < 150)
    .map(({ x }) => ['getRows', 0, 100, like(column('x'), value(x))]);
  await compareRequests(file, requests);
});

test('combined conditions', async () => {
  const rows = Array.from({ length: 500 }, (_, id) => ({
    id,
    name: `Name ${id % 37}`,
    'with.dot': id % 5,
    'quo"te\\': id % 3 ? 'x' : null,
    nested: { a: [id] },
    ...(id % 2 ? { odd: 'YES' } : {}),
  }));
  const file = createFile([header, ...rows]);
  const id = column('id');
  const anyColumn = placeholderCondition => ({ conditionType: 'anyColumnPass', placeholderCondition });
  const placeholder = { exprType: 'placeholder' };
  const conditions = [
    { conditionType: 'and', conditions: [binary('>', id, value('100')), binary('<', id, value(110))] },
    { conditionType: 'or', conditions: [binary('=', id, value(3)), like(column('name'), value('%36'))] },
    { conditionType: 'not', condition: binary('>=', id, value(4)) },
    { conditionType: 'and', conditions: [] },
    { conditionType: 'or', conditions: [] },
    binary('=', column('with.dot'), value(2)),
    { conditionType: 'isNull', expr: column('quo"te\\') },
    like(column('name'), column('name')),
    anyColumn(like(placeholder, value('%yes%'))),
    anyColumn(like(placeholder, value('%12%'))),
    anyColumn(binary('=', placeholder, value('7'))),
    anyColumn({
      conditionType: 'and',
      conditions: [like(placeholder, value('%1%')), binary('=', column('odd'), value('YES'))],
    }),
  ];
  const requests = conditions.flatMap(condition => [
    ['getRows', 0, 10, condition],
    ['getRows', 5, 7, condition],
    ['getRows', 0, 1000, condition],
    ['getRows', 400, 1000, condition],
    ['getRows', 3, 20, condition, [{ uniqueName: 'name', order: 'DESC' }]],
  ]);
  await compareRequests(file, requests);
});

test('unsupported conditions are evaluated in JS', async () => {
  const file = createFile([
    { id: 1, a: { b: 5 }, toString: 'x' },
    { id: 2, a: { b: 6, toString: 1 } },
    { id: 3, a: '\ud800' },
  ]);
  const conditions = [
    binary('=', column('a.b'), value(5)),
    { conditionType: 'isNull', expr: column('constructor') },
    { conditionType: 'isNull', expr: column('__proto__') },
    { conditionType: 'exists' },
    { conditionType: 'not', condition: { conditionType: 'unknown' } },
    binary('like', column('id'), value(1)),
    binary('=', column('a'), column('a')),
    { conditionType: 'anyColumnPass', placeholderCondition: binary('=', { exprType: 'placeholder' }, value(null)) },
    { conditionType: 'isEmpty', expr: column('a') },
    { conditionType: 'in', expr: column('id') },
  ];
  await compareRequests(
    file,
    conditions.map(x => ['getRows', 0, 10, x]),
    { fallbacks: conditions.length }
  );
});

const bigRows = Array.from({ length: 30000 }, (_, id) => ({
  id,
  random: (id * 7919) % 30011,
  group: (id * 31) % 17,
  text: `text ${(id * 7919) % 30011}`,
  nullableNumber: id % 3 ? (id * 13) % 1000 : null,
  nullableText: id % 4 ? `v${(id * 7919) % 5003}` : null,
  mixed: VALUES[(id * 11) % VALUES.length],
  missing: id % 5 ? (id * 17) % 100 : undefined,
  unicode: 'žluťoučký '.repeat(id % 8) + VALUES[37 + (id % 20)],
}));

test('pages', async () => {
  const file = createFile([header, ...bigRows]);
  const pages = [
    [0, 100],
    [100, 100],
    [200, 100],
    [0, 1],
    [29950, 100],
    [29999, 1],
    [30000, 10],
    [50000, 10],
    [12345, 678],
    [0, 0],
    [5, 0],
    [0, 30000],
  ];
  await compareRequests(
    file,
    pages.map(x => ['getRows', ...x])
  );
  const condition = binary('=', column('group'), value(5));
  await compareRequests(
    file,
    pages.map(x => ['getRows', ...x, condition])
  );
  await compareRequests(
    file,
    pages.map(x => ['getRows', ...x, null, [{ uniqueName: 'random', order: 'ASC' }]])
  );
  await compareRequests(
    file,
    pages.map(x => ['getRows', ...x, condition, [{ uniqueName: 'text', order: 'ASC' }]])
  );
});

test('sorting', async () => {
  // single run of 50 000 rows in JS, where the result of JS is deterministic
  const file = createFile([header, ...bigRows]);
  const requests = [];
  for (const uniqueName of Object.keys(bigRows[0]).concat('unknown')) {
    for (const order of ['ASC', 'DESC']) requests.push(['getRows', 0, 30000, null, [{ uniqueName, order }]]);
  }
  for (const names of [
    ['group', 'text'],
    ['nullableNumber', 'nullableText'],
    ['mixed', 'group'],
    ['missing', 'mixed'],
  ]) {
    const sort = names.map((uniqueName, index) => ({ uniqueName, order: index ? 'DESC' : 'ASC' }));
    requests.push(['getRows', 0, 30000, null, sort]);
  }
  await compareRequests(file, requests);
});

test('sorting of random files', async () => {
  // the same order also for values which cannot be compared, it depends on the used algorithm
  let seed = 1;
  const random = max => (seed = (seed * 48271) % 2147483647) % max;
  for (let i = 0; i < 150; i++) {
    const values = Array.from({ length: 1 + random(8) }, () => VALUES[random(VALUES.length)]);
    const isSorted = random(3) == 0;
    const rows = Array.from({ length: random(i % 10 ? 300 : 3000) }, (_, id) => ({
      id,
      x: isSorted && random(20) ? id : values[random(values.length)],
    }));
    const order = random(2) ? 'ASC' : 'DESC';
    await compareRequests(createFile(rows), [['getRows', 0, 5000, null, [{ uniqueName: 'x', order }]]]);
  }
});

test('sorting of more runs', async () => {
  const rows = Array.from({ length: 130000 }, (_, id) => ({ id, a: (id * 7919) % 130003, b: id % 10 }));
  const file = createFile([header, ...rows]);
  // order of equal rows is random in JS, when there are more runs
  await compareRequests(file, [
    ['getRows', 0, 130000, null, [{ uniqueName: 'a', order: 'DESC' }]],
    [
      'getRows',
      0,
      130000,
      null,
      [
        { uniqueName: 'b', order: 'DESC' },
        { uniqueName: 'a', order: 'ASC' },
      ],
    ],
    ['getRows', 100, 500, binary('=', column('b'), value(3)), [{ uniqueName: 'a', order: 'ASC' }]],
  ]);
  const rust = new RustDatastore(file);
  const sorted = await rust.getRows(0, 130000, null, [{ uniqueName: 'b', order: 'ASC' }]);
  assert.deepEqual(
    sorted,
    rows.toSorted((a, b) => a.b - b.b)
  );
  assert.equal(rust.fallbacks, 0);
  await rust.dispose();
});

test('formats of files', async () => {
  const sort = [{ uniqueName: 'a', order: 'DESC' }];
  const requests = [
    ['getRows', 0, 10],
    ['getRows', 1, 10],
    ['getRows', 0, 10, binary('>', column('a'), value(1))],
    ['getRows', 0, 10, null, sort],
    ['getRows', 0, 10, binary('>', column('a'), value(1)), sort],
    ['loadFieldValues', 'a'],
  ];
  const files = {
    empty: '',
    'only line breaks': '\n\r\n\n',
    'only header': JSON.stringify(header) + '\n',
    'header without line break': JSON.stringify(header),
    'without header': '{"a":1}\n{"a":2}\n',
    'without last line break': `${JSON.stringify(header)}\n{"a":1}\n{"a":2}`,
    'one row': '{"a":5}',
    'other line breaks': '{"a":1}\r\n\r\n{"a":2}\r{"a":3}\n\n{"a":4}\n\r',
    spaces: ' { "a" : 1 } \n\t{"a":2.50}\n',
    'duplicate keys': '{"a":1,"b":3,"a":2}\n{"a":3,"\\u0061":0}\n{"\\u0061":7}\n',
    'number keys': '{"b":1,"2":2,"a":3,"1":4}\n',
    numbers: '{"a":-0}\n{"a":1.0}\n{"a":12345678901234567890}\n{"a":1E3}\n{"a":0.1e-7}\n',
    'unicode separators': '{"a":"x\u2028y"}\n{"a":"\u0085"}\n',
    'long lines': `{"a":2,"b":"${'x'.repeat(1000000)}"}\n{"a":3}\n{"b":"${'y'.repeat(300000)}","a":4}\n`,
    'header is not the first': `{"a":1}\n${JSON.stringify(header)}\n{"a":2}\n`,
    'false header': '{"a":1,"__isStreamHeader":false}\n{"a":2}\n',
  };
  for (const content of Object.values(files)) await compareRequests(createFile(content), requests);
});

test('broken files', async () => {
  const js = new JsDatastore(createFile('{"a":1}\n{"a":\n{"a":3}\n'));
  await assert.rejects(js.getRows(0, 10));
  await js.dispose();

  // rows before the broken line are read by the sidecar, others by JS with the same error or result
  const condition = binary('>=', column('a'), value(0));
  for (const broken of ['{"a":', '{"a":1}}', 'x', "{'a':1}", '   ', '\ufeff{"a":1}', '{"a":01}', '{"a":"\t"}']) {
    const file = createFile(`{"a":1}\n{"a":2}\n${broken}\n{"a":4}\n`);
    const requests = [
      ['getRows', 0, 2],
      ['getRows', 3, 10],
      ['getRows', 0, 1, condition],
      ['getRows', 0, 10],
      ['getRows', 2, 10],
      ['getRows', 0, 10, condition],
    ];
    await compareRequests(file, requests, { fallbacks: 3 });
    await compareRequests(file, [['getRows', 0, 10, null, [{ uniqueName: 'a', order: 'DESC' }]]], { fallbacks: 1 });
    await compareRequests(file, [['loadFieldValues', 'a']], { fallbacks: 1 });
  }
  await compareRequests(
    createFile('{"a":\n{"a":1}\n'),
    [
      ['getRows', 0, 1],
      ['getRows', 1, 1],
    ],
    { fallbacks: 2 }
  );

  // valid JSON, but not objects
  const file = createFile('{"a":1}\n5\nnull\n[1]\n"text"\n');
  await compareRequests(file, [
    ['getRows', 0, 2],
    ['getRows', 3, 10],
  ]);
  await compareRequests(
    file,
    [
      // null is handled as the end of the file
      ['getRows', 0, 10],
      ['getRows', 0, 10, condition],
      ['loadFieldValues', 'a'],
    ],
    { fallbacks: 3 }
  );
  const invalidText = createFile(Buffer.from([...Buffer.from('{"a":"'), 0xff, ...Buffer.from('"}\n')]));
  await compareRequests(
    invalidText,
    [
      ['getRows', 0, 10],
      ['getRows', 0, 9, condition],
    ],
    { fallbacks: 2 }
  );
});

test('missing file', async () => {
  const datastore = new RustDatastore(path.join(directory, 'missing.jsonl'));
  assert.equal(await datastore._requestNative({ msgtype: 'getRows', offset: 0, limit: 1 }), undefined);
});

test('formatter function', async () => {
  const file = createFile([header, ...bigRows.slice(0, 1000)]);
  const formatter = row => ({ id: -row.id, formatted: `${row.text}!` });
  await compareRequests(
    file,
    [
      ['getRows', 0, 10],
      ['getRows', 990, 100],
      ['getRows', 0, 10, null, [{ uniqueName: 'random', order: 'ASC' }]],
      // these use formatted rows, the sidecar isn't asked
      ['getRows', 0, 10, like(column('formatted'), value('%9!'))],
      ['loadFieldValues', 'formatted'],
    ],
    { formatter }
  );
  await compareRequests(file, [['getRows', 0, 10]], { formatter: row => (row.id == 5 ? null : row) });
});

test('field values', async () => {
  const file = createFile([header, ...bigRows]);
  const fields = Object.keys(bigRows[0]).concat('unknown');
  await compareRequests(
    file,
    fields.map(x => ['loadFieldValues', x])
  );
  await compareRequests(file, [
    ['loadFieldValues', 'text', 'text 12'],
    ['loadFieldValues', 'text', 'Text 299'],
    ['loadFieldValues', 'text', '1 2 3, 77 text'],
    ['loadFieldValues', 'text', ' , '],
    ['loadFieldValues', 'nullableText', 'v99'],
    ['loadFieldValues', 'unicode', 'ŽLUŤ abc'],
    ['loadFieldValues', 'unicode', 'nothing'],
    ['loadFieldValues', 'unknown', 'nothing'],
  ]);
  // only capitals are found and numbers cannot be searched
  const requests = [
    ['loadFieldValues', 'text', 'T'],
    ['loadFieldValues', 'id', '1'],
    ['loadFieldValues', 'toString'],
  ];
  await compareRequests(file, requests, { fallbacks: 3 });
});

test('growing file', async () => {
  const file = createFile([header]);
  const js = new JsDatastore(file);
  const rust = new RustDatastore(file);
  const condition = binary('=', column('group'), value(3));
  const sort = [{ uniqueName: 'random', order: 'ASC' }];
  let written = 0;
  for (let step = 0; step < 40; step++) {
    const rows = bigRows.slice(written, written + 1 + ((step * 97) % 400));
    const text = rows.map(x => JSON.stringify(x) + '\n').join('');
    // some rows are written by parts, frontend is notified after whole rows
    const middle = Math.floor(text.length / 2);
    fs.appendFileSync(file, text.slice(0, middle));
    if (step % 3 == 1) await rust.getRows(0, 1);
    if (step % 5 == 1) await rust.getRows(0, 1, null, sort);
    fs.appendFileSync(file, text.slice(middle));
    written += rows.length;
    await js.notifyChanged();
    await rust.notifyChanged();
    for (const args of [
      [0, 100],
      [written - 50 > 0 ? written - 50 : 0, 100],
      [0, 1000, condition],
      [5, 20, condition],
    ]) {
      assert.deepEqual(await rust.getRows(...args), await js.getRows(...args), `step ${step} ${JSON.stringify(args)}`);
    }
    // sorted copy is never updated in JS
    const fresh = new JsDatastore(file);
    assert.deepEqual(await rust.getRows(0, 10000, null, sort), await fresh.getRows(0, 10000, null, sort));
    await fresh.dispose();
  }
  assert.equal(rust.fallbacks, 0);
  await js.dispose();
  await rust.dispose();
});

test('replaced file', async () => {
  const file = createFile([{ a: 1 }, { a: 2 }]);
  const rust = new RustDatastore(file);
  const condition = binary('>', column('a'), value(1));
  const sort = [{ uniqueName: 'a', order: 'DESC' }];
  let previous = [{ a: 1 }, { a: 2 }];
  // the same size, bigger, smaller, with a header
  for (const rows of [
    [{ a: 3 }, { a: 1 }],
    [{ a: 3 }, { a: 1 }, { a: 5 }],
    [{ a: 9 }],
    [header, { a: 1 }, { a: 4 }],
    [],
  ]) {
    const check = async expected => {
      const data = expected.filter(x => !x.__isStreamHeader);
      assert.deepEqual(await rust.getRows(0, 10), data);
      assert.deepEqual(
        await rust.getRows(0, 10, condition),
        data.filter(x => x.a > 1)
      );
      assert.deepEqual(
        await rust.getRows(0, 10, null, sort),
        data.toSorted((x, y) => y.a - x.a)
      );
    };
    await check(previous);
    fs.writeFileSync(file, rows.map(x => JSON.stringify(x) + '\n').join(''));
    await check(rows);
    previous = rows;
  }
  assert.equal(rust.fallbacks, 0);
  await rust.dispose();
});

test('concurrent requests', async () => {
  const files = [createFile([header, ...bigRows]), createFile(bigRows.slice(5000))];
  const condition = like(column('text'), value('%77%'));
  const requests = [];
  for (let i = 0; i < 60; i++) {
    const sort = i % 3 ? [{ uniqueName: ['random', 'group', 'nullableText'][(i % 4) % 3], order: 'ASC' }] : null;
    requests.push([(i * 997) % 25000, 50, i % 2 ? condition : null, sort]);
  }
  const run = async datastores => {
    const res = await Promise.all(requests.map((args, i) => datastores[i % 2].getRows(...args)));
    return res;
  };
  const js = files.map(x => new JsDatastore(x));
  const rust = files.map(x => new RustDatastore(x));
  assert.deepEqual(await run(rust), await run(js));
  assert.deepEqual(
    rust.map(x => x.fallbacks),
    [0, 0]
  );
  for (const datastore of [...js, ...rust]) await datastore.dispose();
});

test('temporary files are deleted', async () => {
  const jsldir = apiRequire('utility/directories').jsldir();
  const before = fs.readdirSync(jsldir);
  const rust = new RustDatastore(createFile(bigRows));
  await rust.getRows(0, 10, null, [{ uniqueName: 'random', order: 'ASC' }]);
  assert.equal(fs.readdirSync(jsldir).length, before.length + 1);
  await rust.dispose();
  assert.deepEqual(fs.readdirSync(jsldir), before);
});

test('saving of changes', async () => {
  const structure = { pureName: 't', columns: [{ columnName: 'id', pairingId: 'x' }] };
  const rows = bigRows.slice(0, 5000);
  const files = [
    createFile([header, ...rows]),
    createFile([{ ...header, __isDynamicStructure: true }, ...rows]),
    createFile([{ ...header, __isDynamicStructure: true, __keepDynamicStreamHeader: true }, ...rows]),
    createFile(rows),
    createFile([header]),
    createFile(''),
    createFile('{"b":1.0,"2":-0,"a":"\\u0061\\ud800/","1":[ 1e3 ],"b":2}\r\n\n{"a":1}'),
  ];
  const changeSets = [
    { updates: [], deletes: [], inserts: [] },
    { updates: [], deletes: [], inserts: [], structure },
    {
      updates: [
        { existingRowIndex: 0, fields: { id: 'new', 5: 'number key', added: null } },
        { existingRowIndex: 1, fields: { id: { $$undefined$$: true } } },
        { existingRowIndex: 4999, fields: { text: 'line\nbreak \u2028' } },
        { existingRowIndex: 4998, document: { replaced: true } },
        { existingRowIndex: 4998, fields: { ignored: true } },
        { existingRowIndex: 7, fields: { deleted: true } },
        { existingRowIndex: 100000, fields: { missing: true } },
      ],
      deletes: [{ existingRowIndex: 7 }, { existingRowIndex: 8 }, { existingRowIndex: 9 }],
      inserts: [{ fields: { a: 1 } }, { document: { b: 1, a: 2 }, fields: { a: 3 } }, {}],
      structure,
    },
    {
      updates: Array.from({ length: 300 }, (_, i) => ({ existingRowIndex: i * 13, fields: { id: i } })),
      deletes: Array.from({ length: 300 }, (_, i) => ({ existingRowIndex: i * 11 })),
      inserts: [],
    },
  ];
  const saveJs = async (fileName, target, changeSet) => {
    const reader = await shell.modifyJsonLinesReader({ fileName, changeSet });
    await shell.copyStream(reader, await shell.jsonLinesWriter({ fileName: target }));
  };
  const expectedFile = path.join(directory, 'expected.jsonl');
  const actualFile = path.join(directory, 'actual.jsonl');
  for (const [fileIndex, file] of files.entries()) {
    for (const [index, changeSet] of changeSets.entries()) {
      await saveJs(file, expectedFile, changeSet);
      assert.equal(await modifyJslFile(file, actualFile, changeSet), true, `file ${fileIndex}, changes ${index}`);
      const [actual, expected] = [actualFile, expectedFile].map(x => fs.readFileSync(x, 'utf-8'));
      assert.ok(actual == expected, `file ${fileIndex}, changes ${index}`);
    }
  }

  const empty = changeSets[0];
  const isRefused = async (file, target, changeSet) =>
    assert.equal(await modifyJslFile(file, target, changeSet), false);
  await isRefused(files[0], actualFile, null);
  await isRefused(files[0], files[0], empty);
  await isRefused(files[0], actualFile, { ...empty, dataUpdateCommands: [{ type: 'renameField' }] });
  await isRefused(files[0], actualFile, { ...empty, deletes: [{ existingRowIndex: '1' }] });
  await isRefused(createFile('{"a":1}\n{"a":\n'), actualFile, empty);
  await isRefused(createFile([{ a: 1 }, header, { a: 2 }]), actualFile, empty);
  await isRefused(createFile('5\n'), actualFile, empty);
});

test('fallback after a crash', async () => {
  const script = `
    const { apiRequire } = require(${JSON.stringify(path.join(__dirname, 'harness'))});
    const { execFileSync } = require('child_process');
    const JsonLinesDatastore = apiRequire('utility/JsonLinesDatastore');
    const sort = [{ uniqueName: 'random', order: 'ASC' }];
    (async () => {
      const datastore = new JsonLinesDatastore(process.argv[1]);
      const res = [];
      for (let i = 0; i < 6; i++) {
        const promises = [datastore.getRows(i, 2, null, sort), datastore.getRows(29000, 1)];
        let pids = [];
        try {
          pids = execFileSync('pgrep', ['-P', process.pid, '-f', 'jslProcess'], { encoding: 'utf-8' }).trim().split('\\n');
        } catch {}
        pids.forEach(pid => process.kill(Number(pid), 'SIGKILL'));
        res.push({ killed: pids.length, rows: (await Promise.all(promises)).flat().map(x => x.random) });
        // responses can be received before the exit, next requests would be then sent to the dead process
        await new Promise(resolve => setTimeout(resolve, 300));
      }
      await datastore.dispose();
      console.log('RESULT ' + JSON.stringify(res));
    })();`;
  const file = createFile([header, ...bigRows]);
  const run = binary => {
    const env = { ...process.env, DBGATE_RUST_SIDECAR: binary };
    const { stdout, stderr } = spawnSync(process.execPath, ['-e', script, file], { env, encoding: 'utf-8' });
    const line = stdout.split('\n').find(x => x.startsWith('RESULT '));
    assert.ok(line, stdout + stderr);
    return JSON.parse(line.substring(7));
  };
  const expected = Array.from({ length: 6 }, (_, i) => [i, i + 1, bigRows[29000].random]);
  const crashed = run(process.env.DBGATE_RUST_SIDECAR);
  assert.deepEqual(
    crashed.map(x => x.rows),
    expected
  );
  // it is not started again after repeated failures
  assert.deepEqual(
    crashed.map(x => x.killed),
    [1, 1, 1, 0, 0, 0]
  );
  const missing = run(path.join(directory, 'missing-binary'));
  assert.deepEqual(
    missing.map(x => x.rows),
    expected
  );
  // the script finished, so the idle process doesn't keep its parent running
});

test('controller', async () => {
  const jsldata = apiRequire('controllers/jsldata');
  const jsldir = apiRequire('utility/directories').jsldir();
  const jslid = 'jsl-test-controller';
  fs.copyFileSync(createFile([header, ...bigRows]), path.join(jsldir, `${jslid}.jsonl`));
  const filters = binary('=', column('group'), value(5));
  const sort = [{ uniqueName: 'random', order: 'DESC' }];
  const expected = bigRows.filter(x => evaluateCondition(filters, x)).toSorted((a, b) => b.random - a.random);
  const rows = await jsldata.getRows({ jslid, offset: 10, limit: 20, filters, sort });
  assert.deepEqual(rows, JSON.parse(JSON.stringify(expected.slice(10, 30))));
  const values = await jsldata.loadFieldValues({ jslid, field: 'group' });
  assert.equal(values.length, 17);
  await jsldata.closeDataStore(jslid);
  assert.equal(await requestJsl({ msgtype: 'unknown', datastore: 'x', file: 'x' }), null);
});

test('changes of archive files', async () => {
  const archive = apiRequire('controllers/archive');
  const folder = path.join(apiRequire('utility/directories').archivedir(), 'default');
  fs.mkdirSync(folder, { recursive: true });
  const changeSet = {
    updates: [{ existingRowIndex: 1, fields: { text: 'changed' } }],
    deletes: [{ existingRowIndex: 0 }],
    inserts: [{ fields: { id: 'new' } }],
  };
  const sidecar = process.env.DBGATE_RUST_SIDECAR;
  const results = [];
  try {
    for (const implementation of ['', sidecar]) {
      process.env.DBGATE_RUST_SIDECAR = implementation;
      fs.copyFileSync(createFile([header, ...bigRows.slice(0, 100)]), path.join(folder, 'source.jsonl'));
      const jslid = 'archive://default/source';
      assert.equal(await archive.saveJslData({ folder: 'default', file: 'target', jslid, changeSet }), true);
      assert.equal(await archive.modifyFile({ folder: 'default', file: 'source', changeSet }), true);
      results.push(['source', 'target'].map(x => fs.readFileSync(path.join(folder, `${x}.jsonl`), 'utf-8')));
    }
  } finally {
    process.env.DBGATE_RUST_SIDECAR = sidecar;
  }
  assert.deepEqual(results[1], results[0]);
  assert.ok(results[0][0].includes('changed'));
});
