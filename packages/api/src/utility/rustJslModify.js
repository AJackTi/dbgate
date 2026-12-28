const crypto = require('crypto');
const fs = require('fs');
const _ = require('lodash');
const { removeTablePairingId } = require('dbgate-tools');
const { requestJsl, closeJsl } = require('./rustJsl');
const { getRustSidecarPath } = require('./rustSidecarPath');

function isSupportedChangeSet(changeSet) {
  const { inserts, updates, deletes, dataUpdateCommands } = changeSet || {};
  const isIndex = item => Number.isInteger(item?.existingRowIndex) && item.existingRowIndex >= 0;
  return (
    Array.isArray(inserts) &&
    Array.isArray(updates) &&
    Array.isArray(deletes) &&
    !dataUpdateCommands &&
    updates.every(isIndex) &&
    deletes.every(isIndex)
  );
}

// The same result as in modifyJsonLinesReader
function getChangedRow(row, isDeleted, update) {
  if (!update) return isDeleted ? null : row;
  if (update.document) return update.document;
  return _.omitBy({ ...(isDeleted ? null : row), ...update.fields }, v => v?.$$undefined$$);
}

/**
 * Saves copy of a JSONL file with applied change set in the Rust sidecar. Returns false, when the file has to be created
 * by the JS implementation.
 * @returns {Promise<boolean>}
 */
async function modifyJslFile(fileName, targetFile, changeSet) {
  if (!getRustSidecarPath() || !isSupportedChangeSet(changeSet)) return false;
  try {
    const target = fs.existsSync(targetFile) ? fs.realpathSync(targetFile) : null;
    if (target && target == fs.realpathSync(fileName)) return false;
  } catch (err) {
    return false;
  }

  const datastore = crypto.randomUUID();
  try {
    // the first change of a row is used
    const updates = new Map([...changeSet.updates].reverse().map(x => [x.existingRowIndex, x]));
    const deletes = new Set(changeSet.deletes.map(x => x.existingRowIndex));
    const updateIndexes = [...updates.keys()];
    const response = await requestJsl({ msgtype: 'getRowsAt', datastore, file: fileName, indexes: updateIndexes });
    if (!response) return false;

    const rows = new Map(updateIndexes.map((index, i) => [index, response.rows[i]]));
    const indexes = _.uniq([...updateIndexes, ...deletes]);
    const changedRows = indexes.map(index => getChangedRow(rows.get(index), deletes.has(index), updates.get(index)));
    const insertedRows = changeSet.inserts.map(insert => ({ ...insert.document, ...insert.fields }));
    // jsonLinesWriter could skip it as a header
    if ([...changedRows, ...insertedRows].some(row => row?.__isStreamHeader)) return false;

    const header = changeSet.structure && {
      ...removeTablePairingId(changeSet.structure),
      __isStreamHeader: true,
    };
    // @ts-ignore
    if (header?.__isDynamicStructure) return false;

    const saved = await requestJsl({
      msgtype: 'modifyFile',
      datastore,
      file: fileName,
      target: targetFile,
      version: response.version,
      header: header ? JSON.stringify(header) : null,
      changes: indexes.map((index, i) => [index, changedRows[i] ? JSON.stringify(changedRows[i]) : null]),
      inserts: insertedRows.map(row => JSON.stringify(row)),
    });
    return !!saved;
  } finally {
    closeJsl(datastore);
  }
}

module.exports = { modifyJslFile };
