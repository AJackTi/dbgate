const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const AsyncLock = require('async-lock');
const lock = new AsyncLock();
const stableStringify = require('json-stable-stringify');
const { evaluateCondition } = require('dbgate-sqltree');
const { filterName, getLogger, extractErrorLogData } = require('dbgate-tools');
const { jsldir } = require('./directories');
const LineReader = require('./LineReader');
const { sortFile } = require('./externalSort');
const { requestJsl, closeJsl } = require('./rustJsl');
const { getRustSidecarPath } = require('./rustSidecarPath');

const logger = getLogger('JsonLinesDatastore');

function getSearchedText(value) {
  if (value == null) return '';
  return typeof value == 'object' ? JSON.stringify(value) : String(value);
}

class JsonLinesDatastore {
  constructor(file, formatterFunction) {
    this.file = file;
    this.formatterFunction = formatterFunction;
    this.reader = null;
    this.readedDataRowCount = 0;
    this.readedSchemaRow = false;
    // this.firstRowToBeReturned = null;
    this.notifyChangedCallback = null;
    this.currentFilter = null;
    this.currentSort = null;
    if (formatterFunction) {
      const requirePluginFunction = require('./requirePluginFunction');
      this.rowFormatter = requirePluginFunction(formatterFunction);
    }
    // sort key -> finished sorted copy, reused by later requests for the same sort
    this.sortedFiles = {};
    // sorted copies of previous versions of the file, they can be still opened by a request in progress
    this.obsoleteSortedFiles = [];
    // changed with every change of the file
    this.version = 0;
    // sort key -> in-flight creation, so that concurrent requests share one generated file
    this.sortPromises = {};
    // every path this datastore has created in jsldir(), for cleanup in dispose()
    this.generatedFiles = new Set();
    // used only by the Rust sidecar
    this.nativeId = null;
    this.nativeSortFiles = {};
    this.isAppended = false;
  }

  static async sortFile(infile, outfile, sort) {
    return sortFile(infile, outfile, sort);
  }

  async _closeReader() {
    // console.log('CLOSING READER', this.reader);
    if (!this.reader) return;
    const reader = this.reader;
    this.reader = null;
    this.readedDataRowCount = 0;
    this.readedSchemaRow = false;
    // this.firstRowToBeReturned = null;
    this.currentFilter = null;
    this.currentSort = null;
    await reader.close();
  }

  // Releases everything the datastore owns. Sorted copies of the data file are generated on demand
  // into jsldir() and are reachable only through this datastore, so dropping it without deleting
  // them would leave them on disk until the next API restart.
  async dispose() {
    await this._closeReader();
    if (this.nativeId) closeJsl(this.nativeId);
    this.nativeId = null;
    this.nativeSortFiles = {};
    const generatedFiles = [...this.generatedFiles];
    this.generatedFiles.clear();
    this.sortedFiles = {};
    for (const generatedFile of generatedFiles) {
      try {
        await fs.promises.unlink(generatedFile);
      } catch (e) {
        if (e.code != 'ENOENT') {
          logger.warn(extractErrorLogData(e), 'DBGM-00000 Failed to delete temporary sorted data file');
        }
      }
    }
  }

  // Sorted copies don't contain new rows
  _forgetSortedFiles() {
    this.version += 1;
    this.sortPromises = {};
    for (const sortedFile of this.obsoleteSortedFiles) {
      this.generatedFiles.delete(sortedFile);
      fs.unlink(sortedFile, err => {
        if (err && err.code != 'ENOENT') {
          logger.warn(extractErrorLogData(err), 'DBGM-00000 Failed to delete temporary sorted data file');
        }
      });
    }
    this.obsoleteSortedFiles = Object.values(this.sortedFiles);
    this.sortedFiles = {};
  }

  async notifyChanged(callback) {
    this.notifyChangedCallback = callback;
    // file is written by a running query, which only adds new rows
    this.isAppended = true;
    await lock.acquire('reader', async () => {
      await this._closeReader();
      this._forgetSortedFiles();
    });
    const call = this.notifyChangedCallback;
    this.notifyChangedCallback = null;
    if (call) call();
  }

