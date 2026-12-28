// Starts the packaged desktop app from app/dist and runs a query in SQLite, with and without the Rust sidecar.
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawn, execFileSync } = require('child_process');
const { DatabaseSync } = require('node:sqlite');

const DEBUG_PORT = 9333;
const isWindows = process.platform == 'win32';
const dist = path.resolve(__dirname, '..', 'app', 'dist');

const candidates = {
  linux: ['linux-unpacked/dbgate'],
  win32: ['win-unpacked/DbGate.exe'],
  darwin: [
    process.arch == 'arm64' ? 'mac-arm64/DbGate.app/Contents/MacOS/DbGate' : 'mac/DbGate.app/Contents/MacOS/DbGate',
  ],
}[process.platform];

const sleep = time => new Promise(resolve => setTimeout(resolve, time));

async function repeat(callback, timeout, message) {
  const end = Date.now() + timeout;
  let lastError;
  while (Date.now() < end) {
    try {
      const res = await callback();
      if (res) return res;
    } catch (err) {
      lastError = err;
    }
    await sleep(500);
  }
  throw new Error(`${message}${lastError ? `: ${lastError.message}` : ''}`);
}

/** Evaluates code in the window of the app */
async function evaluate(url, expression) {
  const socket = new WebSocket(url);
  try {
    return await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('Timeout of the window')), 30000);
      const finish = (callback, value) => {
        clearTimeout(timer);
        callback(value);
      };
      socket.onerror = () => finish(reject, new Error('Cannot connect to the window'));
      socket.onopen = () => {
        const params = { expression, awaitPromise: true, returnByValue: true };
        socket.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params }));
      };
      socket.onmessage = ({ data }) => {
        const message = JSON.parse(data);
        if (message.id != 1) return;
        const { result, exceptionDetails } = message.result ?? {};
        if (exceptionDetails) {
          finish(reject, new Error(exceptionDetails.exception?.description ?? exceptionDetails.text));
        } else {
          finish(resolve, result?.value);
        }
      };
    });
  } finally {
    socket.close();
  }
}

function isSidecarRunning() {
  const [command, args] = isWindows ? ['tasklist', []] : ['ps', ['-A', '-o', 'args']];
  return execFileSync(command, args, { encoding: 'utf-8' }).includes('dbgate-sidecar');
}

async function testApp(executable, useSidecar) {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-app-'));
  const databaseFile = path.join(home, 'test.db');
  const db = new DatabaseSync(databaseFile);
  db.exec("CREATE TABLE people (id int, name text); INSERT INTO people VALUES (1, 'Jan')");
  db.close();

  const env = { ...process.env, HOME: home, USERPROFILE: home, DBGATE_RUST_SIDECAR: '0' };
  if (useSidecar) delete env.DBGATE_RUST_SIDECAR; // it is the default
  const args = [`--remote-debugging-port=${DEBUG_PORT}`, `--user-data-dir=${path.join(home, 'user-data')}`];
  if (process.platform == 'linux') args.push('--no-sandbox');
  const child = spawn(executable, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let output = '';
  for (const stream of [child.stdout, child.stderr]) stream.on('data', data => (output += data));
  const exited = new Promise(resolve => child.on('close', resolve));

  try {
    const page = await repeat(
      async () => {
        const pages = await (await fetch(`http://127.0.0.1:${DEBUG_PORT}/json`)).json();
        return pages.find(x => x.type == 'page' && x.url.includes('index'));
      },
      60000,
      'Window was not opened'
    );
    const url = page.webSocketDebuggerUrl;
    const invoke = (name, params) =>
      evaluate(url, `require('electron').ipcRenderer.invoke('${name}', ${JSON.stringify(params)})`);

    await repeat(() => evaluate(url, 'document.body.innerText.length > 50'), 60000, 'Window is empty');
    const connection = { engine: 'sqlite@dbgate-plugin-sqlite', databaseFile, singleDatabase: true };
    const { _id: conid } = await invoke('connections-save', { ...connection, defaultDatabase: 'test.db' });
    const query = { conid, database: 'test.db', sql: 'SELECT id, name FROM people' };
    const res = await repeat(() => invoke('database-connections-query-data', query), 30000, 'Query failed');
    if (res.rows?.[0]?.name != 'Jan') throw new Error(`Wrong result: ${JSON.stringify(res)}`);
    if (isSidecarRunning() != useSidecar) throw new Error(`Sidecar should ${useSidecar ? '' : 'not '}be running`);
    console.log(`${useSidecar ? 'Rust sidecar' : 'Node process'}: OK`);
  } catch (err) {
    console.error(output.slice(-5000));
    throw err;
  } finally {
    if (isWindows) execFileSync('taskkill', ['/pid', String(child.pid), '/t', '/f']);
    else child.kill();
    await Promise.race([exited, sleep(10000)]);
    await repeat(() => !isSidecarRunning(), 10000, 'Sidecar was not closed');
    fs.rmSync(home, { recursive: true, force: true, maxRetries: 5, retryDelay: 500 });
  }
}

async function run() {
  const executable = candidates.map(x => path.join(dist, x)).find(x => fs.existsSync(x));
  if (!executable) throw new Error(`App was not found in ${dist}`);
  const resources = path.resolve(path.dirname(executable), process.platform == 'darwin' ? '../Resources' : 'resources');
  if (fs.existsSync(path.join(resources, 'app-update.yml'))) {
    throw new Error('The app would be updated to the official version');
  }
  await testApp(executable, true);
  await testApp(executable, false);
}

run().then(
  () => process.exit(0),
  err => {
    console.error(err);
    process.exit(1);
  }
);
