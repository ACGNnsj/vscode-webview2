'use strict';
// Checks the published release manifest and, on request, downloads the matching
// artifact with a fail-closed size and SHA-256 verification.
//
// The GitHub Releases API only locates the latest release; the version, size
// and hash always come from the release manifest itself.

const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { Readable, Transform } = require('node:stream');
const { pipeline } = require('node:stream/promises');

const REPO = 'ACGNnsj/vscode-webview2';
const API = 'https://api.github.com';
const MANIFEST = 'release-manifest.json';
const TIMEOUT = 10000;
// The artifact is hundreds of megabytes, so the download gets its own budget.
const DOWNLOAD_TIMEOUT = 30 * 60 * 1000;
// Only the release API and the assets it points at may be fetched.
const ALLOWED_HOSTS = new Set([
  'api.github.com',
  'github.com',
  'objects.githubusercontent.com',
  'release-assets.githubusercontent.com'
]);
// The mock release server used by the test is loopback; it is trusted only
// because the API base itself points there.
function allowedHost(hostname, options) {
  if (ALLOWED_HOSTS.has(hostname)) return true;
  try { return hostname === '127.0.0.1' && new URL(options.api).hostname === '127.0.0.1'; }
  catch { return false; }
}

function defaultHostPlatform() {
  return process.arch === 'arm64' ? 'win32-arm64' : 'win32-x64';
}

function parseArgs(argv) {
  const options = { command: argv[0], repo: process.env.VSCODE_UPDATE_REPO || REPO, api: process.env.VSCODE_UPDATE_API_BASE || API, current: '', upstreamCommit: '', out: '', arch: 'linux-x64', platform: defaultHostPlatform() };
  for (let index = 1; index < argv.length; index++) {
    const flag = argv[index];
    const value = argv[index + 1];
    if (value === undefined) throw new Error('missing value for ' + flag);
    if (flag === '--repo') { options.repo = value; index++; }
    else if (flag === '--api-base') { options.api = value; index++; }
    else if (flag === '--current') { options.current = value; index++; }
    else if (flag === '--upstream-commit') { options.upstreamCommit = value; index++; }
    else if (flag === '--out') { options.out = value; index++; }
    else if (flag === '--arch') {
      if (value !== 'linux-x64' && value !== 'linux-arm64') {
        throw new Error('unsupported Linux server architecture: ' + value + ' (expected linux-x64 or linux-arm64)');
      }
      options.arch = value;
      index++;
    }
    else if (flag === '--platform') {
      if (value !== 'win32-x64' && value !== 'win32-arm64') {
        throw new Error('unsupported Windows host platform: ' + value + ' (expected win32-x64 or win32-arm64)');
      }
      options.platform = value;
      index++;
    }
    else throw new Error('unknown option: ' + flag);
  }
  if (!options.command) throw new Error('usage: update.cjs <check|download|wsl-server> [options]');
  return options;
}

// Transient network failures get a few attempts; deterministic errors (a bad
// manifest, a refused host, a hash mismatch) surface after the first one.
async function retrying(attempt, tries = 3) {
  for (let index = 1; ; index++) {
    try {
      return await attempt();
    } catch (error) {
      if (index >= tries || !error.transient) throw error;
      await new Promise(resolve => setTimeout(resolve, 250 * index));
    }
  }
}

function transient(message) {
  const error = new Error(message);
  error.transient = true;
  return error;
}

// Follows redirects by hand so every hop is checked against the allowlist.
async function fetchAllowed(url, init, options) {
  let target = new URL(url);
  for (let hop = 0; hop < 5; hop++) {
    if (!allowedHost(target.hostname, options)) throw new Error('refusing to fetch ' + target.hostname);
    const response = await fetch(target, { ...init, redirect: 'manual' });
    if (![301, 302, 303, 307, 308].includes(response.status)) return response;
    const location = response.headers.get('location');
    if (!location) return response;
    await response.body?.cancel().catch(() => {});
    target = new URL(location, target);
  }
  throw new Error('too many redirects');
}

