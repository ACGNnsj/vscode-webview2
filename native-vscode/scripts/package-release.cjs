// package-release.cjs
// Packs native-vscode/dist into the Windows x64 release artifact: a zip, its
// SHA-256, and a manifest that records the pinned upstream commits.
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs/promises');
const path = require('node:path');
const build = require('./build-native.cjs');

const NATIVE = path.resolve(__dirname, '..');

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

function run(command, args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, stdio: 'inherit' });
    child.on('error', reject);
    child.on('exit', (code) => (code === 0 ? resolve() : reject(new Error(command + ' exited with ' + code))));
  });
}

async function packageRelease(options = {}) {
  const dist = options.dist || path.join(NATIVE, 'dist');
  const out = options.out || path.join(NATIVE, 'release');
  const repo = options.repo || path.resolve(NATIVE, '..');
  await build.assertLayout(dist);
  const version = await hostVersion();
  await fs.mkdir(out, { recursive: true });
  const name = 'native-vscode-' + version + '-win32-x64';
  const zip = path.join(out, name + '.zip');
  await fs.rm(zip, { force: true });
  // bsdtar writes the zip from the portable tree itself, so unzipping into an
  // empty directory yields the runnable host next to its vendor and scripts.
  // The two excluded names are state a test run leaves behind: the WebView2 user
  // profile and the extension host's .srv-data. Both are recreated on first launch.
  // Performance (#141): this artifact targets win32-x64 only. Debug
  // symbols (*.pdb), source maps (*.map) and prebuilds for other
  // platforms are never loaded here, so they stay out of the zip
  // (~30 MB uncompressed on the 0.3.23 tree); the packed dist is
  // untouched. bsdtar matches '*' across '/', so the patterns below
  // hit at any depth, while a bare name like 'win32-x64' is kept.
  await run(build.TAR, ['-a', '-c', '-f', zip, '-C', dist, '--exclude', '.srv-data', '--exclude', 'native-vscode.exe.WebView2', '--exclude', '*.pdb', '--exclude', '*.map', '--exclude', '*win32-arm64*', '--exclude', '*darwin-*', '--exclude', '*linux-x64*', '--exclude', '*linux-arm64*', '--exclude', '*android-*', '--exclude', '*ios-*', '.'], out);
  const sha256 = await build.sha256File(zip);
  const { size } = await fs.stat(zip);
  const manifest = {
    name: 'native-vscode',
    version,
    platform: 'win32-x64',
    gitCommit: gitCommit(repo),
    upstream: { version: build.VERSION, commit: build.COMMIT, referenceCommit: build.REFERENCE_COMMIT },
    artifact: { file: path.basename(zip), bytes: size, sha256 },
  };
  const manifestPath = path.join(out, 'release-manifest.json');
  await fs.writeFile(manifestPath, JSON.stringify(manifest, null, 2) + '\n');
  return { zip, sha256, manifestPath, manifest };
}

async function main() {
  const result = await packageRelease();
  console.log(JSON.stringify({ zip: result.zip, sha256: result.sha256, manifest: result.manifestPath }));
}

if (require.main === module) {
  main().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { packageRelease, hostVersion, gitCommit, main };