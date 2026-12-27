#!/usr/bin/env node
// update-scoop-manifest.cjs
// Syncs bucket/native-vscode.json from native-vscode/release/release-manifest.json.
// Usage:
//   node native-vscode/scripts/update-scoop-manifest.cjs
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const REPO_ROOT = path.resolve(__dirname, '../..');
const DEFAULT_RELEASE_MANIFEST = path.join(REPO_ROOT, 'native-vscode/release/release-manifest.json');
const SCOOP_MANIFEST = path.join(REPO_ROOT, 'bucket/native-vscode.json');
const REPO_SLUG = 'ACGNnsj/vscode-webview2';

function compareCoreVersion(a, b) {
  const pa = a.split('-')[0].split('.').map(Number);
  const pb = b.split('-')[0].split('.').map(Number);
  for (let i = 0; i < 3; i += 1) {
    if (pa[i] !== pb[i]) return pa[i] - pb[i];
  }
  return 0;
}

function updateScoopManifest(releaseManifestPath = DEFAULT_RELEASE_MANIFEST, scoopManifestPath = SCOOP_MANIFEST) {
  const release = JSON.parse(fs.readFileSync(releaseManifestPath, 'utf8'));
  const version = String(release.version || '').trim();
  const artifact = release.artifact || {};
  const file = String(artifact.file || '').trim();
  const sha256 = String(artifact.sha256 || '').trim().toLowerCase();

  assert.match(version, /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/, `invalid version: ${version}`);
  assert.ok(file.endsWith('.zip') && !file.includes('/') && !file.includes('\\'), `unexpected artifact file: ${file}`);
  assert.match(sha256, /^[0-9a-f]{64}$/, `invalid sha256: ${sha256}`);

  const manifest = JSON.parse(fs.readFileSync(scoopManifestPath, 'utf8'));
  const currentVersion = String(manifest.version || '').trim();
  if (/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(currentVersion) && compareCoreVersion(version, currentVersion) < 0) {
    return { version, file, sha256, skipped: true };
  }

  manifest.version = version;
  manifest.architecture = manifest.architecture || {};
  manifest.architecture['64bit'] = {
    url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${file}`,
    hash: sha256,
  };

  fs.writeFileSync(scoopManifestPath, JSON.stringify(manifest, null, 4) + '\n', 'utf8');
  return { version, file, sha256, skipped: false };
}

if (require.main === module) {
  const result = updateScoopManifest();
  if (result.skipped) {
    console.log('Skipped bucket/native-vscode.json update (target version is older than current)');
  } else {
    console.log('Updated bucket/native-vscode.json');
  }
}

module.exports = { updateScoopManifest, compareCoreVersion };
