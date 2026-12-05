#!/usr/bin/env node
'use strict';
// Offline self-test for scripts/prepare-runtime.ps1.
//
// Usage: node native-vscode/scripts/test-prepare-runtime.cjs --vendor <package dir> [--out <temp dir>]
//
// Builds a throwaway VSIX fixture, serves it from a local HTTP server and drives
// prepare-runtime.ps1 through the success, idempotent, bad-hash, offline,
// truncated-download and concurrent-lock paths. Nothing leaves the machine and
// every case gets its own data root.

const fs = require('fs');
const path = require('path');
const http = require('http');
const crypto = require('crypto');
const { spawn, spawnSync } = require('child_process');

const EXT_ID = 'esbenp.prettier-vscode';
const EXT_VERSION = '12.4.0';
const SCRIPT = path.join(__dirname, 'prepare-runtime.ps1');
const SYSTEM_ROOT = process.env.SystemRoot || 'C:\\Windows';
const POWERSHELL = fs.existsSync(path.join(SYSTEM_ROOT, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe'))
  ? path.join(SYSTEM_ROOT, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe')
  : 'powershell.exe';
const RUN_TIMEOUT_MS = 180000;

function parseArgs(argv) {
  const out = { vendor: null, out: null };
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--vendor') out.vendor = argv[++i];
    else if (a === '--out') out.out = argv[++i];
    else if (a.startsWith('--vendor=')) out.vendor = a.slice('--vendor='.length);
    else if (a.startsWith('--out=')) out.out = a.slice('--out='.length);
    else throw new Error('unknown argument: ' + a);
  }
  if (!out.vendor) {
    throw new Error('usage: node test-prepare-runtime.cjs --vendor <package dir> [--out <temp dir>]');
  }
  return out;
}

// Resolves a command-line path argument before it reaches the file system.
// Relative arguments must stay inside the working directory; absolute arguments
// are normalised as they are so callers can point at a package or a temp dir.
function safeCliPath(value, label) {
  const raw = String(value || '');
  const resolved = path.resolve(raw);
  if (!path.isAbsolute(raw)) {
    const base = path.resolve(process.cwd());
    if (resolved !== base && !resolved.startsWith(base + path.sep)) {
      throw new Error(label + ' escapes the working directory: ' + raw);
    }
  }
  return resolved;
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function buildVsix(dir) {
  fs.mkdirSync(path.join(dir, 'extension'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'extension', 'package.json'), JSON.stringify({
    name: 'prettier-vscode',
    displayName: 'Prettier',
    publisher: 'esbenp',
    version: EXT_VERSION,
    engines: { vscode: '^1.80.0' },
    categories: ['Formatters'],
    main: './extension.js'
  }, null, 2));
  fs.writeFileSync(path.join(dir, 'extension', 'extension.js'),
    'function activate() {}\nfunction deactivate() {}\nmodule.exports = { activate, deactivate };\n');
  fs.writeFileSync(path.join(dir, 'extension.vsixmanifest'), [
    '<?xml version="1.0" encoding="utf-8"?>',
    '<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011">',
    '  <Metadata>',
    '    <Identity Language="en-US" Id="prettier-vscode" Version="__VERSION__" Publisher="esbenp" />',
    '    <DisplayName>Prettier</DisplayName>',
    '    <Description xml:space="preserve">Offline test fixture.</Description>',
    '    <Tags>test</Tags>',
    '    <Categories>Formatters</Categories>',
    '    <GalleryFlags>Public</GalleryFlags>',
    '    <Properties>',
    '      <Property Id="Microsoft.VisualStudio.Code.Engine" Value="^1.80.0" />',
    '      <Property Id="Microsoft.VisualStudio.Code.ExtensionDependencies" Value="" />',
    '    </Properties>',
    '  </Metadata>',
    '  <Installation>',
    '    <InstallationTarget Id="Microsoft.VisualStudio.Code" />',
    '  </Installation>',
    '  <Assets>',
    '    <Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true" />',
    '  </Assets>',
    '</PackageManifest>',
    ''
  ].join('\n').split('__VERSION__').join(EXT_VERSION));
  fs.writeFileSync(path.join(dir, '[Content_Types].xml'), [
    '<?xml version="1.0" encoding="utf-8"?>',
    '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">',
    '  <Default Extension="json" ContentType="application/json" />',
    '  <Default Extension="js" ContentType="application/javascript" />',
    '  <Default Extension="vsixmanifest" ContentType="text/xml" />',
    '</Types>',
    ''
  ].join('\n'));
  const tar = path.join(SYSTEM_ROOT, 'System32', 'tar.exe');
  const zip = path.join(dir, 'fixture.zip');
  const r = spawnSync(tar, ['-a', '-c', '-f', zip, 'extension', 'extension.vsixmanifest', '[Content_Types].xml'],
    { cwd: dir, encoding: 'utf8' });
  if (r.status !== 0) {
    throw new Error('tar.exe failed to build the fixture: ' + (r.stderr || '') + (r.stdout || ''));
  }
  const vsix = path.join(dir, 'prettier-vscode-' + EXT_VERSION + '.vsix');
  fs.renameSync(zip, vsix);
  return vsix;
}

function startServer(file, options) {
  const opts = options || {};
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const body = fs.readFileSync(file);
      if (opts.truncate) {
        res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': String(body.length) });
        res.write(body.subarray(0, Math.floor(body.length / 2)));
        setTimeout(() => { if (res.socket) { res.socket.destroy(); } }, 30);
        return;
      }
      const send = () => {
        res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': String(body.length) });
        res.end(body);
      };
      if (opts.delayMs) { setTimeout(send, opts.delayMs); } else { send(); }
    });
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port;
      resolve({
        port: port,
        url: 'http://127.0.0.1:' + port + '/' + path.basename(file),
        close: () => new Promise((r) => server.close(() => r()))
      });
    });
  });
}

