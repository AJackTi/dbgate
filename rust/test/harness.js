// Runs connection processes in the same way as controllers do, without the API server.
const os = require('os');
const path = require('path');
const fs = require('fs');
const crypto = require('crypto');
const { fork, execFileSync } = require('child_process');

const root = path.resolve(__dirname, '../..');
process.env.DBGATE_RUST_SIDECAR ||= path.join(root, 'rust/target/release/dbgate-sidecar');
process.env.WORKSPACE_DIR ||= fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-sidecar-test-'));
process.env.DEVMODE = '1';

const connection = {
  engine: 'postgres@dbgate-plugin-postgres',
  server: process.env.PGHOST || 'localhost',
  port: process.env.PGPORT || '5432',
  user: process.env.PGUSER || 'postgres',
  password: process.env.PGPASSWORD,
};

// the same initialization as in packages/api/src/index.js
const apiRequire = name => require(path.join(root, 'packages/api/src', name));
const packageRequire = name => require(require.resolve(name, { paths: [path.join(root, 'packages/api')] }));
packageRequire('dbgate-tools').setLogConfig?.({ base: null, targets: [{ type: 'console', level: 'error' }] });
global.DBGATE_PACKAGES = Object.fromEntries(
  ['dbgate-tools', 'dbgate-sqltree', 'dbgate-datalib'].map(name => [name, packageRequire(name)])
);
const { startConnectionProcess } = apiRequire('utility/rustSidecar');

const jsldir = () => path.join(process.env.WORKSPACE_DIR, 'jsl');
// parent process cleans the directory, when it is used for the first time
apiRequire('utility/directories').jsldir();

function psql(database, args) {
  const env = { ...process.env, PGPASSWORD: connection.password };
  const base = ['-h', connection.server, '-p', connection.port, '-U', connection.user, '-d', database];
  return execFileSync('psql', [...base, '-qAt', '-v', 'ON_ERROR_STOP=1', ...args], { env, encoding: 'utf-8' });
}

// API fails when it finds an unknown variable *_FILE, which are common in CI
const childEnv = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.endsWith('_FILE')));

// API_BUNDLE is a path to packages/api/dist/bundle.js, it is much faster to start than development sources
const apiScript = process.env.API_BUNDLE || path.join(root, 'packages/api/src/index.js');
const apiArgs = process.env.API_BUNDLE ? ['--plugins-dir', path.join(root, 'plugins')] : [];
if (process.env.API_BUNDLE) delete childEnv.DEVMODE;

function forkJs(processName) {
  return fork(apiScript, ['--is-forked-api', '--start-process', processName, ...apiArgs], {
    env: childEnv,
    stdio: ['ignore', 'pipe', 'pipe', 'ipc'],
  });
}

class TestProcess {
  constructor(implementation, processName, connectionOverride = {}) {
    this.connection = { ...connection, ...connectionOverride };
    this.jsForks = 0;
    const forkCounted = () => {
      this.jsForks += 1;
      return forkJs(processName);
    };
    this.subprocess =
      implementation == 'rust' ? startConnectionProcess(processName, this.connection, forkCounted) : forkCounted();
    this.messages = [];
    this.listeners = [];
    this.subprocess.on('message', message => {
      if (message.msgtype == 'ping') return;
      this.messages.push(message);
      for (const listener of [...this.listeners]) listener();
    });
    this.pingTimer = setInterval(() => this.subprocess.send({ msgtype: 'ping' }), 10000);
    this.exited = new Promise(resolve => this.subprocess.on('exit', resolve)).finally(() =>
      clearInterval(this.pingTimer)
    );
  }

  send(message) {
    this.subprocess.send(message);
  }

  /** Waits for a message received after the `from` position. */
  waitFor(condition, from = 0, timeout = 8000) {
    return new Promise((resolve, reject) => {
      const check = () => {
        const found = this.messages.slice(from).find(condition);
        if (!found) return;
        this.listeners = this.listeners.filter(x => x != check);
        clearTimeout(timer);
        resolve(found);
      };
      const timer = setTimeout(
        () => reject(new Error(`Timeout, last messages: ${JSON.stringify(this.messages.slice(-3)).slice(0, 500)}`)),
        timeout
      );
      this.listeners.push(check);
      check();
    });
  }

  async request(message) {
    const msgid = crypto.randomUUID();
    this.send({ ...message, msgid });
    const {
      msgtype,
      msgid: _msgid,
      ...response
    } = await this.waitFor(x => x.msgid == msgid && ['response', 'error'].includes(x.msgtype));
    return response;
  }

  connectDatabase(database, structure = null, globalSettings = {}) {
    this.send({ msgtype: 'connect', connection: { ...this.connection, database }, structure, globalSettings });
    return this.waitFor(x => x.msgtype == 'status' && x.status.name == 'ok');
  }

  connectSession(database) {
    this.send({ msgtype: 'connect', ...this.connection, database, globalSettings: {} });
  }

  /** Returns all messages of the execution */
  async execute(message) {
    const from = this.messages.length;
    this.send(message);
    await this.waitFor(x => x.msgtype == 'done', from);
    return this.messages.slice(from);
  }

  close() {
    this.subprocess.kill();
    return this.exited;
  }
}

const readJsl = jslid =>
  fs
    .readFileSync(path.join(jsldir(), `${jslid}.jsonl`), 'utf-8')
    .split('\n')
    .filter(Boolean)
    .map(x => JSON.parse(x));

module.exports = { TestProcess, psql, readJsl, connection, childEnv, root, packageRequire, apiRequire };
