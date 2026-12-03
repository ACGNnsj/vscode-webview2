'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs/promises');
const { createReadStream } = require('node:fs');
const path = require('node:path');

const VERSION = '1.148.0';
const COMMIT = '661626d0e72f97806550790a98fb87116c9db825';
const REFERENCE_COMMIT = '26b5cb1825f3168638e1d34e169cfcfdd7274b50';
const PNPM = '12.16.0';
const CARGO_TARGET = 'x86_64-pc-windows-msvc';
const SERVER = {
  name: 'vscode-server',
  url: `https://vscode.download.prss.microsoft.com/dbazure/download/stable/${COMMIT}/vscode-server-win32-x64.zip`,
  file: 'vscode-server-win32-x64.zip',
  sha256: '4d7d047c651ffd23aa189bda4e2a9ef31897665580a7170dc037f30af2282dc8',
};
const REQUIRED_FILES = [
  'native-vscode.exe',
  'scripts/serve-web.cjs',
  'scripts/terminal-host.cjs',
  'scripts/vsda-stdio.cjs',
  'scripts/jupyter-zeromq.cjs',
  'vendor/vscode-web/package.json',
  'vendor/vscode-web/out/vs/workbench/workbench.web.main.internal.js',
  'vendor/vscode-web/node_modules/vsda/rust/web/vsda.js',
  'vendor/vscode-web/node_modules/vsda/rust/web/vsda_bg.wasm',
  'vendor/vscode-server/node.exe',
  'vendor/vscode-server/product.json',
  'vendor/vscode-server/out/server-main.js',
  'reference/vscode-test-web/out/server/main.js',
  'reference/vscode-test-web/views/workbench.html',
  'reference/vscode-test-web/fs-provider/package.json',
  'reference/vscode-test-web/fs-provider/dist/fsExtensionMain.js',
];

async function sha256File(file) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest('hex');
}

async function verifyArchive(file, expected) {
  assert.match(expected, /^[0-9a-f]{64}$/, `Unpinned SHA-256 for ${file}`);
  const actual = await sha256File(file);
  if (actual !== expected) {
    throw new Error(`SHA-256 mismatch for ${file}: expected ${expected}, got ${actual}`);
  }
}

async function assertLayout(root) {
  for (const relative of REQUIRED_FILES) {
    try {
      if (!(await fs.stat(path.join(root, relative))).isFile()) throw new Error('not a file');
    } catch {
      throw new Error(`Missing runtime file: ${relative}`);
    }
  }
  const web = JSON.parse(await fs.readFile(path.join(root, 'vendor/vscode-web/package.json'), 'utf8'));
  const server = JSON.parse(await fs.readFile(path.join(root, 'vendor/vscode-server/product.json'), 'utf8'));
  assert.equal(web.version, VERSION);
  assert.equal(server.version, VERSION);
  assert.equal(server.commit, COMMIT);
}

async function run(command, args, cwd, env) {
  console.log(`+ ${command} ${args.join(' ')} [${cwd}]`);
  const child = spawn(command, args, { cwd, stdio: 'inherit', shell: /\.(?:cmd|bat)$/i.test(command), env: { ...process.env, ...env } });
  const code = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  if (code !== 0) throw new Error(`${command} exited with code ${code}`);
}

async function capture(command, args, cwd) {
  const child = spawn(command, args, { cwd, stdio: ['ignore', 'pipe', 'inherit'], shell: false });
  let output = '';
  child.stdout.setEncoding('utf8');
  child.stdout.on('data', chunk => { output += chunk; });
  const code = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  if (code !== 0) throw new Error(`${command} exited with code ${code}`);
  return output.trim();
}

