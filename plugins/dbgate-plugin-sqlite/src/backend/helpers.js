// @ts-check
const stream = require('stream');
const { createBulkInsertStreamBase } = global.DBGATE_PACKAGES['dbgate-tools'];

function runStreamItem(dbhan, sql, options, rowCounter, engine) {
  const stmt = dbhan.client.prepare(sql);
  if (stmt.reader) {
    const columns = stmt.columns();
    // const rows = stmt.all();

    options.recordset(
      columns.map((col) => ({
        columnName: col.name,
        dataType: col.type,
      })),
      { engine }
    );

    for (const row of stmt.iterate()) {
      options.row(modifyRow(row, columns));
    }
  } else {
    const info = stmt.run();
    rowCounter.count += Number(info.changes);
    if (!rowCounter.date) rowCounter.date = new Date().getTime();
    if (new Date().getTime() - rowCounter.date > 1000) {
      options.info({
        message: `${rowCounter.count} rows affected`,
        time: new Date(),
        severity: 'info',
        rowsAffected: rowCounter.count,
      });
      rowCounter.count = 0;
      rowCounter.date = null;
    }
  }
}

/** Waits also for closing of the stream, eg. when its reader has failed. */
async function waitForDrain(stream) {
  if (stream.destroyed) return;
  await new Promise((resolve) => {
    const finish = () => {
      stream.off('drain', finish);
      stream.off('close', finish);
      resolve();
    };
    stream.on('drain', finish);
    stream.on('close', finish);
  });
}

// database file -> readers with an open statement
const activeReaders = new Map();

class RowReader {
  constructor(stmt) {
    this.iterator = stmt.iterate();
    this.loadedRows = null;
  }
  next() {
    return (this.loadedRows ?? this.iterator).next();
  }
  /** Reads the rest of rows into memory, which releases the lock of the database. */
  loadAll() {
    this.loadedRows ??= [...this.iterator].values();
  }
  close() {
    this.iterator.return();
  }
}

const isFile = (fileName) => !!fileName && !fileName.startsWith(':');

/**
 * Sends rows of the statement into the stream. Errors are errors of the stream.
 */
async function sendRows(client, stmt, pass) {
  const readers = activeReaders.get(client.name) ?? new Set();
  let reader = null;
  try {
    const columns = stmt.columns();
    reader = new RowReader(stmt);
    if (isFile(client.name)) {
      activeReaders.set(client.name, readers);
      readers.add(reader);
    }
    for (;;) {
      const { done, value } = reader.next();
      if (done) break;
      if (!pass.write(modifyRow(value, columns))) await waitForDrain(pass);
      if (pass.destroyed) return;
    }
    pass.end();
  } catch (err) {
    pass.destroy(err);
  } finally {
    reader?.close();
    readers.delete(reader);
    if (readers.size == 0) activeReaders.delete(client.name);
  }
}

/** Table cannot be written when the same file is being read by another connection of this process. */
function releaseReaders(client) {
  for (const reader of activeReaders.get(client.name) ?? []) reader.loadAll();
}

function createBulkInsertStream(driver, dbhan, name, options) {
  const writable = createBulkInsertStreamBase(driver, stream, dbhan, name, options);
  const { send, checkStructure } = writable;
  writable.send = () => {
    releaseReaders(dbhan.client);
    return send();
  };
  writable.checkStructure = () => {
    releaseReaders(dbhan.client);
    return checkStructure();
  };
  return writable;
}

function modifyRow(row, columns) {
  columns.forEach((col) => {
    const value = row[col.name];
    if (typeof value === 'bigint') {
      const parsed = Number(value);
      row[col.name] = Number.isSafeInteger(parsed) ? parsed : { $bigint: value.toString() };
    } else if (value instanceof Uint8Array || value instanceof ArrayBuffer) {
      row[col.name] = { $binary: { base64: Buffer.from(value).toString('base64') } };
    }
  });
  return row;
}

module.exports = {
  runStreamItem,
  waitForDrain,
  sendRows,
  createBulkInsertStream,
  modifyRow,
};
