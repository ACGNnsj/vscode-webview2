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

function parseCoreVersion(value) {
  const parts = String(value || '').trim().split('-')[0].split('.');
  if (parts.length !== 3) return null;
  const nums = parts.map(part => (/^\d+$/.test(part) ? Number(part) : NaN));
  return nums.every(Number.isInteger) ? nums : null;
}

function compareCoreVersion(a, b) {
  const pa = parseCoreVersion(a);
  const pb = parseCoreVersion(b);
  if (!pa || !pb) return 0;
  const [aMaj, aMin, aPatch] = pa;
  const [bMaj, bMin, bPatch] = pb;
  if (aMaj !== bMaj) return aMaj - bMaj;
  if (aMin !== bMin) return aMin - bMin;
  return aPatch - bPatch;
}

function validateZipArtifact(artifact, label) {
  const file = String((artifact && artifact.file) || '').trim();
  const sha256 = String((artifact && artifact.sha256) || '').trim().toLowerCase();
  assert.ok(file.endsWith('.zip') && !file.includes('/') && !file.includes('\\'), `unexpected ${label} artifact file: ${file}`);
  assert.match(sha256, /^[0-9a-f]{64}$/, `invalid ${label} sha256: ${sha256}`);
  return { file, sha256 };
}

function updateScoopManifest(releaseManifestPath = DEFAULT_RELEASE_MANIFEST, scoopManifestPath = SCOOP_MANIFEST) {
  const release = JSON.parse(fs.readFileSync(releaseManifestPath, 'utf8'));
  const version = String(release.version || '').trim();
  assert.match(version, /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/, `invalid version: ${version}`);

  const x64 = validateZipArtifact((release.artifacts && release.artifacts['win32-x64']) || release.artifact, 'win32-x64');
  const arm64Raw = release.artifacts && release.artifacts['win32-arm64'];
  const arm64 = arm64Raw ? validateZipArtifact(arm64Raw, 'win32-arm64') : null;

  const manifest = JSON.parse(fs.readFileSync(scoopManifestPath, 'utf8'));
  const currentVersion = String(manifest.version || '').trim();
  if (parseCoreVersion(currentVersion) && compareCoreVersion(version, currentVersion) < 0) {
    return { version, file: x64.file, sha256: x64.sha256, skipped: true };
  }

  manifest.version = version;
  manifest.architecture = manifest.architecture || {};
  manifest.architecture['64bit'] = {
    url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${x64.file}`,
    hash: x64.sha256,
  };
  if (arm64) {
    manifest.architecture.arm64 = {
      url: `https://github.com/${REPO_SLUG}/releases/download/v${version}/${arm64.file}`,
      hash: arm64.sha256,
    };
    manifest.autoupdate = manifest.autoupdate || {};
    manifest.autoupdate.architecture = manifest.autoupdate.architecture || {};
    manifest.autoupdate.architecture.arm64 = {
      url: `https://github.com/${REPO_SLUG}/releases/download/v$version/native-vscode-$version-win32-arm64.zip`,
      hash: {
        url: `https://github.com/${REPO_SLUG}/releases/download/v$version/release-manifest.json`,
        jsonpath: "$.artifacts['win32-arm64'].sha256",
      },
    };
  }

  fs.writeFileSync(scoopManifestPath, JSON.stringify(manifest, null, 4) + '\n', 'utf8');
  return { version, file: x64.file, sha256: x64.sha256, arm64, skipped: false };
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
