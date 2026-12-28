const fs = require('fs');
const stream = require('stream');
const { getLogger, getObjectJson } = global.DBGATE_PACKAGES['dbgate-tools'];

const logger = getLogger('xmlWriter');

let dbgateApi;

function escapeXml(value) {
  return value.replace(/[<>&'"]/g, function (c) {
    switch (c) {
      case '<':
        return '&lt;';
      case '>':
        return '&gt;';
      case '&':
        return '&amp;';
      case "'":
        return '&apos;';
      case '"':
        return '&quot;';
    }
  });
}

class StringifyStream extends stream.Transform {
  constructor({ itemElementName, rootElementName }) {
    super({ objectMode: true });
    this.itemElementName = itemElementName || 'row';
    this.rootElementName = rootElementName || 'root';

    this.push(`<${this.rootElementName}>\n`);
  }

  elementValue(element, value) {
    if (typeof value?.$binary?.base64 == 'string') {
      const buffer = Buffer.from(value.$binary.base64, 'base64');
      value = '0x' + buffer.toString('hex').toUpperCase();
    } else if (value?.$decimal != null || value?.$bigint != null) {
      value = value.$decimal ?? value.$bigint;
    } else {
      value = getObjectJson(value) ?? value;
    }
    return `<${element}>${escapeXml(`${value}`)}</${element}>\n`;
  }

  _transform(chunk, encoding, done) {
    if (chunk.__isStreamHeader) {
      done();
      return;
    }
    // more calls of push would be much slower
    let xml = `<${this.itemElementName}>\n`;
    for (const key of Object.keys(chunk)) {
      xml += this.elementValue(key, chunk[key]);
    }
    this.push(`${xml}</${this.itemElementName}>\n`);
    done();
  }

  _final(callback) {
    this.push(`</${this.rootElementName}>\n`);
    callback();
  }
}

async function writer({ fileName, encoding = 'utf-8', itemElementName, rootElementName }) {
  logger.info(`DBGM-00144 Writing file ${fileName}`);
  const createStreams = () => [
    new StringifyStream({ itemElementName, rootElementName }),
    fs.createWriteStream(fileName, encoding),
  ];
  // not available in older versions of the API
  if (!dbgateApi?.nativeCopyWriter) return createStreams();
  return dbgateApi.nativeCopyWriter(
    { type: 'xml', fileName, encoding, itemElementName, rootElementName },
    createStreams
  );
}

writer.initialize = (dbgateEnv) => {
  dbgateApi = dbgateEnv.dbgateApi;
};

module.exports = writer;
