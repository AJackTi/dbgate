// Import and export of XML, JSON, DBF, XLSX and changed JSON lines: results of the sidecar must be the same as from the
// JS implementation. No database server is needed.
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { fork } = require('child_process');
const { sqlite, childEnv, root } = require('./harness');

const pluginRequire = (plugin, name) =>
  require(require.resolve(name, { paths: [path.join(root, `plugins/dbgate-plugin-${plugin}`)] }));
const { DBFFile } = pluginRequire('dbf', 'dbffile');
const xlsx = pluginRequire('excel', 'xlsx');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-formats-'));
const file = name => path.join(directory, name);

class Runner {
  constructor(implementation, name = implementation, extraEnv = {}) {
    const env = {
      ...childEnv,
      WORKSPACE_DIR: file(`workspace-${name}`),
      TMPDIR: file(`tmp-${name}`),
      ALLOW_CONNECTION_FROM_ENV_VARIABLES: '1',
      TEST_PLUGINS: 'xml,dbf,excel',
      ...extraEnv,
    };
    fs.mkdirSync(env.WORKSPACE_DIR, { recursive: true });
    fs.mkdirSync(env.TMPDIR, { recursive: true });
    if (implementation == 'js') delete env.DBGATE_RUST_SIDECAR;
    this.implementation = implementation;
    this.temporaryDirectory = env.TMPDIR;
    this.child = fork(
      path.join(__dirname, 'copyRunner.js'),
      ['--is-forked-api', '--plugins-dir', path.join(root, 'plugins')],
      { env, stdio: ['ignore', 'ignore', process.env.TEST_VERBOSE ? 'inherit' : 'ignore', 'ipc'] }
    );
    this.waiting = {};
    this.lastId = 0;
    this.child.on('message', ({ id, result }) => this.waiting[id]?.resolve(result));
    this.exited = new Promise(resolve => this.child.on('exit', resolve));
    this.exited.then(code => {
      for (const { reject } of Object.values(this.waiting)) reject(new Error(`Runner exited with code ${code}`));
    });
    this.ready = this.wait('ready');
    this.ready.catch(() => {});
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
    const timeout = () => this.waiting[id].reject(new Error(`Timeout (${this.implementation})`));
    const timer = setTimeout(timeout, 15000);
    return this.wait(id).finally(() => clearTimeout(timer));
  }
}

const runners = {};
function startRunners() {
  runners.js = new Runner('js');
  runners.rust = new Runner('rust');
}
async function stopRunners() {
  // files are removed when exiting normally
  Object.values(runners).forEach(x => x.child.disconnect());
  await Promise.all(Object.values(runners).map(x => x.exited));
}
before(startRunners);
after(async () => {
  await stopRunners();
  assert.deepEqual(
    fs.readdirSync(runners.rust.temporaryDirectory).filter(x => x.endsWith('.xml')),
    []
  );
  fs.rmSync(directory, { recursive: true });
});

const options = { progressName: 'job' };

const lastValue = (messages, name) => messages.filter(x => x[name] != null).at(-1)?.[name];
const getSummary = messages => ({
  statuses: messages.filter(x => x.status).map(x => [x.status, x.errorMessage]),
  readRowCount: lastValue(messages, 'readRowCount'),
  errors: messages.filter(x => x.copyStreamError).map(x => x.copyStreamError.message),
});

let lastDirectory = 0;
/** Runs the job by both implementations. `%` in names of files is replaced by a directory of the implementation. */
async function compare(job, extension, { sidecars = 1, refusals = 0, checkMessages = true, pair = runners } = {}) {
  const id = ++lastDirectory;
  const run = async name => {
    const target = file(`${name}-${id}`);
    fs.mkdirSync(target);
    const fileName = path.join(target, `output.${extension}`);
    const addFile = ([functionName, props]) => [functionName, { fileName, ...props }];
    const more = job.more?.map(x => ({ ...x, writer: addFile(x.writer) }));
    const result = await pair[name].run({ options, ...job, more, writer: addFile(job.writer) });
    return { result, content: fs.existsSync(fileName) ? fs.readFileSync(fileName) : null };
  };
  const [js, rust] = await Promise.all([run('js'), run('rust')]);
  const { error } = js.result;
  assert.equal(rust.result.error?.message, error?.message);
  assert.equal(rust.result.error?.code, error?.code);
  if (error?.isCrash) {
    // the script crashes in JS, the error is reported by the sidecar
    assert.deepEqual(getSummary(rust.result.messages).errors, [error.message]);
  } else if (error) {
    assert.deepEqual(getSummary(rust.result.messages).errors, getSummary(js.result.messages).errors);
  } else if (checkMessages) {
    assert.deepEqual(getSummary(rust.result.messages), getSummary(js.result.messages));
  }
  assert.equal(rust.result.sidecars, sidecars, 'number of sidecar processes');
  if (refusals != null) assert.equal(rust.result.refusals, refusals, 'number of refused jobs');
  // content is not flushed in the same moment when copying fails
  if (error) return { error };
  if (!js.content?.equals(rust.content ?? Buffer.alloc(0))) {
    assert.equal(rust.content?.toString(), js.content?.toString());
  }
  fs.rmSync(file(`js-${id}`), { recursive: true });
  fs.rmSync(file(`rust-${id}`), { recursive: true });
  return { content: js.content, text: js.content?.toString() };
}

function writeFile(name, content) {
  fs.writeFileSync(file(name), content);
  return file(name);
}

function createRandom(first) {
  let seed = first;
  return limit => {
    seed = (seed * 48271) % 2147483647;
    return seed % limit;
  };
}

