const { quoteFullName, fullNameToString, getLogger } = require('dbgate-tools');
const requireEngineDriver = require('../utility/requireEngineDriver');
const { connectUtility } = require('../utility/connectUtility');
const { nativeCopyReader } = require('../utility/rustCopy');
const logger = getLogger('tableReader');

/**
 * Creates reader object for {@link copyStream} function. This reader object reads data from table or view.
 * @param {object} options
 * @param {connectionType} options.connection - connection object
 * @param {object} options.systemConnection - system connection (result of driver.connect). If not provided, new connection will be created
 * @param {object} options.driver - driver object. If not provided, it will be loaded from connection
 * @param {string} options.pureName - table name
 * @param {string} options.schemaName - schema name
 * @returns {Promise<readerType>} - reader object
 */
async function tableReader({ connection, systemConnection, pureName, schemaName, driver }) {
  if (!driver) {
    driver = requireEngineDriver(connection);
  }
  const dbhan = systemConnection || (await connectUtility(driver, connection, 'read'));

  const fullName = { pureName, schemaName };

  if (driver.databaseEngineTypes.includes('document')) {
    // @ts-ignore
    logger.info(`DBGM-00064 Reading collection ${fullNameToString(fullName)}`);
    // @ts-ignore
    return await nativeCopyReader(
      { type: 'document', connection, connectionMode: 'read', systemConnection, sql: JSON.stringify(fullName) },
      () => driver.readQuery(dbhan, JSON.stringify(fullName))
    );
  }

  const query = `select * from ${quoteFullName(driver.dialect, fullName)}`;
  const readQuery = structure =>
    nativeCopyReader(
      { type: 'query', connection, connectionMode: 'read', systemConnection, sql: query, structure },
      () => driver.readQuery(dbhan, query, structure)
    );

  const table = await driver.analyseSingleObject(dbhan, fullName, 'tables');
  if (table) {
    // @ts-ignore
    logger.info(`DBGM-00065 Reading table ${fullNameToString(table)}`);
    // @ts-ignore
    return await readQuery(table);
  }
  const view = await driver.analyseSingleObject(dbhan, fullName, 'views');
  if (view) {
    // @ts-ignore
    logger.info(`DBGM-00066 Reading view ${fullNameToString(view)}`);
    // @ts-ignore
    return await readQuery(view);
  }

  return await readQuery(undefined);
}

module.exports = tableReader;
