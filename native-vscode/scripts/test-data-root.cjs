'use strict';
// Acceptance for the stable data root: every file the host persists must land
// under VSCODE_DATA, and the install directory must stay free of host state.
// Usage: node test-data-root.cjs <dist-root> <workspace> <data-root>
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');

const root = path.resolve(process.argv[2]);
const workspace = path.resolve(process.argv[3]);
const data = path.resolve(process.argv[4]);
assert(root && workspace && data, 'Usage: node test-data-root.cjs <dist-root> <workspace> <data-root>');

const exe = path.join(root, 'native-vscode.exe');
assert(fs.existsSync(exe), 'host binary missing: ' + exe);
fs.rmSync(data, { recursive: true, force: true });
fs.mkdirSync(data, { recursive: true });
fs.mkdirSync(workspace, { recursive: true });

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
    const leaked = ['.srv-data', 'native-vscode.exe.WebView2'].filter(name => fs.existsSync(path.join(root, name)));
    assert.deepEqual(leaked, [], 'host state leaked into the install directory: ' + leaked.join(', '));
    console.log(JSON.stringify({ data, present, leaked }));
  } finally {
    child.kill();
  }
})().catch(error => {
  console.error(error);
  child.kill();
  process.exitCode = 1;
});