/** Compares random files created from parts, some of them have to be valid. */
async function compareRandomFiles({ parts, count, maxLength, prefixes = [''], suffix = '', getReader, extension }) {
  const random = createRandom(7);
  let errors = 0;
  for (let i = 0; i < count; i += 1) {
    const text = Array.from({ length: 1 + random(maxLength) }, () => parts[random(parts.length)]).join('');
    const content = prefixes[random(prefixes.length)] + text + (random(4) ? suffix : '');
    const fileName = writeFile(`random.${extension}`, content);
    const res = await compare({ reader: getReader(fileName, random), writer: ['jsonLinesWriter', {}] }, 'jsonl', {
      checkMessages: false,
      refusals: null,
    }).catch(err => {
      throw new Error(`${JSON.stringify(content)}: ${err.message}`);
    });
    if (res.error) errors += 1;
  }
  assert.ok(errors > count / 20 && errors < count * 0.95, `${errors} errors`);
}

const header = (properties = {}) => ({ __isStreamHeader: true, ...properties });
const jsonLines = rows => rows.map(x => JSON.stringify(x) + '\n').join('');
const LONG_TEXT = 'long <text> & "é" 😀 '.repeat(20000);

const ROWS = [
  { id: 1, name: 'simple', price: 1.5, flag: true },
  { id: 2, name: `<a href="x">&amp; 'y'</a>`, price: null, flag: false },
  { id: 3, name: ' line\nbreak\r\n\t\u0001\u000b\u001f \u007f\u0085\u2028\ufeff é 😀 ', price: { $decimal: '10.50' } },
  { id: { $bigint: '9223372036854775807' }, name: '', price: 1e21, flag: 0 },
  { id: { $bigint: '-999999999999999' }, name: '_x000D_ \r', price: -1.5e-9, flag: '=1+1' },
  { id: -0.0000001, name: { nested: [1, { a: null }], text: 'x"y' }, price: 12345678901234567890 },
  { id: 5, name: { $binary: { base64: 'AAH/' } }, price: { $binary: { base64: '' } }, extra: 'x' },
  {},
  { price: null },
  { id: 'last\n', name: '\u00a0nbsp', 20: 'x', 3: 'y' },
];
const LIST_ROWS = [{ id: [1, 'a<', null, [2, { a: 1 }]], name: { $binary: { base64: 'AAH/' } } }];

/** Targets of all kinds, values are kept in different ways in them. */
const WRITERS = [
  ['jsonLinesWriter', {}, 'jsonl'],
  ['jsonWriter', {}, 'json'],
  ['csv.writer', {}, 'csv'],
  ['sqlDataWriter', { dataName: 't' }, 'sql'],
  ['xml.writer', {}, 'xml'],
];

const columns = [
  { src: 'name', dst: 'renamed' },
  { src: 'missing', dst: 'empty' },
  { src: 'id', dst: '1' },
];

/** The same source is written to all formats. */
async function compareWriters(reader, props = {}) {
  let result;
  for (const [functionName, writerProps, extension] of WRITERS) {
    const job = { reader, writer: [functionName, writerProps] };
    const res = await compare(job, extension, props);
    result ??= res;
    await compare({ ...job, options: { ...options, columns } }, extension, props);
  }
  return result;
}

describe('XML writer', () => {
  const run = (content, props = {}, extra = {}, checks = {}) => {
    const reader = ['jsonLinesReader', { fileName: writeFile('source.jsonl', content) }];
    return compare({ reader, writer: ['xml.writer', props], ...extra }, 'xml', checks);
  };

  test('values', async () => {
    const { text } = await run(jsonLines([...ROWS, ...LIST_ROWS]));
    assert.ok(text.includes('<name>&lt;a href=&quot;x&quot;&gt;&amp;amp; &apos;y&apos;&lt;/a&gt;</name>'));
    assert.ok(text.includes('<name>0x0001FF</name>'));
    await run(jsonLines(['_-8 !=AAAA', 'éA', 'QQ', 'Q'].map(base64 => ({ a: { $binary: { base64 } } }))));
    await run(jsonLines([...ROWS, ...LIST_ROWS]), {}, { options: { ...options, columns } });
  });

  test('names of elements', async () => {
    const rows = [{ 'a b': 1, '<x>': 2, '': 3, 'é"': 4, 5: 5 }];
    await run(jsonLines(rows), { itemElementName: 'item', rootElementName: 'röot' });
    await run(jsonLines(rows), { itemElementName: '', rootElementName: null });
  });

  test('headers and empty files', async () => {
    const columnHeader = header({ columns: [{ columnName: 'id' }] });
    await run(jsonLines([columnHeader, ROWS[0], columnHeader, ROWS[1]]));
    await run(jsonLines([columnHeader]));
    await run('');
  });

  test('JS implementation is used for other encodings', () =>
    run(jsonLines(ROWS), { encoding: 'latin1' }, {}, { sidecars: 0 }));

  test('directory does not exist', async () => {
    const fileName = file('no-directory/x.xml');
    const { error } = await run(jsonLines(ROWS), { fileName }, {}, { sidecars: 0 });
    assert.equal(error.code, 'ENOENT');
  });
});

