const _ = require('lodash');
const { spawn } = require('child_process');
const { EventEmitter } = require('events');
const { PassThrough } = require('stream');
const { splitQuery } = require('dbgate-query-splitter');
const { getLogger, extractErrorLogData, extractErrorMessage } = require('dbgate-tools');

const { decryptConnection } = require('./crypting');
const { jsldir } = require('./directories');
const requireEngineDriver = require('./requireEngineDriver');
const pipeForkLogs = require('./pipeForkLogs');
const { isProApp } = require('./checkLicense');
const { enrichQueryResultColumns } = require('./queryResultMetadata');
const { changeSetToSql } = require('dbgate-datalib');
const { scriptToSql } = require('dbgate-sqltree');
const { getQueryResultUpdateSql } = require('./queryResultChangeSet');
const { getRustSidecarPath } = require('./rustSidecarPath');
const { getClickhouseOptions } = require('./rustClickhouse');

const logger = getLogger('rustSidecar');

// Messages of databaseConnectionProcess implemented in Rust, all others are handled by the JS process
const NATIVE_DATABASE_MESSAGES = [
  'connect',
  'ping',
  'syncModel',
  'getStructure',
  'queryData',
  'sqlSelect',
  'loadFieldValues',
  'schemaList',
  'runScript',
  'saveTableData',
  'saveQueryResultData',
];

// Requests to a document database, which are converted by the driver (see createSidecarRequest)
const DOCUMENT_REQUESTS = ['collectionData', 'loadFieldValues', 'updateCollection'];
const NATIVE_DOCUMENT_MESSAGES = ['connect', 'ping', 'syncModel', 'getStructure'];

const MONGO_ENGINE = 'mongo@dbgate-plugin-mongo';
const POSTGRES_ENGINE = 'postgres@dbgate-plugin-postgres';
const MSSQL_ENGINE = 'mssql@dbgate-plugin-mssql';
const ORACLE_ENGINE = 'oracle@dbgate-plugin-oracle';
const CLICKHOUSE_ENGINE = 'clickhouse@dbgate-plugin-clickhouse';
const SUPPORTED_ENGINES = [
  POSTGRES_ENGINE,
  'mysql@dbgate-plugin-mysql',
  'mariadb@dbgate-plugin-mysql',
  'sqlite@dbgate-plugin-sqlite',
  MSSQL_ENGINE,
  MONGO_ENGINE,
  ORACLE_ENGINE,
  CLICKHOUSE_ENGINE,
];

// Messages describing state of the connection. When JS process is only a helper, these are sent from Rust.
const CONNECTION_STATE_MESSAGES = ['status', 'structure', 'structureTime', 'version', 'ping'];

function isSupportedClickhouse(connection) {
  // the JS driver ignores the SSH tunnel, scripts are refused for read-only connections in the JS process
  return !connection.useSshTunnel && !connection.isReadOnly && !!getClickhouseOptions(decryptConnection(connection));
}

function isSupportedConnection(processName, connection) {
  return (
    SUPPORTED_ENGINES.includes(connection?.engine) &&
    // the sidecar itself refuses connection strings of MongoDB, which it doesn't support
    (connection.engine == CLICKHOUSE_ENGINE
      ? isSupportedClickhouse(connection)
      : !connection.useDatabaseUrl || (connection.engine == MONGO_ENGINE && !connection.useSshTunnel)) &&
    connection.authType != 'awsIam' &&
    !connection.sslCertFile &&
    !connection.sslKeyFile &&
    !connection._id?.startsWith('cloud://') &&
    // sockets are named pipes on Windows
    !(connection.authType == 'socket' && process.platform == 'win32') &&
    // pg reads SSL configuration from this variable
    !(connection.engine == POSTGRES_ENGINE && process.env.PGSSLMODE) &&
    // only logins with a password, port of a named instance has to be discovered
    !(
      connection.engine == MSSQL_ENGINE &&
      (connection.windowsDomain ||
        connection.server?.includes('\\') ||
        ['msentra', 'azureManagedIdentity', 'sspi', 'sql'].includes(connection.authType))
    ) &&
    // options read by the JS driver, only the thin mode is supported
    !(
      connection.engine == ORACLE_ENGINE &&
      (connection.authType == 'thick' ||
        connection.useSsl ||
        connection.serviceNameType == 'sid' ||
        process.env.ORA_EDITION ||
        process.env.ORA_DEBUG_JDWP ||
        process.env.ORA_SDTZ)
    ) &&
    // these databases don't have read-only sessions, commands are refused by the JS process
    !(
      connection.isReadOnly &&
      processName != 'copyProcess' &&
      [MSSQL_ENGINE, ORACLE_ENGINE].includes(connection.engine)
    ) &&
    // charts are computed from query results in the session process
    !(processName == 'sessionProcess' && isProApp())
  );
}

