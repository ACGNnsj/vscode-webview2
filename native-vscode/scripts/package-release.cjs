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

async function packageRelease(options = {}) {
  const dist = options.dist || path.join(NATIVE, 'dist');
  const out = options.out || path.join(NATIVE, 'release');
  const repo = options.repo || path.resolve(NATIVE, '..');
  await build.assertLayout(dist);
  const version = await hostVersion();
  // A release names exactly one revision: an unknown HEAD or a dirty tracked
  // tree would ship bytes the manifest cannot identify.
  const commit = gitCommit(repo);
  assert.ok(commit, 'the repository has no readable HEAD commit');
  assert.equal(gitStatus(repo), '', 'the working tree has tracked changes; commit or stash them before packaging');
  await fs.mkdir(out, { recursive: true });
  const name = 'native-vscode-' + version + '-win32-x64';
  const zip = path.join(out, name + '.zip');
  const stage = path.join(out, '.' + name + '.zip.tmp');
  const manifestPath = path.join(out, 'release-manifest.json');
  const manifestStage = path.join(out, '.release-manifest.json.tmp');
  await fs.rm(stage, { force: true });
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
  await run(build.TAR, ['-a', '-c', '-f', stage, '-C', dist, '--exclude', '.srv-data', '--exclude', 'native-vscode.exe.WebView2', '--exclude', '*.pdb', '--exclude', '*.map', '--exclude', '*win32-arm64*', '--exclude', '*darwin-*', '--exclude', '*linux-x64*', '--exclude', '*linux-arm64*', '--exclude', '*android-*', '--exclude', '*ios-*', '.'], out);
  // Verify the staged archive before it replaces the previous release.
  const listed = spawnSync(build.TAR, ['-tf', stage], { encoding: 'utf8' });
  assert.equal(listed.status, 0, 'the staged archive is not readable: ' + listed.stderr);
  const sha256 = await build.sha256File(stage);
  const { size } = await fs.stat(stage);
  // The release workflow exports the ubuntu job's WSL server descriptor
  // (wsl-server.json) through the environment; without it (a local package)
  // the manifest just has no WSL payload.
  let wslServer = null;
  if (process.env.WSL_SERVER_MANIFEST) {
    try {
      const entry = JSON.parse(process.env.WSL_SERVER_MANIFEST);
      if (typeof entry.file === 'string' && Number.isSafeInteger(entry.bytes) &&
          entry.bytes > 0 && typeof entry.sha256 === 'string' &&
          /^[0-9a-f]{64}$/.test(entry.sha256)) {
        wslServer = { file: entry.file, bytes: entry.bytes, sha256: entry.sha256 };
      }
    } catch (error) {
      // In CI a malformed descriptor would silently drop the WSL payload
      // from the release; locally it only means "no payload".
      if (process.env.CI) throw new Error('invalid WSL_SERVER_MANIFEST: ' + error.message);
    }
    // A parsed but incomplete descriptor is the same silent loss.
    if (!wslServer && process.env.CI) {
      throw new Error('invalid WSL_SERVER_MANIFEST: the descriptor is incomplete');
    }
  }
  const manifest = {
    name: 'native-vscode',
    version,
    platform: 'win32-x64',
    gitCommit: commit,
    upstream: { version: build.VERSION, commit: build.COMMIT, referenceCommit: build.REFERENCE_COMMIT },
    artifact: { file: path.basename(zip), bytes: size, sha256 },
    ...(wslServer ? { wslServer } : {}),
  };
  await fs.writeFile(manifestStage, JSON.stringify(manifest, null, 2) + '\n');
  await fs.rename(stage, zip);
  await fs.rename(manifestStage, manifestPath);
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