describe('XML reader', () => {
  const read = (content, props = {}) => ['xml.reader', { fileName: writeFile('source.xml', content), ...props }];
  const toJson = (content, props = {}, checks = {}) =>
    compare({ reader: read(content, props), writer: ['jsonLinesWriter', {}] }, 'jsonl', checks);

  test('documents', async () => {
    const documents = [
      '<root>\n<row>\n<id>1</id>\n<name>a &lt; b</name>\n</row>\n<row><id/><name></name></row></root>',
      '<?xml version="1.0" encoding="utf-8"?>\n<!-- comment <row><id>0</id></row> -->\n<root><row id="1" x="a&quot;">text</row></root>',
      '<root><a><id>1</id></a><b><id>2</id></b><a k="1"/><a/></root>',
      '<root><row><id><![CDATA[a <b> ]] c]]></id><n>x<![CDATA[y]]>z</n></row></root>',
      '<root><row><a><b><c>1</c></b>2</a></row></root>',
      '<root><row><2>b</2><1>a</1><b>1</b><b>2</b><$text>x</$text></row></root>'.replaceAll('$text', 'text'),
      '<root><row><__proto__>1</__proto__><a>1</a></row><row __proto__="1"/></root>',
      '<root><row  a="1"\n b="2"\tc = "3" d=\'4\' é="5" ü="6">\u00a0 x \ufeff</row></root>',
      '<root><row><a>1</a></row><row><a>2</a>',
      '\ufeff<root><row>\u0085é 😀</row></root>',
      'no document',
      '',
    ];
    for (const document of documents) {
      await toJson(document);
      await toJson(document, { itemElementName: 'a' });
      await compareWriters(read(document));
    }
    await toJson('<root><row><id>1</id></row></root>', { encoding: 'latin1' }, { sidecars: 0 });
    await toJson(Buffer.concat([Buffer.from('<r><a>'), Buffer.from([0xff, 0xe2, 0x82]), Buffer.from('</a></r>')]));
  });

  test('exported file', async () => {
    const source = ['jsonLinesReader', { fileName: writeFile('exported.jsonl', jsonLines(ROWS)) }];
    const { content } = await compare({ reader: source, writer: ['xml.writer', {}] }, 'xml');
    await compareWriters(read(content));
  });

  test('errors', async () => {
    const documents = [
      '<!DOCTYPE html>\n<root><row><a>1</a></row></root>',
      '<root><row><é>1</é></row></root>',
      '<?é?><root/>',
      '<root><row><a>1</a></row></root></row>',
      `<root><row>${'x'.repeat(1024 * 1024)}</row></root>`,
      `<root><row a="${'😀'.repeat(512 * 1024)}"/></root>`,
    ];
    for (const document of documents) {
      const { error } = await toJson(document);
      assert.ok(error, document.slice(0, 50));
    }
    assert.equal((await toJson(`<root><row>${'x'.repeat(1024 * 1024 - 2)}</row></root>`)).error, undefined);
    const reader = ['xml.reader', { fileName: file('not-existing.xml') }];
    await compare({ reader, writer: ['jsonLinesWriter', {}] }, 'jsonl', { sidecars: 0 });
  });

  test('file longer than buffers', async () => {
    const row = id => `<row id="${id}"><n>é${'😀'.repeat(id % 40)}</n><![CDATA[x]${id}]]><!-- - ${id} --></row>\n`;
    await toJson(`<root>${Array.from({ length: 30000 }, (_, id) => row(id)).join('')}</root>`);
    await toJson(`<root><row>${LONG_TEXT.slice(0, 200000).replaceAll('<', '')}</row></root>`);
  });

  test('random files', async () => {
    const parts =
      '<a>|</a>|<a>|</a>|<b>|</b>|<b>|</b>|x|x| |<|>|/|!|-|[|]|?|é|<a/>|<b k="1"/>|<!--|-->|<![CDATA[|]]>| k="v"|"|=|\n';
    await compareRandomFiles({
      parts: [...parts.split('|'), '😀'],
      count: 1200,
      maxLength: 12,
      prefixes: ['', '<r>', '<r><a>', '<r><a><b>1</b>'],
      getReader: (fileName, random) => ['xml.reader', { fileName, itemElementName: random(4) ? undefined : 'b' }],
      extension: 'xml',
    });
  });
});

