const _ = require('lodash');
const stream = require('stream');
const driverBase = require('../frontend/driver');
const Analyser = require('./Analyser');
const { createClient } = require('@clickhouse/client');
const createBulkInsertStream = require('./createBulkInsertStream');
const { readResult } = require('./readResult');

// user with the read-only profile cannot change settings
const READONLY_ERROR = '164';

/** @type {import('dbgate-types').EngineDriver} */
const driver = {
  ...driverBase,
  analyserClass: Analyser,
  // creating connection
  async connect({ server, port, user, password, database, useDatabaseUrl, databaseUrl }) {
    const client = createClient({
      url: databaseUrl,
      username: user,
      password: password,
      database,
    });

    return {
      client,
      database,
    };
  },
  // called for retrieve data (eg. browse in data grid) and for update database
  async query(dbhan, query, options) {
    const commandTimeout = options?.commandTimeout;
    if (options?.discardResult) {
      await dbhan.client.command({
        query,
      });
      return {
        rows: [],
        columns: [],
      };
    } else {
      const queryOptions = {
        query,
        format: 'JSONCompactEachRowWithNamesAndTypes',
      };
      let resultSet;
      if (commandTimeout) {
        const settings = { max_execution_time: Math.ceil(parseInt(commandTimeout) / 1000) };
        try {
          resultSet = await dbhan.client.query({ ...queryOptions, clickhouse_settings: settings });
        } catch (err) {
          if (err.code != READONLY_ERROR) throw err;
        }
      }
      resultSet ??= await dbhan.client.query(queryOptions);

      const result = { rows: [], columns: [] };
      await readResult(resultSet, {
        onColumns: (columns) => {
          result.columns = columns;
        },
        onRow: (row) => {
          result.rows.push(row);
        },
      });
      return result;
    }
  },
  // called in query console
  async stream(dbhan, query, options) {
    try {
      if (!query.match(/^\s*(SELECT|WITH)\b/i)) {
        const resp = await dbhan.client.command({
          query,
        });
        // console.log('RESP', resp);
        // const { rowsAffected } = resp || {};
        // if (rowsAffected) {
        //   options.info({
        //     message: `${rowsAffected} rows affected`,
        //     time: new Date(),
        //     severity: 'info',
        //   });
        // }
        options.done();
        return;
      }

      const resultSet = await dbhan.client.query({
        query,
        format: 'JSONCompactEachRowWithNamesAndTypes',
      });

      try {
        await readResult(resultSet, {
          onColumns: (columns) => options.recordset(columns),
          onRow: (row) => options.row(row),
        });
      } catch (err) {
        options.info({
          message: err.toString(),
          time: new Date(),
          severity: 'error',
        });
      }
      options.done();
    } catch (err) {
      const mLine = err.message.match(/\(line (\d+)\,/);
      let line = undefined;
      if (mLine) {
        line = parseInt(mLine[1]) - 1;
      }

      options.info({
        message: err.message,
        time: new Date(),
        severity: 'error',
        line,
      });
      options.done();
    }
  },
  // called when exporting table or view
  async readQuery(dbhan, query, structure) {
    const pass = new stream.PassThrough({
      objectMode: true,
      highWaterMark: 100,
    });

    const resultSet = await dbhan.client.query({
      query,
      format: 'JSONCompactEachRowWithNamesAndTypes',
    });

    const write = (row) => {
      if (pass.destroyed) throw new Error('DBGM-00000 Reading of the result was cancelled');
      if (!pass.write(row)) {
        return new Promise((resolve) => {
          const finish = () => {
            pass.off('drain', finish);
            pass.off('close', finish);
            resolve();
          };
          pass.on('drain', finish);
          pass.on('close', finish);
        });
      }
    };

    readResult(resultSet, {
      onColumns: (columns) => write({ __isStreamHeader: true, ...(structure || { columns }) }),
      onRow: write,
    }).then(
      () => pass.end(),
      (err) => pass.destroy(err)
    );

    return pass;
  },
  async writeTable(dbhan, name, options) {
    return createBulkInsertStream(this, stream, dbhan, name, options);
  },
  // detect server version
  async getVersion(dbhan) {
    const resultSet = await dbhan.client.query({
      query: 'SELECT version() as version',
      format: 'JSONEachRow',
    });
    const dataset = await resultSet.json();
    return { version: dataset[0].version };
  },
  // list databases on server
  async listDatabases(dbhan) {
    const resultSet = await dbhan.client.query({
      query: `SELECT name
              FROM system.databases
              WHERE name NOT IN ('system', 'information_schema', 'information_schema_ro', 'INFORMATION_SCHEMA')`,
      format: 'JSONEachRow',
    });
    const dataset = await resultSet.json();
    return dataset;
  },

  async close(dbhan) {
    return dbhan.client.close();
  },
};

module.exports = driver;
