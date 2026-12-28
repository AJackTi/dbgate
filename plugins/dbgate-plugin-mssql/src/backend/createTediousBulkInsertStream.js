const { createBulkInsertStreamBase, getLogger, extractErrorLogData, getObjectJson } =
  global.DBGATE_PACKAGES['dbgate-tools'];
const tedious = require('tedious');
const getConcreteType = require('./getConcreteType');
const _ = require('lodash');
const logger = getLogger('tediousBulkInsertStream');

const { TYPES } = tedious;
const STRING_TYPES = [TYPES.Char, TYPES.NChar, TYPES.VarChar, TYPES.NVarChar, TYPES.Text, TYPES.NText];

function convertValue(value, isString) {
  if (value == null) return null;
  value = value.$bigint ?? value.$decimal ?? value;
  if (isString) return getObjectJson(value) ?? value.toString();
  if (value.$binary?.base64 != null) return Buffer.from(value.$binary.base64, 'base64');
  if (value.type == 'Buffer' && Array.isArray(value.data)) return Buffer.from(value.data);
  return value;
}

function runBulkInsertBatch(dbhan, tableName, writable, rows) {
  return new Promise((resolve, reject) => {
    const options = { keepNulls: true };

    // instantiate - provide the table where you'll be inserting to, options and a callback
    const bulkLoad = dbhan.client.newBulkLoad(tableName, options, (error, rowCount) => {
      if (error) reject(error);
      else resolve();
    });

    const stringColumns = new Set();

    for (const column of writable.columnNames) {
      const tcol = writable.templateColumns.find(x => x.columnName == column);

      const type = tcol
        ? getConcreteType(tcol.driverNativeColumn.type, tcol.driverNativeColumn.dataLength)
        : TYPES.NVarChar;

      if (STRING_TYPES.includes(type)) stringColumns.add(column);

      bulkLoad.addColumn(column, type, {
        nullable: tcol ? !tcol.notNull : true,
        length: tcol ? tcol.driverNativeColumn.dataLength : undefined,
        precision: tcol ? tcol.driverNativeColumn.precision : undefined,
        scale: tcol ? tcol.driverNativeColumn.scale : undefined,
      });
    }

    const rowsMapped = rows.map(row => _.mapValues(row, (v, k) => convertValue(v, stringColumns.has(k))));
    // console.log('IMPORT ROWS', rowsMapped);

    dbhan.client.execBulkLoad(bulkLoad, rowsMapped);
  });
}

/**
 *
 * @param {import('dbgate-types').EngineDriver} driver
 */
function createTediousBulkInsertStream(driver, stream, dbhan, name, options) {
  const writable = createBulkInsertStreamBase(driver, stream, dbhan, name, options);

  const fullName = name.schemaName
    ? `${driver.dialect.quoteIdentifier(name.schemaName)}.${driver.dialect.quoteIdentifier(name.pureName)}`
    : driver.dialect.quoteIdentifier(name.pureName);

  writable.send = async () => {
    if (writable.buffer.length == 0) return;

    if (!writable.templateColumns) {
      const fullNameQuoted = name.schemaName
        ? `${driver.dialect.quoteIdentifier(name.schemaName)}.${driver.dialect.quoteIdentifier(name.pureName)}`
        : driver.dialect.quoteIdentifier(name.pureName);

      const respTemplate = await driver.query(dbhan, `SELECT * FROM ${fullNameQuoted} WHERE 1=0`, {
        addDriverNativeColumn: true,
      });
      writable.templateColumns = respTemplate.columns;
    }

    const rows = writable.buffer;
    writable.buffer = [];

    try {
      await runBulkInsertBatch(dbhan, fullName, writable, rows);
      writable.rowsReporter.add(rows.length);
    } catch (err) {
      logger.error(extractErrorLogData(err), 'DBGM-00199 Error during bulk insert, insert stopped');
      // writable.emit('error', err);
      writable.destroy(err);
    }
  };

  return writable;
}

module.exports = createTediousBulkInsertStream;
