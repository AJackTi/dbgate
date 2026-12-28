const _ = require('lodash');
const csv = require('csv');
const fs = require('fs');
const stream = require('stream');
const { DBFFile } = require('dbffile');
const nativeHeader = require('./nativeHeader');

const { getLogger, extractErrorLogData } = global.DBGATE_PACKAGES['dbgate-tools'];

const logger = getLogger('dbfReader');

let dbgateApi;

function getFieldType(field) {
  const { type, size } = field;
  switch (type) {
    case 'C':
      return `varchar(${size})`;
    case 'N':
      return 'numeric';
    case 'F':
      return 'float';
    case 'Y':
      return 'money';
    case 'I':
      return 'int';
    case 'L':
      return 'boolean';
    case 'D':
      return 'date';
    case 'T':
      return 'datetime';
    case 'B':
      return 'double';
    case 'M':
      return 'varchar(max)';
    default:
      return 'string';
  }
}

const getColumns = (dbf) =>
  dbf.fields.map((field) => ({
    columnName: field.name,
    dataType: getFieldType(field),
  }));

async function reader({ fileName, encoding = 'ISO-8859-1', includeDeletedRecords = false, limitRows = undefined }) {
  console.log(`Reading file ${fileName}`);
  const downloadedFile = await dbgateApi.download(fileName);
  const createStream = () => createJsStream({ downloadedFile, encoding, includeDeletedRecords, limitRows });
  // not available in older versions of the API
  if (!dbgateApi.nativeCopyReader) return createStream();

  const getHeader = () => nativeHeader({ fileName: downloadedFile, encoding, includeDeletedRecords, getColumns });
  return dbgateApi.nativeCopyReader({ type: 'dbf', fileName: downloadedFile, limitRows, getHeader }, createStream);
}

function createJsStream({ downloadedFile, encoding, includeDeletedRecords, limitRows }) {
  const pass = new stream.PassThrough({
    objectMode: true,
  });

  (async () => {
    try {
      // Open the DBF file
      const dbf = await DBFFile.open(downloadedFile, { encoding, includeDeletedRecords });

      // the library would return random rows
      const { size } = await fs.promises.stat(downloadedFile);
      if (size < dbf._headerLength + dbf.recordCount * dbf._recordLength) {
        throw new Error('DBGM-00000 DBF file is not complete');
      }

      pass.write({
        __isStreamHeader: true,
        columns: getColumns(dbf),
      });

      let readedRows = 0;
      // Read each record and push it into the stream
      for await (const record of dbf) {
        // Emit the record as a chunk
        pass.write(record);
        readedRows++;
        if (limitRows && readedRows >= limitRows) {
          break;
        }
      }

      pass.end();
    } catch (error) {
      // If any error occurs, destroy the stream with the error
      logger.error(extractErrorLogData(error), 'DBGM-00187 Error reading DBF file');
      pass.destroy(error);
    }
  })();

  return pass;
}

reader.initialize = (dbgateEnv) => {
  dbgateApi = dbgateEnv.dbgateApi;
};

module.exports = reader;