async function fetchJson(url, options) {
  const response = await retrying(async () => {
    let response;
    try {
      response = await fetchAllowed(url, {
        headers: { Accept: 'application/vnd.github+json', 'User-Agent': 'native-vscode-update' },
        signal: AbortSignal.timeout(TIMEOUT)
      }, options);
    } catch (error) {
      // A refused host or a malformed URL is deterministic; a network error is not.
      if (!/refusing to fetch|too many redirects/.test(error.message)) error.transient = true;
      throw error;
    }
    if (response.status >= 500 || response.status === 429) throw transient('request failed with status ' + response.status);
    if (!response.ok) throw new Error('request failed with status ' + response.status);
    return response;
  });
  return response.json();
}

async function latestRelease(options) {
  return fetchJson(options.api + '/repos/' + options.repo + '/releases/latest', options);
}

function selectArtifact(manifest, platform) {
  const target = platform || defaultHostPlatform();
  const entry = target === 'win32-arm64'
    ? manifest?.artifacts?.['win32-arm64']
    : (manifest?.artifacts?.['win32-x64'] || manifest?.artifact);
  if (!entry || typeof entry !== 'object') {
    throw new Error('manifest has no ' + target + ' artifact');
  }
  if (!/^[0-9a-f]{64}$/.test(String(entry.sha256))) throw new Error('manifest has no artifact sha256');
  if (!Number.isSafeInteger(entry.bytes) || entry.bytes <= 0) throw new Error('manifest has no artifact size');
  return entry;
}

async function readManifest(release, options) {
  const asset = (release.assets || []).find(item => item.name === MANIFEST);
  if (!asset) throw new Error('release has no ' + MANIFEST);
  const manifest = await fetchJson(asset.browser_download_url, options);
  if (!manifest || typeof manifest.version !== 'string' || !manifest.version) throw new Error('manifest has no version');
  // Validate the default artifact (or target platform artifact for check/download).
  const checkPlatform = options.command === 'wsl-server' ? 'win32-x64' : options.platform;
  selectArtifact(manifest, checkPlatform);
  return manifest;
}

// A newer release has the higher version; pre-release suffixes are ignored.
function compareVersions(left, right) {
  const parts = value => String(value).split('-')[0].split('.').map(part => Number.parseInt(part, 10) || 0);
  const a = parts(left);
  const b = parts(right);
  for (let index = 0; index < Math.max(a.length, b.length); index++) {
    const difference = (a[index] || 0) - (b[index] || 0);
    if (difference !== 0) return difference;
  }
  return 0;
}

async function check(options) {
  const release = await latestRelease(options);
  const manifest = await readManifest(release, options);
  const artifact = selectArtifact(manifest, options.platform);
  const asset = (release.assets || []).find(item => item.name === artifact.file);
  const result = {
    update: compareVersions(manifest.version, options.current) > 0,
    version: manifest.version,
    sha256: artifact.sha256,
    bytes: artifact.bytes,
    url: asset ? asset.browser_download_url : ''
  };
  process.stdout.write(JSON.stringify(result));
  return result;
}

