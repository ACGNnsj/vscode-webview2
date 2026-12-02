'use strict';

const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs/promises');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { createInterface } = require('node:readline');

// Integration check: a bad mount, missing VSDA assets, or stdout noise must fail.
async function main() {
  const [vendorArg, referenceArg] = process.argv.slice(2);
  assert(vendorArg && referenceArg, 'Usage: node test-serve-web.cjs <vendor> <reference>');
  const vendor = path.resolve(vendorArg);
  const reference = path.resolve(referenceArg);
  const webPackage = JSON.parse(await fs.readFile(path.join(vendor, 'vscode-web/package.json'), 'utf8'));
  const serverProduct = JSON.parse(await fs.readFile(path.join(vendor, 'vscode-server/product.json'), 'utf8'));
  assert.equal(webPackage.version, '1.148.0');
  assert.equal(serverProduct.commit, '661626d0e72f97806550790a98fb87116c9db825');
  assert.equal(serverProduct.version, '1.148.0');
  const workspace = await fs.mkdtemp(path.join(os.tmpdir(), 'serve web workspace '));
  await fs.writeFile(path.join(workspace, 'hello world.txt'), 'workspace mount works\n');
  const launcher = path.join(__dirname, 'serve-web.cjs');
  let stdout = '';
  let stderr = '';
  const child = spawn(process.execPath, [launcher, vendor, workspace, reference, '0'], {
    cwd: workspace, stdio: ['ignore', 'pipe', 'pipe']
  });
  const closed = once(child, 'close');
  child.stdout.on('data', chunk => { stdout += chunk; });
  child.stderr.on('data', chunk => { stderr += chunk; });
  const lines = createInterface({ input: child.stdout });
  const timer = setTimeout(() => child.kill(), 15000);
  try {
    const first = await Promise.race([once(lines, 'line').then(([line]) => line),
      closed.then(() => { throw new Error('launcher exited before readiness: ' + stderr); })]);
    const ready = JSON.parse(first);
    assert(Number.isInteger(ready.port) && ready.port > 0 && ready.port <= 65535);
    const base = `http://127.0.0.1:${ready.port}`;
    const root = await fetch(base);
    assert.equal(root.status, 200);
    const html = await root.text();
    const configText = html.match(/id="vscode-workbench-web-configuration"[^>]*data-settings="([^"]+)"/)[1];
    const config = JSON.parse(configText.replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&'));
    assert.equal(config.folderUri.scheme, 'vscode-test-web');
    assert.equal(config.folderUri.authority, 'mount');
    assert.equal(config.productConfiguration.enableTelemetry, false);
    assert(config.additionalBuiltinExtensions.some(extension => extension.path === '/static/extensions/fs'));
    assert(!config.additionalBuiltinExtensions.some(extension => extension.path === '/static/extensions/0'));
    assert.match(html, /workbench\.web\.main\.internal\.js/);
    for (const name of ['vsda.js', 'vsda_bg.wasm']) {
      const asset = `/static/build/node_modules/vsda/rust/web/${name}`;
      const response = await fetch(base + asset);
      assert.equal(response.status, 200, asset);
      assert.deepEqual(Buffer.from(await response.arrayBuffer()), await fs.readFile(path.join(vendor, 'vscode-web/node_modules/vsda/rust/web', name)));
      if (name.endsWith('.wasm')) assert.match(response.headers.get('content-type'), /application\/wasm/);
    }
    const mounted = await fetch(base + '/static/mount/hello%20world.txt');
    assert.equal(await mounted.text(), 'workspace mount works\n');
    const stat = await (await fetch(base + '/static/mount/hello%20world.txt?stat')).json();
    assert.equal(stat.type, 1);
    assert.equal(stat.size, 22);
    const entries = await (await fetch(base + '/static/mount/?readdir')).json();
    assert(entries.some(entry => entry.name === 'hello world.txt' && entry.type === 1));
    assert.equal((await fetch(base + '/static/extensions/fs/package.json')).status, 200);
    assert.equal((await fetch(base + '/static/extensions/0/package.json')).status, 404);
    assert.equal(stdout, first + '\n', 'stdout must contain only readiness');
    // Rust drops its pipe after readiness: request logs must still go to stderr.
    child.stdout.destroy();
    assert.equal((await fetch(base)).status, 200);
    assert.equal((await fetch(base + '/static/mount/hello%20world.txt')).status, 200);
    assert.equal(child.exitCode, null);
    // A reload aborts downloads; the closed response must not print a stack.
    const bundle = new URL(html.match(/from '([^']+workbench\.web\.main\.internal\.js)'/)[1]).pathname;
    const socket = net.connect(ready.port, '127.0.0.1');
    socket.on('error', () => {});
    await once(socket, 'connect');
    socket.write('GET ' + bundle + ' HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n');
    await once(socket, 'data');
    socket.destroy();
    await new Promise(resolve => setTimeout(resolve, 1000));
    assert(!stderr.includes('Premature close'), 'aborted download must not print a stack');
    console.log(`PASS Node ${process.version}: readiness port 0, pinned workbench, official VSDA bytes, workspace read/stat/readdir, extensions, closed stdout`);
  } finally {
    clearTimeout(timer);
    lines.close();
    child.kill();
    await closed;
    await fs.rm(workspace, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