function closedPort() {
  return new Promise((resolve) => {
    const srv = http.createServer();
    srv.listen(0, '127.0.0.1', () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
  });
}

function runPrepare(vendorRoot, dataRoot, manifestPath) {
  return new Promise((resolve) => {
    const args = ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', SCRIPT,
      '-RuntimeRoot', vendorRoot, '-DataRoot', dataRoot, '-Manifest', manifestPath];
    const child = spawn(POWERSHELL, args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    let timedOut = false;
    const timer = setTimeout(() => { timedOut = true; child.kill(); }, RUN_TIMEOUT_MS);
    child.stdout.on('data', (d) => { stdout += d.toString(); });
    child.stderr.on('data', (d) => { stderr += d.toString(); });
    child.on('error', (err) => { clearTimeout(timer); resolve({ code: -1, stdout: stdout, stderr: stderr + String(err) }); });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code: timedOut ? -2 : code, stdout: stdout, stderr: stderr + (timedOut ? '\n[test] run timed out' : '') });
    });
  });
}

function parseIndex(text) {
  const rows = [];
  for (const line of text.split(/\r?\n/)) {
    const t = line.trim();
    if (!t) { continue; }
    let parsed;
    try { parsed = JSON.parse(t); } catch (e) { continue; }
    if (Array.isArray(parsed)) { rows.push.apply(rows, parsed); } else { rows.push(parsed); }
  }
  if (rows.length === 0) {
    try {
      const whole = JSON.parse(text);
      rows.push.apply(rows, Array.isArray(whole) ? whole : [whole]);
    } catch (e) { /* not a whole-file JSON document */ }
  }
  return rows;
}

function isValidJsonText(text) {
  try { JSON.parse(text); return true; } catch (e) { /* fall through */ }
  const lines = text.split(/\r?\n/).filter((l) => l.trim());
  if (!lines.length) { return false; }
  return lines.every((l) => { try { JSON.parse(l); return true; } catch (e) { return false; } });
}

function seedIndex(dataRoot) {
  const dir = path.join(dataRoot, 'rust-host', 'extensions');
  fs.mkdirSync(dir, { recursive: true });
  const file = path.join(dir, 'extensions.json');
  fs.writeFileSync(file, JSON.stringify([{
    identifier: { id: 'other.sample-extension' },
    version: '1.0.0',
    relativeLocation: 'other.sample-extension-1.0.0',
    metadata: { installedTimestamp: 1, pinned: true, source: 'vsix' }
  }], null, 2));
  return file;
}

function writeManifest(file, upstream, url, hash, size) {
  fs.writeFileSync(file, JSON.stringify({
    schema: 1,
    upstream: { version: upstream.version, commit: upstream.commit },
    prettier: { id: EXT_ID, version: EXT_VERSION, url: url, sha256: hash, size: size }
  }, null, 2));
  return file;
}

const cases = [];
function test(name, fn) { cases.push({ name: name, fn: fn }); }

