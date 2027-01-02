#!/usr/bin/env node
// generate-winget-manifest.cjs
// Generates the 4-file WinGet 1.28.0 manifest set for ACGNnsj.NativeVSCode.
// Usage:
//   node native-vscode/scripts/generate-winget-manifest.cjs \
//     --version 0.4.3 \
//     --setup-exe native-vscode/release/native-vscode-0.4.3-win32-x64-setup.exe \
//     [--release-date 2026-12-27] \
//     [--out-dir native-vscode/release/winget]
// Or pass --setup-sha256 <64-hex> directly instead of --setup-exe.
'use strict';

const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');

const REPO_ROOT = path.resolve(__dirname, '../..');
const REPO_URL = 'https://github.com/ACGNnsj/vscode-webview2';
const PACKAGE_ID = 'ACGNnsj.NativeVSCode';
const PRODUCT_CODE = '{7B0E4A52-6C9D-4E1B-9A3F-2D8C5F1E0B64}_is1';
const MANIFEST_VERSION = '1.28.0';

const ALLOWED_FLAGS = new Set(['version', 'setup-exe', 'setup-sha256', 'arm64-setup-exe', 'arm64-setup-sha256', 'release-date', 'out-dir']);

function parseArgs(argv) {
  const opts = new Map();
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (!arg.startsWith('--')) continue;
    const key = arg.slice(2);
    assert.ok(ALLOWED_FLAGS.has(key), `unknown flag: --${key}`);
    const value = argv[i + 1];
    assert.ok(value !== undefined && !value.startsWith('--'), `missing value for --${key}`);
    opts.set(key, value);
    i += 1;
  }
  return opts;
}

function sha256File(filePath) {
  const hash = crypto.createHash('sha256');
  const fd = fs.openSync(filePath, 'r');
  try {
    const buf = Buffer.allocUnsafe(1024 * 1024);
    let bytesRead = 0;
    while ((bytesRead = fs.readSync(fd, buf, 0, buf.length, null)) > 0) {
      hash.update(bytesRead === buf.length ? buf : buf.subarray(0, bytesRead));
    }
  } finally {
    fs.closeSync(fd);
  }
  return hash.digest('hex').toUpperCase();
}

function renderManifests({ version, setupSha256, arm64SetupSha256, releaseDate }) {
  assert.match(version, /^\d+\.\d+\.\d+$/, `invalid release version: ${version}`);
  const sha = String(setupSha256 || '').trim().toUpperCase();
  assert.match(sha, /^[0-9A-F]{64}$/, `invalid setup sha256: ${sha}`);
  const arm64Sha = arm64SetupSha256 ? String(arm64SetupSha256).trim().toUpperCase() : '';
  if (arm64Sha) {
    assert.match(arm64Sha, /^[0-9A-F]{64}$/, `invalid arm64 setup sha256: ${arm64Sha}`);
  }
  assert.match(releaseDate, /^\d{4}-\d{2}-\d{2}$/, `invalid release date: ${releaseDate}`);

  const installerUrl = `${REPO_URL}/releases/download/v${version}/native-vscode-${version}-win32-x64-setup.exe`;
  const arm64InstallerUrl = `${REPO_URL}/releases/download/v${version}/native-vscode-${version}-win32-arm64-setup.exe`;
  const arm64InstallerLines = arm64Sha
    ? [
      `- Architecture: arm64`,
      `  InstallerUrl: ${arm64InstallerUrl}`,
      `  InstallerSha256: ${arm64Sha}`,
    ]
    : [];

  return {
    [`${PACKAGE_ID}.yaml`]: [
      `# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.${MANIFEST_VERSION}.schema.json`,
      `PackageIdentifier: ${PACKAGE_ID}`,
      `PackageVersion: ${version}`,
      `DefaultLocale: en-US`,
      `ManifestType: version`,
      `ManifestVersion: ${MANIFEST_VERSION}`,
      '',
    ].join('\n'),

    [`${PACKAGE_ID}.installer.yaml`]: [
      `# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.${MANIFEST_VERSION}.schema.json`,
      `PackageIdentifier: ${PACKAGE_ID}`,
      `PackageVersion: ${version}`,
      `InstallerLocale: en-US`,
      `InstallerType: inno`,
      `Scope: user`,
      `InstallModes:`,
      `- interactive`,
      `- silent`,
      `- silentWithProgress`,
      `InstallerSwitches:`,
      `  Silent: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART`,
      `  SilentWithProgress: /SILENT /SUPPRESSMSGBOXES /NORESTART`,
      `  Custom: /WINGET`,
      `UpgradeBehavior: install`,
      `Commands:`,
      `- native-vscode`,
      `ProductCode: '${PRODUCT_CODE}'`,
      `ReleaseDate: ${releaseDate}`,
      `AppsAndFeaturesEntries:`,
      `- DisplayName: native-vscode`,
      `  Publisher: ACGNnsj`,
      `  ProductCode: '${PRODUCT_CODE}'`,
      `  InstallerType: inno`,
      `Installers:`,
      `- Architecture: x64`,
      `  InstallerUrl: ${installerUrl}`,
      `  InstallerSha256: ${sha}`,
      ...arm64InstallerLines,
      `ManifestType: installer`,
      `ManifestVersion: ${MANIFEST_VERSION}`,
      '',
    ].join('\n'),

    [`${PACKAGE_ID}.locale.en-US.yaml`]: [
      `# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.${MANIFEST_VERSION}.schema.json`,
      `PackageIdentifier: ${PACKAGE_ID}`,
      `PackageVersion: ${version}`,
      `PackageLocale: en-US`,
      `Publisher: ACGNnsj`,
      `PublisherUrl: ${REPO_URL}`,
      `PublisherSupportUrl: ${REPO_URL}/issues`,
      `PackageName: Native VS Code`,
      `PackageUrl: ${REPO_URL}`,
      `License: MIT`,
      `LicenseUrl: ${REPO_URL}/blob/master/LICENSE`,
      `ShortDescription: Native Windows desktop host for the official VS Code Web Workbench powered by Rust and WebView2.`,
      `Tags:`,
      `- code`,
      `- editor`,
      `- ide`,
      `- vscode`,
      `- webview2`,
      `ReleaseNotesUrl: ${REPO_URL}/releases/tag/v${version}`,
      `ManifestType: defaultLocale`,
      `ManifestVersion: ${MANIFEST_VERSION}`,
      '',
    ].join('\n'),

    [`${PACKAGE_ID}.locale.zh-CN.yaml`]: [
      `# yaml-language-server: $schema=https://aka.ms/winget-manifest.locale.${MANIFEST_VERSION}.schema.json`,
      `PackageIdentifier: ${PACKAGE_ID}`,
      `PackageVersion: ${version}`,
      `PackageLocale: zh-CN`,
      `Publisher: ACGNnsj`,
      `PackageName: Native VS Code`,
      `ShortDescription: 基于 Rust 与 WebView2 的官方 VS Code Web Workbench 原生 Windows 桌面宿主。`,
      `ManifestType: locale`,
      `ManifestVersion: ${MANIFEST_VERSION}`,
      '',
    ].join('\n'),
  };
}