describe('JSON reader', () => {
  const read = (content, props = {}) => ['jsonReader', { fileName: writeFile('source.json', content), ...props }];
  const toJson = (content, props = {}, checks = {}) =>
    compare({ reader: read(content, props), writer: ['jsonLinesWriter', {}] }, 'jsonl', checks);

  test('arrays', async () => {
    const text = JSON.stringify(ROWS);
    await compareWriters(read(text));
    await compareWriters(read(JSON.stringify([...ROWS, ...LIST_ROWS], null, 2), { jsonStyle: 'array' }));
    for (const limitRows of [0, 1, 3, 100, -1]) await toJson(text, { limitRows }, { sidecars: limitRows < 0 ? 0 : 1 });
    await toJson('[]');
    await toJson(' \r\n\t[ { } ,\n{ "a" : 1.0 , "a":-0, "b":1e400,"1":"\\u0041\\/\\ud83d\\ude00\\ud800" } ] \n');
    await toJson(JSON.stringify([header({ columns: [{ columnName: 'id' }] }), ROWS[0]]));
    await toJson(Buffer.concat([Buffer.from('[{"a":"'), Buffer.from([0xff, 0xe2, 0x82]), Buffer.from('"}]')]));
    await toJson(text, { encoding: 'latin1' }, { sidecars: 0 });
  });

  test('objects', async () => {
    const object = { a: { x: 1 }, 'b"\n': { _key: 'replaced', y: 2 }, 5: { z: 3, 1: 'one' }, '': {} };
    const text = JSON.stringify(object);
    await compareWriters(read(text, { jsonStyle: 'object' }));
    for (const keyField of ['id', '', 'x', '0', 'a.b', null]) await toJson(text, { jsonStyle: 'object', keyField });
    const values = JSON.stringify({ a: 'xé😀\n"', b: [1, [2], { c: 3 }], c: null, d: 12, e: true, f: '', a2: {} });
    await toJson(values, { jsonStyle: 'object' });
    await toJson('{"a":{"x":1},"a":{"x":2}}', { jsonStyle: 'object', limitRows: 1 });
    await toJson('{}', { jsonStyle: 'object' });
  });

  test('root field', async () => {
    const rows = [{ x: 1 }, { x: { data: [1] } }];
    const document = { info: { data: 1 }, data: rows, 'a.b': rows, nested: { list: rows, data: {} }, list: [[], rows] };
    const text = JSON.stringify(document);
    for (const rootField of ['data', 'a.b', 'nested.list', 'missing', 'list.1', 'info', 'nested', 'dat', '']) {
      const isFallback = ['info', 'nested', ''].includes(rootField);
      const props = isFallback ? { refusals: 1, checkMessages: false } : {};
      await toJson(text, { rootField }, props);
    }
    await toJson('{"data":{"a":{"x":1}},"data":{"b":{"x":2}}}', { jsonStyle: 'object', rootField: 'data' });
    await toJson('{"a":{"data":[{"x":1}]},"a":{"data":[{"x":2}]}}', { rootField: 'a.data' });
  });

  test('wrong types', async () => {
    // JS implementation is started by the sidecar when it finds out the type
    const props = { refusals: 1 };
    for (const text of ['{"a":1}', '1', '"x"', 'null', '', '  ', '[1]', '["a"]', '[[1]]'])
      await toJson(text, {}, props);
    for (const text of ['[1]', '1', '']) await toJson(text, { jsonStyle: 'object' }, props);
  });

  test('errors', async () => {
    const texts = [
      '[{"a":1}',
      '[{"a":1},]',
      '[{"a":1} {"a":2}]',
      '[{"a":1}}',
      '[{"a":01}]',
      '[{"a":1},{a:1}]',
      '\ufeff[{"a":1}]',
      '[{"a":1}] x',
      '[{"a":1}][{"a":2}]',
      '[{"a":"\t"}]',
      '[{"a":tru}]',
      '[{"a":"\\x"}]',
      `[${JSON.stringify({ a: LONG_TEXT })},{"b":nul}]`,
    ];
    for (const text of texts) {
      const refusals = text[0] == '[' ? 0 : 1;
      assert.ok((await toJson(text, {}, { refusals })).error, text.slice(0, 100));
    }
    for (const text of ['{"a":{}', '{"a":{},}', '{"a" {}}', '{a:{}}', '{"a":{}]', '{"a":{},"b"}']) {
      assert.ok((await toJson(text, { jsonStyle: 'object' })).error, text);
    }
    const reader = ['jsonReader', { fileName: file('not-existing.json') }];
    await compare({ reader, writer: ['jsonLinesWriter', {}] }, 'jsonl', { sidecars: 0 });
  });

  test('file longer than buffers', async () => {
    const rows = Array.from({ length: 30000 }, (_, id) => ({ id, name: `é${'\\"😀'.repeat(id % 30)}`, list: [[id]] }));
    await toJson(JSON.stringify([...rows, { text: LONG_TEXT }, ...rows.slice(0, 10)]));
    await toJson(JSON.stringify({ data: Object.fromEntries(rows.map(x => [`k${x.id}`, x])) }, null, 1), {
      jsonStyle: 'object',
      rootField: 'data',
    });
  });

  test('random files', async () => {
    const rows = [',{"b":[1,{}]}', ', {"a":null}\n', ',{"a":"é😀","b":{"x":[]}}'];
    const others = ['{', '}', '[', ']', ',', ':', '"a"', '1', '-', '{"a":1}', ',"b":{}', '\t'];
    const parts = [...rows, ...rows, ...rows, ...rows, ...rows, ...rows, ...others];
    const getReader = (fileName, random) => {
      const props = { jsonStyle: random(8) ? 'array' : 'object', rootField: random(8) ? undefined : 'a' };
      return ['jsonReader', { fileName, ...props }];
    };
    const valid = '[{"a":1}';
    const prefixes = [valid, valid, valid, valid, valid, '', '[', '{"a":{}', '{"a":['];
    await compareRandomFiles({ parts, count: 1200, maxLength: 4, prefixes, suffix: ']', getReader, extension: 'json' });
  });
});

describe('modified JSON lines', () => {
  const run = (content, props, checks = {}, writer = ['jsonLinesWriter', {}]) => {
    const reader = ['modifyJsonLinesReader', { fileName: writeFile('modified.jsonl', content), ...props }];
    return compare({ reader, writer }, 'txt', checks);
  };
  const columnHeader = header({ columns: [{ columnName: 'id' }] });
  const emptyChanges = { inserts: [], updates: [], deletes: [] };
  const structure = { pureName: 'x', columns: [{ columnName: 'id', pairingId: 'p' }], pairingId: 'q' };

  test('change sets', async () => {
    const removed = { $$undefined$$: true };
    const changeSet = {
      deletes: [{ existingRowIndex: 1 }, { existingRowIndex: 4 }, { existingRowIndex: 5 }, { existingRowIndex: 1 }],
      updates: [
        { existingRowIndex: 0, fields: { name: 'new', id: removed, 1: 'one' } },
        { existingRowIndex: 0, fields: { name: 'ignored' } },
        { existingRowIndex: 2, document: { whole: 'document', x: removed } },
        { existingRowIndex: 3, fields: { constructor: 1, flag: { $$undefined$$: 0 } } },
        { existingRowIndex: 4, fields: { undeleted: 1, y: removed } },
        { existingRowIndex: 5, document: { undeleted: 2 } },
        { existingRowIndex: 6 },
      ],
      inserts: [{ document: { a: 1, b: 2 }, fields: { b: 3 } }, { fields: { c: 1 } }, {}],
    };
    for (const rows of [ROWS, [columnHeader, ...ROWS], [ROWS[0], columnHeader, ...ROWS], [], [columnHeader]]) {
      const text = jsonLines(rows);
      for (const props of [{}, { limitRows: 3 }]) {
        await run(text, { ...props, changeSet });
        await run(text, { ...props, changeSet: { ...changeSet, structure } });
        await run(text, { ...props, changeSet: emptyChanges });
        await run(text, { ...props, changeSet }, {}, ['xml.writer', {}]);
      }
    }
    const invalid = await run('{"a":1}\n{"a":}\n', { changeSet });
    assert.ok(invalid.error);
  });

  test('merged rows', async () => {
    const text = jsonLines([columnHeader, ...ROWS]);
    const mergedRows = [{ id: 1, name: 'merged' }, { id: 77 }];
    await run(text, {});
    await run(text, { mergedRows });
    await run(text, { mergedRows, mergeKey: ['id'], mergeMode: 'append', limitRows: 1 });
    await run(text, { mergedRows, mergeKey: ['id'] }, { sidecars: 0 });
  });

  test('JS implementation is used for the rest', async () => {
    const text = jsonLines(ROWS);
    const dataUpdateCommands = [{ type: 'deleteField', oldField: 'id' }];
    await run(text, { changeSet: { ...emptyChanges, dataUpdateCommands } }, { sidecars: 0 });
    const updates = [{ existingRowIndex: '1', fields: { name: 'x' } }];
    await run(text, { changeSet: { ...emptyChanges, updates } }, { sidecars: 0 });
    const inserts = [{ document: { a: '\ud800' } }];
    await run(text, { changeSet: { ...emptyChanges, inserts } }, { sidecars: 0 });
  });
});

