const ObjectId = require('mongodb').ObjectId;
const { getLogger, extractErrorLogData } = global.DBGATE_PACKAGES['dbgate-tools'];
const { EJSON } = require('bson');

const logger = getLogger('mongoBulkInsert');

function createBulkInsertStream(driver, stream, dbhan, name, options) {
  const collectionName = name.pureName;
  const db = dbhan.getDatabase();

  const writable = new stream.Writable({
    objectMode: true,
  });

  writable.buffer = [];
  writable.wasHeader = false;

  writable.addRow = (row) => {
    if (!writable.wasHeader) {
      writable.wasHeader = true;
      if (row.__isStreamHeader) return;
    }
    if (options.createStringId) {
      row = {
        _id: new ObjectId().toString(),
        ...row,
      };
    }
    writable.buffer.push(EJSON.deserialize(row));
  };

  /** Drops or truncates the collection, only the first call does something. */
  writable.checkStructure = async () => {
    if (writable.wasStructureChecked) return;
    writable.wasStructureChecked = true;
    try {
      if (options.dropIfExists) {
        logger.info(`DBGM-00137 Dropping collection ${collectionName}`);
        await db
          .collection(collectionName)
          .drop()
          .catch((err) => {
            if (err.codeName != 'NamespaceNotFound') throw err;
          });
      } else if (options.truncate) {
        logger.info(`DBGM-00138 Truncating collection ${collectionName}`);
        await db.collection(collectionName).deleteMany({});
      }
    } catch (err) {
      logger.error(extractErrorLogData(err), 'DBGM-00139 Error during preparing mongo bulk insert collection, stopped');
      throw err;
    }
  };

  writable.send = async () => {
    const rows = writable.buffer;
    writable.buffer = [];
    // empty list of documents is refused by the driver
    if (rows.length == 0) return;
    try {
      await db.collection(collectionName).insertMany(rows);
    } catch (err) {
      logger.error(extractErrorLogData(err), 'DBGM-00197 Error bulk insert collection, stopped');
      throw err;
    }
  };

  writable.sendIfFull = async () => {
    if (writable.buffer.length > 100) {
      await writable.send();
    }
  };

  const writeRow = async (row) => {
    await writable.checkStructure();
    writable.addRow(row);
    await writable.sendIfFull();
  };

  writable._write = (chunk, encoding, callback) => {
    writeRow(chunk).then(() => callback(), callback);
  };

  const finish = async () => {
    await writable.checkStructure();
    await writable.send();
  };

  writable._final = (callback) => {
    finish().then(() => callback(), callback);
  };

  return writable;
}

module.exports = createBulkInsertStream;
