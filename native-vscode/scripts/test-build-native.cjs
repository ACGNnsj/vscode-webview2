'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const build = require('./build-native.cjs');

async function main() {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'native build test '));
  try {
    const archive = path.join(root, 'archive.txt');
    await fs.writeFile(archive, 'pinned input');
    const actual = await build.sha256File(archive);
    await build.verifyArchive(archive, actual);
    await assert.rejects(build.verifyArchive(archive, '0'.repeat(64)), /SHA-256 mismatch/);
    await fs.access(build.TAR);
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/fs-provider/package.json'));
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/views/workbench-esm.html'));
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/views/callback.html'));
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/out/browser/esm/main.js'));
    // node-pty's Windows native module is conpty.node; pty.node is the Unix build.
    assert.ok(build.REQUIRED_FILES.includes('vendor/vscode-server/node_modules/node-pty/prebuilds/win32-x64/conpty.node'));
    assert.ok(build.REQUIRED_FILES.includes('runtime-manifest.json'));
    assert.ok(build.REQUIRED_FILES.includes('launch.cmd'));
    assert.ok(build.REQUIRED_FILES.includes('scripts/prepare-runtime.ps1'));
    assert.ok(build.REQUIRED_FILES.includes('scripts/update.cjs'));

    const cachedSource = path.join(root, 'cached-source');
    await fs.mkdir(cachedSource, { recursive: true });
    const git = args => {
      const result = spawnSync('git', args, { cwd: cachedSource, encoding: 'utf8' });
      assert.equal(result.status, 0, String(result.stderr || result.error));
      return result.stdout.trim();
    };
    git(['init']);
    git(['remote', 'add', 'origin', 'https://example.invalid']);
    git(['config', 'user.email', 'build-test@example.invalid']);
    git(['config', 'user.name', 'Build Test']);
    await fs.writeFile(path.join(cachedSource, 'pinned.txt'), 'cached');
    git(['add', 'pinned.txt']);
    git(['commit', '-m', 'pinned source']);
    const cachedCommit = git(['rev-parse', 'HEAD']);
    await build.fetchSource('https://example.invalid', cachedCommit, cachedSource);
    assert.equal(await fs.readFile(path.join(cachedSource, 'pinned.txt'), 'utf8'), 'cached');

    for (const relative of build.REQUIRED_FILES) {
      const file = path.join(root, relative);
      await fs.mkdir(path.dirname(file), { recursive: true });
      const value = relative === 'vendor/vscode-web/package.json'
        ? JSON.stringify({ version: build.VERSION })
        : relative === 'vendor/vscode-server/product.json'
          ? JSON.stringify({ version: build.VERSION, commit: build.COMMIT, extensionsGallery: build.OPEN_VSX_GALLERY })
          : relative === 'runtime-manifest.json'
            ? JSON.stringify({ upstream: { version: build.VERSION, commit: build.COMMIT }, prettier: { sha256: 'a'.repeat(64) } })
            : '';
      await fs.writeFile(file, value);
    }
    await build.assertLayout(root);
    const manifestPath = path.join(root, 'runtime-manifest.json');
    const manifest = JSON.parse(await fs.readFile(manifestPath, 'utf8'));
    await fs.writeFile(manifestPath, JSON.stringify({ ...manifest, upstream: { ...manifest.upstream, commit: '0'.repeat(40) } }));
    await assert.rejects(build.assertLayout(root), /runtime manifest upstream commit/);
    await fs.writeFile(manifestPath, JSON.stringify(manifest));
    await assert.rejects(build.assertNodeRuntime(root), /SHA-256 mismatch/);

    const serverMain = path.join(root, 'vendor/vscode-server/out/server-main.js');
    await fs.rm(serverMain);
    await assert.rejects(build.assertLayout(root), /server-main\.js/);
    await fs.writeFile(serverMain, '');
    const next = path.join(root, 'next');
    const dist = path.join(root, 'dist');
    await fs.mkdir(next, { recursive: true });
    await fs.mkdir(dist, { recursive: true });
    await fs.writeFile(path.join(next, 'value'), 'new');
    await fs.writeFile(path.join(dist, 'value'), 'old');
    let failRename = true;
    await assert.rejects(build.replaceDirectory(next, dist, async (from, to) => {
      if (failRename && from === next) { failRename = false; throw new Error('injected rename'); }
      await fs.rename(from, to);
    }), /injected rename/);
    assert.equal(await fs.readFile(path.join(dist, 'value'), 'utf8'), 'old');
    assert.equal(await fs.readFile(path.join(next, 'value'), 'utf8'), 'new');
    await build.replaceDirectory(next, dist);
    assert.equal(await fs.readFile(path.join(dist, 'value'), 'utf8'), 'new');
    assert.equal(await fs.stat(next).catch(() => false), false);
    assert.equal(await fs.stat(dist + '.previous').catch(() => false), false);

    const zipSource = path.join(root, 'zip-source');
    const zipFolder = 'node-v24.22.1-win-x64';
    const zipRoot = path.join(zipSource, zipFolder);
    const zip = path.join(root, 'node.zip');
    const nodeDestination = path.join(root, 'node-destination');
    await fs.mkdir(path.join(zipRoot, 'lib'), { recursive: true });
    await fs.writeFile(path.join(zipRoot, 'node.exe'), 'fresh-node');
    await fs.writeFile(path.join(zipRoot, 'lib/npm.js'), 'fresh-npm');
    await fs.mkdir(nodeDestination, { recursive: true });
    await fs.writeFile(path.join(nodeDestination, 'stale.txt'), 'must be replaced');
    const zipped = spawnSync(build.TAR, ['-a', '-c', '-f', zip, '-C', zipSource, zipFolder], { encoding: 'utf8' });
    assert.equal(zipped.status, 0, String(zipped.stderr || zipped.error));
    const extracted = await build.extractArchive(zip, nodeDestination, zipFolder);
    assert.equal(await fs.readFile(path.join(extracted, 'node.exe'), 'utf8'), 'fresh-node');
    assert.equal(await fs.readFile(path.join(extracted, 'lib/npm.js'), 'utf8'), 'fresh-npm');
    assert.equal(await fs.stat(path.join(nodeDestination, 'stale.txt')).catch(() => false), false);
    const productFixture = path.join(root, 'product-open-vsx.json');
    await fs.writeFile(productFixture, JSON.stringify({ version: build.VERSION, commit: build.COMMIT }));
    const configured = await build.configureOpenVsxGallery(productFixture);
    assert.deepEqual(configured.extensionsGallery, build.OPEN_VSX_GALLERY);
    assert.deepEqual(configured.linkProtectionTrustedDomains, [build.OPEN_VSX_TRUSTED_DOMAIN]);
    // Idempotent and preserves an explicit custom gallery.
    // Re-running on an already-configured file must not duplicate the trusted domain.
    const idempotent = await build.configureOpenVsxGallery(productFixture);
    assert.deepEqual(idempotent.linkProtectionTrustedDomains, [build.OPEN_VSX_TRUSTED_DOMAIN]);
    // An explicit custom gallery stays untouched without injecting Open VSX trust.
    const customFixture = path.join(root, 'product-custom.json');
    await fs.writeFile(customFixture, JSON.stringify({
      extensionsGallery: { serviceUrl: 'https://registry.example/gallery' },
      linkProtectionTrustedDomains: ['https://example.com'],
    }));
    const preserved = await build.configureOpenVsxGallery(customFixture);
    assert.equal(preserved.extensionsGallery.serviceUrl, 'https://registry.example/gallery');
    assert.deepEqual(preserved.linkProtectionTrustedDomains, ['https://example.com']);

    // Windows ARM64 config and layout checks.
    assert.equal(build.normalizeArch('x64'), 'x64');
    assert.equal(build.normalizeArch('aarch64'), 'arm64');
    assert.equal(build.normalizeArch('win32-arm64'), 'arm64');
    assert.throws(() => build.normalizeArch('ia32'), /unsupported Windows architecture/);
    assert.equal(build.cliArch(['--arch', 'arm64']), 'arm64');
    assert.equal(build.cliArch(['--arch', 'x64']), 'x64');
    const arm64Cfg = build.archConfig('arm64');
    assert.equal(arm64Cfg.platform, 'win32-arm64');
    assert.equal(arm64Cfg.cargoTarget, 'aarch64-pc-windows-msvc');
    assert.equal(arm64Cfg.gulpTask, 'vscode-reh-win32-arm64');
    assert.match(arm64Cfg.node.sha256, /^[0-9a-f]{64}$/);
    assert.match(arm64Cfg.nodeExeSha256, /^[0-9a-f]{64}$/);
    assert.notEqual(arm64Cfg.nodeExeSha256, build.NODE_EXE_SHA256);
    const arm64Files = build.requiredFilesFor('arm64');
    assert.ok(arm64Files.includes('vendor/vscode-server/node_modules/node-pty/prebuilds/win32-arm64/conpty.node'));
    assert.ok(!arm64Files.includes('vendor/vscode-server/node_modules/node-pty/prebuilds/win32-x64/conpty.node'));
    const arm64Root = path.join(root, 'arm64-dist');
    for (const relative of arm64Files) {
      const file = path.join(arm64Root, relative);
      await fs.mkdir(path.dirname(file), { recursive: true });
      const value = relative === 'vendor/vscode-web/package.json'
        ? JSON.stringify({ version: build.VERSION })
        : relative === 'vendor/vscode-server/product.json'
          ? JSON.stringify({ version: build.VERSION, commit: build.COMMIT, extensionsGallery: build.OPEN_VSX_GALLERY })
          : relative === 'runtime-manifest.json'
            ? JSON.stringify({ upstream: { version: build.VERSION, commit: build.COMMIT }, prettier: { sha256: 'a'.repeat(64) } })
            : '';
      await fs.writeFile(file, value);
    }
    await build.assertLayout(arm64Root, 'arm64');
    await assert.rejects(build.assertLayout(arm64Root, 'x64'), /win32-x64/);

    console.log('PASS build-native layout, node pin, extraction and rollback checks');
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