describe('DBF reader', () => {
  const FIELDS = [
    { name: 'ID', type: 'I', size: 4 },
    { name: 'NAME', type: 'C', size: 30 },
    { name: 'PRICE', type: 'N', size: 12, decimalPlaces: 2 },
    { name: 'RATIO', type: 'F', size: 12, decimalPlaces: 4 },
    { name: 'FLAG', type: 'L', size: 1 },
    { name: 'DAY', type: 'D', size: 8 },
    { name: 'TIME', type: 'T', size: 8 },
    { name: 'DOUBLE', type: 'B', size: 8 },
    { name: '1', type: 'C', size: 3 },
  ];
  const NAMES = ['simple', ' příliš žluťoučký ', '', '<&>"\'\t\r\n\u0001', 'ü€'];
  const RECORDS = Array.from({ length: 300 }, (_, x) => ({
    ID: x * 1000 - 5,
    NAME: NAMES[x % NAMES.length],
    PRICE: x % 7 ? x * 1.25 : null,
    RATIO: -x / 7,
    FLAG: [true, false, null][x % 3],
    DAY: x % 4 ? new Date(Date.UTC(1850 + x, x % 12, 1 + (x % 28))) : null,
    TIME: x % 5 ? new Date(Date.UTC(2000, 1, x, x % 24, x % 60, 59)) : null,
    DOUBLE: x / 3,
    1: 'x',
  }));

  let lastFile = 0;
  /** `change` can modify content of the file, `getOffset` returns a position of the field. */
  async function createFile(change = () => {}, encoding = 'win1250', fields = FIELDS, records = RECORDS) {
    lastFile += 1;
    const fileName = file(`source-${lastFile}.dbf`);
    const dbf = await DBFFile.create(fileName, fields, { encoding });
    await dbf.appendRecords(records);
    const content = fs.readFileSync(fileName);
    const recordLength = content.readUInt16LE(10);
    const getOffset = (record, name) => {
      const index = fields.findIndex(x => x.name == name);
      const start = fields.slice(0, Math.max(index, 0)).reduce((sum, x) => sum + x.size, name ? 1 : 0);
      return content.readUInt16LE(8) + record * recordLength + start;
    };
    fs.writeFileSync(fileName, change(content, getOffset) ?? content);
    return fileName;
  }
  const toJson = (fileName, props = {}, checks = {}) =>
    compare({ reader: ['dbf.reader', { fileName, ...props }], writer: ['jsonLinesWriter', {}] }, 'jsonl', checks);

  test('values', async () => {
    const fileName = await createFile();
    const { text } = await compareWriters(['dbf.reader', { fileName, encoding: 'win1250' }]);
    assert.ok(text.includes('příliš žluťoučký'));
    for (const encoding of ['ISO-8859-1', 'cp437', 'utf8', 'utf-8', 'latin1']) await toJson(fileName, { encoding });
    for (const limitRows of [0, 1, 150, 1000]) await toJson(fileName, { limitRows });
    await toJson(fileName, { encoding: 'gbk' }, { sidecars: 0 });
    await toJson(fileName, { encoding: 'utf16le' }, { sidecars: 0 });
    await toJson(await createFile(undefined, 'win1250', FIELDS, []));
  });

  test('numbers and flags', async () => {
    const numbers = [
      '1.5x',
      '*****',
      '-',
      '.5',
      '+7',
      '1e5',
      '1e+',
      'Infinity',
      '-0',
      '\t3 4',
      '1,5',
      '0x10',
      '',
      '\u00a08',
    ];
    const flags = 'TtYyFfNn?1 ';
    const change = (content, getOffset) => {
      numbers.forEach((x, index) => {
        content.write(x.padEnd(12), getOffset(index, 'PRICE'), 'latin1');
        content.write(x.padStart(12), getOffset(index, 'RATIO'), 'latin1');
        content.write(flags[index % flags.length], getOffset(index, 'FLAG'), 'latin1');
      });
      content.writeDoubleLE(NaN, getOffset(0, 'DOUBLE'));
      content.writeDoubleLE(-Infinity, getOffset(1, 'DOUBLE'));
      content.writeDoubleLE(1e300, getOffset(2, 'DOUBLE'));
    };
    const fileName = await createFile(change);
    await compareWriters(['dbf.reader', { fileName, encoding: 'latin1' }]);
  });

  test('deleted records', async () => {
    const change = (content, getOffset) => {
      for (const record of [0, 3, 4, 299]) content.write('*', getOffset(record), 'latin1');
    };
    const fileName = await createFile(change);
    await toJson(fileName);
    await toJson(fileName, { limitRows: 2 });
    await toJson(fileName, { includeDeletedRecords: true });
  });

  test('invalid dates are left to the JS implementation', async () => {
    for (const day of ['20240230', '2024013', '00000000', '00500101', 'x'.repeat(8), '99999999']) {
      const change = (content, getOffset) => {
        content.write(day.padEnd(8, '\0'), getOffset(5, 'DAY'), 'latin1');
      };
      await toJson(await createFile(change), {}, { refusals: 1 });
    }
    const change = (content, getOffset) => {
      content.writeInt32LE(2000000000, getOffset(5, 'TIME'));
    };
    await toJson(await createFile(change), {}, { refusals: 1 });
  });

  test('wrong files', async () => {
    const cases = [
      content => Buffer.alloc(0),
      content => Buffer.from('not a DBF file'),
      content => content.subarray(0, content.length - 5000),
      content => content.fill('X', 32 + 11, 32 + 12),
      content => {
        content.writeInt32LE(1000, 4);
      },
    ];
    for (const [index, change] of cases.entries()) {
      const { error } = await toJson(await createFile(change), {}, { sidecars: 0 });
      assert.ok(error, `case ${index}`);
    }
    assert.ok((await toJson(file('not-existing.dbf'), {}, { sidecars: 0 })).error);
  });
});

