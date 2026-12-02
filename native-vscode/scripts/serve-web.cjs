'use strict';

const fs = require('node:fs/promises');
const path = require('node:path');
const { once } = require('node:events');

// Reserve stdout for the Rust parent's one-line readiness protocol. This also
// redirects upstream request logging, which writes directly to process.stdout.
const writeReady = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);

// The upstream static server logs every client abort as an error, and a page
// reload always aborts a few downloads. Drop those blocks, keep the rest.
const abortError = /^\s*Error(?: \[[A-Z_]+\])?: (?:read ECONNRESET|read ECONNABORTED|write EPIPE|socket hang up|Premature close)\s*$/;
const writeStderr = process.stderr.write.bind(process.stderr);
let pending = '';
let dropping = false;
process.stderr.write = (chunk, encoding, callback) => {
  pending += typeof chunk === 'string' ? chunk : chunk.toString(encoding);
  const lines = pending.split('\n');
  pending = lines.pop();
  const kept = [];
  for (const line of lines) {
    if (dropping) {
      if (/^\s+at\s/.test(line)) continue;
      dropping = false;
    }
    if (abortError.test(line)) {
      dropping = true;
      continue;
    }
    kept.push(line);
  }
  const text = kept.length ? kept.join('\n') + '\n' : '';
  if (!text) {
    if (typeof callback === 'function') callback();
    return true;
  }
  if (typeof encoding === 'function') return writeStderr(text, encoding);
  return writeStderr(text, encoding, callback);
};

async function main() {
  const [vendorArg, workspaceArg, referenceArg, portArg] = process.argv.slice(2);
  if (process.argv.length !== 6 || !vendorArg || !workspaceArg || !referenceArg ||
      !/^\d+$/.test(portArg) || Number(portArg) > 65535) {
    throw new Error('Usage: node serve-web.cjs <vendor> <workspace> <reference> <port:0-65535>');
  }
  const vendor = path.resolve(vendorArg);
  const workspace = path.resolve(workspaceArg);
  const reference = path.resolve(referenceArg);
  const build = path.join(vendor, 'vscode-web');
  for (const directory of [build, workspace, reference]) {
    if (!(await fs.stat(directory)).isDirectory()) throw new Error(`Not a directory: ${directory}`);
  }
  for (const file of ['package.json', 'out/vs/workbench/workbench.web.main.internal.js',
    'node_modules/vsda/rust/web/vsda.js', 'node_modules/vsda/rust/web/vsda_bg.wasm']) {
    if (!(await fs.stat(path.join(build, file))).isFile()) throw new Error(`Missing build asset: ${file}`);
  }
  const { runServer } = require(path.join(reference, 'out/server/main.js'));
  const server = await runServer('127.0.0.1', Number(portArg), {
    build: { type: 'static', location: build, quality: 'stable', version: '661626d0e72f97806550790a98fb87116c9db825' },
    folderUri: undefined,
    folderMountPath: workspace,
    extensionPaths: [],
    extensionDevelopmentPath: undefined,
    extensionIds: undefined,
    printServerLog: true
  });
  if (!server.listening) await once(server, 'listening');
  writeReady(JSON.stringify({ port: server.address().port }) + '\n');
}

main().catch(error => { console.error(error); process.exitCode = 1; });
