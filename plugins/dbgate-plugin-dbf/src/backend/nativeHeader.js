const fs = require('fs');
const iconv = require('iconv-lite');
const { DBFFile } = require('dbffile');

/** Characters for all bytes, null when characters of the encoding can have more bytes */
function getCharset(encoding) {
  const bytes = Buffer.from(Array.from({ length: 256 }, (value, index) => index));
  const charset = [...bytes].map((byte) => iconv.decode(Buffer.from([byte]), encoding, { stripBOM: false })).join('');
  const isSingleByte = charset.length == 256 && iconv.decode(bytes, encoding) == charset;
  return isSingleByte && !/[\ud800-\udfff]/.test(charset) ? charset : null;
}

/** Description of the file for the Rust sidecar, null when it has to be read by the JS implementation */
async function nativeHeader({ fileName, encoding, includeDeletedRecords, getColumns }) {
  if (typeof encoding != 'string') return null;
  let dbf;
  try {
    dbf = await DBFFile.open(fileName, { encoding, includeDeletedRecords });
  } catch (err) {
    // the error is reported by the JS implementation
    return null;
  }
  const { fields, recordCount, _headerLength: headerLength, _recordLength: recordLength } = dbf;
  const isUtf8 = /^utf-?8$/i.test(encoding);
  const charset = isUtf8 ? undefined : getCharset(encoding);
  const { size } = await fs.promises.stat(fileName);
  if (charset === null || fields.some((x) => x.type == 'M' || x.name == '__proto__')) return null;
  if (!(recordCount >= 0) || size < headerLength + recordCount * recordLength) return null;
  return {
    fields: fields.map((x) => ({ name: x.name, type: x.type, size: x.size })),
    header: { __isStreamHeader: true, columns: getColumns(dbf) },
    recordCount,
    headerLength,
    recordLength,
    includeDeletedRecords: !!includeDeletedRecords,
    charset,
  };
}

module.exports = nativeHeader;