async function fetchSource(url, commit, directory) {
  await fs.mkdir(directory, { recursive: true });
  if (await fs.stat(path.join(directory, '.git')).catch(() => false)) {
    await run('git', ['remote', 'set-url', 'origin', url], directory);
  } else {
    await run('git', ['init'], directory);
    await run('git', ['remote', 'add', 'origin', url], directory);
  }
  await run('git', ['config', 'core.longpaths', 'true'], directory);
  const cached = await capture('git', ['rev-parse', 'HEAD'], directory).catch(() => '');
  if (cached !== commit) {
    await run('git', ['-c', 'http.version=HTTP/1.1', '-c', 'http.postBuffer=524288000', 'fetch', '--depth', '1', 'origin', commit], directory);
    await run('git', ['checkout', '--detach', 'FETCH_HEAD'], directory);
  }
  await run('git', ['reset', '--hard', commit], directory);
  assert.equal(await capture('git', ['rev-parse', 'HEAD'], directory), commit);
  return directory;
}

async function download(input, directory) {
  const file = path.join(directory, input.file);
  try {
    await verifyArchive(file, input.sha256);
    console.log(`cached ${input.name}: ${file}`);
    return file;
  } catch {
    await fs.rm(file, { force: true });
  }
  await fs.mkdir(directory, { recursive: true });
  const args = ['-fL', '--retry', '10', '--retry-all-errors', '--retry-delay', '2', '--connect-timeout', '30', '--speed-limit', '1', '--speed-time', '60', '--output', file];
  try {
    await run('curl.exe', ['-C', '-', ...args, input.url], directory);
  } catch {
    await fs.rm(file, { force: true });
    await run('curl.exe', [...args, input.url], directory);
  }
  await verifyArchive(file, input.sha256);
  return file;
}

async function replaceDirectory(next, destination, rename = fs.rename) {
  const backup = destination + '.previous';
  await fs.rm(backup, { recursive: true, force: true });
  let previous = false;
  try {
    if (await fs.stat(destination).catch(() => false)) {
      await rename(destination, backup);
      previous = true;
    }
    await rename(next, destination);
  } catch (error) {
    if (previous) await rename(backup, destination);
    throw error;
  }
  if (previous) await fs.rm(backup, { recursive: true, force: true });
}
// Windows ships bsdtar as System32\tar.exe; Git for Windows also puts a GNU tar on PATH, so use the absolute path.
const TAR = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe');

async function extractServer(archive, destination) {
  const staging = destination + '.next';
  const root = path.join(staging, 'vscode-server-win32-x64');
  await fs.rm(staging, { recursive: true, force: true });
  await fs.mkdir(staging, { recursive: true });
  await run(TAR, ['-xf', archive, '-C', staging], path.dirname(staging));
  for (const relative of ['node.exe', 'product.json', 'out/server-main.js']) await fs.stat(path.join(root, relative));
  const product = JSON.parse(await fs.readFile(path.join(root, 'product.json'), 'utf8'));
  assert.equal(product.version, VERSION);
  assert.equal(product.commit, COMMIT);
  await replaceDirectory(staging, destination);
  return path.join(destination, 'vscode-server-win32-x64');
}

async function copy(source, destination) {
  await fs.mkdir(path.dirname(destination), { recursive: true });
  await fs.cp(source, destination, { recursive: true });
}

