const _ = require('lodash');
const stream = require('stream');
const tls = require('tls');

const driverBase = require('../frontend/driver');
const Analyser = require('./Analyser');
const { makeUniqueColumnNames } = global.DBGATE_PACKAGES['dbgate-tools'];
const createOracleBulkInsertStream = require('./createOracleBulkInsertStream');

let platformInfo;

let oracledbValue;
function getOracledb() {
  if (!oracledbValue) {
    oracledbValue = require('oracledb');
    oracledbValue.fetchAsString = [oracledbValue.CLOB, oracledbValue.NCLOB];
    oracledbValue.fetchAsBuffer = [oracledbValue.BLOB];
  }
  return oracledbValue;
}

function extractOracleColumns(result) {
  if (!result /*|| !result.fields */) return [];
  const res = result.map(fld => ({
    columnName: fld.name, //columnName: fld.name.toLowerCase(),
  }));
  makeUniqueColumnNames(res);
  return res;
}

function zipDataRow(rowArray, columns) {
  let obj = _.zipObject(
    columns.map(x => x.columnName),
    rowArray
  );
  //console.log('zipDataRow columns', columns);
  //console.log('zipDataRow', obj);
  return obj;
}

function nativeDateToIsoString(date) {
  const pad = n => String(n).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

function modifyRow(row, columns) {
  columns.forEach(col => {
    const val = row[col.columnName];
    if (val instanceof Date) {
      row[col.columnName] = nativeDateToIsoString(val);
    } else if (Buffer.isBuffer(val)) {
      row[col.columnName] = { $binary: { base64: val.toString('base64') } };
    }
  });
  return row;
}

function createConnectString({ server, port, serviceName, serviceNameType, ssl }) {
  if (serviceName && serviceNameType == 'sid') {
    const address = `(PROTOCOL=${ssl ? 'TCPS' : 'TCP'})(HOST=${server})(PORT=${port || 1521})`;
    return `(DESCRIPTION=(ADDRESS=${address})(CONNECT_DATA=(SID=${serviceName})))`;
  }
  return `${ssl ? 'tcps://' : ''}${server}:${port || 1521}${serviceName ? `/${serviceName}` : ''}`;
}

/** Certificate authority of the server, the driver has an option only for a wallet with a client certificate. */
function trustCertificate(ca) {
  if (!tls.setDefaultCACertificates) {
    throw new Error('DBGM-00000 CA certificate without a client certificate requires Node.js 22.19, 24.5 or newer');
  }
  // every connection has its own process, the certificate is not used by the API server
  const certificates = tls.getCACertificates('default');
  if (!certificates.includes(ca)) tls.setDefaultCACertificates([...certificates, ca]);
}

/** The certificate of the server is always verified by the driver, only the check of its host name is optional. */
function getSslOptions({ ca, cert, key, password, rejectUnauthorized }, isThick) {
  const options = { sslServerDNMatch: !!rejectUnauthorized };
  // the instant client reads certificates only from its wallet
  if (isThick) return options;
  if (cert || key) {
    options.walletContent = [key, cert, ...(ca ? [ca] : tls.rootCertificates)].filter(x => x).join('\n');
    if (password) options.walletPassword = password;
  } else if (ca) {
    trustCertificate(ca.toString());
  }
  return options;
}

let oracleClientInitialized = false;

/** @type {import('dbgate-types').EngineDriver} */
const driver = {
  ...driverBase,
  analyserClass: Analyser,

  async connect({
    engine,
    server,
    port,
    user,
    password,
    database,
    databaseUrl,
    useDatabaseUrl,
    serviceName,
    serviceNameType,
    ssl,
    isReadOnly,
    authType,
    clientLibraryPath,
    socketPath,
  }) {
    const oracledb = getOracledb();
    if (authType == 'thick' && !oracleClientInitialized) {
      oracledb.initOracleClient({ libDir: clientLibraryPath || process.env.ORACLE_INSTANT_CLIENT });
      oracleClientInitialized = true;
    }
    const client = await oracledb.getConnection({
      user,
      password,
      connectString: useDatabaseUrl
        ? databaseUrl
        : createConnectString({ server, port, serviceName, serviceNameType, ssl }),
      ...(ssl && getSslOptions(ssl, authType == 'thick')),
    });
    if (database) {
      await client.execute(`ALTER SESSION SET CURRENT_SCHEMA = ${database}`);
    }
    return {
      client,
      database,
    };
  },
  async close(dbhan) {
    return dbhan.client.close();
  },
  async query(dbhan, sql, options) {
    if (sql == null || sql.trim() == '') {
      return {
        rows: [],
        columns: [],
      };
    }

    const mtrim = sql.match(/^(.*);\s*$/s);
    if (mtrim) {
      sql = mtrim[1];
    }

    const commandTimeout = options?.commandTimeout;
    let previousCallTimeout;
    if (commandTimeout) {
      previousCallTimeout = dbhan.client.callTimeout;
      dbhan.client.callTimeout = parseInt(commandTimeout);
    }

    let res;
    try {
      res = await dbhan.client.execute(sql);
    } finally {
      if (commandTimeout) {
        dbhan.client.callTimeout = previousCallTimeout || 0;
      }
    }
    try {
      const columns = extractOracleColumns(res.metaData);
      return { rows: (res.rows || []).map(row => modifyRow(zipDataRow(row, columns), columns)), columns };
    } catch (err) {
      return {
        rows: [],
        columns: [],
      };
    }
  },
  stream(dbhan, sql, options) {
    /*
    const query = new pg.Query({
      text: sql,
      rowMode: 'array',
    });
*/
    // console.log('queryStream', sql);

    if (sql.trim().toLowerCase().startsWith('select')) {
      const query = dbhan.client.queryStream(sql);
      // const consumeStream = new Promise((resolve, reject) => {
      let rowcount = 0;
      let wasHeader = false;
      let columns = null;

      query.on('metadata', row => {
        // console.log('metadata', row);
        if (!wasHeader) {
          columns = extractOracleColumns(row);
          if (columns && columns.length > 0) {
            options.recordset(columns, { engine: driverBase.engine });
          }
          wasHeader = true;
        }

        // options.row(zipDataRow(row, columns));
      });

      query.on('data', row => {
        // console.log('stream DATA');
        if (!wasHeader) {
          columns = extractOracleColumns(row);
          if (columns && columns.length > 0) {
            options.recordset(columns, { engine: driverBase.engine });
          }
          wasHeader = true;
        }
        options.row(modifyRow(zipDataRow(row, columns), columns));
      });

      query.on('end', () => {
        const { command, rowCount } = query._result || {};

        if (command != 'SELECT' && _.isNumber(rowCount)) {
          options.info({
            message: `${rowCount} rows affected`,
            time: new Date(),
            severity: 'info',
          });
        }

        if (!wasHeader) {
          columns = extractOracleColumns(query._result);
          if (columns && columns.length > 0) {
            options.recordset(columns);
          }
          wasHeader = true;
        }

        options.done();
      });

      query.on('error', error => {
        const { message, offset, procName } = error;
        // get line number from string s of character at offset
        const lineNumber = (sql.substring(0, offset).match(/\n/g) || []).length;
        options.info({
          message,
          offset,
          line: lineNumber,
          procedure: procName,
          time: new Date(),
          severity: 'error',
        });
        options.done();
      });
      query.on('close', function () {
        //console.log("stream 'close' event");
        // The underlying ResultSet has been closed, so the connection can now
        // be closed, if desired.  Note: do not close connections on 'end'.
        //resolve(rowcount);
      });
      //});
    } else {
      dbhan.client.execute(sql, (err, res) => {
        if (err) {
          console.log('Error query', err, sql);
          const lineNumber = (sql.substring(0, err.offset).match(/\n/g) || []).length;
          options.info({
            message: err.message,
            line: lineNumber,
            offset: err.offset,
            time: new Date(),
            severity: 'error',
          });
        } else {
          const { rowsAffected, metaData, rows } = res || {};

          if (rows && metaData) {
            const columns = extractOracleColumns(metaData);
            options.recordset(columns, { engine: driverBase.engine });
            for (const row of rows) {
              options.row(modifyRow(zipDataRow(row, columns), columns));
            }
          } else if (rowsAffected) {
            options.info({
              message: `${rowsAffected} rows affected`,
              time: new Date(),
              severity: 'info',
              rowsAffected,
            });
          }
        }
        options.done();
      });
    }
    //const numrows = await consumeStream;
    //console.log('Rows selected: ' + numrows);
    //client.query(query);
  },
  async getVersionCore(dbhan) {
    try {
      const { rows } = await this.query(
        dbhan,
        "SELECT product || ' ' || version_full as \"version\" FROM product_component_version WHERE product LIKE 'Oracle%Database%'"
      );
      return rows[0].version.replace('  ', ' ');
    } catch (e) {
      const { rows } = await this.query(dbhan, 'SELECT banner as "version" FROM v$version');
      return rows[0].version;
    }
  },
  async getVersion(dbhan) {
    try {
      //const { rows } = await this.query(client, "SELECT banner as version FROM v$version WHERE banner LIKE 'Oracle%'");
      // const { rows } = await this.query(client, 'SELECT version as "version" FROM v$instance');
      const version = await this.getVersionCore(dbhan);

      const m = version.match(/(\d+[a-z]+)\s+(\w+).*?(\d+)\.(\d+)/);
      //console.log('M', m);
      let versionText = null;
      let versionMajor = null;
      let versionMinor = null;
      if (m) {
        versionText = `Oracle ${m[1]} ${m[2]}`;
        if (m[3]) versionMajor = parseInt(m[3]);
        if (m[4]) versionMinor = parseInt(m[4]);
      }

      return {
        version,
        versionText,
        versionMajor,
        versionMinor,
      };
    } catch (e) {
      return {
        version: '???',
        versionText: 'Oracle ???',
        versionMajor: null,
        versionMinor: null,
      };
    }
  },
  async readQuery(dbhan, sql, structure) {
    /*
    const query = new pg.Query({
      text: sql,
      rowMode: 'array',
    });
*/
    // console.log('readQuery', sql, structure);
    const query = await dbhan.client.queryStream(sql);

    let wasHeader = false;
    let columns = null;

    const pass = new stream.PassThrough({
      objectMode: true,
      highWaterMark: 100,
    });

    query.on('metadata', row => {
      // console.log('readQuery metadata', row);
      if (!wasHeader) {
        columns = extractOracleColumns(row);
        if (columns && columns.length > 0) {
          pass.write({
            __isStreamHeader: true,
            engine: driverBase.engine,
            ...(structure || { columns }),
          });
        }
        wasHeader = true;
      }
    });

    query.on('data', row => {
      pass.write(modifyRow(zipDataRow(row, columns), columns));
    });

    query.on('end', () => {
      pass.end();
    });

    query.on('error', error => {
      pass.destroy(error);
    });

    //client.query(query);

    return pass;
  },
  async writeTable(dbhan, name, options) {
    return createOracleBulkInsertStream(this, stream, dbhan, name, options);
  },
  async listDatabases(dbhan) {
    const { rows } = await this.query(dbhan, 'SELECT username as "name" from all_users order by username');
    return rows;
  },

  getAuthTypes() {
    if (platformInfo?.isElectron || process.env.ORACLE_INSTANT_CLIENT) {
      return [
        {
          title: 'Thin mode (default) - direct connection to Oracle database',
          name: 'thin',
        },
        {
          title: 'Thick mode - connection via Oracle instant client',
          name: 'thick',
        },
      ];
    }
  },
};

driver.initialize = dbgateEnv => {
  platformInfo = dbgateEnv.platformInfo;
};

module.exports = driver;
