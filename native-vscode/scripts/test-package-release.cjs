// test-package-release.cjs
// Checks the release packager on a fake portable tree: zip, hash and manifest.
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const build = require('./build-native.cjs');
const { assertZipMagic, packageRelease, mergeReleaseManifests, hostVersion } = require('./package-release.cjs');

async function fakeDist(root, arch = 'x64') {
  for (const relative of build.requiredFilesFor(arch)) {
    const file = path.join(root, relative);
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(file, '');
  }
  await fs.writeFile(path.join(root, 'vendor/vscode-web/package.json'), JSON.stringify({ version: build.VERSION }));
  await fs.writeFile(path.join(root, 'vendor/vscode-server/product.json'), JSON.stringify({ version: build.VERSION, commit: build.COMMIT, extensionsGallery: build.OPEN_VSX_GALLERY }));
  await fs.writeFile(path.join(root, 'runtime-manifest.json'), JSON.stringify({
    upstream: { version: build.VERSION, commit: build.COMMIT },
    prettier: { sha256: 'a'.repeat(64) }
  }));
  // Runtime state a launch leaves behind; the packager must not ship it.
  for (const state of ['.srv-data/eh-logs/log.txt', 'native-vscode.exe.WebView2/EBWebView/profile.txt']) {
    const file = path.join(root, state);
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(file, '');
  }
  // Perf S1 (#141): debug symbols, source maps, build artifacts and non-target
  // prebuilds must not ship; target prebuilds and TypeScript lib.*.d.ts stay.
  for (const sample of [
    'vendor/node_modules/node-pty/prebuilds/win32-x64/conpty/conpty.pdb',
    'vendor/node_modules/node-pty/prebuilds/win32-x64/conpty/conpty.lib',
    'vendor/node_modules/node-pty/prebuilds/win32-x64/conpty/conpty.exp',
    'vendor/node_modules/node-pty/prebuilds/win32-ia32/conpty/conpty.node',
    'vendor/node_modules/node-pty/prebuilds/win32-arm64/conpty/conpty.pdb',
    'vendor/node_modules/node-pty/prebuilds/win32-arm64/conpty/conpty.node',
    'vendor/node_modules/node-pty/prebuilds/win32-x64/conpty/conpty.node',
    'vendor/node_modules/node-pty/prebuilds/darwin-x64/pty.node',
    'vendor/node_modules/node-pty/prebuilds/linux-x64/pty.node',
    'vendor/node_modules/node-pty/prebuilds/linux-armhf/pty.node',
    'vendor/node_modules/node-pty/prebuilds/alpine-x64/pty.node',
    'vendor/node_modules/xterm/dist/a.js.map',
    'vendor/node_modules/xterm/dist/tsconfig.tsbuildinfo',
    'vendor/node_modules/xterm/dist/a.js',
    'vendor/vscode-server/extensions/node_modules/typescript/lib/lib.es2022.d.ts',
  ]) {
    const file = path.join(root, sample);
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(file, 'x');
  }
}

