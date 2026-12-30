'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs/promises');
const { createReadStream } = require('node:fs');
const path = require('node:path');

const VERSION = '1.151.1';
const COMMIT = '5333c1dd678257d8b3d71cbd683e0923ad2d3d0d';
const REFERENCE_COMMIT = '26b5cb1825f3168638e1d34e169cfcfdd7274b50';
const PNPM = '12.26.0';
const NODE_VERSION = '24.22.3';

// The build tool and the shipped runtime are the same official Node.js release.
// Checksums come from https://nodejs.org/dist/v${NODE_VERSION}/SHASUMS256.txt.
const ARCH_CONFIG = {
  x64: {
    arch: 'x64',
    platform: 'win32-x64',
    cargoTarget: 'x86_64-pc-windows-msvc',
    serverFolder: 'vscode-reh-win32-x64',
    gulpTask: 'vscode-reh-win32-x64',
    nodeFolder: `node-v${NODE_VERSION}-win-x64`,
    node: {
      name: 'node',
      url: `https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-win-x64.zip`,
      file: `node-v${NODE_VERSION}-win-x64.zip`,
      // nodejs.org frequently times out from mainland networks; the mirror is the same bytes.
      mirrors: [`https://registry.npmmirror.com/-/binary/node/v${NODE_VERSION}/node-v${NODE_VERSION}-win-x64.zip`],
      sha256: 'e612af99f626ab415ea225af6bce5c971feb448cb5cae250bb1c3fa50c5f7d9f',
    },
    nodeExeSha256: '86fc4785327db5f5c7558dc6156c543b433c313e813a222e088086222ab4afa6',
  },
  arm64: {
    arch: 'arm64',
    platform: 'win32-arm64',
    cargoTarget: 'aarch64-pc-windows-msvc',
    serverFolder: 'vscode-reh-win32-arm64',
    gulpTask: 'vscode-reh-win32-arm64',
    nodeFolder: `node-v${NODE_VERSION}-win-arm64`,
    node: {
      name: 'node',
      url: `https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-win-arm64.zip`,
      file: `node-v${NODE_VERSION}-win-arm64.zip`,
      mirrors: [`https://registry.npmmirror.com/-/binary/node/v${NODE_VERSION}/node-v${NODE_VERSION}-win-arm64.zip`],
      sha256: 'b3cc74a295b39d4f273271e96f58c06dd2b35757ca12abec64c7d0598b434f14',
    },
    nodeExeSha256: '172e320db179ce416fc012b96b9917dacfb442beb081de57c4deaed7b5a24644',
  },
};

function normalizeArch(raw) {
  const value = String(raw || '').trim().toLowerCase();
  if (value === 'x64' || value === 'x86_64' || value === 'amd64' || value === 'win32-x64') return 'x64';
  if (value === 'arm64' || value === 'aarch64' || value === 'win32-arm64') return 'arm64';
  throw new Error(`unsupported Windows architecture: ${raw} (expected x64 or arm64)`);
}

function archConfig(arch = 'x64') {
  return ARCH_CONFIG[normalizeArch(arch)];
}

function cliArch(argv = process.argv.slice(2)) {
  const index = argv.indexOf('--arch');
  if (index === -1) return normalizeArch(process.arch);
  const value = argv[index + 1];
  if (!value || value.startsWith('--')) throw new Error('missing value for --arch');
  return normalizeArch(value);
}