/** The same steps as in connectUtility, the sidecar gets a connection which it can directly open. */
async function resolveConnection(connection, driver, getSshTunnel) {
  // connectUtility loads controllers, which load this module
  const { extractConnectionSslParams } = require('./connectUtility');

  const decrypted = { database: connection.defaultDatabase, ...decryptConnection(connection) };
  if (!decrypted.port) decrypted.port = String(driver.defaultPort);
  /** @type {any} */
  const resolved = _.pick(decrypted, [
    'engine',
    'server',
    'port',
    'user',
    'password',
    'database',
    'databaseFile',
    'isReadOnly',
    'useSeparateSchemas',
    'defaultIsolationLevel',
    'enableCleartextPlugin',
    'trustServerCertificate',
    'useDatabaseUrl',
    'databaseUrl',
    'serviceName',
  ]);
  if (connection.engine == ORACLE_ENGINE) {
    // values of dates depend on the time zone
    resolved.timeZoneOffsets = [Date.UTC(2020, 0, 1), Date.UTC(2020, 6, 1), Date.now()].map(time => [
      time,
      -new Date(time).getTimezoneOffset(),
    ]);
  }

  if (connection.engine == CLICKHOUSE_ENGINE) {
    return { ...resolved, clickhouse: getClickhouseOptions(decrypted) };
  }

  if (connection.useSshTunnel) {
    const tunnel = await getSshTunnel(decrypted);
    if (tunnel.state == 'error') throw new Error(tunnel.message);
    resolved.server = tunnel.localHost;
    resolved.port = tunnel.localPort;
  }
  if (connection.authType == 'socket') {
    resolved.socketPath = connection.socketPath || driver.defaultSocketPath;
    resolved.port = driver.defaultPort;
  } else {
    const ssl = await extractConnectionSslParams(connection);
    if (ssl) resolved.ssl = { caFile: ssl.sslCaFile, rejectUnauthorized: ssl.rejectUnauthorized };
  }
  return resolved;
}

/** Every line of the output is one message */
function readMessages(output, handleMessage) {
  let chunks = [];
  output.on('data', data => {
    let start = 0;
    for (let end = data.indexOf(10); end >= 0; end = data.indexOf(10, start)) {
      chunks.push(data.subarray(start, end));
      const line = chunks.length == 1 ? chunks[0] : Buffer.concat(chunks);
      chunks = [];
      start = end + 1;
      handleMessage(JSON.parse(line.toString('utf-8')));
    }
    if (start < data.length) chunks.push(data.subarray(start));
  });
}

/**
 * Runs the Rust sidecar behind the interface of a forked process, which is used by controllers.
 *
 * JS process is still used in two cases:
 * - as a replacement, when the sidecar cannot be started or when it refuses the database
 * - as a helper with its own connection, for messages of databaseConnectionProcess not implemented in Rust
 */
