// File formats of import and export in the Rust sidecar, see rustCopy.js
const _ = require('lodash');
const stream = require('stream');
const { parserStream } = require('stream-json');
const { removeTablePairingId } = require('dbgate-tools');

const isUtf8 = ({ encoding }) => ['utf-8', 'utf8'].includes(encoding?.toLowerCase());
const isLimit = ({ limitRows }) => !limitRows || (Number.isInteger(limitRows) && limitRows > 0);
// half of a surrogate pair cannot be passed to the sidecar
const isText = value => value == null || (_.isString(value) && !/[\ud800-\udfff]/u.test(value));
const isIndex = value => Number.isInteger(value) && value >= 0;

/** Values, which don't exist in JSON, would be lost in the message for the sidecar. */
function isJsonValue(value) {
  const text = JSON.stringify(value);
  return !/\\ud[89a-f]/.test(text) && _.isEqual(JSON.parse(text), value);
}

const isRowChange = ({ existingRowIndex, document, fields }) =>
  isIndex(existingRowIndex) && [document, fields].every(x => x == null || _.isPlainObject(x));

function isSupportedChangeSet({ structure, inserts, updates, deletes, dataUpdateCommands }) {
  return (
    !dataUpdateCommands &&
    [inserts, updates, deletes].every(_.isArray) &&
    [...updates, ...deletes].every(isRowChange) &&
    inserts.every(x => isRowChange({ ...x, existingRowIndex: 0 })) &&
    isJsonValue([structure ?? null, inserts, updates, deletes])
  );
}

const isSupportedReader = {
  xml: options => isUtf8(options) && isText(options.itemElementName),
  json: options =>
    isUtf8(options) && isLimit(options) && isText(options.keyField) && isText(options.rootField ?? undefined),
  dbf: isLimit,
  xlsx: options => isLimit(options) && _.isString(options.sheetName) && isText(options.sheetName),
  changes: options => {
    const { changeSet, mergedRows, mergeKey, mergeMode } = options;
    if (!isUtf8(options) || !isLimit(options)) return false;
    if (changeSet) return isSupportedChangeSet(changeSet);
    if (!mergedRows || !mergeKey) return true;
    return (
      mergeMode != 'merge' && _.isArray(mergedRows) && mergedRows.every(_.isPlainObject) && isJsonValue(mergedRows)
    );
  },
};

const isSupportedWriter = {
  xml: options => isUtf8(options) && isText(options.itemElementName) && isText(options.rootElementName),
  xlsx: () => true,
};

function getChanges({ changeSet, mergedRows, mergeKey, limitRows }) {
  if (changeSet) {
    const { structure, updates, deletes, inserts } = changeSet;
    const header = structure ? { ...removeTablePairingId(structure), __isStreamHeader: true } : null;
    return { limitRows, header, updates, deletes, inserts };
  }
  return { inserts: mergedRows && mergeKey ? mergedRows.map(document => ({ document })) : [] };
}

/** @returns {Promise<any>} options for the sidecar, null when the file has to be read by the JS implementation */
async function getFormatReader(options) {
  const { type, fileName } = options;
  switch (type) {
    case 'xml':
      return _.pick(options, ['type', 'fileName', 'itemElementName']);
    case 'json':
      return _.pick(options, ['type', 'fileName', 'jsonStyle', 'keyField', 'rootField', 'limitRows']);
    case 'xlsx':
      return _.pick(options, ['type', 'fileName', 'sheetName', 'skipHeaderRows', 'limitRows']);
    case 'dbf': {
      const header = await options.getHeader();
      return header && { type, fileName, limitRows: options.limitRows, ...header };
    }
    case 'changes':
      return { type, fileName, ...getChanges(options) };
  }
}

/**
 * Fails with the same error as jsonReader.
 *
 * @param {string} text - part of the document
 * @returns {Promise<never>}
 */
async function checkJsonDocument(text) {
  await stream.promises.pipeline(
    stream.Readable.from([text]),
    parserStream(),
    new stream.Writable({ objectMode: true, write: (chunk, encoding, callback) => callback() })
  );
  throw new Error('DBGM-00000 Invalid JSON');
}

/** Copying to XLSX can be refused after the query was already executed. */
const canRepeatReader = ({ type, sql }) => type != 'query' || /^\s*select\b/i.test(sql);

module.exports = {
  isSupportedReader,
  isSupportedWriter,
  getFormatReader,
  checkJsonDocument,
  canRepeatReader,
};