const CARGO_TARGET = ARCH_CONFIG.x64.cargoTarget;
const NODE = ARCH_CONFIG.x64.node;
// win-x64/node.exe, as pinned by upstream build/checksums/nodejs.txt.
const NODE_EXE_SHA256 = ARCH_CONFIG.x64.nodeExeSha256;
const SERVER_FOLDER = ARCH_CONFIG.x64.serverFolder;
// Open VSX Registry implements the VS Code gallery API so self-built OSS
// servers and the Web Workbench can search and install extensions online.
const OPEN_VSX_GALLERY = {
  serviceUrl: 'https://open-vsx.org/vscode/gallery',
  itemUrl: 'https://open-vsx.org/vscode/item',
  resourceUrlTemplate: 'https://open-vsx.org/vscode/unpkg/{publisher}/{name}/{version}/{path}',
  extensionUrlTemplate: 'https://open-vsx.org/vscode/gallery/{publisher}/{name}/latest',
};
const OPEN_VSX_TRUSTED_DOMAIN = 'https://open-vsx.org';
const WEB_FOLDER = 'vscode-web';
// Dependency installs skip lifecycle scripts; compile only the native modules the
// packaged server ships. Upstream's remote dev dependencies are not copied into it.
const NATIVE_MODULES = [
  { name: '@parcel/watcher', binary: 'build/Release/watcher.node' },
  { name: '@vscode/deviceid', binary: 'build/Release/windows.node' },
  { name: '@vscode/native-watchdog', binary: 'build/Release/watchdog.node' },
  { name: '@vscode/spdlog', binary: 'build/Release/spdlog.node' },
  { name: '@vscode/sqlite3', binary: 'build/Release/vscode-sqlite3.node' },
  { name: '@vscode/windows-ca-certs', binary: 'build/Release/crypt32.node' },
  { name: '@vscode/windows-registry', binary: 'build/Release/winregistry.node' },
  { name: 'kerberos', binary: 'build/Release/kerberos.node' }
];

function requiredFilesFor(arch = 'x64') {
  const { platform } = archConfig(arch);
  return [
    'native-vscode.exe',
    'LICENSE',
    'LICENSE.txt',
    'ThirdPartyNotices.txt',
    'runtime-manifest.json',
    'launch.cmd',
    'bin/native-vscode.cmd',
    'scripts/terminal-host.cjs',
    'scripts/vsda-stdio.cjs',
    'scripts/jupyter-zeromq.cjs',
    'scripts/prepare-runtime.ps1',
    'scripts/update.cjs',
    'vendor/vscode-web/package.json',
    'vendor/vscode-web/out/vs/workbench/workbench.web.main.internal.js',
    'vendor/vscode-web/LICENSE.txt',
    'vendor/vscode-web/ThirdPartyNotices.txt',
    'vendor/vscode-server/node.exe',
    'vendor/vscode-server/product.json',
    'vendor/vscode-server/out/server-main.js',
    'vendor/vscode-server/out/bootstrap-fork.js',
    'vendor/vscode-server/out/nls.messages.json',
    'vendor/vscode-server/LICENSE.txt',
    'vendor/vscode-server/ThirdPartyNotices.txt',
    'reference/vscode-test-web/out/browser/esm/main.js',
    'reference/vscode-test-web/views/workbench-esm.html',
    'reference/vscode-test-web/views/callback.html',
    'reference/vscode-test-web/fs-provider/package.json',
    ...NATIVE_MODULES.map(({ name, binary }) => `vendor/vscode-server/node_modules/${name}/${binary}`),
    'vendor/vscode-server/node_modules/@vscode/windows-process-tree/build/Release/windows_process_tree.node',
    // node-pty loads conpty.node on Windows; pty.node is the Unix build.
    `vendor/vscode-server/node_modules/node-pty/prebuilds/${platform}/conpty.node`,
    `vendor/vscode-server/node_modules/node-pty/prebuilds/${platform}/conpty_console_list.node`,
  ];
}

const REQUIRED_FILES = requiredFilesFor('x64');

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

