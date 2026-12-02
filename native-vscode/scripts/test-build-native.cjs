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
    assert.equal(build.quotePowerShell("a'b"), "'a''b'");
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/fs-provider/package.json'));
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/fs-provider/dist/fsExtensionMain.js'));
    assert.ok(build.REQUIRED_FILES.includes('reference/vscode-test-web/views/workbench.html'));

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
          ? JSON.stringify({ version: build.VERSION, commit: build.COMMIT })
          : '';
      await fs.writeFile(file, value);
    }
    await build.assertLayout(root);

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
    const zipRoot = path.join(zipSource, 'vscode-server-win32-x64');
    const zip = path.join(root, 'server.zip');
    const serverDestination = path.join(root, 'server-destination');
    await fs.mkdir(path.join(zipRoot, 'out'), { recursive: true });
    await fs.writeFile(path.join(zipRoot, 'node.exe'), 'fresh-node');
    await fs.writeFile(path.join(zipRoot, 'product.json'), JSON.stringify({ version: build.VERSION, commit: build.COMMIT }));
    await fs.writeFile(path.join(zipRoot, 'out/server-main.js'), 'fresh-server');
    await fs.mkdir(path.join(serverDestination, 'vscode-server-win32-x64'), { recursive: true });
    await fs.writeFile(path.join(serverDestination, 'vscode-server-win32-x64/product.json'), 'stale');
    await fs.writeFile(path.join(serverDestination, 'stale.txt'), 'must be replaced');
    const command = 'Compress-Archive -LiteralPath ' + build.quotePowerShell(path.join(zipSource, 'vscode-server-win32-x64')) + ' -DestinationPath ' + build.quotePowerShell(zip) + ' -Force';
    const zipped = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', command], { encoding: 'utf8' });
    assert.equal(zipped.status, 0, String(zipped.stderr || zipped.error));
    const extracted = await build.extractServer(zip, serverDestination);
    assert.equal(await fs.readFile(path.join(extracted, 'out/server-main.js'), 'utf8'), 'fresh-server');
    assert.equal(await fs.readFile(path.join(extracted, 'node.exe'), 'utf8'), 'fresh-node');
    assert.equal(await fs.stat(path.join(serverDestination, 'stale.txt')).catch(() => false), false);
    console.log('PASS build-native archive, layout, extraction and rollback checks');
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
