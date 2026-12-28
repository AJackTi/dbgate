// Import and export of MongoDB collections: files and collections must be the same as from the JS implementation.
// See mongoHarness.js for configuration.
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { fork } = require('child_process');
const { childEnv, sqlite } = require('./harness');
const { connection: serverConnection, connectClient, readExact, seed, documents, BSON } = require('./mongoHarness');

const skip = !process.env.MONGO_HOST && 'MONGO_HOST is not set';
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-mongo-copy-'));
const file = name => path.join(directory, name);
const writeFile = (name, content) => {
  fs.writeFileSync(file(name), content);
  return file(name);
};

function startRunner(implementation) {
  const env = {
    ...childEnv,
    WORKSPACE_DIR: file(`workspace-${implementation}`),
    ALLOW_CONNECTION_FROM_ENV_VARIABLES: '1',
    TEST_PLUGINS: 'xml',
  };
  fs.mkdirSync(env.WORKSPACE_DIR);
  if (implementation == 'js') delete env.DBGATE_RUST_SIDECAR;
  const child = fork(
    path.join(__dirname, 'copyRunner.js'),
    ['--is-forked-api', '--plugins-dir', path.resolve(__dirname, '../../plugins')],
    { env, stdio: ['ignore', 'ignore', process.env.TEST_VERBOSE ? 'inherit' : 'ignore', 'ipc'] }
  );
  const waiting = {};
  const wait = (id, timeout = 20000) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`Timeout (${implementation})`)), timeout);
      waiting[id] = result => {
        clearTimeout(timer);
        resolve(result);
      };
    });
  child.on('message', ({ id, result }) => waiting[id]?.(result));
  const ready = wait('ready');
  let lastId = 0;
  return {
    async run(job) {
      await ready;
      lastId += 1;
      child.send({ id: lastId, job });
      return await wait(lastId);
    },
    close: () => child.kill(),
  };
}

/** Counts can be reported more times during copying, only the last ones are important. */
function summarizeMessages(messages) {
  const res = { statuses: [], readRows: null, errors: [] };
  for (const { status, errorMessage, copyStreamError, readRowCount } of messages) {
    if (status) res.statuses.push([status, errorMessage]);
    if (copyStreamError) res.errors.push(copyStreamError.message);
    res.readRows = readRowCount ?? res.readRows;
  }
  if (res.errors.length > 0) res.readRows = null;
  return res;
}

