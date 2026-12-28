const {
  readResult,
  splitArray,
  getExactKind,
} = require('../../../../plugins/dbgate-plugin-clickhouse/src/backend/readResult');

async function read(lines) {
  const res = { columns: null, rows: [] };
  const rows = lines.map(text => ({ text, json: () => JSON.parse(text) }));
  const resultSet = {
    // parts of the result are arrays of rows
    async *stream() {
      yield rows.slice(0, 1);
      yield rows.slice(1);
    },
  };
  await readResult(resultSet, {
    onColumns: columns => {
      res.columns = columns.map(x => `${x.columnName}: ${x.dataType}`);
    },
    onRow: row => {
      res.rows.push(row);
    },
  });
  return res;
}

test('items of an array', () => {
  const items = ['1', '"a,\\"],["', '[1,[2,"]"]]', '{"x":[1,2],"y":"}"}', 'null', '-1.5e3'];
  expect(splitArray(`[${items.join(', ')}]`)).toEqual(items);
});

test('kinds of numbers', () => {
  expect(getExactKind('Nullable(UInt64)')).toBe('$bigint');
  expect(getExactKind('LowCardinality(Nullable(Int256))')).toBe('$bigint');
  expect(getExactKind('Decimal(38, 2)')).toBe('$decimal');
  for (const type of ['Int32', 'Float64', 'String', 'Array(UInt64)']) expect(getExactKind(type)).toBeNull();
});

test('exact numbers', async () => {
  const { columns, rows } = await read([
    '["a","b","c"]',
    '["UInt64","Nullable(Decimal(38, 2))","String"]',
    '[18446744073709551615, 12345678901234567890.12, "9007199254740993, x"]',
    '[5, null, ""]',
    '[9007199254740991, 1.5, "xxxxxxxxxxxxxxxxxxxxx"]',
  ]);
  expect(columns).toEqual(['a: UInt64', 'b: Nullable(Decimal(38, 2))', 'c: String']);
  expect(rows).toEqual([
    { a: { $bigint: '18446744073709551615' }, b: { $decimal: '12345678901234567890.12' }, c: '9007199254740993, x' },
    { a: 5, b: null, c: '' },
    { a: 9007199254740991, b: 1.5, c: 'xxxxxxxxxxxxxxxxxxxxx' },
  ]);
});

test('exception sent as a row', async () => {
  const exception = JSON.stringify(['Code: 395. DB::Exception: It has failed. (SOME_ERROR) (version 25.8)']);
  await expect(read(['["a","b"]', '["Int32","String"]', '[1,"x"]', exception])).rejects.toThrow('It has failed.');
  // text of the user
  expect((await read(['["a"]', '["String"]', exception])).rows.length).toBe(1);
});
