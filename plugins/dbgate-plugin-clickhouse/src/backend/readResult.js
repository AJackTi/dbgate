const _ = require('lodash');
const { parseError } = require('@clickhouse/client');

const TEXT_TYPES = ['String', 'Enum', 'JSON', 'Object', 'Dynamic', 'Variant'];

/** Numbers of these types can lose precision in JSON.parse */
function getExactKind(dataType) {
  const type = dataType.replace(/^LowCardinality\(/, '').replace(/^Nullable\(/, '');
  if (type.startsWith('Decimal')) return '$decimal';
  if (/^U?Int(64|128|256)/.test(type)) return '$bigint';
  return null;
}

/** Texts of items of a JSON array */
function splitArray(text) {
  const items = [];
  let depth = 0;
  let start = 0;
  // strings are skipped as a whole
  for (const { 0: token, index } of text.matchAll(/"(?:[^"\\]|\\.)*"|[[\]{},]/g)) {
    if (token == ',' && depth == 1) {
      items.push(text.substring(start, index).trim());
      start = index + 1;
    } else if (token == '[' || token == '{') {
      depth += 1;
      if (depth == 1) start = index + 1;
    } else if (token == ']' || token == '}') {
      depth -= 1;
      if (depth == 0) items.push(text.substring(start, index).trim());
    }
  }
  return items;
}

/** Number in the same format as from other databases, undefined when it is exact also as a number */
function getExactValue(text, kind) {
  if (!/^-?\d+(\.\d+)?$/.test(text)) return undefined;
  if (kind == '$bigint') return Number.isSafeInteger(Number(text)) ? undefined : { $bigint: text };
  const digits = text.replace(/[-.]/g, '').replace(/^0+/, '');
  return digits.length <= 15 || String(Number(text)) == text ? undefined : { $decimal: text };
}

/**
 * Reads result of a query in the format JSONCompactEachRowWithNamesAndTypes.
 *
 * @param {any} resultSet
 * @param {{ onColumns: (columns: any[]) => any, onRow: (row: any) => any }} handlers - returned promises are awaited
 */
async function readResult(resultSet, { onColumns, onRow }) {
  let names = null;
  let types = null;
  let kinds = [];
  let detectsExceptions = false;

  for await (const rows of resultSet.stream()) {
    for (const row of rows) {
      const values = row.json();
      if (!names) {
        names = values;
        continue;
      }
      if (!types) {
        types = values;
        kinds = types.map(getExactKind);
        if (!kinds.some((x) => x)) kinds = null;
        detectsExceptions = types.length != 1 || !TEXT_TYPES.some((x) => types[0].includes(x));
        await onColumns(names.map((columnName, i) => ({ columnName, dataType: types[i] })));
        continue;
      }
      // servers before 25.11 send an exception in the middle of a result as a row
      if (detectsExceptions && values.length == 1 && /^Code: .*Exception: /s.test(values[0])) {
        throw parseError(values[0]);
      }
      if (kinds && /[\d.]{16}/.test(row.text)) {
        const items = splitArray(row.text);
        kinds.forEach((kind, i) => {
          if (kind) values[i] = getExactValue(items[i], kind) ?? values[i];
        });
      }
      const promise = onRow(_.zipObject(names, values));
      if (promise) await promise;
    }
  }
}

module.exports = { readResult, splitArray, getExactValue, getExactKind };
