'use strict';
// Acceptance for a relocated runtime: the read-only payload may move, but the
// user data stays with the installed package.
// Usage: node test-runtime-relocation.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');

const repo = path.resolve(__dirname, '..', '..');
const root = path.join(repo, 'native-vscode', 'dist');
const scratch = path.join(repo, '.scratch', 'native-build');
const relocated = path.join(scratch, 'relocated-runtime');
const workspace = path.join(scratch, 'relocation-workspace');
const data = path.join(root, '.srv-data');

const exe = path.join(root, 'native-vscode.exe');
assert(fs.existsSync(exe), 'host binary missing: ' + exe);

const junction = (target, link) => {
  fs.rmSync(link, { recursive: true, force: true });
  fs.symlinkSync(target, link, 'junction');
};
fs.rmSync(relocated, { recursive: true, force: true });
fs.mkdirSync(relocated, { recursive: true });
junction(path.join(root, 'vendor'), path.join(relocated, 'vendor'));
junction(path.join(root, 'scripts'), path.join(relocated, 'scripts'));

fs.rmSync(workspace, { recursive: true, force: true });
fs.mkdirSync(workspace, { recursive: true });
// The marker stands in for the settings and extensions of an earlier run.
fs.rmSync(data, { recursive: true, force: true });
fs.mkdirSync(path.join(data, 'rust-host'), { recursive: true });
const marker = path.join(data, 'rust-host', 'marker.txt');
fs.writeFileSync(marker, 'kept');

const env = { ...process.env, VSCODE_RUNTIME: relocated };
delete env.VSCODE_DATA;
const child = spawn(exe, [workspace], { env, stdio: ['ignore', 'pipe', 'pipe'] });
let output = '';
child.stdout.on('data', chunk => { output += chunk; });
child.stderr.on('data', chunk => { output += chunk; });

const wait = ms => new Promise(resolve => setTimeout(resolve, ms));

(async () => {
  try {
    const wanted = ['rust-host', 'eh-logs', 'webview2'];
    const deadline = Date.now() + 90000;
    while (Date.now() < deadline) {
      if (wanted.every(name => fs.existsSync(path.join(data, name)))) break;
      await wait(500);
    }
    const present = wanted.filter(name => fs.existsSync(path.join(data, name)));
    assert.deepEqual(present, wanted, 'data root is incomplete: ' + JSON.stringify({ data, present, output: output.slice(-2000) }));
    assert.equal(fs.readFileSync(marker, 'utf8'), 'kept', 'user data did not survive the runtime move');
    assert.ok(!fs.existsSync(path.join(relocated, '.srv-data')), 'the data root moved with the runtime');
    console.log(JSON.stringify({ relocated, data, present, kept: marker }));
  } finally {
    child.kill();
    await new Promise(resolve => { child.once('exit', resolve); setTimeout(resolve, 3000); });
  }
})().catch(error => {
  console.error(error);
  child.kill();
  process.exitCode = 1;
});