async function main() {
  assert.equal(process.platform, 'win32', 'The portable package target is Windows');
  assert.equal(process.arch, 'x64', 'The portable package target is x64');
  delete process.env.NODE_OPTIONS;
  process.env.GIT_LFS_SKIP_SMUDGE = '1';
  const native = path.resolve(__dirname, '..');
  const repo = path.resolve(native, '..');
  const work = path.join(repo, '.scratch', 'native-build');
  process.env.npm_config_cache ||= path.join(work, 'npm-cache');
  process.env.pnpm_config_store_dir ||= path.join(work, 'pnpm-store');
  process.env.PNPM_HOME = path.join(work, 'pnpm-home');
  const downloads = path.join(work, 'downloads');
  await fs.mkdir(downloads, { recursive: true });
  const [source, reference, serverArchive] = await Promise.all([
    fetchSource('https://github.com/microsoft/vscode.git', COMMIT, path.join(work, 'src-build')),
    fetchSource('https://github.com/microsoft/vscode-test-web.git', REFERENCE_COMMIT, path.join(work, 'vscode-test-web-26b5cb18')),
    download(SERVER, downloads),
  ]);
  const server = await extractServer(serverArchive, path.join(work, 'vscode-server'));
  const buildNode = path.join(server, 'node.exe');
  const npxCli = path.join(path.dirname(process.execPath), 'node_modules/npm/bin/npx-cli.js');
  await fs.access(npxCli);
  process.env.PATH = `${server}${path.delimiter}${process.env.PATH || ''}`;
  // pnpm 12 places store-operation-locks below os.homedir() on Windows.
  const temp = path.join(work, 'temp');
  const pnpmEnv = { USERPROFILE: path.join(work, 'user-profile'), LOCALAPPDATA: path.join(work, 'local-appdata'), TEMP: temp, TMP: temp };
  const pnpmArgs = [npxCli, '--yes', `pnpm@${PNPM}`, 'install', '--frozen-lockfile', '--ignore-scripts', '--node-linker=hoisted', '--package-import-method=copy'];
  // Web packaging needs JS layouts only; the official Server supplies the native runtime.
  for (const directory of [source, path.join(source, 'build'), path.join(source, 'remote')]) {
    await run(buildNode, pnpmArgs, directory, pnpmEnv);
  }
  await run(buildNode, [npxCli, '--yes', `pnpm@${PNPM}`, 'run', 'gulp', 'vscode-web-min'], source, pnpmEnv);
  await run('npm.cmd', ['ci'], reference, { PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD: '1' });
  await run('npm.cmd', ['ci', '--prefix', 'fs-provider'], reference);
  await run('npm.cmd', ['run', 'compile'], reference);
  await run('npm.cmd', ['prune', '--omit=dev'], reference);
  const cargoTargetDir = path.join(native, 'src-host/target');
  const cargoArgs = ['--target', CARGO_TARGET, '--target-dir', cargoTargetDir, '--manifest-path', path.join(native, 'src-host/Cargo.toml')];
  await run('cargo', ['clean', '--package', 'native-vscode-host', ...cargoArgs], native);
  await run('cargo', ['build', '--locked', '--release', ...cargoArgs], native);

  const next = path.join(native, 'dist.next');
  const dist = path.join(native, 'dist');
  await fs.rm(next, { recursive: true, force: true });
  await fs.mkdir(next, { recursive: true });
  await copy(path.join(work, 'vscode-web'), path.join(next, 'vendor/vscode-web'));
  await copy(path.join(server, 'node_modules/vsda/rust/web'), path.join(next, 'vendor/vscode-web/node_modules/vsda/rust/web'));
  await copy(server, path.join(next, 'vendor/vscode-server'));
  for (const item of ['out', 'node_modules', 'resources', 'views', 'package.json', 'package-lock.json', 'fs-provider/package.json', 'fs-provider/dist']) {
    const from = path.join(reference, item);
    if (await fs.stat(from).catch(() => false)) await copy(from, path.join(next, 'reference/vscode-test-web', item));
  }
  for (const item of ['serve-web.cjs', 'terminal-host.cjs', 'vsda-stdio.cjs']) {
    await copy(path.join(native, 'scripts', item), path.join(next, 'scripts', item));
  }
  await copy(path.join(native, 'demo-workspace'), path.join(next, 'demo-workspace'));
  await copy(path.join(cargoTargetDir, CARGO_TARGET, 'release/native-vscode-host.exe'), path.join(next, 'native-vscode.exe'));
  await assertLayout(next);
  await replaceDirectory(next, dist);
  console.log(JSON.stringify({ dist, version: VERSION, commit: COMMIT, referenceCommit: REFERENCE_COMMIT }));
}

module.exports = { VERSION, COMMIT, REFERENCE_COMMIT, REQUIRED_FILES, sha256File, verifyArchive, assertLayout, replaceDirectory, extractServer, fetchSource, TAR, main };
if (require.main === module) main().catch(error => { console.error(error); process.exitCode = 1; });
