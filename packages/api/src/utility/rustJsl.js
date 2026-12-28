// Reading of JSONL files for the data grid in the Rust sidecar (mode jslProcess), see /rust. One process is used for all
// files. All functions return null, when the request has to be processed by the JS implementation.
const { spawn } = require('child_process');
const { getLogger, extractErrorLogData } = require('dbgate-tools');

const { readMessages } = require('./rustSidecar');
const { getRustSidecarPath } = require('./rustSidecarPath');

const logger = getLogger('rustJsl');

// The process is not started again after more failures
const MAX_FAILURES = 3;

let runningProcess = null;
let failureCount = 0;
let lastMsgid = 0;

class JslProcess {
  constructor() {
    this.requests = new Map();
    this.child = spawn(getRustSidecarPath(), ['jslProcess'], {
      stdio: ['pipe', 'pipe', 'inherit'],
      windowsHide: true,
    });
    this.setReferenced(false);
    // failed write is followed by close
    this.child.stdin.on('error', err => logger.debug(extractErrorLogData(err), 'DBGM-00000 Rust sidecar input closed'));
    this.child.on('error', err => {
      logger.error(extractErrorLogData(err), 'DBGM-00000 Error running Rust sidecar');
      // the binary is missing
      if (this.child.pid == null) this.handleClose(MAX_FAILURES);
    });
    this.child.on('close', code => {
      logger.error({ code }, 'DBGM-00000 Rust sidecar for data files exited, JS implementation is used');
      this.handleClose(1);
    });
    readMessages(this.child.stdout, message => this.handleMessage(message));
  }

  handleClose(failures) {
    if (runningProcess != this) return;
    runningProcess = null;
    failureCount += failures;
    for (const resolve of this.requests.values()) resolve(null);
    this.requests.clear();
  }

  handleMessage({ msgtype, msgid, ...response }) {
    if (msgtype == 'sidecarLog') {
      logger[response.level]?.(response.message);
      return;
    }
    const resolve = this.requests.get(msgid);
    this.requests.delete(msgid);
    if (this.requests.size == 0) this.setReferenced(false);
    resolve?.(msgtype == 'response' ? response : null);
  }

  // Idle process must not keep its parent running
  setReferenced(value) {
    const method = value ? 'ref' : 'unref';
    for (const item of [this.child, this.child.stdin, this.child.stdout]) item?.[method]?.();
  }

  send(message) {
    this.child.stdin.write(JSON.stringify(message) + '\n');
  }

  request(message) {
    return new Promise(resolve => {
      lastMsgid += 1;
      if (this.requests.size == 0) this.setReferenced(true);
      this.requests.set(lastMsgid, resolve);
      this.send({ ...message, msgid: lastMsgid });
    });
  }
}

/**
 * @param {{ msgtype: string, datastore: string, file: string, [property: string]: any }} message
 * @returns {Promise<any>}
 */
async function requestJsl(message) {
  if (!getRustSidecarPath() || failureCount >= MAX_FAILURES) return null;
  try {
    if (!runningProcess) runningProcess = new JslProcess();
    return await runningProcess.request(message);
  } catch (err) {
    logger.error(extractErrorLogData(err), 'DBGM-00000 Error calling Rust sidecar');
    return null;
  }
}

/** Releases memory used for the datastore */
function closeJsl(datastore) {
  runningProcess?.send({ msgtype: 'close', datastore });
}

module.exports = {
  requestJsl,
  closeJsl,
};