async function assertLayout(root, arch = 'x64') {
  for (const relative of requiredFilesFor(arch)) {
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
  assert.match(
    String((server.extensionsGallery && server.extensionsGallery.serviceUrl) || ''),
    /^https:\/\//,
    'server product.json extensionsGallery.serviceUrl'
  );
  const manifest = JSON.parse(await fs.readFile(path.join(root, 'runtime-manifest.json'), 'utf8'));
  assert.equal(manifest.upstream.version, VERSION, 'runtime manifest upstream version');
  assert.equal(manifest.upstream.commit, COMMIT, 'runtime manifest upstream commit');
  assert.match(manifest.prettier.sha256, /^[0-9a-f]{64}$/, 'runtime manifest prettier SHA-256');
}

// The runtime inside the built server must be the pinned official Node.js build.
async function assertNodeRuntime(root, arch = 'x64') {
  await verifyArchive(path.join(root, 'vendor/vscode-server/node.exe'), archConfig(arch).nodeExeSha256);
}

async function run(command, args, cwd, env) {
  console.log(`+ ${command} ${args.join(' ')} [${cwd}]`);
  const child = spawn(command, args, { cwd, stdio: 'inherit', shell: /\\.(?:cmd|bat)$/i.test(command), env: { ...process.env, ...env } });
  const code = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  if (code !== 0) throw new Error(`${command} exited with code ${code}`);
}

async function capture(command, args, cwd, env) {
  const child = spawn(command, args, { cwd, stdio: ['ignore', 'pipe', 'inherit'], shell: false, env: { ...process.env, ...env } });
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

// The Workbench is patched at the TypeScript source level. Runtime string
// rewrites of the minified bundle would break whenever the minifier reshapes it.
// Every patch in patches/vscode is listed here, in application order.
const PATCHES = [
  '0001-native-large-file-limit.patch',
  '0002-native-file-dialogs.patch',
  '0003-native-profiles.patch',
  '0004-native-sign.patch',
  '0005-copilot-plugin-probe.patch',
  '0006-native-vsda.patch',
  '0007-native-workspace-provider.patch',
];

// Returns false instead of throwing so a failed patch stops the build with a
// message rather than an unhandled rejection.
async function applyPatches(source) {
  for (const patch of PATCHES) {
    const file = path.join(__dirname, '..', 'patches', 'vscode', patch);
    try {
      await run('git', ['apply', '--check', file], source);
      await run('git', ['apply', file], source);
    } catch (error) {
      console.error(`cannot apply ${patch}: ${error.message}`);
      return false;
    }
  }
  return true;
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
  // The mirrors serve the same bytes; the pinned SHA-256 is what actually authenticates the archive.
  for (const url of [...(input.mirrors || []), input.url]) {
    try {
      await run('curl.exe', ['-C', '-', ...args, url], directory);
    } catch {
      await fs.rm(file, { force: true });
      try {
        await run('curl.exe', [...args, url], directory);
      } catch {
        await fs.rm(file, { force: true });
        continue;
      }
    }
    try {
      await verifyArchive(file, input.sha256);
      return file;
    } catch {
      await fs.rm(file, { force: true });
    }
  }
  throw new Error(`Could not download ${input.name} from any pinned source`);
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
// Windows ships bsdtar as System32\\tar.exe; Git for Windows also puts a GNU tar on PATH, so use the absolute path.
const TAR = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe');

async function extractArchive(archive, destination, folder) {
  const staging = destination + '.next';
  await fs.rm(staging, { recursive: true, force: true });
  await fs.mkdir(staging, { recursive: true });
  await run(TAR, ['-xf', archive, '-C', staging], path.dirname(staging));
  const root = path.join(staging, folder);
  await fs.stat(root);
  await replaceDirectory(staging, destination);
  return path.join(destination, folder);
}

async function copy(source, destination) {
  await fs.mkdir(path.dirname(destination), { recursive: true });
  await fs.cp(source, destination, { recursive: true });
}

async function configureOpenVsxGallery(productPath) {
  const product = JSON.parse(await fs.readFile(productPath, 'utf8'));
  const existing = product.extensionsGallery;
  if (!existing || typeof existing !== 'object' || typeof existing.serviceUrl !== 'string' || !existing.serviceUrl.trim()) {
    product.extensionsGallery = { ...OPEN_VSX_GALLERY };
  }
  const serviceUrl = String(product.extensionsGallery.serviceUrl || '');
  const usesOpenVsx = serviceUrl === OPEN_VSX_TRUSTED_DOMAIN || serviceUrl.startsWith(OPEN_VSX_TRUSTED_DOMAIN + '/');
  if (usesOpenVsx) {
    const domains = Array.isArray(product.linkProtectionTrustedDomains)
      ? product.linkProtectionTrustedDomains.filter(item => typeof item === 'string' && item.length > 0)
      : [];
    if (!domains.includes(OPEN_VSX_TRUSTED_DOMAIN)) {
      domains.push(OPEN_VSX_TRUSTED_DOMAIN);
    }
    product.linkProtectionTrustedDomains = domains;
  }
  await fs.writeFile(productPath, JSON.stringify(product, null, '\t') + '\n');
  return product;
}

async function buildNativeModules(buildNode, npxCli, source, work, env, arch = 'x64') {
  const targetArch = normalizeArch(arch);
  const nativeEnv = {
    ...env,
    npm_config_arch: targetArch,
    npm_config_runtime: 'node',
    npm_config_target: NODE_VERSION,
    npm_config_disturl: 'https://nodejs.org/dist',
    npm_config_build_from_source: 'true',
  };
  for (const { name, binary } of NATIVE_MODULES) {
    const original = path.join(source, 'remote', 'node_modules', name);
    // node-addon-api's generated projects exceed MAX_PATH in this deep worktree.
    const staged = name === '@vscode/windows-ca-certs';
    const directory = staged ? path.join(work, 'native-windows-ca-certs') : original;
    if (staged) {
      await fs.rm(directory, { recursive: true, force: true });
      await copy(original, directory);
      await fs.rm(path.join(directory, 'build'), { recursive: true, force: true });
    }
    await run(buildNode, [npxCli, '--yes', 'node-gyp@12.4.0', 'rebuild', '--devdir', path.join(work, 'node-gyp')], directory, nativeEnv);
    const artifact = path.join(directory, binary);
    await fs.access(artifact);
    if (staged) await copy(artifact, path.join(original, binary));
  }
}

async function main(argv = process.argv.slice(2)) {
  const arch = cliArch(argv);
  const cfg = archConfig(arch);
  assert.equal(process.platform, 'win32', 'The portable package target is Windows');
  assert.equal(process.arch, arch, `The portable package target is ${arch} (running on ${process.arch})`);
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
  const [source, reference, nodeArchive] = await Promise.all([
    fetchSource('https://github.com/microsoft/vscode.git', COMMIT, path.join(work, 'src-build')),
    fetchSource('https://github.com/microsoft/vscode-test-web.git', REFERENCE_COMMIT, path.join(work, 'vscode-test-web-26b5cb18')),
    download(cfg.node, downloads),
  ]);
  if (!await applyPatches(source)) {
    process.exitCode = 1;
    return;
  }
  const nodeHome = await extractArchive(nodeArchive, path.join(work, 'node'), cfg.nodeFolder);
  const buildNode = path.join(nodeHome, 'node.exe');
  const npxCli = path.join(nodeHome, 'node_modules', 'npm', 'bin', 'npx-cli.js');
  // Running npm.cmd through a shell mangles the arguments; drive npm's CLI with the pinned node instead.
  const npmCli = path.join(nodeHome, 'node_modules', 'npm', 'bin', 'npm-cli.js');
  await fs.access(npxCli);
  await fs.access(npmCli);
  await verifyArchive(buildNode, cfg.nodeExeSha256);
  process.env.PATH = `${nodeHome}${path.delimiter}${process.env.PATH || ''}`;
  // pnpm 12 places store-operation-locks below os.homedir() on Windows.
  const temp = path.join(work, 'temp');
  const pnpmEnv = { USERPROFILE: path.join(work, 'user-profile'), LOCALAPPDATA: path.join(work, 'local-appdata'), TEMP: temp, TMP: temp };
  // The built-in extensions get their own install roots, so that the hoisted layout is the one upstream's build expects.
  await run(buildNode, [path.join(__dirname, 'derive-pnpm-install-roots.cjs'), '--source', source, '--node-linker', 'hoisted'], native);
  const pnpmArgs = [npxCli, '--yes', `pnpm@${PNPM}`, 'install', '--frozen-lockfile', '--ignore-scripts', '--node-linker=hoisted', '--package-import-method=copy'];
  for (const directory of [path.join(source, 'extensions'), path.join(source, 'extensions/copilot'), source, path.join(source, 'build'), path.join(source, 'remote')]) {
    await run(buildNode, pnpmArgs, directory, pnpmEnv);
  }
  await buildNativeModules(buildNode, npxCli, source, work, pnpmEnv, arch);
  await run(buildNode, [npxCli, '--yes', `pnpm@${PNPM}`, 'run', 'gulp', 'vscode-web-min'], source, pnpmEnv);
  // The OSS build skips the metadata-only Windows signing and resource patching of the official package.
  await run(buildNode, [npxCli, '--yes', `pnpm@${PNPM}`, 'run', 'gulp', cfg.gulpTask], source, { ...pnpmEnv, VSCODE_OSS_BUILD: '1' });
  const server = path.join(work, cfg.serverFolder);
  const web = path.join(work, WEB_FOLDER);
  await fs.access(path.join(server, 'product.json'));
  await fs.access(path.join(web, 'package.json'));
  await run(buildNode, [npmCli, 'ci'], reference, { PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD: '1' });
  await run(buildNode, [npmCli, 'ci', '--prefix', 'fs-provider'], reference);
  await run(buildNode, [npmCli, 'run', 'compile'], reference);
  await run(buildNode, [npmCli, 'prune', '--omit=dev'], reference);
  const cargoTargetDir = path.join(native, 'src-host/target');
  const cargoArgs = ['--target', cfg.cargoTarget, '--target-dir', cargoTargetDir, '--manifest-path', path.join(native, 'src-host/Cargo.toml')];
  await run('cargo', ['clean', '--package', 'native-vscode-host', ...cargoArgs], native);
  await run('cargo', ['build', '--locked', '--release', ...cargoArgs], native);

  const next = path.join(native, 'dist.next');
  const dist = path.join(native, 'dist');
  await fs.rm(next, { recursive: true, force: true });
  await fs.mkdir(next, { recursive: true });
  await copy(web, path.join(next, 'vendor/vscode-web'));
  await copy(server, path.join(next, 'vendor/vscode-server'));
  await configureOpenVsxGallery(path.join(next, 'vendor/vscode-server/product.json'));
  // Upstream's server packaging carries no license file, so we add ours to every payload root.
  for (const folder of ['', 'vendor/vscode-web', 'vendor/vscode-server']) {
    await copy(path.join(source, 'LICENSE.txt'), path.join(next, folder, 'LICENSE.txt'));
    await copy(path.join(source, 'ThirdPartyNotices.txt'), path.join(next, folder, 'ThirdPartyNotices.txt'));
  }
  await copy(path.join(repo, 'LICENSE'), path.join(next, 'LICENSE'));
  for (const item of ['out', 'node_modules', 'resources', 'views', 'package.json', 'package-lock.json', 'fs-provider/package.json']) {
    const from = path.join(reference, item);
    if (await fs.stat(from).catch(() => false)) await copy(from, path.join(next, 'reference/vscode-test-web', item));
  }
  for (const item of requiredFilesFor(arch).filter(file => file.startsWith('scripts/'))) {
    await copy(path.join(native, item), path.join(next, item));
  }
  for (const item of ['runtime-manifest.json', 'launch.cmd']) {
    await copy(path.join(native, item), path.join(next, item));
  }
  // The CLI shim `--register-path` puts on PATH: a thin launcher next to the
  // host instead of the install root itself (which would also expose
  // launch.cmd, the uninstaller and the payload directories).
  await fs.mkdir(path.join(next, 'bin'), { recursive: true });
  await copy(path.join(native, 'bin/native-vscode.cmd'), path.join(next, 'bin/native-vscode.cmd'));
  await copy(path.join(native, 'demo-workspace'), path.join(next, 'demo-workspace'));
  await copy(path.join(cargoTargetDir, cfg.cargoTarget, 'release/native-vscode-host.exe'), path.join(next, 'native-vscode.exe'));
  await assertLayout(next, arch);
  await assertNodeRuntime(next, arch);
  await replaceDirectory(next, dist);
  console.log(JSON.stringify({ dist, arch, platform: cfg.platform, version: VERSION, commit: COMMIT, referenceCommit: REFERENCE_COMMIT }));
}

module.exports = { VERSION, COMMIT, REFERENCE_COMMIT, ARCH_CONFIG, NODE_EXE_SHA256, NATIVE_MODULES, REQUIRED_FILES, OPEN_VSX_GALLERY, OPEN_VSX_TRUSTED_DOMAIN, normalizeArch, archConfig, cliArch, requiredFilesFor, configureOpenVsxGallery, sha256File, verifyArchive, assertLayout, assertNodeRuntime, replaceDirectory, extractArchive, fetchSource, buildNativeModules, TAR, main };
if (require.main === module) main().catch(error => { console.error(error); process.exitCode = 1; });