function generateWingetManifests({ version, setupSha256, arm64SetupSha256, releaseDate, outDir }) {
  const files = renderManifests({ version, setupSha256, arm64SetupSha256, releaseDate });
  const targetDir = path.join(outDir, 'manifests', 'a', 'ACGNnsj', 'NativeVSCode', version);
  fs.mkdirSync(targetDir, { recursive: true });
  const written = [];
  for (const [name, content] of Object.entries(files)) {
    const fullPath = path.join(targetDir, name);
    fs.writeFileSync(fullPath, content, 'utf8');
    written.push(fullPath);
  }
  return { version, targetDir, files: written };
}

if (require.main === module) {
  const opts = parseArgs(process.argv.slice(2));
  const version = opts.get('version') || (() => {
    const manifestPath = path.join(REPO_ROOT, 'native-vscode/release/release-manifest.json');
    return JSON.parse(fs.readFileSync(manifestPath, 'utf8')).version;
  })();
  const setupSha256 = opts.get('setup-sha256') || (() => {
    const setupExe = opts.get('setup-exe')
      ? path.resolve(opts.get('setup-exe'))
      : path.join(REPO_ROOT, 'native-vscode/release', `native-vscode-${version}-win32-x64-setup.exe`);
    return sha256File(setupExe);
  })();
  const arm64SetupSha256 = opts.get('arm64-setup-sha256') || (() => {
    const explicit = opts.get('arm64-setup-exe');
    if (explicit) return sha256File(path.resolve(explicit));
    const defaultArm64Exe = path.join(REPO_ROOT, 'native-vscode/release', `native-vscode-${version}-win32-arm64-setup.exe`);
    try {
      return sha256File(defaultArm64Exe);
    } catch (error) {
      if (error && error.code === 'ENOENT') return '';
      throw error;
    }
  })();
  const releaseDate = opts.get('release-date') || new Date().toISOString().slice(0, 10);
  const outDir = opts.get('out-dir')
    ? path.resolve(opts.get('out-dir'))
    : path.join(REPO_ROOT, 'native-vscode/release/winget');

  const result = generateWingetManifests({ version, setupSha256, arm64SetupSha256, releaseDate, outDir });
  console.log(JSON.stringify(result, null, 2));
}

module.exports = { renderManifests, generateWingetManifests, sha256File };
