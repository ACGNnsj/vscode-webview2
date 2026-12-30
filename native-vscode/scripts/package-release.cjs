// package-release.cjs
// Packs native-vscode/dist into a Windows release artifact (win32-x64 or
// win32-arm64): a zip, its SHA-256, and a manifest that records the pinned
// upstream commits. Also merges per-architecture manifests into the unified
// release-manifest.json published on GitHub Releases.
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs/promises');
const path = require('node:path');
const build = require('./build-native.cjs');

const NATIVE = path.resolve(__dirname, '..');

// Non-runtime artifacts and foreign-platform prebuilds excluded from both the
// portable zip and native-vscode.iss. TypeScript .d.ts files are intentionally
// kept because VS Code's built-in TS language server requires lib.*.d.ts.
const COMMON_EXCLUDES = [
  '.srv-data',
  'native-vscode.exe.WebView2',
  '*.pdb',
  '*.map',
  '*.tsbuildinfo',
  '*.lib',
  '*.exp',
  '*.obj',
  '*.ilk',
  '*win32-ia32*',
  '*darwin-*',
  '*linux-x64*',
  '*linux-arm*',
  '*android-*',
  '*ios-*',
  '*alpine*',
  '*musl*',
  '*freebsd*',
  '*sunos*',
  '*openbsd*',
];

async function hostVersion() {
  const cargo = await fs.readFile(path.join(NATIVE, 'src-host/Cargo.toml'), 'utf8');
  const match = /^\s*version\s*=\s*"([^"]+)"/m.exec(cargo);
  assert.ok(match, 'Cargo.toml has no package version');
  return match[1];
}

function gitCommit(repo) {
  const result = spawnSync('git', ['rev-parse', 'HEAD'], { cwd: repo, encoding: 'utf8' });
  return result.status === 0 ? result.stdout.trim() : null;
}

// Tracked changes only: build output and local scratch are untracked, so they
// must not block a release, but uncommitted source would make the recorded
// commit a lie.
function gitStatus(repo) {
  const result = spawnSync('git', ['status', '--porcelain', '--untracked-files=no'], { cwd: repo, encoding: 'utf8' }); // NOSONAR: a developer runs the packager from a shell, so git comes from its PATH by design.
  assert.equal(result.status, 0, 'git status failed: ' + result.stderr);
  return result.stdout.trim();
}

function run(command, args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, stdio: 'inherit' });
    child.on('error', reject);
    child.on('exit', (code) => (code === 0 ? resolve() : reject(new Error(command + ' exited with ' + code))));
  });
}

async function assertZipMagic(filePath) {
  // eslint-disable-next-line security/detect-non-literal-fs-filename
  const handle = await fs.open(filePath, 'r'); // nosemgrep
  // eslint-disable-next-line security-node/detect-unhandled-async-errors
  try {
    const header = Buffer.alloc(4);
    const { bytesRead } = await handle.read(header, 0, 4, 0);
    assert.equal(bytesRead, 4, 'the staged archive is shorter than a ZIP header');
    assert.ok(
      header[0] === 0x50 && header[1] === 0x4b && header[2] === 0x03 && header[3] === 0x04,
      'the staged archive does not start with a PK\\x03\\x04 ZIP header'
    );
  } finally {
    await handle.close();
  }
}

function isValidArtifact(entry) {
  return Boolean(
    entry && typeof entry === 'object' && !Array.isArray(entry) &&
    typeof entry.file === 'string' && entry.file.length > 0 &&
    Number.isSafeInteger(entry.bytes) && entry.bytes > 0 &&
    typeof entry.sha256 === 'string' && /^[0-9a-f]{64}$/.test(entry.sha256)
  );
}

// The release workflow exports the ubuntu matrix descriptors through the
// environment; without them (a local package) the manifest has no Linux
// payload. CI requires both architectures to be present and valid so a
// missing arm64 or x64 payload can never ship silently.
function parseLinuxDescriptor(raw, expectedArch, envName) {
  let entry;
  try {
    entry = JSON.parse(raw);
  } catch (error) {
    if (process.env.CI) throw new Error('invalid ' + envName + ': ' + error.message);
    return null;
  }
  const valid =
    isValidArtifact(entry) &&
    (entry.arch === undefined || entry.arch === expectedArch);
  if (!valid) {
    if (process.env.CI) throw new Error('invalid ' + envName + ': the descriptor is incomplete');
    return null;
  }
  return { file: entry.file, bytes: entry.bytes, sha256: entry.sha256 };
}