// Downloads one manifest entry (file/bytes/sha256) and prints the same JSON
// shape for every artifact, so one host-side parser covers them all.
async function downloadEntry(meta, asset, options, out, manifest) {
  // The artifact lands in the current directory. A name that tries to leave
  // it is refused before anything is written.
  const base = path.resolve(process.cwd()) + path.sep;
  const target = path.resolve(base, String(out || meta.file || ''));
  if (!target.startsWith(base)) {
    throw new Error('the output must stay inside ' + base);
  }
  await retrying(async () => {
    // Every attempt stages under its own name, so two runs cannot publish
    // bytes they did not hash.
    const part = target + '.' + crypto.randomBytes(8).toString('hex') + '.part';
    try {
      let response;
      try {
        response = await fetchAllowed(asset.browser_download_url, { signal: AbortSignal.timeout(DOWNLOAD_TIMEOUT) }, options);
      } catch (error) {
        if (!/refusing to fetch|too many redirects/.test(error.message)) error.transient = true;
        throw error;
      }
      if (response.status >= 500 || response.status === 429) throw transient('download failed with status ' + response.status);
      if (!response.ok) throw new Error('download failed with status ' + response.status);
      const digest = crypto.createHash('sha256');
      let bytes = 0;
      const counter = new Transform({
        transform(chunk, encoding, callback) {
          bytes += chunk.length;
          // Stop at the published size instead of accepting unbounded bytes.
          if (bytes > meta.bytes) {
            callback(new Error('download exceeds the manifest size'));
            return;
          }
          digest.update(chunk);
          callback(null, chunk);
        }
      });
      await pipeline(Readable.fromWeb(response.body), counter, fs.createWriteStream(part)).catch(error => {
        // A connection closed mid-body surfaces as TypeError("terminated")
        // with the socket error in cause.
        const code = error.code || error.cause?.code;
        if (['ECONNRESET', 'ECONNREFUSED', 'ETIMEDOUT', 'EAI_AGAIN', 'UND_ERR_SOCKET', 'UND_ERR_CONNECT_TIMEOUT'].includes(code)
          || error.name === 'AbortError' || /^terminated$/i.test(error.message)) {
          error.transient = true;
        }
        throw error;
      });
      const hash = digest.digest('hex');
      if (bytes !== meta.bytes || hash !== meta.sha256) {
        // Fail closed: the artifact is rejected, so nothing is published.
        throw new Error('verification failed: ' + bytes + ' of ' + meta.bytes + ' bytes, sha256 ' + hash);
      }
      fs.renameSync(part, target);
      process.stdout.write(JSON.stringify({ file: target, bytes, sha256: hash, artifact: meta.file, version: manifest.version, url: asset.browser_download_url }));
    } finally {
      // The staging file never survives this attempt, not even when the
      // publication fails.
      fs.rmSync(part, { force: true });
    }
  });
}

async function download(options) {
  const release = await latestRelease(options);
  const manifest = await readManifest(release, options);
  const artifact = selectArtifact(manifest, options.platform);
  const asset = (release.assets || []).find(item => item.name === artifact.file);
  if (!asset) throw new Error('release has no ' + artifact.file);
  await downloadEntry(artifact, asset, options, options.out, manifest);
}

// The Linux vscode-server payload WSL and SSH windows run (the manifest
// carries one entry per architecture; older releases only have wslServer).
async function wslServer(options) {
  const arch = options.arch || 'linux-x64';
  const envHint = arch === 'linux-arm64'
    ? 'VSCODE_LINUX_SERVER_TAR_ARM64'
    : 'VSCODE_LINUX_SERVER_TAR_X64, VSCODE_WSL_SERVER_TAR or VSCODE_LINUX_SERVER_TAR';
  const release = await latestRelease(options);
  const manifest = await readManifest(release, options);
  const meta = arch === 'linux-arm64'
    ? manifest.linuxServers?.['linux-arm64']
    : (manifest.linuxServers?.['linux-x64'] || manifest.wslServer);
  if (!meta || !/^[0-9a-f]{64}$/.test(String(meta.sha256)) ||
      !Number.isSafeInteger(meta.bytes) || meta.bytes <= 0 || typeof meta.file !== 'string') {
    throw new Error('this release carries no ' + arch + ' Linux server payload; set ' + envHint);
  }
  // The Linux server must be the same build as the host's bundled one: an
  // older host downloading the latest release would install a mismatched
  // server under its own commit path.
  if (!options.upstreamCommit || manifest.upstream?.commit !== options.upstreamCommit) {
    throw new Error('the latest release bundles a different vscode commit; set ' + envHint);
  }
  const asset = (release.assets || []).find(item => item.name === meta.file);
  if (!asset) throw new Error('release has no ' + meta.file);
  await downloadEntry(meta, asset, options, options.out, manifest);
}

async function main(argv) {
  const options = parseArgs(argv);
  if (options.command === 'check') return check(options);
  if (options.command === 'download') return download(options);
  if (options.command === 'wsl-server') return wslServer(options);
  throw new Error('unknown command: ' + options.command);
}

if (require.main === module) {
  main(process.argv.slice(2)).catch(error => {
    console.error(error.message);
    process.exitCode = 1;
  });
}

module.exports = { compareVersions, parseArgs, selectArtifact, wslServer, main };