describe('XLSX writer', () => {
  const write = (content, props = {}, extra = {}, checks = {}) => {
    const reader = ['jsonLinesReader', { fileName: writeFile('sheet.jsonl', content) }];
    return compare({ reader, writer: ['excel.writer', { sheetName: 'My sheet', ...props }], ...extra }, 'xlsx', checks);
  };
  const columnHeader = names => header({ columns: names.map(columnName => ({ columnName })) });
  const NAMES = ['id', 'name', 'price', 'flag'];

  test('values', async () => {
    const { content } = await write(jsonLines([columnHeader(NAMES), ...ROWS]));
    const sheet = xlsx.read(content).Sheets['My sheet'];
    assert.equal(sheet.B3.v, ROWS[1].name);
    assert.equal(sheet['!ref'], 'A1:D11');
    await write(jsonLines(ROWS));
    await write(jsonLines(ROWS), {}, { options: { ...options, columns } });
    await write(jsonLines([columnHeader(['x\ny', ' a', '<&>', '']), { '<&>': 1, ' a': '\n' }]));
    await write(jsonLines([columnHeader(['id']), ROWS[0], columnHeader(['name']), ROWS[1]]));
    await write(jsonLines([columnHeader(['id'])]));
    await write(jsonLines([columnHeader(NAMES), {}, {}]));
    await write(jsonLines([columnHeader(NAMES), {}, { id: null }]));
    const wide = Array.from({ length: 800 }, (_, x) => `c${x}`);
    await write(jsonLines([columnHeader(wide), { c0: 1, c701: 'ZZ', c799: 2 }]));
  });

  test('more sheets', async () => {
    const more = ['my SHEET', 'Other & <x>', 'x'.repeat(40), 'x'.repeat(40), ''].map((sheetName, index) => {
      const fileName = writeFile(`sheet-${index}.jsonl`, jsonLines([columnHeader(NAMES), ...ROWS.slice(index)]));
      return { reader: ['jsonLinesReader', { fileName }], writer: ['excel.writer', { sheetName }] };
    });
    await write(jsonLines(ROWS), {}, { more }, { sidecars: 6 });
    // one of sheets is created by the JS implementation
    const fileName = writeFile('sheet-js.jsonl', jsonLines([columnHeader(['id']), { id: { $bigint: 5 } }]));
    const mixed = { reader: ['jsonLinesReader', { fileName }], writer: ['excel.writer', { sheetName: 'js' }] };
    await write(jsonLines(ROWS), {}, { more: [mixed, ...more] }, { sidecars: 7, refusals: 1 });
  });

  test('arrays and objects', async () => {
    const values = [[1, 2], { v: 5, t: 'n' }, { a: '<&"é' }, [], {}];
    const { content } = await write(jsonLines([columnHeader(['id']), ...values.map(id => ({ id }))]));
    const sheet = xlsx.read(content).Sheets['My sheet'];
    values.forEach((x, index) => assert.equal(sheet[`A${index + 2}`].v, JSON.stringify(x)));
  });

  test('dates', async () => {
    const MINUTE = 60000;
    const DAY = 24 * 60 * MINUTE;
    const times = [
      // years 1840-2140
      ...Array.from({ length: 1100 }, (_, x) => -47400 * DAY + x * (100 * DAY + 61 * MINUTE)),
      // changes of daylight saving time in 2024
      ...['2024-03-10', '2024-03-31', '2024-10-27', '2024-11-03'].flatMap(x =>
        Array.from({ length: 200 }, (_, index) => Date.parse(x) - DAY / 4 + index * 11 * MINUTE)
      ),
    ];
    const records = [...times.map(x => ({ ID: x / MINUTE, TIME: new Date(x) })), { ID: 1, TIME: null }];
    const fields = [
      { name: 'ID', type: 'N', size: 12 },
      { name: 'TIME', type: 'T', size: 8 },
    ];
    const fileName = file('dates.dbf');
    await (await DBFFile.create(fileName, fields)).appendRecords(records);
    const reader = ['dbf.reader', { fileName }];
    const noDates = writeFile('no-dates.jsonl', jsonLines([columnHeader(['id']), { id: 1 }]));
    const more = [{ reader: ['jsonLinesReader', { fileName: noDates }], writer: ['excel.writer', { sheetName: 'x' }] }];
    const zones = [
      'UTC',
      'America/New_York',
      'Europe/Dublin',
      'Asia/Kolkata',
      'Asia/Ho_Chi_Minh',
      'Australia/Lord_Howe',
    ];
    await Promise.all(
      zones.map(async TZ => {
        const name = TZ.replace('/', '-');
        const pair = Object.fromEntries(['js', 'rust'].map(x => [x, new Runner(x, `${x}-${name}`, { TZ })]));
        const job = { reader, writer: ['excel.writer', { sheetName: 'S' }], more };
        const { content } = await compare(job, 'xlsx', { sidecars: 2, pair });
        const sheet = xlsx.read(content, { cellNF: true }).Sheets.S;
        assert.equal(sheet.B2.t, 'n');
        assert.equal(sheet.B2.z, 'm/d/yy');
        Object.values(pair).forEach(x => x.child.disconnect());
        await Promise.all(Object.values(pair).map(x => x.exited));
      })
    );
  });

  test('JS implementation is used for the rest', async () => {
    // rows are counted only once
    const row = { id: { $bigint: 5 } };
    await write(jsonLines([columnHeader(['id']), ...ROWS, row]), {}, {}, { refusals: 1 });
    assert.equal((await write(jsonLines([{ id: '😀'.repeat(16383) }]))).error, undefined);
    const reader = ['jsonLinesReader', { fileName: writeFile('sheet.jsonl', jsonLines(ROWS)) }];
    await compare({ reader, writer: ['excel.writer', {}] }, 'ods', { sidecars: 0 });
  });

  test('temporary files are removed', () => {
    const files = fs.readdirSync(runners.rust.temporaryDirectory).filter(x => x.endsWith('.xml'));
    // refused files are removed with the process
    assert.ok(files.length <= 5, files.join());
  });
});

