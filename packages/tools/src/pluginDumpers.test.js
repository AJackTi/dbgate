const tools = require('./index');

const previousPackages = global.DBGATE_PACKAGES;
global.DBGATE_PACKAGES = { ...previousPackages, 'dbgate-tools': tools };
const mssql = require('../../../plugins/dbgate-plugin-mssql/src/frontend/driver');
const oracle = require('../../../plugins/dbgate-plugin-oracle/src/frontend/driver');
global.DBGATE_PACKAGES = previousPackages;

const mssqlDriver = mssql.default ?? mssql;
const oracleDriver = [oracle.default ?? oracle].flat()[0];

const INJECTION = "x'); DROP TABLE t; --";
const ESCAPED = "x''); DROP TABLE t; --";

function dump(driver, callback) {
  const dmp = driver.createDumper();
  callback(dmp);
  return dmp.s;
}

/** Removes quoted names and string literals, the rest is executed as commands. */
const withoutStrings = sql => sql.replace(/\[(?:[^\]]|\]\])*\]|'(?:[^']|'')*'/g, '?');

describe('SQL Server', () => {
  const table = { schemaName: 'dbo', pureName: INJECTION, objectComment: INJECTION, columns: [] };
  const column = { ...table, columnName: INJECTION, columnComment: INJECTION, dataType: 'int' };

  test.each([
    ['createTableComment', dmp => dmp.createTableComment?.(table) ?? dmp.updateTableComment?.(table)],
    ['createColumnComment', dmp => dmp.createColumnComment?.(column) ?? dmp.updateColumnComment?.(column)],
    ['renameTable', dmp => dmp.renameTable(table, INJECTION)],
    ['renameColumn', dmp => dmp.renameColumn(column, INJECTION)],
    ['dropTable', dmp => dmp.dropTable({ ...table, pureName: "x'y" }, { testIfExists: true })],
  ])('texts are escaped: %s', (name, callback) => {
    const sql = dump(mssqlDriver, callback);
    expect(sql).not.toBe('');
    expect(withoutStrings(sql)).not.toMatch(/DROP TABLE t|'/);
  });

  test('comments of created table', () => {
    const sql = dump(mssqlDriver, dmp => dmp.createTable({ ...table, columns: [column] }));
    expect(sql).toContain(`N'${ESCAPED}'`);
    expect(withoutStrings(sql)).not.toMatch(/DROP TABLE t|'/);
  });
});

describe('Oracle', () => {
  test.each([
    ['date', "TO_DATE('x''y', "],
    ['TIMESTAMP', "TO_TIMESTAMP('x''y', "],
  ])('dates are escaped: %s', (dataType, expected) => {
    expect(dump(oracleDriver, dmp => dmp.putValue("x'y", dataType))).toContain(expected);
    expect(dump(oracleDriver, dmp => dmp.putValue(null, dataType))).toMatch(/^null$/i);
  });
});

describe('script in a transaction', () => {
  const run = async failing => {
    const commands = [];
    const driver = {
      ...tools.driverBase,
      dumperClass: tools.SqlDumper,
      supportsTransactions: true,
      getQuerySplitterOptions: () => ({ stringsBegins: [], stringsEnds: {}, stringEscapes: {} }),
      query: async (dbhan, sql) => {
        commands.push(sql.trim().replace(/;$/, ''));
        await new Promise(resolve => setTimeout(resolve, 5));
        if (failing.some(x => sql.toLowerCase().includes(x))) throw new Error(`failed ${sql}`);
        return { rows: [] };
      },
    };
    const error = await driver.script({}, 'select 1;', { useTransaction: true }).then(
      () => null,
      err => err.message.toLowerCase()
    );
    return { commands: commands.length, error };
  };

  test('is finished after commit', async () => expect(await run([])).toEqual({ commands: 3, error: null }));
  test('error of commit is reported', async () => expect((await run(['commit'])).error).toMatch('commit'));
  test('error of rollback does not replace the first one', async () =>
    expect((await run(['select', 'rollback'])).error).toMatch('select'));
});

test('getObjectJson', () => {
  const { getObjectJson } = tools;
  expect(getObjectJson({ a: [1] })).toBe('{"a":[1]}');
  expect(getObjectJson([1, null])).toBe('[1,null]');
  expect(getObjectJson(Object.create(null))).toBe('{}');
  for (const value of [null, undefined, 0, '', 'x', new Date(0)]) expect(getObjectJson(value)).toBeUndefined();
});
