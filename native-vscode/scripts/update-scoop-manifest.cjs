#!/usr/bin/env node
// update-scoop-manifest.cjs
// Syncs bucket/native-vscode.json from a release-manifest.json file.
// Usage:
//   node native-vscode/scripts/update-scoop-manifest.cjs [path/to/release-manifest.json]
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const REPO_ROOT = path.resolve(__dirname, '../..');
const DEFAULT_RELEASE_MANIFEST = path.join(REPO_ROOT, 'native-vscode/release/release-manifest.json');
const SCOOP_MANIFEST = path.join(REPO_ROOT, 'bucket/native-vscode.json');
const REPO_SLUG = 'ACGNnsj/vscode-webview2';

function updateScoopManifest(releaseManifestPath = DEFAULT_RELEASE_MANIFEST, scoopManifestPath = SCOOP_MANIFEST) {
  const release = JSON.parse(fs.readFileSync(releaseManifestPath, 'utf8'));
  const version = String(release.version || '').trim();
  const artifact = release.artifact || {};
  const file = String(artifact.file || '').trim();
  const sha256 = String(artifact.sha256 || '').trim().toLowerCase();

  assert.match(version, /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/, `invalid version: ${version}`);
  assert.ok(file.endsWith('.zip'), `unexpected artifact file: ${file}`);
  assert.match(sha256, /^[0-9a-f]{64}$/, `invalid sha256: ${sha256}`);

  const manifest = JSON.parse(fs.readFileSync(scoopManifestPath, 'utf8'));
  manifest.version = version;
  manifest.architecture = manifest.architecture || {};
  manifest.architecture['64bit'] = {
    url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${file}`,
    hash: sha256,
  };

  fs.writeFileSync(scoopManifestPath, JSON.stringify(manifest, null, 4) + '\n', 'utf8');
  return { version, file, sha256, scoopManifestPath };
}

if (require.main === module) {
  const input = process.argv[2] ? path.resolve(process.argv[2]) : DEFAULT_RELEASE_MANIFEST;
  const result = updateScoopManifest(input);
  console.log(JSON.stringify(result));
}

module.exports = { updateScoopManifest };