describe('XLSX reader', () => {
  let lastFile = 0;
  /** Every file needs own name, because workbooks are cached. */
  const save = content => writeFile(`book-${(lastFile += 1)}.xlsx`, content);
  const run = (fileName, props = {}, checks = {}, writer = ['jsonLinesWriter', {}]) =>
    compare({ reader: ['excel.reader', { fileName, sheetName: 'S', ...props }], writer }, 'txt', checks);

  const ARRAYS = [
    ['id', 'name', 'x', 'id'],
    [1, 'a & <b> "é" 😀', true, 5],
    [],
    [2, '', null, 6],
    [null, '  ', undefined, null],
    [1e21, '_x0041_ \r\n ', false, -0.5],
    [undefined, 'only name'],
    [3, 'last', undefined, undefined, 'over header'],
  ];
  const createBook = (arrays, props = {}) => {
    const workbook = xlsx.utils.book_new();
    xlsx.utils.book_append_sheet(workbook, xlsx.utils.aoa_to_sheet([['other'], [1]]), 'Other');
    xlsx.utils.book_append_sheet(workbook, xlsx.utils.aoa_to_sheet(arrays), 'S');
    return xlsx.write(workbook, { type: 'buffer', bookType: 'xlsx', ...props });
  };

  /** Replaces files in a workbook. */
  function changeBook(content, changes, compression = true) {
    const { CFB } = xlsx;
    const zip = CFB.read(content, { type: 'buffer' });
    for (const [name, change] of Object.entries(changes)) {
      const entry = CFB.find(zip, `/${name}`);
      CFB.utils.cfb_add(zip, `/${name}`, Buffer.from(change(entry ? Buffer.from(entry.content).toString() : '')));
    }
    return CFB.write(zip, { type: 'buffer', fileType: 'zip', compression });
  }
  const SHEET = 'xl/worksheets/sheet2.xml';
  const createSheet = (rows, before = '') => {
    const main = 'http://schemas.openxmlformats.org/spreadsheetml/2006/main';
    const head = `<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\r\n<worksheet xmlns="${main}">`;
    return changeBook(createBook(ARRAYS), {
      [SHEET]: () => `${head}${before}<sheetData>${rows}</sheetData></worksheet>`,
    });
  };
  const HEADER = '<row r="1"><c r="A1" t="str"><v>a</v></c><c r="B1" t="inlineStr"><is><t>b</t></is></c></row>';

  test('workbooks', async () => {
    for (const props of [{}, { bookSST: true }, { bookSST: true, compression: true }]) {
      const fileName = save(createBook(ARRAYS, props));
      for (const [functionName, writerProps] of WRITERS) await run(fileName, {}, {}, [functionName, writerProps]);
      await run(fileName, { limitRows: 2 });
      await run(fileName, { limitRows: 3, skipHeaderRows: '0' });
      await run(fileName, { sheetName: 'Other' });
      // the JS implementation is used from now, when the workbook is already loaded
      await run(fileName, { skipHeaderRows: 5 }, { refusals: 1, checkMessages: false });
    }
    const position = [undefined, undefined];
    await run(save(createBook([[], [...position, 'a', 'b'], [...position, 3, 4]])));
    // columns without names
    await run(save(createBook([[], [null, null, 'a', 'b'], [1, 2, 3, 4]])), {}, { refusals: 1 });
    await run(save(createBook([['x'], ['a', 'b'], [1, 2]])), { skipHeaderRows: '1' });
  });

  test('cells', async () => {
    const rows = [
      '<row r="2" spans="1:2"><c r="A2" s="1"><f>1+1</f><v>2</v></c><c r="B2" t="e"><v>#N/A</v></c></row>',
      '<row r="4"><c r="A4" t="e"><v>#NULL!</v></c><c r="B4" t="b"><v>1</v></c></row>',
      '<row r="5"><c r="A5"/><c r="B5" t="str"><v> &#65;&amp;lt;_x0042_ </v></c></row><row r="6"/>',
      '<row r="7"><c r="A7"><v>1.50E+2</v></c><c r="B7" t="b"><v>0</v></c><c r="D7"><v>4</v></c></row>',
      '<row r="8"><c r="A8"><v></v></c><c r="B8" t="str"/></row><row r="9"><c r="A9"><v>-0</v></c></row>',
    ].join('\n');
    await run(save(createSheet(HEADER + rows)));
    await run(save(createSheet(HEADER + rows, '<dimension ref="A1:B9"/>')));
    await run(save(createSheet(HEADER + rows, '<dimension ref="A1:B4"/>')));
    await run(
      save(createSheet(HEADER + rows, '<dimension ref="A1"/><sheetViews><sheetView workbookViewId="0"/></sheetViews>'))
    );
    await run(save(createSheet(HEADER.replace(' r="1"', '') + rows)));
  });

  test('shared strings', async () => {
    const items = [
      '<si><t>id</t></si>',
      '<si><r><t>ri</t></r><r><rPr><b/><sz val="11"/></rPr><t xml:space="preserve">ch </t></r></si>',
      '<si><t>é&#10;_x000D_</t><phoneticPr fontId="1"/></si>',
      '<si><t></t></si>',
      '<si><t>読</t><rPh sb="0" eb="1"><t>よ</t></rPh></si>',
    ];
    const book = createBook(ARRAYS, { bookSST: true });
    const strings = '<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="5" uniqueCount="5">';
    const cell = (reference, index) => `<c r="${reference}" t="s"><v>${index}</v></c>`;
    const row = index => `<row r="${index}">${cell(`A${index}`, index - 1)}${cell(`B${index}`, index % 5)}</row>`;
    const changes = {
      'xl/sharedStrings.xml': () => `<?xml version="1.0"?>\n${strings}${items.join('')}</sst>`,
      [SHEET]: text =>
        text.replace(/<sheetData>.*<\/sheetData>/s, `<sheetData>${[1, 2, 3, 4, 5].map(row).join('')}</sheetData>`),
    };
    await run(save(changeBook(book, changes)));
  });

  test('unusual files are left to the JS implementation', async () => {
    const sheets = [
      '<row r="2"><c r="A2" t="d"><v>2024-01-02T00:00:00Z</v></c></row>',
      '<row r="2"><c r="A2" t="str"><v>&#233;&#x1F600;</v></c></row>',
      '<row r="2"><c r="A2" t="str"><v><![CDATA[x]]></v></c></row>',
      '<row r="2"><c r="A2"><v>0x10</v></c></row>',
      '<row r="3"><c r="A3"><v>3</v></c></row><row r="2"><c r="A2"><v>2</v></c></row>',
      "<row r='2'><c r='A2'><v>2</v></c></row>",
      '<!-- comment --><row r="2"><c r="A2"><v>2</v></c></row>',
    ];
    const props = { refusals: 1 };
    for (const rows of sheets) await run(save(createSheet(HEADER + rows)), {}, props);
    await run(
      save(
        createBook([
          ['a', null, 'c'],
          [1, 2, 3],
        ])
      ),
      {},
      props
    );
    await run(
      save(
        createBook([
          ['a', 5],
          [1, 2],
        ])
      ),
      {},
      props
    );
    const csvFile = writeFile('text.xlsx', 'a,b\n1,2\n');
    await run(csvFile, { sheetName: 'Sheet1' }, props);
    const oldFile = createBook(ARRAYS, { bookType: 'biff8' });
    await run(save(oldFile), {}, props);
  });

  test('errors', async () => {
    const fileName = save(createBook(ARRAYS));
    const missing = await runners.rust.run({
      reader: ['excel.reader', { fileName, sheetName: 'missing' }],
      writer: ['jsonLinesWriter', { fileName: file('missing.jsonl') }],
    });
    const expected = await runners.js.run({
      reader: ['excel.reader', { fileName, sheetName: 'missing' }],
      writer: ['jsonLinesWriter', { fileName: file('missing-js.jsonl') }],
    });
    assert.ok(expected.error);
    assert.equal(missing.error.message, expected.error.message);
  });

  test('more buffers', async () => {
    const rows = Array.from({ length: 20000 }, (_, id) => [id, `é😀${id}`, id % 2 == 0, id % 3 ? 'x' : null]);
    await run(save(createBook([['id', 'text', 'flag', 'x'], ...rows], { bookSST: true, compression: true })));
  });
});

