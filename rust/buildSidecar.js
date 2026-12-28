// Builds the sidecar for distribution: node rust/buildSidecar.js docker|app
const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');

const root = path.resolve(__dirname, '..');

// The Docker binaries are static, the same ones are used in Debian and Alpine. The desktop app uses glibc, so that host
// names are resolved in the same way as in Node (eg. *.local). The number is the oldest supported version of glibc.
const TARGETS = {
  docker: {
    'linux-x64': 'x86_64-unknown-linux-musl',
    'linux-arm64': 'aarch64-unknown-linux-musl',
  },
  // directories are named by electron-builder macros ${os}-${arch}
  app: {
    linux: {
      'linux-x64': 'x86_64-unknown-linux-gnu.2.28',
      'linux-arm64': 'aarch64-unknown-linux-gnu.2.28',
    },
    darwin: {
      'mac-x64': 'x86_64-apple-darwin',
      'mac-arm64': 'aarch64-apple-darwin',
    },
    win32: {
      'win-x64': 'x86_64-pc-windows-msvc',
      'win-arm64': 'aarch64-pc-windows-msvc',
    },
  }[process.platform],
};

const product = process.argv[2];
const targets = TARGETS[product];
if (!targets) {
  console.error('Usage: node rust/buildSidecar.js docker|app');
  process.exit(1);
}

const run = (command, args) => execFileSync(command, args, { cwd: __dirname, stdio: 'inherit' });
const targetDirectory = process.env.CARGO_TARGET_DIR || path.join(__dirname, 'target');
const outputDirectory = path.join(root, product, 'rust-sidecar');
run('rustup', ['toolchain', 'install']); // version from rust-toolchain.toml
fs.rmSync(outputDirectory, { recursive: true, force: true });

for (const [name, target] of Object.entries(targets)) {
  // version of glibc is understood only by cargo-zigbuild
  const triple = target.replace(/\.[\d.]+$/, '');
  run('rustup', ['target', 'add', triple]);
  // zig is both C compiler and linker for other architectures and libraries
  run('cargo', [target.includes('linux') ? 'zigbuild' : 'build', '--release', '--locked', '--target', target]);

  const fileName = triple.includes('windows') ? 'dbgate-sidecar.exe' : 'dbgate-sidecar';
  const output = path.join(outputDirectory, name, fileName);
  fs.mkdirSync(path.dirname(output), { recursive: true });
  fs.copyFileSync(path.join(targetDirectory, triple, 'release', fileName), output);
  fs.chmodSync(output, 0o755);
  console.log(`${path.relative(root, output)}: ${fs.statSync(output).size} bytes`);
}
