'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { legacyZmqPath } = require('./jupyter-zeromq.cjs');

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'jupyter-zeromq-'));
try {
  const extension = path.join(root, 'ms-toolsai.jupyter-test', 'dist', 'extension.node.js');
  const modules = path.join(path.dirname(extension), 'node_modules');
  fs.mkdirSync(path.join(modules, 'zeromq'), { recursive: true });
  fs.mkdirSync(path.join(modules, 'zeromqold'), { recursive: true });
  const version = value => fs.writeFileSync(path.join(modules, 'zeromq/package.json'), JSON.stringify({ version: value }));
  fs.writeFileSync(path.join(modules, 'zeromqold/package.json'), '{}');
  version('6.0.0-beta.16');
  assert.equal(legacyZmqPath(extension), path.join(modules, 'zeromqold'));
  version('6.0.0-beta.17');
  assert.equal(legacyZmqPath(extension), undefined);
  assert.equal(legacyZmqPath(path.join(root, 'other.extension', 'dist', 'extension.node.js')), undefined);
  console.log('Jupyter ZeroMQ fallback selection passed');
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
