// Sheets with rows written by the Rust sidecar. The rest of the workbook is created by the xlsx library from empty
// sheets, whose content is replaced in the resulting ZIP file. Files are not compressed there.
const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');
const xlsx = require('xlsx');

const LOCAL_HEADER_LENGTH = 30;
const DIRECTORY_HEADER_LENGTH = 46;
const END_LENGTH = 22;
const MAX_ZIP_SIZE = 0xffffffff;
const COPY_BUFFER_SIZE = 1024 * 1024;

const dataFiles = new Set();

process.on('exit', () => {
  for (const fileName of dataFiles) fs.rmSync(fileName, { force: true });
});

/** Temporary file for rows */
function createDataFile() {
  const fileName = path.join(os.tmpdir(), `dbgate-${crypto.randomUUID()}.xml`);
  dataFiles.add(fileName);
  // it contains exported data
  fs.writeFileSync(fileName, '', { mode: 0o600 });
  return fileName;
}

function removeDataFile(fileName) {
  fs.rmSync(fileName, { force: true });
  dataFiles.delete(fileName);
}

/** The cell with a date adds the format of dates to styles of the workbook */
const createEmptySheet = ({ hasDates = false } = {}) => ({
  '!ref': 'A1',
  ...(hasDates && { A1: { t: 'n', v: 0, z: xlsx.SSF.get_table()[14] } }),
});
const writeWorkbook = (workbook) => xlsx.write(workbook, { type: 'buffer', bookType: 'xlsx' });

/** Entries of ZIP file created by the xlsx library */
function readZip(buffer) {
  const end = buffer.length - END_LENGTH;
  const count = buffer.readUInt16LE(end + 10);
  let position = buffer.readUInt32LE(end + 16);
  const entries = [];
  for (let index = 0; index < count; index++) {
    const nameLength = buffer.readUInt16LE(position + 28);
    const headerEnd = position + DIRECTORY_HEADER_LENGTH + nameLength;
    const directory = Buffer.from(buffer.subarray(position, headerEnd));
    const offset = directory.readUInt32LE(42);
    const start = offset + LOCAL_HEADER_LENGTH + nameLength;
    entries.push({
      name: directory.toString('latin1', DIRECTORY_HEADER_LENGTH),
      directory,
      header: Buffer.from(buffer.subarray(offset, start)),
      content: buffer.subarray(start, start + directory.readUInt32LE(20)),
    });
    position = headerEnd;
  }
  return { entries, end: Buffer.from(buffer.subarray(end)) };
}

/** Text before and after rows in the XML file with the sheet */
function createSheetFrame({ rows, columns }) {
  const workbook = xlsx.utils.book_new();
  xlsx.utils.book_append_sheet(workbook, createEmptySheet(), 'Sheet');
  const entry = readZip(writeWorkbook(workbook)).entries.find((x) => x.name == 'xl/worksheets/sheet1.xml');
  const range = xlsx.utils.encode_range({ s: { r: 0, c: 0 }, e: { r: rows - 1, c: columns - 1 } });
  const parts = entry.content.toString().split('<sheetData/>');
  const [head, tail] = parts.map((x) => x.replace(/ (ref|sqref)="A1"/, ` $1="${range}"`));
  return { head: `${head}<sheetData>`, tail: `</sheetData>${tail}` };
}

function copyFile(source, target) {
  const input = fs.openSync(source, 'r');
  try {
    const buffer = Buffer.allocUnsafe(COPY_BUFFER_SIZE);
    for (let length; (length = fs.readSync(input, buffer)) > 0;) fs.writeFileSync(target, buffer.subarray(0, length));
  } finally {
    fs.closeSync(input);
  }
}

/**
 * @param {any} workbook
 * @param {string} fileName
 * @param {Map<any, {head: string, tail: string, dataFile: string, checksum: number, size: number}>} nativeSheets - by
 *   sheets in the workbook
 */
function saveWorkbook(workbook, fileName, nativeSheets) {
  const { entries, end } = readZip(writeWorkbook(workbook));
  let offset = 0;
  let directorySize = 0;
  workbook.SheetNames.forEach((name, index) => {
    const sheet = nativeSheets.get(workbook.Sheets[name]);
    if (!sheet) return;
    const entry = entries.find((x) => x.name == `xl/worksheets/sheet${index + 1}.xml`);
    const size = Buffer.byteLength(sheet.head) + sheet.size + Buffer.byteLength(sheet.tail);
    entry.sheet = sheet;
    entry.sheetSize = Math.min(size, MAX_ZIP_SIZE);
    for (const [header, position] of [
      [entry.header, 14],
      [entry.directory, 16],
    ]) {
      header.writeUInt32LE(sheet.checksum, position);
      header.writeUInt32LE(entry.sheetSize, position + 4);
      header.writeUInt32LE(entry.sheetSize, position + 8);
    }
  });
  for (const { directory, header, content, sheetSize } of entries) {
    directory.writeUInt32LE(Math.min(offset, MAX_ZIP_SIZE), 42);
    offset += header.length + (sheetSize ?? content.length);
    directorySize += directory.length;
  }
  if (offset + directorySize >= MAX_ZIP_SIZE) throw new Error('DBGM-00000 Too much data for XLSX file');
  end.writeUInt32LE(offset, 16);

  const target = fs.openSync(fileName, 'w');
  try {
    // writes all data, unlike writeSync
    const write = (data) => fs.writeFileSync(target, data);
    for (const { header, content, sheet } of entries) {
      write(header);
      if (sheet) {
        write(sheet.head);
        copyFile(sheet.dataFile, target);
        write(sheet.tail);
      } else {
        write(content);
      }
    }
    write(Buffer.concat([...entries.map((x) => x.directory), end]));
  } finally {
    fs.closeSync(target);
  }
  for (const { dataFile } of nativeSheets.values()) removeDataFile(dataFile);
}

module.exports = { createDataFile, createEmptySheet, createSheetFrame, saveWorkbook };