function collectLinuxServers({ skip = false } = {}) {
  if (skip) return {};
  const x64Raw = process.env.LINUX_SERVER_MANIFEST_X64 || process.env.WSL_SERVER_MANIFEST;
  const arm64Raw = process.env.LINUX_SERVER_MANIFEST_ARM64;
  if (process.env.CI && (!x64Raw || !arm64Raw)) {
    throw new Error('CI requires both LINUX_SERVER_MANIFEST_X64 and LINUX_SERVER_MANIFEST_ARM64');
  }
  const linuxServers = {};
  if (x64Raw) {
    const entry = parseLinuxDescriptor(x64Raw, 'linux-x64', 'LINUX_SERVER_MANIFEST_X64');
    if (entry) linuxServers['linux-x64'] = entry;
  }
  if (arm64Raw) {
    const entry = parseLinuxDescriptor(arm64Raw, 'linux-arm64', 'LINUX_SERVER_MANIFEST_ARM64');
    if (entry) linuxServers['linux-arm64'] = entry;
  }
  return linuxServers;
}

async function writeJsonAtomically(targetPath, data) {
  const stagePath = path.join(path.dirname(targetPath), '.' + path.basename(targetPath) + '.tmp');
  // eslint-disable-next-line security/detect-non-literal-fs-filename
  await fs.writeFile(stagePath, JSON.stringify(data, null, 2) + '\n'); // nosemgrep
  // eslint-disable-next-line security/detect-non-literal-fs-filename
  await fs.rename(stagePath, targetPath); // nosemgrep
}

async function packageRelease(options = {}) {
  const arch = build.normalizeArch(options.arch || 'x64');
  const platform = 'win32-' + arch;
  const dist = options.dist || path.join(NATIVE, 'dist');
  const out = options.out || path.join(NATIVE, 'release');
  const repo = options.repo || path.resolve(NATIVE, '..');
  await build.assertLayout(dist, arch);
  const version = await hostVersion();
  // A release names exactly one revision: an unknown HEAD or a dirty tracked
  // tree would ship bytes the manifest cannot identify.
  const commit = gitCommit(repo);
  assert.ok(commit, 'the repository has no readable HEAD commit');
  assert.equal(gitStatus(repo), '', 'the working tree has tracked changes; commit or stash them before packaging');
  await fs.mkdir(out, { recursive: true });
  const name = 'native-vscode-' + version + '-' + platform;
  const zip = path.join(out, name + '.zip');
  // Keep a .zip suffix on the staging file AND pass --format zip explicitly:
  // bsdtar -a infers the format from the filename extension, so a .zip.tmp
  // suffix silently falls back to an uncompressed POSIX ustar tar archive.
  const stage = path.join(out, '.staging-' + name + '.zip');
  const archManifestPath = path.join(out, 'release-manifest-' + platform + '.json');
  const manifestPath = arch === 'x64' ? path.join(out, 'release-manifest.json') : archManifestPath;
  await fs.rm(stage, { force: true });
  // bsdtar writes the zip from the portable tree itself, so unzipping into an
  // empty directory yields the runnable host next to its vendor and scripts.
  // The two runtime-state exclusions are recreated on first launch, and each
  // artifact targets one Windows architecture only. bsdtar matches '*' across
  // '/', so the patterns below hit at any depth, while the target
  // architecture's own prebuilds are kept.
  const excludedWinArch = arch === 'arm64' ? '*win32-x64*' : '*win32-arm64*';
  const excludeArgs = [...COMMON_EXCLUDES, excludedWinArch].flatMap((pattern) => ['--exclude', pattern]);
  await run(build.TAR, ['-a', '-c', '--format', 'zip', '-f', stage, '-C', dist, ...excludeArgs, '.'], out);
  // Verify the staged archive is a real ZIP and readable before replacing the
  // previous release.
  await assertZipMagic(stage);
  const listed = spawnSync(build.TAR, ['-tf', stage], { encoding: 'utf8' });
  assert.equal(listed.status, 0, 'the staged archive is not readable: ' + listed.stderr);
  const sha256 = await build.sha256File(stage);
  const { size } = await fs.stat(stage);
  const linuxServers = collectLinuxServers({ skip: Boolean(options.skipLinuxServers) });
  const artifact = { file: path.basename(zip), bytes: size, sha256 };
  const manifest = {
    name: 'native-vscode',
    version,
    platform,
    gitCommit: commit,
    upstream: { version: build.VERSION, commit: build.COMMIT, referenceCommit: build.REFERENCE_COMMIT },
    artifact,
    artifacts: { [platform]: artifact },
    ...(Object.keys(linuxServers).length ? { linuxServers } : {}),
    // v0.4.0 / v0.4.1 clients still call `update.cjs wsl-server` and read
    // this top-level field; keep it pointing at the x64 payload forever.
    ...(linuxServers['linux-x64'] ? { wslServer: linuxServers['linux-x64'] } : {}),
  };
  await fs.rename(stage, zip);
  await writeJsonAtomically(archManifestPath, manifest);
  if (arch === 'x64') {
    await writeJsonAtomically(manifestPath, manifest);
  }
  return { zip, sha256, manifestPath, archManifestPath, manifest };
}