test('first install succeeds', async (ctx) => {
  const dataRoot = ctx.dataRoot('install');
  const manifestPath = path.join(ctx.runDir, 'manifest-install.json');
  const server = await startServer(ctx.vsix, {});
  try {
    writeManifest(manifestPath, ctx.upstream, server.url, ctx.hash, ctx.size);
    const r = await ctx.prepare(dataRoot, manifestPath);
    ctx.assert(r.code === 0, 'expected exit 0, got ' + r.code + '\nstdout:\n' + r.stdout + '\nstderr:\n' + r.stderr);
    const indexFile = path.join(dataRoot, 'rust-host', 'extensions', 'extensions.json');
    ctx.assert(fs.existsSync(indexFile), 'extensions.json was not written');
    const rows = parseIndex(fs.readFileSync(indexFile, 'utf8'));
    ctx.assert(rows.some((row) => row && row.identifier && row.identifier.id === EXT_ID
      && row.version === EXT_VERSION && row.metadata && row.metadata.source === 'vsix'),
      'no vsix entry for ' + EXT_ID + ' in ' + JSON.stringify(rows));
    const stampFile = path.join(dataRoot, 'rust-host', 'runtime-prepared.json');
    ctx.assert(fs.existsSync(stampFile), 'runtime-prepared.json was not written');
    const stamp = JSON.parse(fs.readFileSync(stampFile, 'utf8'));
    ctx.assert(stamp.schema === 1 && stamp.upstream.version === ctx.upstream.version
      && stamp.upstream.commit === ctx.upstream.commit && stamp.prettier.id === EXT_ID
      && stamp.prettier.version === EXT_VERSION && typeof stamp.preparedAt === 'string',
      'stamp content is wrong: ' + JSON.stringify(stamp));
    const lines = r.stdout.trim().split(/\r?\n/).filter((l) => l.trim());
    ctx.assert(lines.length === 1, 'stdout is not a single line: ' + r.stdout);
    JSON.parse(lines[0]);
  } finally {
    await server.close();
  }
});

test('rerun is idempotent and needs no network', async (ctx) => {
  const dataRoot = ctx.dataRoot('idempotent');
  const manifestPath = path.join(ctx.runDir, 'manifest-idempotent.json');
  const server = await startServer(ctx.vsix, {});
  writeManifest(manifestPath, ctx.upstream, server.url, ctx.hash, ctx.size);
  const first = await ctx.prepare(dataRoot, manifestPath);
  ctx.assert(first.code === 0, 'first run failed: ' + first.stderr + first.stdout);
  await server.close();
  const indexFile = path.join(dataRoot, 'rust-host', 'extensions', 'extensions.json');
  const before = fs.readFileSync(indexFile);
  const deadPort = await closedPort();
  const offlineManifest = path.join(ctx.runDir, 'manifest-idempotent-offline.json');
  writeManifest(offlineManifest, ctx.upstream, 'http://127.0.0.1:' + deadPort + '/never.vsix', ctx.hash, ctx.size);
  const second = await ctx.prepare(dataRoot, offlineManifest);
  ctx.assert(second.code === 0, 'second run failed: ' + second.stderr + second.stdout);
  ctx.assert(before.equals(fs.readFileSync(indexFile)), 'extensions.json changed on the idempotent rerun');
});

test('wrong sha256 fails closed', async (ctx) => {
  const dataRoot = ctx.dataRoot('badsha');
  const indexFile = seedIndex(dataRoot);
  const stampFile = path.join(dataRoot, 'rust-host', 'runtime-prepared.json');
  fs.writeFileSync(stampFile, '{"seed":"untouched"}');
  const indexBefore = fs.readFileSync(indexFile);
  const stampBefore = fs.readFileSync(stampFile);
  const manifestPath = path.join(ctx.runDir, 'manifest-badsha.json');
  const server = await startServer(ctx.vsix, {});
  try {
    writeManifest(manifestPath, ctx.upstream, server.url, '0'.repeat(64), ctx.size);
    const r = await ctx.prepare(dataRoot, manifestPath);
    ctx.assert(r.code === 6, 'expected exit 6, got ' + r.code + '\n' + r.stdout + r.stderr);
    ctx.assert(/SHA-256 mismatch/.test(r.stderr + r.stdout),
      'output does not mention SHA-256 mismatch:\n' + r.stdout + r.stderr);
    ctx.assert(indexBefore.equals(fs.readFileSync(indexFile)), 'extensions.json changed');
    ctx.assert(stampBefore.equals(fs.readFileSync(stampFile)), 'runtime-prepared.json changed');
    const prepareDir = path.join(dataRoot, 'rust-host', '.prepare');
    const leftovers = fs.existsSync(prepareDir)
      ? fs.readdirSync(prepareDir).filter((f) => f.endsWith('.part')) : [];
    ctx.assert(leftovers.length === 0, 'leftover .part files: ' + leftovers.join(', '));
  } finally {
    await server.close();
  }
});