describe('MongoDB copy', { skip }, () => {
  const databaseName = `sidecar_copy_${process.pid}`;
  const connection = { ...serverConnection, database: databaseName };
  const runners = {};
  let client;
  let db;
  before(async () => {
    client = await connectClient();
    db = client.db(databaseName);
    await seed(db);
    runners.js = startRunner('js');
    runners.rust = startRunner('rust');
  });
  after(async () => {
    Object.values(runners).forEach(x => x.close());
    await db.dropDatabase();
    await client.close();
    fs.rmSync(directory, { recursive: true });
  });

  function compareResults(js, rust, sidecars) {
    assert.deepEqual(rust.error, js.error);
    assert.deepEqual(summarizeMessages(rust.messages), summarizeMessages(js.messages));
    assert.equal(rust.sidecars, sidecars);
  }

  let lastFile = 0;
  async function compareFiles(job, { sidecars = 1 } = {}) {
    lastFile += 1;
    const [functionName, props] = job.writer;
    const results = {};
    for (const name of ['js', 'rust']) {
      fs.mkdirSync(file(`${name}-${lastFile}`));
      const fileName = file(`${name}-${lastFile}/output`);
      const result = await runners[name].run({ ...job, writer: [functionName, { fileName, ...props }] });
      results[name] = { result, content: fs.existsSync(fileName) ? fs.readFileSync(fileName, 'utf-8') : null };
    }
    compareResults(results.js.result, results.rust.result, sidecars);
    if (!results.js.result.error) assert.equal(results.rust.content, results.js.content);
    return results.js.content;
  }

  const options = { progressName: 'job' };
  const columns = [
    { src: '_id', dst: 'id' },
    { src: 'missing', dst: 'empty' },
    { src: 'name', dst: 'renamed' },
    { src: 'created', dst: '1' },
  ];
  const WRITERS = [
    ['jsonLinesWriter', {}],
    ['jsonLinesWriter', { header: false }],
    ['jsonWriter', {}],
    ['jsonWriter', { jsonStyle: 'object', keyField: 'number', rootField: 'data' }],
    ['sqlDataWriter', { dataName: 'table' }],
    ['csv.writer', {}],
    ['csv.writer', { delimiter: ';', quoted: true }],
    ['xml.writer', {}],
  ];

  for (const [name, props] of WRITERS) {
    const title = `${name} ${JSON.stringify(props)}`;
    for (const pureName of ['types', 'empty', 'v_people', 'missing', 'people']) {
      test(`${pureName} to ${title}`, () =>
        compareFiles({ reader: ['tableReader', { connection, pureName }], writer: [name, props], options }));
    }
    test(`mapped columns to ${title}`, () =>
      compareFiles(
        {
          reader: ['tableReader', { connection, pureName: 'v_people' }],
          writer: [name, props],
          options: { ...options, columns },
        },
        { sidecars: props.jsonStyle == 'object' ? 0 : 1 }
      ));
    for (const collection of ['types', 'people', 'missing']) {
      test(`query of ${collection} to ${title}`, () =>
        compareFiles(
          {
            reader: [
              'queryReader',
              { connection, queryType: 'json', query: { collection, sort: { number: -1, _id: 1 } } },
            ],
            writer: [name, props],
            options,
          },
          { sidecars: props.jsonStyle == 'object' || name == 'xml.writer' ? 0 : 1 }
        ));
    }
  }

  test('export of a big collection is complete', async () => {
    const count = 30000;
    const big = db.collection('big');
    await big.insertMany(Array.from({ length: count }, (x, index) => ({ _id: index, text: 'x'.repeat(index % 300) })));
    const fileName = file('big.jsonl');
    const job = {
      reader: ['tableReader', { connection, pureName: 'big' }],
      writer: ['jsonLinesWriter', { fileName, header: false }],
      options,
    };
    const { error, messages } = await runners.rust.run(job);
    assert.equal(error, null);
    assert.equal(summarizeMessages(messages).readRows, count);
    const rows = fs.readFileSync(fileName, 'utf-8').trim().split('\n');
    assert.equal(rows.length, count);
    rows.forEach((row, index) => assert.equal(JSON.parse(row)._id, index));
    await big.drop();
  });

  const queries = {
    condition: { queryType: 'json', query: { collection: 'people', condition: { name: 'Bob', number: { $lt: 50 } } } },
    'invalid condition': { queryType: 'json', query: { collection: 'people', condition: { $x: 1 } } },
    script: { query: "db.getCollection('people').find({ number: { $lt: 5 } }).sort({ number: -1 })" },
  };
  for (const [name, properties] of Object.entries(queries)) {
    test(`queryReader: ${name}`, () =>
      compareFiles({
        reader: ['queryReader', { connection, ...properties }],
        writer: ['jsonLinesWriter', {}],
        options,
      }));
  }
  test('queryReader: script evaluated in JS', () =>
    compareFiles(
      {
        reader: ['queryReader', { connection, query: 'db.people.find({ number: 1 + 1 })' }],
        writer: ['jsonLinesWriter', {}],
        options,
      },
      { sidecars: 0 }
    ));

  test('reader used by a custom script', async () => {
    const job = { reader: ['tableReader', { connection, pureName: 'v_people' }] };
    const [js, rust] = await Promise.all([runners.js.run(job), runners.rust.run(job)]);
    assert.equal(js.rows.length, 50);
    assert.deepEqual(rust.rows, js.rows);
  });

  /** Runs the import in both implementations, generated IDs are not compared. */
  async function compareImport(
    reader,
    { props = {}, jobOptions = options, existing = [], sidecars = 1, hasIds = true } = {}
  ) {
    const results = {};
    for (const name of ['js', 'rust']) {
      const collection = db.collection('imported');
      await collection.deleteMany({});
      if (existing.length > 0) await collection.insertMany(existing);
      const writer = ['tableWriter', { connection, pureName: 'imported', ...props }];
      const result = await runners[name].run({ reader, writer, options: jobOptions });
      const content = (await readExact(collection)).map(x => {
        if (hasIds) return x;
        const { _id, ...rest } = JSON.parse(x);
        return JSON.stringify({ idType: _id.$oid ? 'ObjectId' : typeof _id, length: _id.length, ...rest });
      });
      results[name] = { result, content };
    }
    compareResults(results.js.result, results.rust.result, sidecars);
    assert.deepEqual(results.rust.content, results.js.content);
    return { ...results.js, rust: results.rust };
  }
  const jsonl = (name, rows) => [
    'jsonLinesReader',
    { fileName: writeFile(name, rows.map(x => (typeof x == 'string' ? x : JSON.stringify(x))).join('\n') + '\n') },
  ];
  const range = (count, create) => Array.from({ length: count }, (x, index) => create(index));

  test('import of all types', async () => {
    const relaxed = documents.filter(x => x._id != 'text').map(x => BSON.EJSON.stringify(x));
    const { content } = await compareImport(jsonl('types.jsonl', relaxed));
    assert.equal(content.length, relaxed.length);
  });

  test('import of all types in the canonical format', async () => {
    const rows = documents.filter(x => x._id != 'text').map(x => BSON.EJSON.stringify(x, { relaxed: false }));
    const { content } = await compareImport(jsonl('canonical.jsonl', rows));
    assert.equal(content.length, rows.length);
  });

  test('import of an exported collection', async () => {
    const exported = file('exported.jsonl');
    const writer = ['jsonLinesWriter', { fileName: exported }];
    await runners.rust.run({ reader: ['tableReader', { connection, pureName: 'people' }], writer, options });
    const { content } = await compareImport(['jsonLinesReader', { fileName: exported }]);
    assert.equal(content.length, 350);
  });

  test('import of unusual values', () =>
    compareImport(
      jsonl('values.jsonl', [
        '{"_id":1,"a":1.0,"b":-0,"c":-0.0,"d":1e3,"e":2147483647,"f":2147483648,"g":-2147483648,"h":-2147483649}',
        '{"_id":2,"a":{"$bigint":"5"},"b":{"$decimal":"1.5"},"c":{"$unknown":1},"d":{"$":1}}',
        '{"_id":3,"a":{"$date":"2024-01-01"},"b":{"$date":"2024-02-30T00:00:00Z"},"c":{"$date":5},"d":{"$date":"x"}}',
        '{"_id":4,"a":{"$date":"2024-01-01T24:00:00Z"},"b":{"$date":"2024-01-01T10:00:00+02:00"},"c":{"$date":-5}}',
        '{"_id":5,"a":{"$oid":"ABCDEF001122334455667788"},"b":{"x":1,"$oid":"abcdef001122334455667788"}}',
        '{"_id":6,"a":{"$numberInt":"5"},"b":{"$numberLong":"5"},"c":{"$numberDouble":"5"},"d":{"$numberLong":"9223372036854775807"}}',
        '{"_id":7,"a":{"$numberDecimal":"1E5"},"b":{"$numberDecimal":"00.10"},"c":{"$numberDecimal":"-0"},"d":{"$numberDecimal":".5"}}',
        '{"_id":8,"a":{"$binary":{"base64":"AAEC","subType":"02"}},"b":{"$binary":{"base64":"","subType":"00"}}}',
        '{"_id":9,"a":{"$regex":"x","$options":"i"},"b":[{"$undefined":true}],"c":{"$symbol":"x"},"d":{"$code":"x"}}',
        '{"_id":10,"2":"b","1":"a","x":{"5":1,"4":2},"x":{"dup":1},"empty":{},"":1,"a.b":1,"$c":1}',
        '{"_id":{"b":1,"a":{"$oid":"abcdef001122334455667788"}},"text":"\\u00e9\\ud83d\\ude00\\n\\u0000"}',
        '{"_id":{"$oid":"abcdef001122334455667788"},"deep":[[[{"a":[{"$oid":"abcdef001122334455667788"}]}]]]}',
        '{"_id":"$oid","$ref":"x","y":{"$ref":"c","$id":1},"z":{"$minKey":1}}',
      ])
    ));

  test('import without IDs', () =>
    compareImport(jsonl('no-ids.jsonl', ['{"a":1}', '{"a":2,"_id":null}', '{}', '{"b":{"$numberLong":"1"}}']), {
      hasIds: false,
    }));

  test('import with generated text IDs', async () => {
    const rows = ['{"a":1}', '{"a":2,"_id":5}', '{}', '{"b":{"$numberLong":"1"}}', '{"_id":null}'];
    const { content } = await compareImport(jsonl('text-ids.jsonl', rows), {
      hasIds: false,
      props: { createStringId: true },
    });
    assert.equal(content.filter(x => x.includes('"length":24')).length, 3);
  });

  test('import with mapped columns', () =>
    compareImport(
      jsonl('mapped.jsonl', [
        { _id: 1, name: 'x' },
        { _id: 2, created: { $date: 5 } },
      ]),
      {
        jobOptions: { ...options, columns: [{ src: '_id', dst: '_id' }, ...columns] },
      }
    ));

  test('import of CSV', () => {
    const fileName = writeFile(
      'import.csv',
      `_id,name,"with ""quotes"""\n${range(250, x => `${x},"a\n${x}",`).join('\n')}\n`
    );
    return compareImport(['csv.reader', { fileName }]);
  });

  test('import from SQLite', () => {
    const databaseFile = file('source.db');
    const source = sqlite.openClient(databaseFile);
    source.exec('CREATE TABLE t (_id INTEGER PRIMARY KEY, name TEXT, x REAL)');
    source.exec("INSERT INTO t VALUES (1, 'a', 1.5), (2, NULL, 2.0), (3, 'ž', -1e300)");
    source.close();
    return compareImport(['tableReader', { connection: { ...sqlite.connection, databaseFile }, pureName: 't' }]);
  });

  test('copy of a collection', async () => {
    const reader = ['tableReader', { connection, pureName: 'people' }];
    for (const [name, runner] of Object.entries(runners)) {
      const pureName = `copied_${name}`;
      const { error } = await runner.run({ reader, writer: ['tableWriter', { connection, pureName }], options });
      assert.equal(error, null);
      const [source, copied] = await Promise.all(['people', pureName].map(x => readExact(db.collection(x))));
      // integers out of the safe range are not converted back
      const withoutCode = rows => rows.map(x => x.replace(/"code":{"\$[a-z]+\w+":"[0-9]+"}/, ''));
      assert.deepEqual(withoutCode(copied), withoutCode(source));
    }
  });

  test('replaced collections', async () => {
    const collection = db.collection('replaced');
    const rows = range(150, x => ({ _id: x }));
    for (const props of [{ dropIfExists: true }, { truncate: true }, {}]) {
      for (const runner of Object.values(runners)) {
        for (const isMissing of [false, true]) {
          for (const imported of [rows, []]) {
            await collection.drop().catch(() => {});
            if (!isMissing) {
              await collection.insertMany([{ _id: 1000 }, { _id: 1001 }]);
              await collection.createIndex({ x: 1 });
            }
            const writer = ['tableWriter', { connection, pureName: 'replaced', ...props }];
            const { error } = await runner.run({ reader: jsonl('replaced.jsonl', imported), writer, options });
            assert.equal(error, null);
            const isKept = !isMissing && !props.dropIfExists && !props.truncate;
            assert.equal(await collection.countDocuments(), imported.length + (isKept ? 2 : 0));
            const indexes = await collection.indexes().catch(() => []);
            assert.equal(indexes.length > 1, !isMissing && !props.dropIfExists);
          }
        }
      }
    }
  });

  test('copy of a query', () =>
    compareImport(['queryReader', { connection, queryType: 'json', query: { collection: 'people' } }], {
      hasIds: false,
    }));

  test('export to a table in SQLite', async () => {
    const contents = {};
    for (const name of ['js', 'rust']) {
      const target = { ...sqlite.connection, databaseFile: file(`target-${name}.db`) };
      sqlite.openClient(target.databaseFile).close();
      const writer = ['tableWriter', { connection: target, pureName: 'people', createIfNotExists: true }];
      const reader = ['queryReader', { connection, queryType: 'json', query: { collection: 'v_people' } }];
      const results = [await runners[name].run({ reader, writer, options })];
      const collectionReader = ['tableReader', { connection, pureName: 'v_people' }];
      const collectionWriter = [writer[0], { ...writer[1], pureName: 'people2' }];
      results.push(await runners[name].run({ reader: collectionReader, writer: collectionWriter, options }));
      const database = sqlite.openClient(target.databaseFile);
      const tables = ['people', 'people2'].map(x => database.prepare(`SELECT * FROM ${x}`).all());
      database.close();
      contents[name] = { errors: results.map(x => x.error), tables };
    }
    assert.equal(contents.js.tables[0].length, 50);
    assert.deepEqual(contents.rust, contents.js);
  });

  // JS inserts documents by 101
  const existing = [{ _id: 250 }];
  test('import of a duplicate ID', async () => {
    const rows = range(400, x => ({ _id: x, x }));
    const { result, content } = await compareImport(jsonl('duplicate.jsonl', rows), { existing });
    assert.match(result.error.message, /duplicate key/);
    assert.equal(content.length, 251);
  });

  test('import of invalid JSON', async () => {
    const rows = [...range(150, x => ({ _id: x })), '{"_id":1000', ...range(5, x => ({ _id: 2000 + x }))];
    const fileName = jsonl('invalid.jsonl', rows)[1].fileName;
    const job = {
      reader: ['jsonLinesReader', { fileName }],
      writer: ['tableWriter', { connection, pureName: 'invalid' }],
      options,
    };
    const js = await runners.js.run(job);
    await db.collection('invalid').deleteMany({});
    const rust = await runners.rust.run(job);
    assert.equal(rust.error.message, js.error.message);
  });

  async function importRows(rows) {
    const collection = db.collection('imported_rows');
    const results = {};
    for (const [name, runner] of Object.entries(runners)) {
      await collection.deleteMany({});
      const writer = ['tableWriter', { connection, pureName: 'imported_rows' }];
      const { error } = await runner.run({ reader: jsonl('rows.jsonl', rows), writer, options });
      results[name] = { error: error?.message ?? null, count: await collection.countDocuments() };
    }
    assert.deepEqual(results.rust, results.js);
    return results.js;
  }

  test('import of rows which fill all batches', async () => {
    assert.deepEqual(await importRows(range(202, x => ({ _id: x }))), { error: null, count: 202 });
    assert.deepEqual(await importRows([{ __isStreamHeader: true }]), { error: null, count: 0 });
  });

  test('import of a value which cannot be converted', async () => {
    const rows = [...range(150, x => ({ _id: x })), { _id: 150, a: { $oid: 'x' } }];
    const { error, count } = await importRows(rows);
    assert.match(error, /24 character hex string/);
    assert.equal(count, 101);
  });

  test('import of many rows', async () => {
    const rows = range(25000, x => ({ _id: x, a: { $date: x }, b: { $numberLong: '5' }, text: 'x'.repeat(500) }));
    assert.deepEqual(await importRows(rows), { error: null, count: 25000 });
  });

  test('import of big documents', async () => {
    const rows = range(5, x => ({ _id: x, text: 'x'.repeat(14 * 1024 * 1024) }));
    assert.deepEqual(await importRows(rows), { error: null, count: 5 });
    const { error } = await importRows([{ _id: 1, text: 'x'.repeat(17 * 1024 * 1024) }]);
    assert.match(error, /Document is larger than the maximum size 16777216/);
  });

  test('wrong password', { skip: !serverConnection.user && 'MONGO_USER is not set' }, async () => {
    const reader = ['tableReader', { connection: { ...connection, password: 'wrong' }, pureName: 'people' }];
    const job = { reader, writer: ['jsonLinesWriter', { fileName: file('wrong.jsonl') }], options };
    const [js, rust] = await Promise.all([runners.js.run(job), runners.rust.run(job)]);
    assert.deepEqual(rust.error, js.error);
    assert.match(js.error.message, /Authentication failed/);
  });
});
