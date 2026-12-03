'use strict';

const fs = require('node:fs');
const Module = require('node:module');
const path = require('node:path');

function legacyZmqPath(filename) {
  if (!/ms-toolsai\.jupyter-[^\\/]+[\\/]dist[\\/][^\\/]+$/.test(filename)) return undefined;
  const modules = path.join(path.dirname(filename), 'node_modules');
  try {
    const primary = JSON.parse(fs.readFileSync(path.join(modules, 'zeromq/package.json'), 'utf8'));
    const legacy = path.join(modules, 'zeromqold');
    // ponytail: scoped to the broken prebuild; drop when Jupyter upgrades it.
    if (primary.version === '6.0.0-beta.16' && fs.existsSync(path.join(legacy, 'package.json'))) return legacy;
  } catch { /* Use Jupyter's normal loader when its layout changes. */ }
  return undefined;
}

const load = Module._load;
Module._load = function (request, parent, isMain) {
  const legacy = request === 'zeromq' && legacyZmqPath(parent?.filename || '');
  return load.call(this, legacy || request, parent, isMain);
};

module.exports = { legacyZmqPath };
