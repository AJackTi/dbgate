const _ = require('lodash');
const { changeSetToSql } = require('dbgate-datalib');
const { scriptToSql } = require('dbgate-sqltree');

function validateQueryResultChangeSet(driver, changeSet) {
  if (!driver.databaseEngineTypes?.includes('sql') || !driver.supportsEditableQueryResults) {
    throw new Error('DBGM-00405 Editable query results are not supported by this driver');
  }
  if (changeSet?.inserts?.length > 0 || changeSet?.deletes?.length > 0) {
    throw new Error('DBGM-00406 Query result saving supports UPDATE operations only');
  }
  for (const update of changeSet?.updates || []) {
    if (!update.pureName) {
      throw new Error('DBGM-00407 Query result update is missing target table');
    }
    if (_.isEmpty(update.fields)) {
      throw new Error('DBGM-00408 Query result update is missing changed fields');
    }
    if (_.isEmpty(update.condition)) {
      throw new Error('DBGM-00409 Query result update is missing row condition');
    }
    if (Object.values(update.condition).some(value => value === null || value === undefined)) {
      throw new Error('DBGM-00410 Query result update has incomplete row condition');
    }
  }
}

/** SQL for saving changes in a query result, `sql` is used if it was already created by the caller */
function getQueryResultUpdateSql(driver, changeSet, sql) {
  validateQueryResultChangeSet(driver, changeSet);
  if (sql) return sql;
  const script = changeSetToSql({ ...changeSet, inserts: [], deletes: [] }, null, driver.dialect);
  if (script.some(command => command.commandType != 'update')) {
    throw new Error('DBGM-00412 Query result saving supports UPDATE operations only');
  }
  return scriptToSql(driver, script);
}

module.exports = {
  getQueryResultUpdateSql,
};