class RustSidecarProcess extends EventEmitter {
  constructor(processName, connection, forkJsProcess) {
    super();
    this.isSession = processName == 'sessionProcess';
    this.driver = requireEngineDriver(connection);
    this.isDocumentDatabase = connection.engine == MONGO_ENGINE;
    this.isExecutingScript = false;
    // messages for the JS process, which will replace the sidecar when the running script is finished
    this.waitingForReplacement = null;
    this.forkJsProcess = forkJsProcess;
    this.jsReplacement = null;
    this.jsHelper = null;
    this.helperRequests = new Set();
    this.connectMessage = null;
    // messages to be repeated in the replacement process, null when the database is connected
    this.unconfirmedMessages = [];
    this.structure = null;
    // messages which cannot be translated without the structure
    this.waitingForStructure = [];
    this.queries = {};
    // messages which could be repeated by the JS driver
    this.queryMessages = {};
    this.sendQueue = Promise.resolve();
    // log records are received as messages, this stream is only a part of the interface
    this.stdout = new PassThrough();

    this.child = spawn(getRustSidecarPath(), [processName], {
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    this.stderr = this.child.stderr;
    // failed write is followed by exit
    this.child.stdin.on('error', err => logger.debug(extractErrorLogData(err), 'DBGM-00000 Rust sidecar input closed'));
    this.child.on('error', err => {
      logger.error(extractErrorLogData(err), 'DBGM-00000 Error running Rust sidecar');
      if (this.child.pid == null) this.replaceWithJsProcess();
    });
    // all output is processed before this event, unlike for the "exit" event
    this.child.on('close', code => {
      if (this.jsReplacement) return;
      this.jsHelper?.kill();
      this.emit('exit', code);
    });
    readMessages(this.child.stdout, message => this.handleSidecarMessage(message));
  }

  get pid() {
    return (this.jsReplacement ?? this.child).pid;
  }

  kill() {
    this.jsHelper?.kill();
    return (this.jsReplacement ?? this.child).kill();
  }

  /** @param {(err?: Error) => void} [callback] */
  send(message, callback = undefined) {
    if (message.msgtype == 'saveTableData' && !this.structure && !this.jsReplacement) {
      // other messages don't wait, eg. pings must be delivered when loading of the structure takes long
      this.waitingForStructure.push([message, callback]);
      return;
    }
    // preparing of messages is asynchronous, but order must be kept
    this.sendQueue = this.sendQueue.then(async () => {
      try {
        await this.sendCore(message);
        callback?.();
      } catch (err) {
        logger.error(extractErrorLogData(err), 'DBGM-00000 Error sending message to Rust sidecar');
        if (message.msgid) this.emitErrorResponse(message.msgid, err);
        else callback?.(err);
      }
    });
  }

  sendWaitingForStructure() {
    const waiting = this.waitingForStructure;
    this.waitingForStructure = [];
    for (const [message, callback] of waiting) this.send(message, callback);
  }

  setStructure(structure) {
    this.structure = structure;
    this.sendWaitingForStructure();
  }

  async sendCore(message) {
    if (this.jsReplacement) {
      this.jsReplacement.send(message);
      return;
    }
    const { msgtype } = message;
    if (msgtype == 'connect') {
      this.connectMessage = message;
      if (!this.isSession && message.structure) this.setStructure(message.structure);
    } else if (msgtype != 'ping') {
      if (this.isDocumentDatabase && this.isSession) {
        this.sendDocumentSessionMessage(message);
        return;
      }
      this.unconfirmedMessages?.push(message);
    }

    if (!this.isSession) {
      if (this.isDocumentDatabase && DOCUMENT_REQUESTS.includes(msgtype)) {
        this.sendDocumentRequest(message);
        return;
      }
      const nativeMessages = this.isDocumentDatabase ? NATIVE_DOCUMENT_MESSAGES : NATIVE_DATABASE_MESSAGES;
      if (!nativeMessages.includes(msgtype)) {
        this.sendToJsHelper(message);
        return;
      }
      if (msgtype == 'ping' || msgtype == 'syncModel') this.jsHelper?.send(message);
    }

    if (['queryData', 'sqlSelect', 'loadFieldValues'].includes(msgtype)) this.queryMessages[message.msgid] = message;

    const translated = await this.translateMessage(message);
    // could be replaced when waiting
    if (this.jsReplacement) return;
    this.sendToSidecar(translated);
  }

  sendToSidecar(message) {
    this.child.stdin.write(JSON.stringify(message) + '\n');
  }

  isReadOnly() {
    const connection = this.isSession ? this.connectMessage : this.connectMessage?.connection;
    return !!connection?.isReadOnly;
  }

  sendDocumentRequest(message) {
    const { msgid, msgtype } = message;
    const request =
      msgtype == 'updateCollection' && this.isReadOnly() ? null : this.driver.createSidecarRequest?.(message);
    if (request) this.sendToSidecar({ msgtype: 'documentRequest', msgid, request });
    else this.sendToJsHelper(message);
  }

  /** Scripts are written in JavaScript, only the simplest ones can be executed without it. */
  sendDocumentSessionMessage(message) {
    if (this.waitingForReplacement) {
      this.waitingForReplacement.push(message);
      return;
    }
    const sqlItems =
      message.msgtype == 'executeQuery' && !this.isReadOnly() ? this.getScriptRequests(message.sql) : null;
    if (sqlItems) {
      this.unconfirmedMessages?.push(message);
      this.isExecutingScript = true;
      this.sendToSidecar({ ..._.pick(message, ['msgtype', 'autoCommit', 'limitRows']), sqlItems });
      return;
    }
    this.waitingForReplacement = [message];
    // nothing was executed yet, when the connection is not confirmed
    if (!this.isExecutingScript || this.unconfirmedMessages) this.replaceDocumentSession();
  }

  getScriptRequests(sql) {
    const items = splitQuery(sql, this.driver.getQuerySplitterOptions('stream')).map(item =>
      this.driver.createSidecarRequest?.({ msgtype: 'readQuery', sql: item })
    );
    return items.every(Boolean) ? items.map(item => ({ text: JSON.stringify(item) })) : null;
  }

  /** Sessions have no state on the server, all next messages are sent to the JS process. */
  replaceDocumentSession() {
    const messages = this.waitingForReplacement;
    this.waitingForReplacement = null;
    this.replaceWithJsProcess();
    this.child.kill();
    for (const message of messages) this.jsReplacement.send(message);
  }

  async translateMessage(message) {
    switch (message.msgtype) {
      case 'connect': {
        const connection = this.isSession ? _.omit(message, ['msgtype', 'globalSettings']) : message.connection;
        let resolved;
        try {
          const { getSshTunnel } = require('./sshTunnel');
          resolved = await resolveConnection(connection, this.driver, getSshTunnel);
        } catch (err) {
          resolved = { error: extractErrorMessage(err) };
        }
        return {
          msgtype: 'connect',
          connection: resolved,
          structure: this.isSession ? undefined : message.structure,
          globalSettings: message.globalSettings,
          jslDirectory: this.isSession ? jsldir() : undefined,
        };
      }
      case 'queryData':
        this.queries[message.msgid] = message.sql;
        return message;
      case 'runScript':
        return { ..._.omit(message, ['sql']), sqlItems: this.splitScript(message.sql) };
      case 'saveTableData': {
        const { changeSet } = message;
        const script = this.driver.createSaveChangeSetScript(changeSet, this.structure, () =>
          changeSetToSql(changeSet, this.structure, this.driver.dialect)
        );
        return {
          msgid: message.msgid,
          msgtype: 'runScript',
          useTransaction: true,
          sqlItems: this.splitScript(scriptToSql(this.driver, script)),
        };
      }
      case 'saveQueryResultData':
        return {
          ..._.pick(message, ['msgid', 'autoCommit']),
          msgtype: 'runScript',
          sqlItems: this.splitScript(getQueryResultUpdateSql(this.driver, message.changeSet, message.sql)),
          response: { result: { state: 'ok' } },
        };
      case 'executeQuery': {
        this.structure = message.dbinfo;
        const streamOptions = this.driver.getQuerySplitterOptions('stream');
        /** @type {any[]} */
        const sqlItems = splitQuery(message.sql, { ...streamOptions, returnRichInfo: true });
        return {
          ..._.pick(message, ['msgtype', 'autoCommit', 'limitRows']),
          sqlItems: sqlItems.map(item => ({
            text: item.text,
            startLine: (item.trimStart || item.start)?.line,
            // the driver splits the query itself
            statements: streamOptions.noSplit ? this.splitScript(item.text) : undefined,
          })),
        };
      }
      default:
        return message;
    }
  }

  splitScript(sql) {
    return sql ? splitQuery(sql, this.driver.getQuerySplitterOptions('script')) : [];
  }

  async handleSidecarMessage(message) {
    // it was replaced, unfinished work is repeated in the JS process
    if (this.jsReplacement) return;
    // session can be replaced until its first query is processed
    if (this.isSession && !message.msgtype.startsWith('sidecar')) this.unconfirmedMessages = null;
    switch (message.msgtype) {
      case 'sidecarLog':
        logger[message.level](message.message);
        return;
      case 'sidecarConnected':
        if (!this.isSession) this.unconfirmedMessages = null;
        return;
      case 'sidecarUnsupported':
        logger.info(`DBGM-00000 Using JS driver instead of Rust sidecar: ${message.reason}`);
        if (message.msgid) {
          const query = this.queryMessages[message.msgid];
          delete this.queries[message.msgid];
          delete this.queryMessages[message.msgid];
          this.sendToJsHelper(query);
          return;
        }
        this.replaceWithJsProcess();
        return;
      case 'enrichColumns': {
        const columns = await this.enrichColumns(message.sql, message.columns);
        this.child.stdin.write(JSON.stringify({ msgtype: 'enrichColumnsResponse', columns }) + '\n');
        return;
      }
      case 'done':
        this.isExecutingScript = false;
        this.emit('message', message);
        if (this.waitingForReplacement) this.replaceDocumentSession();
        return;
      case 'structure':
        this.setStructure(message.structure);
        break;
      case 'response': {
        const sql = message.sidecarSql ?? this.queries[message.msgid];
        delete this.queries[message.msgid];
        delete this.queryMessages[message.msgid];
        delete message.sidecarSql;
        if (message.columns) message.columns = await this.enrichColumns(sql, message.columns);
        break;
      }
    }
    this.emit('message', message);
  }

  enrichColumns(sql, columns) {
    const logError = err => logger.warn(extractErrorLogData(err), 'DBGM-00000 Error enriching query columns');
    return enrichQueryResultColumns({
      columns,
      sql,
      driver: this.driver,
      dbhan: null,
      dbinfo: this.structure,
      onNativeMetadataError: logError,
      onFallbackMetadataError: logError,
    });
  }

  emitErrorResponse(msgid, err) {
    this.emit('message', { msgtype: 'response', msgid, errorMessage: extractErrorMessage(err) });
  }

  replaceWithJsProcess() {
    if (this.jsReplacement) return;
    const subprocess = this.forkJsProcess();
    this.jsReplacement = subprocess;
    this.jsHelper?.kill();
    this.jsHelper = null;
    pipeForkLogs(subprocess);
    subprocess.on('message', message => this.emit('message', message));
    subprocess.on('exit', code => this.emit('exit', code));
    subprocess.on('error', err => this.emit('error', err));
    if (this.connectMessage) subprocess.send(this.connectMessage);
    for (const message of this.unconfirmedMessages ?? []) subprocess.send(message);
    this.unconfirmedMessages = null;
    // JS process waits for the structure itself
    this.sendWaitingForStructure();
  }

  sendToJsHelper(message) {
    if (!this.jsHelper) this.startJsHelper();
    if (message.msgid) this.helperRequests.add(message.msgid);
    this.jsHelper.send(message);
  }

  startJsHelper() {
    const subprocess = this.forkJsProcess();
    this.jsHelper = subprocess;
    pipeForkLogs(subprocess);
    subprocess.on('message', message => {
      if (CONNECTION_STATE_MESSAGES.includes(message.msgtype)) return;
      if (message.msgid) this.helperRequests.delete(message.msgid);
      this.emit('message', message);
    });
    subprocess.on('exit', () => {
      if (this.jsHelper != subprocess) return;
      this.jsHelper = null;
      const requests = [...this.helperRequests];
      this.helperRequests.clear();
      for (const msgid of requests) {
        this.emitErrorResponse(msgid, new Error('DBGM-00000 Database process exited before response was received'));
      }
    });
    subprocess.on('error', err => logger.error(extractErrorLogData(err), 'DBGM-00000 Error in JS helper process'));
    subprocess.send({
      ...this.connectMessage,
      structure: this.structure,
      // refreshed together with the structure in the sidecar
      globalSettings: _.omit(this.connectMessage.globalSettings, ['connection.autoRefresh']),
    });
  }
}

/**
 * Starts process holding a database connection.
 *
 * Experimental: when the sidecar is enabled by environment variable DBGATE_RUST_SIDECAR (see /rust),
 * it is used instead of the JS process for connections which it supports.
 *
 * @param {'databaseConnectionProcess' | 'sessionProcess'} processName
 * @param {() => import('child_process').ChildProcess} forkJsProcess
 * @returns {import('child_process').ChildProcess}
 */
function startConnectionProcess(processName, connection, forkJsProcess) {
  if (!isSupportedConnection(processName, connection) || !getRustSidecarPath()) {
    return forkJsProcess();
  }
  // @ts-ignore only the used part of ChildProcess is implemented
  return new RustSidecarProcess(processName, connection, forkJsProcess);
}

module.exports = {
  startConnectionProcess,
  isSupportedConnection,
  resolveConnection,
  readMessages,
};
