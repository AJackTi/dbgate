// Runs import/export jobs in the same way as scripts started by the runners controller. Child process of copy.test.js
// and formats.test.js.
const path = require('path');
const net = require('net');
const childProcess = require('child_process');

const root = path.resolve(__dirname, '../..');
let sidecars = 0;
// jobs left to the JS implementation by the sidecar
let refusals = 0;
const { spawn } = childProcess;
childProcess.spawn = (command, ...args) => {
  const child = spawn(command, ...args);
  if (command == process.env.DBGATE_RUST_SIDECAR) {
    sidecars += 1;
    child.stdout.on('data', data => {
      if (data.includes('"sidecarUnsupported"')) refusals += 1;
    });
  }
  return child;
};

// console.log is used in the CSV plugin
console.log = () => {};
const fileName = process.env.API_BUNDLE || path.join(root, 'packages/api/src/index.js');
const dbgateApi = require(fileName);
const requirePlugin = require(path.join(root, 'plugins/dbgate-plugin-csv/dist/backend.js'));
dbgateApi.registerPlugins(requirePlugin);

const plugins = { csv: requirePlugin };
for (const name of (process.env.TEST_PLUGINS ?? '').split(',').filter(Boolean)) {
  plugins[name] = require(path.join(root, `plugins/dbgate-plugin-${name}/dist/backend.js`));
  dbgateApi.registerPlugins(plugins[name]);
}

const getFunction = name => {
  const [plugin, functionName] = name.split('.');
  return functionName ? plugins[plugin].shellApi[functionName] : dbgateApi[plugin];
};

// scripts don't close connections, they are closed with the process
const sockets = new Set();
const { connect } = net.Socket.prototype;
net.Socket.prototype.connect = function (...args) {
  sockets.add(this);
  this.once('close', () => sockets.delete(this));
  return connect.apply(this, args);
};

const originalSend = process.send.bind(process);
let messages = [];
let jobName;
process.send = message => {
  const { progressName } = message.copyStreamError ?? message;
  // progress of a failed job can be reported during the next one
  if (!progressName || progressName == jobName) {
    messages.push(JSON.parse(JSON.stringify(message).replaceAll(jobName, 'job')));
  }
  return true;
};

async function runJob(id, job) {
  jobName = `job-${id}`;
  const replaceName = (key, value) => (key == 'progressName' ? jobName : value);
  const { reader, writer, options, more = [] } = JSON.parse(JSON.stringify(job, replaceName));
  messages = [];
  sidecars = 0;
  refusals = 0;
  let error = null;
  let rows;
  // error thrown in a stream crashes the script, it is not reported by copyStream
  const crashed = new Promise((resolve, reject) => {
    process.removeAllListeners('uncaughtException');
    process.on('uncaughtException', err => {
      // Oracle driver disconnects abandoned connections after garbage collection, their sockets are already closed here
      if (err.stack.includes('NetworkSession.disconnect')) return;
      reject(Object.assign(err, { isCrash: true }));
    });
  });
  crashed.catch(() => {});
  try {
    const input = await getFunction(reader[0])(reader[1]);
    if (writer) {
      const output = await getFunction(writer[0])(writer[1]);
      await Promise.race([dbgateApi.copyStream(input, output, options), crashed]);
      for (const { reader, writer } of more) {
        const input = await getFunction(reader[0])(reader[1]);
        await dbgateApi.copyStream(input, await getFunction(writer[0])(writer[1]));
      }
      await dbgateApi.finalizer.run();
    } else {
      // stream used directly by a custom script
      rows = [];
      for await (const row of input) rows.push(row);
    }
  } catch (err) {
    error = { message: err.message, code: err.code, isCrash: err.isCrash };
  }
  for (const socket of sockets) socket.destroy();
  return { error, messages, sidecars, refusals, rows };
}

process.on('message', async ({ id, job }) => originalSend({ id, result: await runJob(id, job) }));
process.on('disconnect', () => process.exit());
originalSend({ id: 'ready' });
