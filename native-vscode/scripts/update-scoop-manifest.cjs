#!/usr/bin/env node
// update-scoop-manifest.cjs
// Syncs bucket/native-vscode.json from native-vscode/release/release-manifest.json
// (or a manifest path within this repository).
// Usage:
//   node native-vscode/scripts/update-scoop-manifest.cjs [relative/path/to/release-manifest.json]
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const REPO_ROOT = fs.realpathSync(path.resolve(__dirname, '../..'));
const DEFAULT_RELEASE_MANIFEST = path.join(REPO_ROOT, 'native-vscode/release/release-manifest.json');
const SCOOP_MANIFEST = path.join(REPO_ROOT, 'bucket/native-vscode.json');
const REPO_SLUG = 'ACGNnsj/vscode-webview2';

function resolveInsideRepo(targetPath) {
  const resolved = path.resolve(REPO_ROOT, targetPath);
  const rootPrefix = REPO_ROOT.endsWith(path.sep) ? REPO_ROOT : REPO_ROOT + path.sep;
  assert.ok(
    resolved.startsWith(rootPrefix),
    `path must stay within repository root: ${targetPath}`,
  );
  return resolved;
}

function updateScoopManifest(releaseManifestPath = DEFAULT_RELEASE_MANIFEST, scoopManifestPath = SCOOP_MANIFEST) {
  const safeReleasePath = resolveInsideRepo(releaseManifestPath);
  const safeScoopPath = resolveInsideRepo(scoopManifestPath);
  const release = JSON.parse(fs.readFileSync(safeReleasePath, 'utf8'));
  const version = String(release.version || '').trim();
  const artifact = release.artifact || {};
  const file = String(artifact.file || '').trim();
  const sha256 = String(artifact.sha256 || '').trim().toLowerCase();

  assert.match(version, /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/, `invalid version: ${version}`);
  assert.ok(file.endsWith('.zip') && !file.includes('/') && !file.includes('\\'), `unexpected artifact file: ${file}`);
  assert.match(sha256, /^[0-9a-f]{64}$/, `invalid sha256: ${sha256}`);

  const manifest = JSON.parse(fs.readFileSync(safeScoopPath, 'utf8'));
  manifest.version = version;
  manifest.architecture = manifest.architecture || {};
  manifest.architecture['64bit'] = {
    url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${file}`,
    hash: sha256,
  };

  fs.writeFileSync(safeScoopPath, JSON.stringify(manifest, null, 4) + '\n', 'utf8');
  return { version, file, sha256, scoopManifestPath: safeScoopPath };
}

if (require.main === module) {
  const input = process.argv[2] ? resolveInsideRepo(process.argv[2]) : DEFAULT_RELEASE_MANIFEST;
  const result = updateScoopManifest(input);
  console.log(`Updated bucket/native-vscode.json to v${result.version}`);
}

module.exports = { updateScoopManifest, resolveInsideRepo };
