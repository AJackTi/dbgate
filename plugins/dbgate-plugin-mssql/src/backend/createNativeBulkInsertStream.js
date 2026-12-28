const { createBulkInsertStreamBase, getLogger, extractErrorLogData } = global.DBGATE_PACKAGES['dbgate-tools'];

const logger = getLogger('nativeBulkInsertStream');

function runBulkInsertBatch(dbhan, tableName, writable, rows) {
  return new Promise((resolve, reject) => {
    const tableMgr = dbhan.client.tableMgr();
    tableMgr.bind(tableName, bulkMgr => {
      bulkMgr.insertRows(rows, err => {
        if (err) reject(err);
        resolve();
      });
    });
  });
}

/**
 *
 * @param {import('dbgate-types').EngineDriver} driver
 */
function createNativeBulkInsertStream(driver, stream, dbhan, name, options) {
  const writable = createBulkInsertStreamBase(driver, stream, dbhan, name, options);

  const fullName = name.schemaName
    ? `${driver.dialect.quoteIdentifier(name.schemaName)}.${driver.dialect.quoteIdentifier(name.pureName)}`
    : driver.dialect.quoteIdentifier(name.pureName);

  writable.send = async () => {
    const rows = writable.buffer;
    writable.buffer = [];

    if (rows.length == 0) return;
    try {
      await runBulkInsertBatch(dbhan, fullName, writable, rows);
      writable.rowsReporter.add(rows.length);
    } catch (err) {
      logger.error(extractErrorLogData(err), 'DBGM-00000 Error during bulk insert, insert stopped');
      writable.destroy(err);
    }
  };

  return writable;
}

module.exports = createNativeBulkInsertStream;