async function readArchManifest(filePath, expectedPlatform) {
  // eslint-disable-next-line security/detect-non-literal-fs-filename
  const data = JSON.parse(await fs.readFile(filePath, 'utf8')); // nosemgrep
  assert.equal(data.platform, expectedPlatform, `expected ${expectedPlatform} manifest at ${filePath}`);
  assert.ok(isValidArtifact(data.artifact), `invalid artifact in ${filePath}`);
  return data;
}

async function mergeReleaseManifests(options = {}) {
  const out = options.out || path.join(NATIVE, 'release');
  const x64Path = options.x64ManifestPath || path.join(out, 'release-manifest-win32-x64.json');
  const arm64Path = options.arm64ManifestPath || path.join(out, 'release-manifest-win32-arm64.json');
  const x64 = await readArchManifest(x64Path, 'win32-x64');
  let arm64 = null;
  try {
    arm64 = await readArchManifest(arm64Path, 'win32-arm64');
  } catch (error) {
    if (process.env.CI || error.code !== 'ENOENT') throw error;
  }
  const artifacts = {
    'win32-x64': { file: x64.artifact.file, bytes: x64.artifact.bytes, sha256: x64.artifact.sha256 },
  };
  if (arm64) {
    assert.equal(arm64.version, x64.version, 'win32-arm64 manifest version differs from win32-x64');
    assert.equal(arm64.gitCommit, x64.gitCommit, 'win32-arm64 manifest gitCommit differs from win32-x64');
    assert.deepEqual(arm64.upstream, x64.upstream, 'win32-arm64 manifest upstream differs from win32-x64');
    artifacts['win32-arm64'] = { file: arm64.artifact.file, bytes: arm64.artifact.bytes, sha256: arm64.artifact.sha256 };
  }
  const linuxServers = collectLinuxServers();
  const manifest = {
    name: 'native-vscode',
    version: x64.version,
    platform: 'win32-x64',
    gitCommit: x64.gitCommit,
    upstream: x64.upstream,
    artifact: artifacts['win32-x64'],
    artifacts,
    ...(Object.keys(linuxServers).length ? { linuxServers } : {}),
    ...(linuxServers['linux-x64'] ? { wslServer: linuxServers['linux-x64'] } : {}),
  };
  const manifestPath = path.join(out, 'release-manifest.json');
  await writeJsonAtomically(manifestPath, manifest);
  return { manifestPath, manifest };
}

function parseCliArgs(argv) {
  const options = { merge: false, skipLinuxServers: false, arch: '', out: '' };
  const args = [...argv];
  while (args.length > 0) {
    const arg = args.shift();
    if (arg === '--merge') { options.merge = true; continue; }
    if (arg === '--skip-linux-servers') { options.skipLinuxServers = true; continue; }
    if (arg === '--arch' || arg === '--out') {
      const value = args.shift();
      if (!value || value.startsWith('--')) throw new Error('missing value for ' + arg);
      if (arg === '--arch') options.arch = build.normalizeArch(value);
      else options.out = value;
      continue;
    }
    throw new Error('unknown option: ' + arg);
  }
  return options;
}

async function main(argv = process.argv.slice(2)) {
  const cli = parseCliArgs(argv);
  if (cli.merge) {
    const result = await mergeReleaseManifests({ out: cli.out || undefined });
    console.log(JSON.stringify({ manifest: result.manifestPath, platforms: Object.keys(result.manifest.artifacts) }));
    return;
  }
  const arch = cli.arch || (process.arch === 'arm64' ? 'arm64' : 'x64');
  const result = await packageRelease({
    arch,
    out: cli.out || undefined,
    skipLinuxServers: cli.skipLinuxServers,
  });
  console.log(JSON.stringify({ zip: result.zip, sha256: result.sha256, manifest: result.manifestPath }));
}

if (require.main === module) {
  main().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { COMMON_EXCLUDES, assertZipMagic, packageRelease, mergeReleaseManifests, hostVersion, gitCommit, parseCliArgs, main };