  async _openReader(fileName) {
    // console.log('OPENING READER', fileName);
    // console.log(fs.readFileSync(fileName, 'utf-8'));

    const fileStream = fs.createReadStream(fileName);
    return new LineReader(fileStream);
  }

  parseLine(line) {
    const res = JSON.parse(line);
    return this.rowFormatter ? this.rowFormatter(res) : res;
  }

  async _readLine(parse) {
    // if (this.firstRowToBeReturned) {
    //   const res = this.firstRowToBeReturned;
    //   this.firstRowToBeReturned = null;
    //   return res;
    // }
    for (;;) {
      const line = await this.reader.readLine();
      if (!line) {
        // EOF
        return null;
      }

      if (!this.readedSchemaRow) {
        this.readedSchemaRow = true;
        const parsedLine = JSON.parse(line);
        if (parsedLine.__isStreamHeader) {
          // skip to next line
          continue;
        }
      }
      if (this.currentFilter) {
        const parsedLine = this.parseLine(line);
        if (evaluateCondition(this.currentFilter, parsedLine)) {
          this.readedDataRowCount += 1;
          return parse ? parsedLine : true;
        }
      } else {
        this.readedDataRowCount += 1;
        return parse ? this.parseLine(line) : true;
      }
    }

    // return new Promise((resolve, reject) => {
    //   const reader = this.reader;
    //   if (!reader.hasNextLine()) {
    //     resolve(null);
    //     return;
    //   }

    //   reader.nextLine((err, line) => {
    //     if (err) {
    //       reject(err);
    //       return;
    //     }
    //     if (!this.readedSchemaRow) {
    //       this.readedSchemaRow = true;
    //       resolve(true);
    //       return;
    //     }
    //     if (this.currentFilter) {
    //       const parsedLine = JSON.parse(line);
    //       if (evaluateCondition(this.currentFilter, parsedLine)) {
    //         console.log('TRUE');
    //         resolve(parse ? parsedLine : true);
    //         this.readedDataRowCount += 1;
    //         return;
    //       } else {
    //         console.log('FALSE');
    //         // skip row
    //         return;
    //       }
    //     }

    //     this.readedDataRowCount += 1;
    //     resolve(parse ? JSON.parse(line) : true);
    //   });
    // });
  }

  async _ensureReader(offset, filter, sort, sortedFile = null) {
    if (
      this.readedDataRowCount > offset ||
      stableStringify(filter) != stableStringify(this.currentFilter) ||
      stableStringify(sort) != stableStringify(this.currentSort)
    ) {
      await this._closeReader();
    }
    if (!this.reader) {
      const reader = await this._openReader(sortedFile ?? this.file);
      this.reader = reader;
      this.currentFilter = filter;
      this.currentSort = sort;
    }
    // if (!this.readedSchemaRow) {
    //   const line = await this._readLine(true); // skip structure
    //   if (!line.__isStreamHeader) {
    //     // line contains data
    //     this.firstRowToBeReturned = line;
    //   }
    // }
    while (this.readedDataRowCount < offset) {
      const line = await this._readLine(false);
      if (line == null) break;
      // if (this.firstRowToBeReturned) {
      //   this.firstRowToBeReturned = null;
      // } else {
      //   await this._readLine(false);
      // }
    }
  }

  async enumRows(eachRow) {
    await lock.acquire('reader', async () => {
      await this._ensureReader(0, null);
      for (;;) {
        const line = await this._readLine(true);
        if (line == null) break;
        const shouldContinue = eachRow(line);
        if (!shouldContinue) break;
      }
    });
  }

  async _createSortedFile(sortKey, sort) {
    const jslid = crypto.randomUUID();
    const sortedFile = path.join(jsldir(), `${jslid}.jsonl`);
    // Register the path before the sort starts, so that dispose() also removes a partial file.
    this.generatedFiles.add(sortedFile);
    try {
      const { version } = this;
      await JsonLinesDatastore.sortFile(this.file, sortedFile, sort);
      if (version == this.version) this.sortedFiles[sortKey] = sortedFile;
      else this.obsoleteSortedFiles.push(sortedFile);
      return sortedFile;
    } catch (e) {
      logger.error(extractErrorLogData(e), 'DBGM-00417 Failed to sort data file, returning unsorted results');
      // Remove any partial output file left by the failed sort so it does
      // not accumulate in jsldir() across repeated failures.
      this.generatedFiles.delete(sortedFile);
      try { fs.unlinkSync(sortedFile); } catch { /* best-effort */ }
      return null;
    }
  }

