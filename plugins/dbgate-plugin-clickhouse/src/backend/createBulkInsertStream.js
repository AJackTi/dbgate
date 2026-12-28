const { createBulkInsertStreamBase, getLogger, extractErrorLogData } = global.DBGATE_PACKAGES['dbgate-tools'];
const _ = require('lodash');

const logger = getLogger('clickhouseBulkInsert');

/** Numbers from other databases, which are not exact in JS */
function convertValue(value) {
  const number = value?.$bigint ?? value?.$decimal;
  if (!_.isString(number) || !/^-?\d+(\.\d+)?$/.test(number)) return value;
  // the server accepts numbers in strings, but not for all types
  return JSON.rawJSON ? JSON.rawJSON(number) : number;
}

/**
 *
 * @param {import('dbgate-types').EngineDriver} driver
 */
function createClickhouseBulkInsertStream(driver, stream, dbhan, name, options) {
  const writable = createBulkInsertStreamBase(driver, stream, dbhan, name, options);

  writable.send = async () => {
    const rows = writable.buffer;
    writable.buffer = [];
    if (rows.length == 0) return;

    try {
      await dbhan.client.insert({
        table: writable.fullNameQuoted,
        values: rows.map((row) => _.mapValues(row, convertValue)),
        format: 'JSONEachRow',
      });
      writable.rowsReporter.add(rows.length);
    } catch (err) {
      logger.error(extractErrorLogData(err), 'DBGM-00000 Error during bulk insert, insert stopped');
      writable.destroy(err);
    }
  };

  return writable;
}

module.exports = createClickhouseBulkInsertStream;