test('unreachable url reports download failed', async (ctx) => {
  const dataRoot = ctx.dataRoot('offline');
  const indexFile = seedIndex(dataRoot);
  const indexBefore = fs.readFileSync(indexFile);
  const deadPort = await closedPort();
  const manifestPath = path.join(ctx.runDir, 'manifest-offline.json');
  writeManifest(manifestPath, ctx.upstream, 'http://127.0.0.1:' + deadPort + '/x.vsix', ctx.hash, ctx.size);
  const r = await ctx.prepare(dataRoot, manifestPath);
  ctx.assert(r.code === 5, 'expected exit 5, got ' + r.code + '\n' + r.stdout + r.stderr);
  ctx.assert(/download failed/.test(r.stderr + r.stdout),
    'output does not mention download failed:\n' + r.stdout + r.stderr);
  ctx.assert(indexBefore.equals(fs.readFileSync(indexFile)), 'extensions.json changed');
});

test('truncated download fails closed', async (ctx) => {
  const dataRoot = ctx.dataRoot('truncated');
  const indexFile = seedIndex(dataRoot);
  const indexBefore = fs.readFileSync(indexFile);
  const manifestPath = path.join(ctx.runDir, 'manifest-truncated.json');
  const server = await startServer(ctx.vsix, { truncate: true });
  try {
    writeManifest(manifestPath, ctx.upstream, server.url, ctx.hash, ctx.size);
    const r = await ctx.prepare(dataRoot, manifestPath);
    ctx.assert(r.code !== 0, 'expected a non-zero exit, got 0');
    ctx.assert(indexBefore.equals(fs.readFileSync(indexFile)), 'extensions.json changed');
  } finally {
    await server.close();
  }
});

test('a failed prepare keeps the existing extension index', async (ctx) => {
  const dataRoot = ctx.dataRoot('preserve');
  const indexFile = seedIndex(dataRoot);
  const indexBefore = fs.readFileSync(indexFile, 'utf8');
  const manifestPath = path.join(ctx.runDir, 'manifest-preserve.json');
  const server = await startServer(ctx.vsix, {});
  try {
    writeManifest(manifestPath, ctx.upstream, server.url, 'f'.repeat(64), ctx.size);
    const r = await ctx.prepare(dataRoot, manifestPath);
    ctx.assert(r.code !== 0, 'expected a non-zero exit, got 0');
    const indexAfter = fs.readFileSync(indexFile, 'utf8');
    ctx.assert(indexAfter === indexBefore, 'extensions.json was modified');
    const rows = parseIndex(indexAfter);
    ctx.assert(rows.some((row) => row && row.identifier && row.identifier.id === 'other.sample-extension'),
      'the pre-seeded extension row disappeared');
  } finally {
    await server.close();
  }
});

test('an incomplete runtime is rejected', async (ctx) => {
  const emptyRoot = path.join(ctx.runDir, 'empty-runtime');
  fs.mkdirSync(emptyRoot, { recursive: true });
  const manifestPath = path.join(ctx.runDir, 'manifest-empty.json');
  writeManifest(manifestPath, ctx.upstream, 'http://127.0.0.1:1/x.vsix', ctx.hash, ctx.size);
  const r = await ctx.prepare(ctx.dataRoot('incomplete'), manifestPath, emptyRoot);
  ctx.assert(r.code === 2, 'expected exit 2, got ' + r.code + '\n' + r.stdout + r.stderr);
  ctx.assert(/runtime is incomplete/.test(r.stderr + r.stdout),
    'output does not mention the incomplete runtime:\n' + r.stdout + r.stderr);
});

test('a runtime that does not match the manifest is rejected', async (ctx) => {
  const manifestPath = path.join(ctx.runDir, 'manifest-mismatch.json');
  writeManifest(manifestPath, { version: '0.0.1', commit: 'deadbeef' }, 'http://127.0.0.1:1/x.vsix', ctx.hash, ctx.size);
  const r = await ctx.prepare(ctx.dataRoot('mismatch'), manifestPath);
  ctx.assert(r.code === 3, 'expected exit 3, got ' + r.code + '\n' + r.stdout + r.stderr);
  ctx.assert(/runtime does not match manifest/.test(r.stderr + r.stdout),
    'output does not mention the mismatch:\n' + r.stdout + r.stderr);
});

