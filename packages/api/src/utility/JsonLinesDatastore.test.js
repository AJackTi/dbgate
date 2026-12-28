const fs = require('fs');
const os = require('os');
const path = require('path');

// uuid 14 is ESM only; jest can require() it only on Node 24.9+, so keep this suite runnable on older Node
jest.mock('uuid', () => {
  const { randomUUID } = require('crypto');
  return { v1: () => randomUUID(), v4: () => randomUUID() };
});

const JsonLinesDatastore = require('./JsonLinesDatastore');

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-datastore-'));
afterAll(() => fs.rmSync(directory, { recursive: true, force: true }));

let lastFile = 0;
function createDatastore(rows) {
  const file = path.join(directory, `${(lastFile += 1)}.jsonl`);
  const append = added => fs.appendFileSync(file, added.map(x => `${JSON.stringify(x)}\n`).join(''));
  append(rows);
  return { datastore: new JsonLinesDatastore(file), append };
}

const sort = [{ uniqueName: 'a', order: 'ASC' }];

test('values which are not texts can be searched', async () => {
  const rows = [{ a: 123 }, { a: 45 }, { a: 'x12' }, { a: null }, { a: true }, { a: { b: 12 } }, {}];
  const { datastore } = createDatastore(rows);
  expect((await datastore.loadFieldValues('a', '12')).map(x => x.value)).toEqual([123, 'x12', { b: 12 }]);
  await datastore.dispose();
});

test('sorted data contain rows added later', async () => {
  const { datastore, append } = createDatastore([{ a: 3 }, { a: 1 }]);
  expect(await datastore.getRows(0, 10, null, sort)).toEqual([{ a: 1 }, { a: 3 }]);
  for (const a of [2, 0]) {
    append([{ a }]);
    await datastore.notifyChanged();
    expect((await datastore.getRows(0, 10, null, sort)).some(x => x.a == a)).toBe(true);
  }
  expect(await datastore.getRows(0, 10, null, sort)).toEqual([{ a: 0 }, { a: 1 }, { a: 2 }, { a: 3 }]);
  await datastore.dispose();
});

test('file changed during sorting', async () => {
  const rows = Array.from({ length: 20000 }, (_, a) => ({ a }));
  const { datastore, append } = createDatastore(rows);
  const first = datastore.getRows(0, 1, null, sort);
  append([{ a: -1 }]);
  await datastore.notifyChanged();
  await first;
  expect(await datastore.getRows(0, 1, null, sort)).toEqual([{ a: -1 }]);
  await datastore.dispose();
});

test('order of equal rows is kept in big files', async () => {
  const rows = Array.from({ length: 120000 }, (_, id) => ({ id, a: id % 3 }));
  const { datastore } = createDatastore(rows);
  const sorted = await datastore.getRows(0, rows.length, null, sort);
  expect(sorted.length).toBe(rows.length);
  expect(
    sorted.every((x, i) => i == 0 || sorted[i - 1].a < x.a || (sorted[i - 1].a == x.a && sorted[i - 1].id < x.id))
  ).toBe(true);
  await datastore.dispose();
});
