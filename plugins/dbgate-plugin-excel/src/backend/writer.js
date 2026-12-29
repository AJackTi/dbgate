const xlsx = require('xlsx');
const stream = require('stream');
const nativeSheets = require('./nativeSheets');
const { getObjectJson } = global.DBGATE_PACKAGES['dbgate-tools'];

const MAX_SHEET_NAME_LENGTH = 31;
// Excel preserves only 15 significant digits; use 10^15-1 as the safe threshold.
const EXCEL_MAX_SAFE = BigInt(999_999_999_999_999);
const EXCEL_MIN_SAFE = -EXCEL_MAX_SAFE;
const writingWorkbooks = {};
// sheets written by the Rust sidecar
const writtenSheets = {};

let dbgateApi;

function isSafeForExcel(bigintValue) {
  return bigintValue >= EXCEL_MIN_SAFE && bigintValue <= EXCEL_MAX_SAFE;
}

function normalizeExcelValue(value) {
  if (typeof value === 'bigint') {
    return isSafeForExcel(value) ? Number(value) : value.toString();
  }
  if (value !== null && typeof value === 'object') {
    if (value.$decimal !== undefined) {
      return value.$decimal;
    }
    if (value.$bigint !== undefined) {
      const bi = BigInt(value.$bigint);
      return isSafeForExcel(bi) ? Number(bi) : value.$bigint;
    }
    if (value.$binary?.base64 !== undefined) {
      return value.$binary.base64;
    }
    // arrays and objects would be understood as formulas and cells
    return getObjectJson(value) ?? value;
  }
  return value;
}

async function saveExcelFiles() {
  for (const file in writingWorkbooks) {
    if (writtenSheets[file]) nativeSheets.saveWorkbook(writingWorkbooks[file], file, writtenSheets[file]);
    else xlsx.writeFile(writingWorkbooks[file], file);
    delete writingWorkbooks[file];
    delete writtenSheets[file];
  }
}

function createWorkbook(fileName) {
  let workbook = writingWorkbooks[fileName];
  if (workbook) return workbook;
  workbook = xlsx.utils.book_new();
  writingWorkbooks[fileName] = workbook;
  return workbook;
}

function appendSheet({ fileName, sheetName: requestedName }, sheet) {
  const workbook = createWorkbook(fileName);
  const existingLower = new Set(workbook.SheetNames.map((n) => n.toLowerCase()));
  const base = (requestedName || 'Sheet 1').substring(0, MAX_SHEET_NAME_LENGTH);
  let sheetName = base;
  if (existingLower.has(sheetName.toLowerCase())) {
    let counter = 1;
    do {
      const suffix = `_${counter}`;
      sheetName = base.substring(0, MAX_SHEET_NAME_LENGTH - suffix.length) + suffix;
      counter++;
    } while (existingLower.has(sheetName.toLowerCase()));
  }
  xlsx.utils.book_append_sheet(workbook, sheet, sheetName);
}

class ExcelSheetWriterStream extends stream.Writable {
  constructor({ fileName, sheetName }) {
    super({ objectMode: true });
    this.rows = [];
    this.structure = null;
    this.fileName = fileName;
    this.sheetName = sheetName;
    this.requireFixedStructure = true;
  }
  _write(chunk, enc, next) {
    if (this.structure) {
      this.rows.push(this.structure.columns.map((col) => normalizeExcelValue(chunk[col.columnName])));
    } else {
      this.structure = chunk;
      this.rows.push(chunk.columns.map((x) => x.columnName));
    }

    next();
  }

  _final(callback) {
    appendSheet(this, xlsx.utils.aoa_to_sheet(this.rows));
    callback();
  }
}

async function writer({ fileName, sheetName }) {
  const createStream = () => new ExcelSheetWriterStream({ fileName, sheetName });
  // not available in older versions of the API
  if (!dbgateApi?.nativeCopyWriter || !/\.xlsx$/i.test(fileName)) return createStream();

  let frame;
  const dataFile = nativeSheets.createDataFile();
  const options = {
    type: 'xlsx',
    fileName: dataFile,
    prepare: (size) => {
      frame = nativeSheets.createSheetFrame(size);
      return frame;
    },
    onResult: (result) => {
      const sheet = nativeSheets.createEmptySheet(result);
      appendSheet({ fileName, sheetName }, sheet);
      writtenSheets[fileName] ??= new Map();
      writtenSheets[fileName].set(sheet, { ...frame, ...result, dataFile });
    },
  };
  return Object.assign(await dbgateApi.nativeCopyWriter(options, createStream), { requireFixedStructure: true });
}

writer.initialize = (dbgateEnv) => {
  dbgateApi = dbgateEnv.dbgateApi;
  dbgateApi.finalizer.register(saveExcelFiles);
};

module.exports = writer;
