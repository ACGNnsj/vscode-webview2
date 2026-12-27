'use strict';
// Builds the Linux vscode-server payload for WSL and SSH (linux-x64 and
// linux-arm64) from the same pinned upstream commit as the Windows host, and
// packs it for release.
//
// Runs on Linux only (the release workflow's ubuntu jobs); build-native.cjs
// stays the Windows entry point.

const { execFileSync } = require('node:child_process');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { VERSION, COMMIT, fetchSource, configureOpenVsxGallery } = require('./build-native.cjs');

const PNPM_VERSION = '12.26.0';

function archTagFor(arch) {
  if (arch === 'x64' || arch === 'arm64') return 'linux-' + arch;
  throw new Error('unsupported Linux server architecture: ' + arch + ' (expected x64 or arm64)');
}

function normalizeArch(arch) {
  if (arch === undefined || arch === '') {
    return process.arch === 'x64' || process.arch === 'arm64'
      ? process.arch
      : (() => { throw new Error('unsupported host architecture: ' + process.arch); })();
  }
  archTagFor(arch);
  return arch;
}

function run(command, args, cwd) {
  execFileSync(command, args, { cwd, stdio: 'inherit' });
}

// Runs a probe command whose failure is an answer, not an error.
function tryRun(command, args, cwd) {
  try {
    run(command, args, cwd);
    return true;
  } catch {
    return false;
  }
}

function pnpm(args, cwd) {
  run('npx', ['--yes', `pnpm@${PNPM_VERSION}`, ...args], cwd);
}

function applyPatches(source, native) {
  const directory = path.join(native, 'patches', 'vscode');
  const names = fs.readdirSync(directory).filter(name => name.endsWith('.patch')).sort();
  for (const name of names) {
    const patch = path.join(directory, name);
    // A reused checkout may already carry the patch.
    if (tryRun('git', ['apply', '--reverse', '--check', patch], source)) continue;
    run('git', ['apply', patch], source);
  }
}

function sha256File(file) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    fs.createReadStream(file)
      .on('data', chunk => hash.update(chunk))
      .on('end', () => resolve(hash.digest('hex')))
      .on('error', reject);
  });
}

function cliArch() {
  const index = process.argv.indexOf('--arch');
  return index === -1 ? undefined : process.argv[index + 1];
}

async function main(options = {}) {
  if (process.platform !== 'linux') {
    throw new Error('the Linux server payload must be built on Linux');
  }
  const arch = normalizeArch(options.arch ?? cliArch());
  const archTag = archTagFor(arch);
  const SERVER_FOLDER = 'vscode-reh-' + archTag;
  const native = path.resolve(__dirname, '..');
  const repo = path.resolve(native, '..');
  const work = path.join(repo, '.scratch', 'native-build-linux-' + arch);
  fs.mkdirSync(work, { recursive: true });
  const source = await fetchSource(
    'https://github.com/microsoft/vscode.git',
    COMMIT,
    path.join(work, 'src-build')
  );
  applyPatches(source, native);
  run(
    process.execPath,
    [path.join(__dirname, 'derive-pnpm-install-roots.cjs'), '--source', source, '--node-linker', 'hoisted'],
    native
  );

  const install = ['install', '--frozen-lockfile', '--node-linker=hoisted', '--package-import-method=copy'];
  // Scripts stay off for the build tooling; the remote server's own install
  // compiles its native modules (node-pty, sqlite3, spdlog, ...).
  pnpm([...install, '--ignore-scripts'], path.join(source, 'extensions'));
  pnpm([...install, '--ignore-scripts'], path.join(source, 'extensions/copilot'));
  pnpm([...install, '--ignore-scripts'], source);
  pnpm([...install, '--ignore-scripts'], path.join(source, 'build'));
  pnpm(install, path.join(source, 'remote'));
  // The OSS build skips the metadata-only product patching (rcedit and the
  // Authenticode steps); the env var only matters for the gulp task.
  process.env.VSCODE_OSS_BUILD = '1';
  pnpm(['run', 'gulp', SERVER_FOLDER], source);
  delete process.env.VSCODE_OSS_BUILD;

  const server = path.join(work, SERVER_FOLDER);
  fs.accessSync(path.join(server, 'product.json'));
  await configureOpenVsxGallery(path.join(server, 'product.json'));
  // The OSS product names its launcher code-server-oss; the WSL install path
  // expects bin/code-server.
  const bin = path.join(server, 'bin');
  const ossLauncher = path.join(bin, 'code-server-oss');
  if (fs.existsSync(ossLauncher) && !fs.existsSync(path.join(bin, 'code-server'))) {
    fs.renameSync(ossLauncher, path.join(bin, 'code-server'));
  }
  fs.accessSync(path.join(bin, 'code-server'));
  // Upstream's server packaging carries no license file, so the payload gets
  // the same two files as the Windows server.
  for (const name of ['LICENSE.txt', 'ThirdPartyNotices.txt']) {
    fs.copyFileSync(path.join(source, name), path.join(server, name));
  }

  const release = path.join(native, 'release');
  fs.mkdirSync(release, { recursive: true });
  const file = `${SERVER_FOLDER}-${COMMIT}.tar.gz`;
  const archive = path.join(release, file);
  run('tar', ['-czf', archive, '-C', work, SERVER_FOLDER]);
  const bytes = fs.statSync(archive).size;
  const sha256 = await sha256File(archive);
  const descriptor = {
    file,
    bytes,
    sha256,
    version: VERSION,
    upstreamCommit: COMMIT,
    arch: archTag,
  };
  const text = JSON.stringify(descriptor, null, 2) + '\n';
  fs.writeFileSync(path.join(release, `linux-server-${arch}.json`), text);
  // v0.4.0 / v0.4.1 tools and workflows still look for wsl-server.json;
  // keep an identical copy for x64 so they stay valid.
  if (arch === 'x64') fs.writeFileSync(path.join(release, 'wsl-server.json'), text);
  console.log(`Linux server payload (${archTag}): ${archive} (${bytes} bytes, sha256 ${sha256})`);
}

if (require.main === module) {
  main().catch(error => {
    console.error(error);
    process.exitCode = 1;
  });
}

module.exports = { main, archTagFor, normalizeArch, cliArch, SERVER_FOLDER: 'vscode-reh-linux-x64' };
