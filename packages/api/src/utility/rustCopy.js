const _ = require('lodash');
const fs = require('fs');
const path = require('path');
const stream = require('stream');
const { spawn } = require('child_process');
const { driverBase, getLogger, extractErrorLogData } = require('dbgate-tools');

const requireEngineDriver = require('./requireEngineDriver');
const { isSupportedConnection, resolveConnection, readMessages } = require('./rustSidecar');
const { getRustSidecarPath } = require('./rustSidecarPath');
const rustCopyFormats = require('./rustCopyFormats');

const logger = getLogger('rustCopy');

// Streams created by functions in the shell directory have this property, when they can be replaced by the sidecar
const NATIVE_COPY = Symbol('nativeCopy');

const DIALECTS = {
  'postgres@dbgate-plugin-postgres': 'postgres',
  'mysql@dbgate-plugin-mysql': 'mysql',
  'mariadb@dbgate-plugin-mysql': 'mysql',
  'sqlite@dbgate-plugin-sqlite': 'sqlite',
  'mssql@dbgate-plugin-mssql': 'mssql',
  'oracle@dbgate-plugin-oracle': 'oracle',
  'clickhouse@dbgate-plugin-clickhouse': 'clickhouse',
};

const isUtf8 = ({ encoding }) => ['utf-8', 'utf8'].includes(encoding?.toLowerCase());
const isDelimiter = value => value == null || (/^[\x01-\x7f]$/.test(value) && !/["\r\n]/.test(value));
// lodash understands these characters as a path to a nested value
const isPropertyName = name => _.isString(name) && !/[.[\]]/.test(name);

const isNewConnection = ({ connection, systemConnection }) => _.isPlainObject(connection) && !systemConnection;

const isSupportedReader = {
  ...rustCopyFormats.isSupportedReader,
  query: isNewConnection,
  document: options => isNewConnection(options) && !!requireEngineDriver(options.connection).createSidecarRequest,
  jsonl: isUtf8,
  csv: options => isUtf8(options) && isDelimiter(options.delimiter),
};

const isSupportedWriter = {
  ...rustCopyFormats.isSupportedWriter,
  jsonl: isUtf8,
  json: options => isUtf8(options) && (!options.keyField || isPropertyName(options.keyField)),
  sql: isUtf8,
  csv: options =>
    isUtf8(options) &&
    isDelimiter(options.delimiter) &&
    [undefined, null, '', '\n', '\r', '\r\n'].includes(options.recordDelimiter),
};

const flattenStreams = async streams => _.flattenDeep([await streams]);

/** Opens the source when somebody starts reading, sources often cannot be opened twice. */
function lazyReadable(openStreams) {
  async function* read() {
    const streams = await flattenStreams(openStreams());
    // errors are thrown when reading from the last stream
    yield* streams.length > 1 ? stream.pipeline(streams, () => {}) : streams[0];
  }
  return stream.Readable.from(read(), { objectMode: true });
}

/** Opens the target when somebody starts writing. */
function lazyWritable(openStreams) {
  let opened = null;
  let finished = null;
  const open = () => {
    opened ??= flattenStreams(openStreams()).then(streams => {
      finished = streams.length > 1 ? stream.promises.pipeline(streams) : stream.promises.finished(streams[0]);
      finished.catch(err => writable.destroy(err));
      return streams[0];
    });
    return opened;
  };
  const writable = new stream.Writable({
    objectMode: true,
    write(chunk, encoding, callback) {
      open().then(target => target.write(chunk, encoding, callback), callback);
    },
    final(callback) {
      open()
        .then(target => {
          target.end();
          return finished;
        })
        .then(() => callback(), callback);
    },
  });
  return writable;
}

/**
 * Reader for copyStream, which can be replaced by the Rust sidecar.
 *
 * @param {any} options - options of the reader with its type
 * @param {() => any} openStreams - creates streams of the JS implementation
 */
async function nativeCopyReader(options, openStreams) {
  if (!getRustSidecarPath() || !isSupportedReader[options.type](options)) return await openStreams();
  return Object.assign(lazyReadable(openStreams), { [NATIVE_COPY]: { options, openStreams } });
}

/**
 * Writer for copyStream, which can be replaced by the Rust sidecar.
 *
 * @param {any} options - options of the writer with its type
 * @param {() => any} openStreams - creates streams of the JS implementation
 */
async function nativeCopyWriter(options, openStreams) {
  if (!getRustSidecarPath() || !isSupportedWriter[options.type](options)) return await openStreams();
  return Object.assign(lazyWritable(openStreams), { [NATIVE_COPY]: { options, openStreams } });
}

/** `writable` is not changed, it does nothing until the first row is written. It also prepares the table for the sidecar. */
function nativeCopyTableWriter(writable, { connection, ...options }) {
  if (getRustSidecarPath() && _.isPlainObject(connection)) {
    writable[NATIVE_COPY] = {
      options: { type: 'table', connection, connectionMode: 'write', writable, ...options },
      openStreams: () => writable,
    };
  }
  return writable;
}

const openJsStreams = async endpoint => (endpoint[NATIVE_COPY] ? endpoint[NATIVE_COPY].openStreams() : endpoint);

/** @returns {Promise<any>} null when the connection is not supported */
async function resolveCopyConnection({ connection, connectionMode }) {
  // connectUtility loads controllers, which load shell functions
  const { loadConnection } = require('./connectUtility');
  const { getSshTunnelProxy } = require('./sshTunnelProxy');
  const driver = requireEngineDriver(connection);
  const loaded = await loadConnection(driver, connection, connectionMode);
  if (!isSupportedConnection('copyProcess', loaded)) return null;
  return await resolveConnection(loaded, driver, getSshTunnelProxy);
}

function getSidecarWriter(options) {
  switch (options.type) {
    case 'csv': {
      const { writeBom, writeSepHeader, delimiter, recordDelimiter } = options;
      const sepHeader = writeSepHeader ? `sep=${delimiter}${recordDelimiter || '\n'}` : '';
      return {
        ..._.pick(options, ['type', 'fileName', 'delimiter', 'recordDelimiter', 'booleanFormat']),
        header: !!options.header,
        quoted: !!options.quoted,
        prefix: `${writeBom ? '\ufeff' : ''}${sepHeader}`,
      };
    }
    case 'jsonl':
      return { type: 'jsonl', fileName: options.fileName, header: !!options.header };
    case 'xml':
      return _.pick(options, ['type', 'fileName', 'itemElementName', 'rootElementName']);
    default:
      return _.pick(options, ['type', 'fileName', 'jsonStyle', 'keyField', 'rootField']);
  }
}

/** Table name and dialect for INSERT commands, see sqlDataWriter */
function prepareSqlScript({ fileName, dataName }, header) {
  const driver = (header?.engine && requireEngineDriver(header.engine)) || driverBase;
  const dialect = driver == driverBase ? 'base' : DIALECTS[header.engine];
  if (!dialect) return { unsupported: `SQL of ${header.engine}` };
  const dmp = driver.createDumper();
  dmp.put('%f', { pureName: dataName || (header ? header.pureName : path.parse(fileName).name) });
  return { dialect, table: dmp.s };
}

async function isTransactionalTable({ driver, dbhan, pureName }) {
  if (DIALECTS[driver.engine] != 'mysql') return true;
  const dmp = driver.createDumper();
  dmp.put('^select ENGINE ^as engine ^from information_schema.TABLES ^where TABLE_SCHEMA = DATABASE() ^and ');
  dmp.put('TABLE_NAME = %v', pureName);
  const { rows } = await driver.query(dbhan, dmp.s);
  return rows.length == 1 && rows[0].engine == 'InnoDB';
}

/** Creates or truncates the table */
async function prepareTable(options, header) {
  const { writable } = options;
  await writable.addRow(header);
  if (writable.errored) throw writable.errored;
  return {
    table: writable.fullNameQuoted,
    columns: writable.columnNames.map(name => ({ name, dataType: writable.columnDataTypes[name] })),
    // failed INSERT must not leave any rows in the table
    allowBigInserts: await isTransactionalTable(options),
  };
}

/** Script or a query in JSON as a request for the sidecar, null when it has to be processed by the JS driver */
function getDocumentRequest({ connection, sql, query }) {
  const driver = requireEngineDriver(connection);
  const message = query ? { msgtype: 'readJsonQuery', query } : { msgtype: 'readQuery', sql };
  const request = driver.createSidecarRequest?.(message);
  return request ? JSON.stringify(request) : null;
}

/** Conversions of dates for SQL Server and Excel, which depend on the JS engine and its time zone */
function convertDates({ times = [], texts = [], locals = [] }) {
  const excelStart = new Date(1899, 11, 30);
  return {
    excelEpoch: excelStart.getTime() - excelStart.getTimezoneOffset() * 60000,
    times: times.map(x => Date.parse(x)),
    texts: texts.map(x => new Date(x).toString()),
    locals: locals.map(x => [-new Date(x).getTimezoneOffset(), new Date(x).getFullYear()]),
  };
}

function createCopyError({ error, invalidJson }) {
  if (invalidJson) {
    try {
      JSON.parse(invalidJson);
    } catch (err) {
      return err;
    }
  }
  return Object.assign(new Error(error?.message ?? 'DBGM-00000 Invalid JSON'), error);
}

/** @returns {Promise<boolean>} false when it has to be done by the JS implementation, nothing was written yet */
function runCopyProcess(message, { prepare, onProgress, onResult, driver }) {
  return new Promise((resolve, reject) => {
    const child = spawn(getRustSidecarPath(), ['copyProcess'], {
      stdio: ['pipe', 'pipe', 'inherit'],
      windowsHide: true,
    });
    let hasStarted = true;
    const send = data => child.stdin.write(JSON.stringify(data) + '\n');
    const fail = err => {
      reject(err);
      child.kill();
    };
    // failed write is followed by close
    child.stdin.on('error', err => logger.debug(extractErrorLogData(err), 'DBGM-00000 Rust sidecar input closed'));
    child.on('error', err => {
      logger.error(extractErrorLogData(err), 'DBGM-00000 Error running Rust sidecar');
      hasStarted = child.pid != null;
    });
    // ignored when the result was already received
    child.on('close', code => {
      if (hasStarted) reject(new Error(`DBGM-00000 Rust sidecar exited with code ${code}`));
      else resolve(false);
    });
    readMessages(child.stdout, message => {
      switch (message.msgtype) {
        case 'sidecarLog':
          logger[message.level](message.message);
          break;
        case 'sidecarUnsupported':
          logger.info(`DBGM-00000 Using JS implementation instead of Rust sidecar: ${message.reason}`);
          resolve(false);
          break;
        case 'copyPrepare':
          Promise.resolve(message.header).then(prepare).then(send).catch(fail);
          break;
        case 'copyConvertDates':
          send(convertDates(message));
          break;
        case 'copyConvertDocuments':
          send({ documents: driver.createSidecarDocuments(message.rows) });
          break;
        case 'copyProgress':
          onProgress(message);
          break;
        case 'copyResult':
          try {
            onResult(message.result);
          } catch (err) {
            reject(err);
          }
          break;
        case 'copyFinished':
          resolve(true);
          break;
        case 'copyError':
          if (message.invalidJsonDocument != null) {
            // always fails, but not immediately
            resolve(rustCopyFormats.checkJsonDocument(message.invalidJsonDocument));
          }
          reject(createCopyError(message));
          break;
      }
    });
    send(message);
  });
}

/**
 * Copies data in the Rust sidecar, if it is enabled and both sides are supported.
 *
 * @param {any} input
 * @param {any} output
 * @param {{columns?: any[], reporter?: any}} options
 * @returns {Promise<boolean>} false when it has to be done by the JS implementation
 */
async function runNativeCopy(input, output, { columns, reporter }) {
  if (!input[NATIVE_COPY] || !output[NATIVE_COPY] || !getRustSidecarPath()) return false;
  const reader = input[NATIVE_COPY].options;
  const writer = output[NATIVE_COPY].options;
  if (columns) {
    if (!columns.every(x => isPropertyName(x.src) && _.isString(x.dst))) return false;
    // key of the object can be undefined
    if (writer.jsonStyle == 'object') return false;
  }
  if (writer.type == 'xlsx' && !rustCopyFormats.canRepeatReader(reader)) return false;

  /** @type {any} */
  let sidecarReader = _.pick(reader, ['type', 'fileName', 'delimiter', 'limitRows']);
  if (reader.type == 'csv') sidecarReader.header = !!reader.header;
  if (reader.type == 'query' || reader.type == 'document') {
    const isDocument = requireEngineDriver(reader.connection).databaseEngineTypes?.includes('document');
    // names of properties and texts in XML are created from instances of BSON classes
    if (reader.query && (writer.jsonStyle == 'object' || writer.type == 'xml')) return false;
    const sql = isDocument ? getDocumentRequest(reader) : reader.sql;
    const connection = sql != null && (await resolveCopyConnection(reader));
    if (!connection) return false;
    sidecarReader = { type: 'query', sql, structure: reader.structure, connection };
  }
  if (rustCopyFormats.isSupportedReader[reader.type]) {
    sidecarReader = await rustCopyFormats.getFormatReader(reader);
    if (!sidecarReader) return false;
  }
  /** @type {any} */
  let sidecarWriter;
  /** @type {(header: any) => Promise<any>} */
  let prepare = writer.prepare ?? (async header => prepareSqlScript(writer, header));
  const { writable } = writer;
  if (writable) {
    // rows are inserted with bind variables
    if (DIALECTS[writer.driver.engine] == 'oracle') return false;
    const connection = await resolveCopyConnection(writer);
    if (!connection) return false;
    if (writer.driver.createSidecarDocuments) {
      const prepares = !!(writer.dropIfExists || writer.truncate);
      sidecarWriter = { type: 'collection', connection, prepares, ..._.pick(writer, ['pureName', 'createStringId']) };
      prepare = async () => {
        await writable.checkStructure();
        return {};
      };
    } else {
      sidecarWriter = { type: 'table', connection };
      prepare = header => prepareTable(writer, header);
    }
    // the stream is not used, errors are handled when preparing the table
    writable.on('error', () => {});
  } else {
    sidecarWriter = getSidecarWriter(writer);
    // the same errors as from streams
    await (await fs.promises.open(writer.fileName, 'w')).close();
  }
  if (reader.fileName) await (await fs.promises.open(reader.fileName, 'r')).close();

  let readRows = 0;
  let writtenRows = 0;
  const onProgress = message => {
    if (message.readRows > readRows) reporter?.add(message.readRows - readRows);
    if (message.writtenRows > writtenRows) writable?.rowsReporter?.add(message.writtenRows - writtenRows);
    ({ readRows, writtenRows } = message);
  };
  const isFinished = await runCopyProcess(
    { reader: sidecarReader, writer: sidecarWriter, columns },
    { prepare, onProgress, onResult: writer.onResult, driver: writer.driver }
  );
  if (isFinished) {
    reporter?.finish();
    writable?.rowsReporter?.finish();
  } else {
    // rows will be counted again
    reporter?.add(-readRows);
  }
  return isFinished;
}

module.exports = {
  nativeCopyReader,
  nativeCopyWriter,
  nativeCopyTableWriter,
  openJsStreams,
  runNativeCopy,
};