  // Returns the sorted copy for the given sort, or null when sorting failed. Sorting happens
  // outside of the reader lock, so concurrent callers must share one in-flight creation - otherwise
  // each of them would generate its own file and all but the last would be orphaned in jsldir().
  async _ensureSortedFile(sort) {
    const sortKey = stableStringify(sort);
    if (this.sortedFiles[sortKey]) {
      return this.sortedFiles[sortKey];
    }
    if (!this.sortPromises[sortKey]) {
      const promise = this._createSortedFile(sortKey, sort).finally(() => {
        if (this.sortPromises[sortKey] == promise) delete this.sortPromises[sortKey];
      });
      this.sortPromises[sortKey] = promise;
    }
    return this.sortPromises[sortKey];
  }

  _canUseNative() {
    return !!getRustSidecarPath() && !!this.file;
  }

  // Returns null, when the request has to be processed in JS
  async _requestNative(message) {
    if (!this.nativeId) this.nativeId = crypto.randomUUID();
    const response = await requestJsl({
      ...message,
      datastore: this.nativeId,
      file: path.resolve(this.file),
      canAppend: this.isAppended,
    });
    return response?.rows;
  }

  async _getNativeRows(offset, limit, filter, sort) {
    // filter is evaluated on formatted rows
    if (!this._canUseNative() || (filter && this.rowFormatter)) return null;
    let sortFile = null;
    if (sort) {
      // contains only positions of rows, the sidecar creates also a temporary file next to it
      const sortKey = stableStringify(sort);
      sortFile = this.nativeSortFiles[sortKey];
      if (!sortFile) {
        const baseName = path.join(jsldir(), crypto.randomUUID());
        sortFile = `${baseName}.sorted`;
        this.nativeSortFiles[sortKey] = sortFile;
        this.generatedFiles.add(sortFile);
        this.generatedFiles.add(`${baseName}.tmp`);
      }
    }
    const rows = await this._requestNative({
      msgtype: 'getRows',
      offset,
      limit,
      // as a text, so that numbers are parsed in the same way as in rows
      filter: filter ? JSON.stringify(filter) : null,
      sort: sort || null,
      sortFile,
    });
    if (!rows || !this.rowFormatter) return rows;
    const formatted = rows.map(row => this.rowFormatter(row));
    return formatted.some(row => row == null) ? null : formatted;
  }

  async loadFieldValues(field, search) {
    if (this._canUseNative() && !this.rowFormatter && (!search || typeof search == 'string')) {
      const rows = await this._requestNative({ msgtype: 'loadFieldValues', field, search });
      if (rows) return rows.map(({ value }) => ({ value }));
    }
    const res = new Set();
    await this.enumRows(row => {
      if (!filterName(search, getSearchedText(row[field]))) return true;
      res.add(row[field]);
      return res.size < 100;
    });
    // @ts-ignore
    return [...res].map(value => ({ value }));
  }

  async getRows(offset, limit, filter, sort) {
    const nativeRows = await this._getNativeRows(offset, limit, filter, sort);
    if (nativeRows) return nativeRows;
    const res = [];
    const sortedFile = sort ? await this._ensureSortedFile(sort) : null;
    // sorting failed, fall back to unsorted results
    if (!sortedFile) sort = null;
    await lock.acquire('reader', async () => {
      await this._ensureReader(offset, filter, sort, sortedFile);
      // console.log(JSON.stringify(this.currentFilter, undefined, 2));
      for (let i = 0; i < limit; i += 1) {
        const line = await this._readLine(true);
        // console.log('READED LINE', i);
        if (line == null) break;
        res.push(line);
      }
    });
    return res;
  }
}

module.exports = JsonLinesDatastore;
