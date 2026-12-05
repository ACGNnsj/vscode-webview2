'use strict';
// Acceptance for the stable data root: every file the host persists must land
// under VSCODE_DATA, and the install directory must stay free of host state.
// Usage: node test-data-root.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');

const repo = path.resolve(__dirname, '..', '..');
const root = path.join(repo, 'native-vscode', 'dist');
const scratch = path.join(repo, '.scratch', 'native-build');
const workspace = path.join(scratch, 'data-root-workspace');
const data = path.join(scratch, 'data-root-data');

const exe = path.join(root, 'native-vscode.exe');
assert(fs.existsSync(exe), 'host binary missing: ' + exe);
fs.rmSync(data, { recursive: true, force: true });
fs.rmSync(workspace, { recursive: true, force: true });
fs.mkdirSync(data, { recursive: true });
fs.mkdirSync(workspace, { recursive: true });

// Host state that may already sit in the install directory from an earlier run
// is not a leak; only state the host creates during this run is.
const leaks = ['.srv-data', 'native-vscode.exe.WebView2'];
const before = new Set(leaks.filter(name => fs.existsSync(path.join(root, name))));

const child = spawn(exe, [workspace], {
  env: { ...process.env, VSCODE_DATA: data },
  stdio: ['ignore', 'pipe', 'pipe']
});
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
    const leaked = leaks.filter(name => !before.has(name) && fs.existsSync(path.join(root, name)));
    assert.deepEqual(leaked, [], 'host state leaked into the install directory: ' + leaked.join(', '));
    console.log(JSON.stringify({ data, present, leaked }));
  } finally {
    child.kill();
    await new Promise(resolve => { child.once('exit', resolve); setTimeout(resolve, 3000); });
  }
})().catch(error => {
  console.error(error);
  child.kill();
  process.exitCode = 1;
});