function normalizeEntries(stdout) {
  return stdout
    .split(/\r?\n/)
    .filter(Boolean)
    .map((entry) => entry.replace(/^\.\//, ''));
}

async function main() {
  const scratch = await fs.mkdtemp(path.join(os.tmpdir(), 'native-release-'));
  try {
    const dist = path.join(scratch, 'dist');
    const armDist = path.join(scratch, 'dist-arm64');
    const out = path.join(scratch, 'release');
    await fakeDist(dist, 'x64');
    await fakeDist(armDist, 'arm64');
    const git = (...args) => {
      const result = spawnSync('git', args, { cwd: scratch, encoding: 'utf8' }); // NOSONAR: the test fixture shells out to the developer's git, as the packager does.
      assert.equal(result.status, 0, result.stderr);
      return result.stdout.trim();
    };
    git('init', '-q');
    git('add', '-A');
    git('-c', 'user.email=test@example.com', '-c', 'user.name=test', 'commit', '-qm', 'fixture');
    // The release workflow exports both ubuntu matrix descriptors; they land
    // in linuxServers, while wslServer stays for v0.4.0 / v0.4.1 clients.
    const x64Descriptor = {
      file: 'vscode-reh-linux-x64-abc.tar.gz', bytes: 7, sha256: 'd'.repeat(64), arch: 'linux-x64', extra: 'dropped'
    };
    const arm64Descriptor = {
      file: 'vscode-reh-linux-arm64-abc.tar.gz', bytes: 8, sha256: 'e'.repeat(64), arch: 'linux-arm64', extra: 'dropped'
    };
    process.env.LINUX_SERVER_MANIFEST_X64 = JSON.stringify(x64Descriptor);
    process.env.LINUX_SERVER_MANIFEST_ARM64 = JSON.stringify(arm64Descriptor);
    const result = await packageRelease({ dist, out, repo: scratch });
    delete process.env.LINUX_SERVER_MANIFEST_X64;
    delete process.env.LINUX_SERVER_MANIFEST_ARM64;
    assert.ok(result.zip.endsWith('.zip'));
    await assertZipMagic(result.zip);
    assert.equal(result.sha256, await build.sha256File(result.zip));
    assert.equal(result.manifest.artifact.sha256, result.sha256);
    assert.equal(result.manifest.upstream.commit, build.COMMIT);
    assert.equal(result.manifest.version, await hostVersion());
    assert.equal(result.manifest.gitCommit, git('rev-parse', 'HEAD'));
    assert.deepEqual(result.manifest.linuxServers, {
      'linux-x64': { file: x64Descriptor.file, bytes: x64Descriptor.bytes, sha256: x64Descriptor.sha256 },
      'linux-arm64': { file: arm64Descriptor.file, bytes: arm64Descriptor.bytes, sha256: arm64Descriptor.sha256 },
    });
    assert.deepEqual(result.manifest.wslServer, result.manifest.linuxServers['linux-x64']);
    assert.deepEqual(
      // eslint-disable-next-line security/detect-non-literal-fs-filename
      (await fs.readdir(out)).filter((name) => name.endsWith('.tmp') || name.startsWith('.staging-')), // nosemgrep
      [],
      'the packager left a staging file'
    );
    // In CI a malformed or missing descriptor must fail instead of dropping
    // one of the architectures silently.
    const previousCi = process.env.CI;
    process.env.CI = '1';
    try {
      const validX64 = JSON.stringify(x64Descriptor);
      const validArm64 = JSON.stringify(arm64Descriptor);
      for (const [x64, arm64] of [
        ['not json', validArm64],
        [validX64, 'not json'],
        // Parses, but sha256 is an array: coercing it would accept the field
        // and preserve the wrong type.
        [JSON.stringify({ file: 'x.tar.gz', bytes: 1, sha256: ['d'.repeat(64)] }), validArm64],
        [validX64, JSON.stringify({ file: 'x.tar.gz', bytes: 1, sha256: ['e'.repeat(64)] })],
        [validX64, undefined],
        [undefined, undefined],
      ]) {
        if (x64 === undefined) delete process.env.LINUX_SERVER_MANIFEST_X64;
        else process.env.LINUX_SERVER_MANIFEST_X64 = x64;
        if (arm64 === undefined) delete process.env.LINUX_SERVER_MANIFEST_ARM64;
        else process.env.LINUX_SERVER_MANIFEST_ARM64 = arm64;
        await assert.rejects(
          packageRelease({ dist, out, repo: scratch }),
          /invalid LINUX_SERVER_MANIFEST_|CI requires both/
        );
      }
    } finally {
      if (previousCi === undefined) delete process.env.CI;
      else process.env.CI = previousCi;
      delete process.env.LINUX_SERVER_MANIFEST_X64;
      delete process.env.LINUX_SERVER_MANIFEST_ARM64;
    }
    // Locally (CI unset) a null or malformed descriptor is ignored rather
    // than crashing the packager.
    const ciForNull = process.env.CI;
    delete process.env.CI;
    try {
      process.env.LINUX_SERVER_MANIFEST_X64 = 'null';
      delete process.env.LINUX_SERVER_MANIFEST_ARM64;
      const noPayload = await packageRelease({ dist, out, repo: scratch });
      assert.equal(noPayload.manifest.linuxServers, undefined);
      assert.equal(noPayload.manifest.wslServer, undefined);
    } finally {
      if (ciForNull !== undefined) process.env.CI = ciForNull;
      delete process.env.LINUX_SERVER_MANIFEST_X64;
    }
    // ARM64 packaging keeps win32-arm64 prebuilds, drops win32-x64 prebuilds,
    // and merges cleanly with the x64 manifest into release-manifest.json.
    const armResult = await packageRelease({ dist: armDist, out, repo: scratch, arch: 'arm64', skipLinuxServers: true });
    assert.ok(armResult.zip.endsWith('-win32-arm64.zip'));
    await assertZipMagic(armResult.zip);
    assert.equal(armResult.manifest.platform, 'win32-arm64');
    assert.deepEqual(armResult.manifest.artifacts['win32-arm64'], armResult.manifest.artifact);
    const armListed = spawnSync(build.TAR, ['-tf', armResult.zip], { encoding: 'utf8' });
    assert.equal(armListed.status, 0, armListed.stderr);
    const armEntries = normalizeEntries(armListed.stdout);
    assert.ok(armEntries.every((entry) => !entry.includes('/prebuilds/win32-x64/')), 'arm64 zip carries win32-x64 prebuilds');
    assert.ok(armEntries.some((entry) => entry.endsWith('/prebuilds/win32-arm64/conpty/conpty.node')), 'arm64 zip lost win32-arm64 prebuild');
    process.env.LINUX_SERVER_MANIFEST_X64 = JSON.stringify(x64Descriptor);
    process.env.LINUX_SERVER_MANIFEST_ARM64 = JSON.stringify(arm64Descriptor);
    try {
      const merged = await mergeReleaseManifests({ out });
      assert.equal(merged.manifest.platform, 'win32-x64');
      assert.deepEqual(merged.manifest.artifact, merged.manifest.artifacts['win32-x64']);
      assert.equal(merged.manifest.artifacts['win32-arm64'].file, path.basename(armResult.zip));
      assert.equal(merged.manifest.artifacts['win32-arm64'].sha256, armResult.sha256);
      assert.deepEqual(merged.manifest.linuxServers['linux-arm64'], {
        file: arm64Descriptor.file, bytes: arm64Descriptor.bytes, sha256: arm64Descriptor.sha256,
      });
    } finally {
      delete process.env.LINUX_SERVER_MANIFEST_X64;
      delete process.env.LINUX_SERVER_MANIFEST_ARM64;
    }
    // A dirty tracked tree makes the recorded commit a lie (checked with CI
    // cleared so the descriptor guard does not run first).
    const ciDuringDirty = process.env.CI;
    delete process.env.CI;
    try {
      await fs.appendFile(path.join(dist, 'native-vscode.exe'), 'dirty');
      await assert.rejects(packageRelease({ dist, out, repo: scratch }), /tracked changes/);
    } finally {
      if (ciDuringDirty !== undefined) process.env.CI = ciDuringDirty;
    }
    const listed = spawnSync(build.TAR, ['-tf', result.zip], { encoding: 'utf8' });
    assert.equal(listed.status, 0, listed.stderr);
    const entries = normalizeEntries(listed.stdout);
    assert.ok(entries.length > 0, 'the zip has no entries');
    assert.ok(entries.includes('native-vscode.exe'), entries.slice(0, 3).join(' '));
    assert.ok(entries.every((entry) => !entry.startsWith('/')), entries.slice(0, 3).join(' '));
    assert.ok(entries.every((entry) => !/\.srv-data|WebView2/.test(entry)), 'the zip carries launch state');
    assert.ok(entries.every((entry) => !entry.endsWith('.pdb')), 'the zip carries debug symbols');
    assert.ok(entries.every((entry) => !entry.endsWith('.map')), 'the zip carries source maps');
    assert.ok(entries.every((entry) => !entry.endsWith('.tsbuildinfo')), 'the zip carries tsbuildinfo');
    assert.ok(entries.every((entry) => !/\.(lib|exp|obj|ilk)$/.test(entry)), 'the zip carries native link artifacts');
    assert.ok(entries.every((entry) => !entry.includes('/prebuilds/win32-arm64/')), 'the zip carries win32-arm64 prebuilds');
    assert.ok(entries.every((entry) => !entry.includes('/prebuilds/win32-ia32/')), 'the zip carries win32-ia32 prebuilds');
    assert.ok(entries.every((entry) => !entry.includes('/prebuilds/darwin-')), 'the zip carries darwin prebuilds');
    assert.ok(entries.every((entry) => !entry.includes('/prebuilds/linux-')), 'the zip carries linux prebuilds');
    assert.ok(entries.every((entry) => !entry.includes('/prebuilds/alpine-')), 'the zip carries alpine prebuilds');
    assert.ok(entries.some((entry) => entry.endsWith('/prebuilds/win32-x64/conpty/conpty.node')), 'the zip lost the win32-x64 prebuild');
    assert.ok(entries.some((entry) => entry.endsWith('/xterm/dist/a.js')), 'the zip lost runtime files');
    assert.ok(entries.some((entry) => entry.endsWith('/typescript/lib/lib.es2022.d.ts')), 'the zip lost TypeScript lib .d.ts');
    // The release notes point at these, so the archive itself must carry them.
    for (const name of ['LICENSE', 'LICENSE.txt', 'ThirdPartyNotices.txt']) {
      assert.ok(entries.includes(name), `the zip lost ${name}`);
    }
    console.log(JSON.stringify({ mode: 'package-release', zip: path.basename(result.zip), sha256: result.sha256, entries: entries.length }));
  } finally {
    await fs.rm(scratch, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});