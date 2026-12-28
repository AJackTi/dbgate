const fs = require('fs');
const os = require('os');
const path = require('path');

const mockWarn = jest.fn();
jest.mock('dbgate-tools', () => ({
  getLogger: () => ({ warn: mockWarn }),
  extractErrorLogData: (err, data) => ({ errorMessage: err.message, ...data }),
}));
const mockPlatformInfo = { isDevMode: false };
jest.mock('./platformInfo', () => mockPlatformInfo);

const { getRustSidecarPath, getBundledSidecarPath } = require('./rustSidecarPath');

const fileName = process.platform == 'win32' ? 'dbgate-sidecar.exe' : 'dbgate-sidecar';
const saved = process.env.DBGATE_RUST_SIDECAR;
let directory;

beforeEach(() => {
  directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-sidecar-path-'));
  mockPlatformInfo.isDevMode = false;
  mockWarn.mockClear();
});

afterEach(() => {
  fs.rmSync(directory, { recursive: true });
  if (saved == null) delete process.env.DBGATE_RUST_SIDECAR;
  else process.env.DBGATE_RUST_SIDECAR = saved;
});

function createBinary(file, mode = 0o755) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, '', { mode });
  return file;
}

test('is disabled by default', () => {
  delete process.env.DBGATE_RUST_SIDECAR;
  expect(getRustSidecarPath()).toBeNull();
  for (const value of ['', ' ', '0', 'false', 'False']) {
    process.env.DBGATE_RUST_SIDECAR = value;
    expect(getRustSidecarPath()).toBeNull();
  }
  expect(mockWarn).not.toHaveBeenCalled();
});

test('path to a binary', () => {
  const file = createBinary(path.join(directory, 'my sidecar'));
  process.env.DBGATE_RUST_SIDECAR = file;
  expect(getRustSidecarPath()).toBe(file);
  expect(mockWarn).not.toHaveBeenCalled();
});

test('unusable binary is reported once', () => {
  const missing = path.join(directory, 'missing');
  for (const file of [missing, missing, directory, directory]) {
    process.env.DBGATE_RUST_SIDECAR = file;
    expect(getRustSidecarPath()).toBeNull();
  }
  expect(mockWarn.mock.calls.map(([data]) => data.file)).toEqual([missing, directory]);
});

(process.platform == 'win32' ? test.skip : test)('file which is not executable', () => {
  process.env.DBGATE_RUST_SIDECAR = createBinary(path.join(directory, 'sidecar'), 0o644);
  expect(getRustSidecarPath()).toBeNull();
  expect(mockWarn).toHaveBeenCalledTimes(1);
});

test('bundled binary is searched for', () => {
  // it is not distributed in the directory with sources
  for (const value of ['1', 'true', 'TRUE']) {
    process.env.DBGATE_RUST_SIDECAR = value;
    expect(getRustSidecarPath()).toBeNull();
  }
  expect(mockWarn.mock.calls.map(([data]) => data.file)).toEqual([getBundledSidecarPath(__dirname)]);
});

test('location of the bundled binary', () => {
  const platform = `${process.platform}-${process.arch}`;
  const docker = path.join('/home', 'dbgate-docker');
  expect(getBundledSidecarPath(docker)).toBe(path.join(docker, 'rust-sidecar', platform, fileName));

  const resources = path.join('/opt', 'my.app.asar.dir', 'DbGate', 'resources');
  for (const asar of ['app.asar', 'app-x64.asar', 'app-arm64.asar']) {
    const bundle = path.join(resources, asar, 'packages', 'api', 'dist');
    expect(getBundledSidecarPath(bundle)).toBe(path.join(resources, 'rust-sidecar', fileName));
  }

  mockPlatformInfo.isDevMode = true;
  const root = path.resolve(__dirname, '../../../..');
  expect(getBundledSidecarPath(__dirname)).toBe(path.join(root, 'rust/target/release', fileName));
});
