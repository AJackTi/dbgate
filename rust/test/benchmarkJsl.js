// Compares reading of a JSONL file for the data grid in JS and in the Rust sidecar, see rust/README.md.
// Usage: node benchmarkJsl.js
const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');
const { monitorEventLoopDelay, performance } = require('perf_hooks');
const { apiRequire } = require('./harness');

const JsonLinesDatastore = apiRequire('utility/JsonLinesDatastore');
const { modifyJslFile } = apiRequire('utility/rustJslModify');
const shell = apiRequire('shell/index');

const ROWS = Number(process.env.ROWS || 500000);
const RUNS = Number(process.env.RUNS || 3);
const sidecar = process.env.DBGATE_RUST_SIDECAR;
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'jsl-benchmark-'));
const file = path.join(directory, 'data.jsonl');
const target = path.join(directory, 'target.jsonl');

function createFile() {
  const output = fs.openSync(file, 'w');
  let text = JSON.stringify({ __isStreamHeader: true, columns: [{ columnName: 'id' }] }) + '\n';
  for (let id = 1; id <= ROWS; id++) {
    const row = {
      id,
      name: `name ${id}`,
      hash: crypto.createHash('md5').update(String(id)).digest('hex'),
      price: { $decimal: (id * 1.25).toFixed(2) },
      big: id * 1000,
      flag: id % 3 == 0,
      created: new Date(1.7e12 + id * 60000).toISOString(),
      ratio: id % 5 ? id / 7 : null,
      note: id % 4 ? `Příliš žluťoučký ${id % 1000}` : null,
      status: ['new', 'open', 'closed'][id % 3],
    };
    text += JSON.stringify(row) + '\n';
    if (text.length > 1e6 || id == ROWS) {
      fs.writeSync(output, text);
      text = '';
    }
  }
  fs.closeSync(output);
}

const column = columnName => ({ exprType: 'column', columnName });
const like = (left, value) => ({ conditionType: 'like', left, right: { exprType: 'value', value } });
const rare = {
  conditionType: 'binary',
  operator: '=',
  left: column('hash'),
  right: { exprType: 'value', value: 'missing' },
};
const search = { conditionType: 'anyColumnPass', placeholderCondition: like({ exprType: 'placeholder' }, '%missing%') };
const sort = uniqueName => [{ uniqueName, order: 'DESC' }];
const changeSet = {
  inserts: [],
  deletes: [],
  updates: Array.from({ length: 100 }, (_, i) => ({ existingRowIndex: i * 7, fields: { name: 'x' } })),
};

const OPERATIONS = {
  'first page': x => x.getRows(0, 100),
  'page at the end': x => x.getRows(ROWS - 100, 100),
  'filter, no match': x => x.getRows(0, 100, rare),
  'filter with contains': x => x.getRows(0, 100, like(column('note'), '%missing%')),
  'search in all columns': x => x.getRows(0, 100, search),
  'sort by number': x => x.getRows(0, 100, null, sort('id')),
  'sort by text': x => x.getRows(0, 100, null, sort('hash')),
  'sort by nullable text': x => x.getRows(0, 100, null, sort('note')),
  'sort and filter': x => x.getRows(0, 100, rare, sort('hash')),
  'field values': x => x.loadFieldValues('status'),
  'save 100 changes': async () => {
    if (await modifyJslFile(file, target, changeSet)) return;
    const reader = await shell.modifyJsonLinesReader({ fileName: file, changeSet });
    await shell.copyStream(reader, await shell.jsonLinesWriter({ fileName: target }));
  },
};

async function measure(implementation, operation) {
  process.env.DBGATE_RUST_SIDECAR = implementation == 'rust' ? sidecar : '';
  const datastore = new JsonLinesDatastore(file);
  const delay = monitorEventLoopDelay({ resolution: 1 });
  delay.enable();
  await new Promise(resolve => setTimeout(resolve, 20));
  delay.reset();
  const cpu = process.cpuUsage();
  const start = performance.now();
  await operation(datastore);
  const duration = performance.now() - start;
  const { user, system } = process.cpuUsage(cpu);
  await new Promise(resolve => setTimeout(resolve, 5));
  delay.disable();
  await datastore.dispose();
  return [duration, (user + system) / 1000, delay.max / 1e6];
}

const median = values => values.sort((a, b) => a - b)[Math.floor(values.length / 2)];

async function run() {
  createFile();
  console.log(`${ROWS} rows, ${Math.round(fs.statSync(file).size / 1e6)} MB, median of ${RUNS} runs in milliseconds`);
  console.log('                         time            CPU of API      longest block of event loop');
  console.log('                         JS     Rust     JS     Rust     JS     Rust');
  // starts the process
  await measure('rust', OPERATIONS['first page']);
  for (const [name, operation] of Object.entries(OPERATIONS)) {
    const results = { js: [], rust: [] };
    for (let i = 0; i < RUNS; i++) {
      for (const implementation of ['js', 'rust'])
        results[implementation].push(await measure(implementation, operation));
    }
    const cells = [0, 1, 2].flatMap(index => ['js', 'rust'].map(x => median(results[x].map(y => y[index]))));
    console.log(name.padEnd(22) + cells.map(x => x.toFixed(x < 10 ? 1 : 0).padStart(6)).join('  '));
  }
}

run()
  .catch(err => {
    console.error(err);
    process.exitCode = 1;
  })
  .finally(() => fs.rmSync(directory, { recursive: true }));