describe('SQLite', () => {
  const connection = name => ({ ...sqlite.connection, databaseFile: file(name) });
  const COLUMNS = 'id integer primary key, name text, price real, data blob';

  test('files are exported from a table and imported', async () => {
    const client = sqlite.openClient(file('source.db'));
    client.exec(`CREATE TABLE t (${COLUMNS})`);
    const insert = client.prepare('INSERT INTO t VALUES (?, ?, ?, ?)');
    for (let id = 0; id < 3000; id += 1) {
      insert.run(id, id % 7 ? `name <${id}> 'é'` : null, id / 8, id % 5 ? null : Buffer.from([id % 256, 1]));
    }
    client.close();
    const table = ['tableReader', { connection: connection('source.db'), pureName: 't' }];
    const query = ['queryReader', { connection: connection('source.db'), sql: 'select id, name, data from t' }];
    for (const reader of [table, query]) {
      for (const [writer, extension] of [
        ['xml.writer', 'xml'],
        ['excel.writer', 'xlsx'],
      ]) {
        const { content } = await compare({ reader, writer: [writer, { sheetName: 'S' }] }, extension);
        const fileName = writeFile(`exported-${reader[0]}.${extension}`, content);
        const results = [];
        for (const name of ['js', 'rust']) {
          const database = `${name}-${reader[0]}-${extension}.db`;
          sqlite.openClient(file(database)).close();
          const props = { connection: connection(database), pureName: 't', createIfNotExists: true };
          const plugin = writer.replace('writer', 'reader');
          const job = { reader: [plugin, { fileName, sheetName: 'S' }], writer: ['tableWriter', props] };
          const { error, sidecars } = await runners[name].run(job);
          assert.equal(error, null);
          assert.equal(sidecars, name == 'js' ? 0 : 1);
          const target = sqlite.openClient(file(database));
          results.push(target.prepare('SELECT * FROM t ORDER BY 1').all());
          results.push(target.prepare('SELECT sql FROM sqlite_master').all());
          target.close();
        }
        assert.ok(results[0].length >= 3000);
        assert.deepEqual(results.slice(2), results.slice(0, 2));
      }
    }
  });
});

describe('XLSX writer errors', () => {
  const write = (rows, props = {}, checks = {}) => {
    const reader = ['jsonLinesReader', { fileName: writeFile('error.jsonl', jsonLines(rows)) }];
    return compare({ reader, writer: ['excel.writer', props] }, 'xlsx', checks);
  };
  // invalid workbook stays in the memory of the process
  const restartRunners = async () => {
    await stopRunners();
    startRunners();
  };

  test('wrong sheet name', async () => {
    const { error } = await write(ROWS, { sheetName: 'a/b' });
    assert.ok(error);
    await restartRunners();
  });

  test('too long text', async () => {
    const { error } = await write([{ id: 1 }, { id: 'x'.repeat(32768) }], {}, { refusals: 1 });
    assert.equal(error.message, 'Text length must not exceed 32767 characters');
    await restartRunners();
  });

  test('no rows', async () => {
    await write([], {}, { refusals: 1 });
    await restartRunners();
  });
});
