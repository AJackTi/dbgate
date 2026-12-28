const fs = require('fs');
const path = require('path');
const { getLogger, extractErrorLogData } = require('dbgate-tools');
const platformInfo = require('./platformInfo');

const logger = getLogger('rustSidecar');
const FILE_NAME = process.platform == 'win32' ? 'dbgate-sidecar.exe' : 'dbgate-sidecar';

const reportedPaths = new Set();

/** @param {string} directory - directory of this module, or of the bundle */
function getBundledSidecarPath(directory) {
  if (platformInfo.isDevMode) {
    return path.resolve(directory, '../../../../rust/target/release', FILE_NAME);
  }
  // files inside of the archive cannot be executed, see extraResources in app/package.json
  const asar = directory.match(/^(.*?)[\\/]app(-x64|-arm64)?\.asar(?=[\\/]|$)/);
  if (asar) return path.join(asar[1], 'rust-sidecar', FILE_NAME);
  return path.join(directory, 'rust-sidecar', `${process.platform}-${process.arch}`, FILE_NAME);
}

/**
 * Environment variable DBGATE_RUST_SIDECAR contains 1 or true for the binary distributed with DbGate, or a path to
 * another binary. The sidecar is not used, when it is empty, 0 or false.
 *
 * @returns {string | null} null when the JS implementation should be used
 */
function getRustSidecarPath() {
  const value = process.env.DBGATE_RUST_SIDECAR?.trim();
  if (!value || /^(0|false)$/i.test(value)) return null;

  const file = /^(1|true)$/i.test(value) ? getBundledSidecarPath(__dirname) : value;
  try {
    fs.accessSync(file, fs.constants.X_OK);
    if (!fs.statSync(file).isFile()) throw new Error('DBGM-00000 Path is not a file');
    return file;
  } catch (err) {
    if (!reportedPaths.has(file)) {
      reportedPaths.add(file);
      logger.warn(
        extractErrorLogData(err, { file }),
        'DBGM-00000 Rust sidecar cannot be used, JS implementation will be used'
      );
    }
    return null;
  }
}

module.exports = {
  getRustSidecarPath,
  getBundledSidecarPath,
};
