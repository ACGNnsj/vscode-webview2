'use strict';
// Exercises the architecture selection of build-linux-server.cjs without
// running the full upstream build.

const assert = require('node:assert/strict');
const { archTagFor, normalizeArch, cliArch, SERVER_FOLDER } = require('./build-linux-server.cjs');

assert.equal(archTagFor('x64'), 'linux-x64');
assert.equal(archTagFor('arm64'), 'linux-arm64');
assert.throws(() => archTagFor('armv7l'), /unsupported Linux server architecture/);
assert.equal(normalizeArch('x64'), 'x64');
assert.equal(normalizeArch('arm64'), 'arm64');
assert.throws(() => normalizeArch('ia32'), /unsupported Linux server architecture/);
assert.equal(SERVER_FOLDER, 'vscode-reh-linux-x64', 'the legacy export stays x64');

const original = process.argv;
try {
  process.argv = [original[0], original[1]];
  assert.equal(cliArch(), undefined);
  process.argv = [original[0], original[1], '--arch', 'arm64'];
  assert.equal(cliArch(), 'arm64');
  process.argv = [original[0], original[1], '--arch'];
  assert.equal(cliArch(), undefined);
} finally {
  process.argv = original;
}

console.log('Linux server architecture selection checks passed');