test('concurrent prepares are serialised by the lock', async (ctx) => {
  const dataRoot = ctx.dataRoot('concurrent');
  const manifestPath = path.join(ctx.runDir, 'manifest-concurrent.json');
  const server = await startServer(ctx.vsix, { delayMs: 2500 });
  try {
    writeManifest(manifestPath, ctx.upstream, server.url, ctx.hash, ctx.size);
    const first = ctx.prepare(dataRoot, manifestPath);
    await new Promise((r) => setTimeout(r, 800));
    const second = ctx.prepare(dataRoot, manifestPath);
    const results = await Promise.all([first, second]);
    const codes = results.map((r) => r.code).sort((a, b) => a - b);
    ctx.assert(codes[0] === 0 && codes[1] !== 0,
      'expected exactly one success, got ' + JSON.stringify(codes) + '\n'
      + results.map((r) => 'stdout:\n' + r.stdout + '\nstderr:\n' + r.stderr).join('\n---\n'));
    const loser = results[0].code === 0 ? results[1] : results[0];
    ctx.assert(loser.code === 4, 'expected exit 4 from the losing run, got ' + loser.code + '\n' + loser.stderr);
    ctx.assert(/already running/.test(loser.stderr + loser.stdout),
      'the losing run does not mention the lock:\n' + loser.stdout + loser.stderr);
    const indexFile = path.join(dataRoot, 'rust-host', 'extensions', 'extensions.json');
    ctx.assert(fs.existsSync(indexFile), 'extensions.json is missing');
    ctx.assert(isValidJsonText(fs.readFileSync(indexFile, 'utf8')), 'extensions.json is not valid JSON');
  } finally {
    await server.close();
  }
});

async function main() {
  const args = parseArgs(process.argv);
  const vendorRoot = safeCliPath(args.vendor, '--vendor');
  const serverRoot = path.join(vendorRoot, 'vendor', 'vscode-server');
  const required = ['node.exe', path.join('out', 'server-main.js'), 'product.json'];
  for (const rel of required) {
    if (!fs.existsSync(path.join(serverRoot, rel))) {
      throw new Error('vendor runtime is incomplete, missing ' + path.join('vendor', 'vscode-server', rel));
    }
  }
  const product = JSON.parse(fs.readFileSync(path.join(serverRoot, 'product.json'), 'utf8'));
  const upstream = { version: product.version, commit: product.commit };

  // The vendored Server binary only writes inside the workspace, so the run
  // directory lives next to the package unless --out says otherwise.
  const base = safeCliPath(args.out || path.join(__dirname, '..', '.prepare-runtime-test'), '--out');
  fs.mkdirSync(base, { recursive: true });
  const runDir = fs.mkdtempSync(path.join(base, 'run-'));
  const fixtureDir = path.join(runDir, 'fixture');
  fs.mkdirSync(fixtureDir, { recursive: true });
  const vsix = buildVsix(fixtureDir);
  const hash = sha256(vsix);
  const size = fs.statSync(vsix).size;

  const ctx = {
    vendorRoot: vendorRoot,
    upstream: upstream,
    vsix: vsix,
    hash: hash,
    size: size,
    runDir: runDir,
    lastRun: null,
    dataRoot: (name) => {
      const dir = path.join(runDir, 'data-' + name);
      fs.mkdirSync(dir, { recursive: true });
      return dir;
    },
    prepare: async (dataRoot, manifestPath, runtimeRoot) => {
      const r = await runPrepare(runtimeRoot || vendorRoot, dataRoot, manifestPath);
      ctx.lastRun = r;
      return r;
    },
    assert: (cond, msg) => { if (!cond) { throw new Error(msg); } }
  };

  const results = [];
  let failed = 0;
  for (const c of cases) {
    const started = Date.now();
    try {
      await c.fn(ctx);
      results.push({ name: c.name, ok: true, ms: Date.now() - started });
      process.stderr.write('ok   ' + c.name + '\n');
    } catch (err) {
      failed++;
      results.push({ name: c.name, ok: false, ms: Date.now() - started, error: err.message });
      process.stderr.write('FAIL ' + c.name + '\n' + err.message + '\n');
      if (ctx.lastRun) {
        process.stderr.write('--- last run stdout ---\n' + ctx.lastRun.stdout
          + '--- last run stderr ---\n' + ctx.lastRun.stderr + '\n');
      }
    }
  }

  if (failed) {
    process.stderr.write('run directory kept for diagnosis: ' + runDir + '\n');
    process.exit(1);
  }
  try {
    fs.rmSync(runDir, { recursive: true, force: true });
    if (!args.out) { fs.rmSync(base, { recursive: true, force: true }); }
  } catch (e) { /* keep it */ }
  process.stdout.write(JSON.stringify({
    ok: true,
    cases: results.length,
    results: results.map((r) => r.name)
  }) + '\n');
}

main().catch((err) => {
  process.stderr.write(String(err && err.stack ? err.stack : err) + '\n');
  process.exit(1);
});
