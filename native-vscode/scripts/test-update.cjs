'use strict';
// Exercises the update helper against a local mock release server.

const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const script = path.join(__dirname, 'update.cjs');
const payload = Buffer.from('native-vscode release payload');
const digest = crypto.createHash('sha256').update(payload).digest('hex');
const winArm64Payload = Buffer.from('native-vscode win32-arm64 release payload');
const winArm64Digest = crypto.createHash('sha256').update(winArm64Payload).digest('hex');
const wslPayload = Buffer.from('linux server payload');
const wslDigest = crypto.createHash('sha256').update(wslPayload).digest('hex');
const wslFile = 'vscode-reh-linux-x64-abc.tar.gz';
const arm64Payload = Buffer.from('linux arm64 server payload');
const arm64Digest = crypto.createHash('sha256').update(arm64Payload).digest('hex');
const arm64File = 'vscode-reh-linux-arm64-abc.tar.gz';
const repo = 'mock/native-vscode';

// The helper runs in its own process so this one keeps serving the mock
// release server while the helper is exercised.
function run(args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [script, ...args], { cwd, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    child.on('error', reject);
    child.on('close', status => resolve({ status, stdout, stderr }));
  });
}

async function answer(result) {
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout);
}

async function main() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'native-vscode-update-'));
  const target = path.join(directory, 'artifact.zip');
  // The staging file carries a random name, so the test looks for
  // leftovers instead of a fixed path.
  const staging = () => fs.readdirSync(directory).filter(name => name.endsWith('.part'));
  const good = { version: '9.9.9', artifact: { file: 'native-vscode-9.9.9-win32-x64.zip', bytes: payload.length, sha256: digest } };
  let manifest = good;
  let base = '';
  let manifestUrl = '';
  const server = http.createServer((request, response) => {
    if (request.url.endsWith('/releases/latest')) {
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end(JSON.stringify({
        tag_name: 'v9.9.9',
        assets: [
          // The API digest is deliberately wrong: the manifest is the authority.
          { name: 'release-manifest.json', browser_download_url: manifestUrl, digest: 'sha256:' + 'b'.repeat(64), size: 1 },
          { name: 'native-vscode-9.9.9-win32-x64.zip', browser_download_url: base + '/artifact.zip' },
          { name: 'native-vscode-9.9.9-win32-arm64.zip', browser_download_url: base + '/artifact-arm64.zip' },
          { name: wslFile, browser_download_url: base + '/wsl.tar.gz' },
          { name: arm64File, browser_download_url: base + '/arm64.tar.gz' }
        ]
      }));
      return;
    }
    if (request.url === '/release-manifest.json') {
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end(typeof manifest === 'string' ? manifest : JSON.stringify(manifest));
      return;
    }
    if (request.url === '/redirect-manifest.json') {
      response.writeHead(302, { location: 'http://example.com/release-manifest.json' });
      response.end();
      return;
    }
    if (request.url === '/artifact.zip') {
      response.writeHead(200, { 'content-type': 'application/octet-stream' });
      response.end(payload);
      return;
    }
    if (request.url === '/artifact-arm64.zip') {
      response.writeHead(200, { 'content-type': 'application/octet-stream' });
      response.end(winArm64Payload);
      return;
    }
    if (request.url === '/wsl.tar.gz') {
      response.writeHead(200, { 'content-type': 'application/octet-stream' });
      response.end(wslPayload);
      return;
    }
    if (request.url === '/arm64.tar.gz') {
      response.writeHead(200, { 'content-type': 'application/octet-stream' });
      response.end(arm64Payload);
      return;
    }
    response.writeHead(404);
    response.end();
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  base = 'http://127.0.0.1:' + server.address().port;
  manifestUrl = base + '/release-manifest.json';
  try {
    const same = await answer(await run(['check', '--current', '9.9.9', '--platform', 'win32-x64', '--repo', repo, '--api-base', base], directory));
    assert.equal(same.update, false, 'the same version is not an update');

    const older = await answer(await run(['check', '--current', '9.9.8', '--platform', 'win32-x64', '--repo', repo, '--api-base', base], directory));
    assert.equal(older.update, true);
    assert.equal(older.version, '9.9.9');
    assert.equal(older.sha256, digest, 'the hash comes from the manifest');
    assert.equal(older.bytes, payload.length, 'the size comes from the manifest');
    assert.match(older.url, /artifact[.]zip$/);

    const newer = await answer(await run(['check', '--current', '10.0.0', '--platform', 'win32-x64', '--repo', repo, '--api-base', base], directory));
    assert.equal(newer.update, false, 'a newer local build is not an update');

    const offline = await run(['check', '--current', '9.9.8', '--platform', 'win32-x64', '--repo', repo, '--api-base', 'http://127.0.0.1:1'], directory);
    assert.notEqual(offline.status, 0, 'an offline check fails');
    assert.equal(offline.stdout, '', 'an offline check stays silent');

    // A redirect is followed only when every hop stays on the allowlist.
    manifestUrl = base + '/redirect-manifest.json';
    const redirected = await run(['check', '--current', '9.9.8', '--platform', 'win32-x64', '--repo', repo, '--api-base', base], directory);
    assert.notEqual(redirected.status, 0, 'a redirect off the allowlist fails');
    assert.match(redirected.stderr, /refusing to fetch example[.]com/);
    manifestUrl = base + '/release-manifest.json';

    manifest = 'not json';
    const broken = await run(['check', '--current', '9.9.8', '--platform', 'win32-x64', '--repo', repo, '--api-base', base], directory);
    assert.notEqual(broken.status, 0, 'a broken manifest fails');
    assert.equal(broken.stdout, '', 'a broken manifest stays silent');
    manifest = good;

    const downloaded = await run(['download', '--platform', 'win32-x64', '--repo', repo, '--api-base', base, '--out', 'artifact.zip'], directory);
    assert.equal(downloaded.status, 0, downloaded.stderr);
    const published = JSON.parse(downloaded.stdout);
    assert.equal(published.version, '9.9.9', 'the version comes from the manifest');
    assert.equal(published.artifact, good.artifact.file, 'the artifact name comes from the manifest');
    assert.match(published.url, /artifact[.]zip$/, 'the url comes from the release asset');
    assert.deepEqual(fs.readFileSync(target), payload);
    assert.deepEqual(staging(), [], 'the staging file is gone');

    fs.rmSync(target, { force: true });
    manifest = { version: good.version, artifact: { ...good.artifact, sha256: 'c'.repeat(64) } };
    const wrongHash = await run(['download', '--platform', 'win32-x64', '--repo', repo, '--api-base', base, '--out', 'artifact.zip'], directory);
    assert.notEqual(wrongHash.status, 0, 'a wrong hash fails');
    assert.deepEqual(staging(), [], 'the staging file is deleted');
    assert.equal(fs.existsSync(target), false, 'nothing is published');

    manifest = { version: good.version, artifact: { ...good.artifact, bytes: payload.length + 1 } };
    const wrongSize = await run(['download', '--platform', 'win32-x64', '--repo', repo, '--api-base', base, '--out', 'artifact.zip'], directory);
    assert.notEqual(wrongSize.status, 0, 'a wrong size fails');
    assert.deepEqual(staging(), [], 'the staging file is deleted');
    assert.equal(fs.existsSync(target), false, 'nothing is published');

    const folder = path.join(directory, 'folder');
    fs.mkdirSync(folder);
    const blocked = await run(['download', '--platform', 'win32-x64', '--repo', repo, '--api-base', base, '--out', 'folder'], directory);
    assert.notEqual(blocked.status, 0, 'an output that is a directory fails');
    assert.deepEqual(staging(), [], 'the staging file is deleted');

    const escaped = await run(['download', '--platform', 'win32-x64', '--repo', repo, '--api-base', base, '--out', '../escape.zip'], directory);
    assert.notEqual(escaped.status, 0, 'an output outside the directory fails');
    assert.equal(fs.existsSync(path.join(directory, '..', 'escape.zip')), false, 'nothing is written outside');

    // The Linux server payloads ride the same release as further entries:
    // old releases only carry wslServer, newer ones carry linuxServers.
    const upstream = 'e'.repeat(40);
    manifest = {
      version: good.version,
      artifact: good.artifact,
      upstream: { version: '1.151.1', commit: upstream },
      wslServer: { file: wslFile, bytes: wslPayload.length, sha256: wslDigest }
    };
    const wsl = await run(['wsl-server', '--repo', repo, '--api-base', base, '--upstream-commit', upstream, '--out', 'wsl.tar.gz'], directory);
    assert.equal(wsl.status, 0, wsl.stderr);
    const wslAnswer = JSON.parse(wsl.stdout);
    assert.equal(wslAnswer.sha256, wslDigest);
    assert.equal(wslAnswer.bytes, wslPayload.length);
    fs.rmSync(path.join(directory, 'wsl.tar.gz'), { force: true });
    // A legacy manifest without linuxServers cannot serve arm64.
    const legacyArm64 = await run(['wsl-server', '--arch', 'linux-arm64', '--repo', repo, '--api-base', base, '--upstream-commit', upstream, '--out', 'arm.tar.gz'], directory);
    assert.notEqual(legacyArm64.status, 0, 'arm64 is not in a legacy manifest');
    assert.match(legacyArm64.stderr, /linux-arm64.*VSCODE_LINUX_SERVER_TAR_ARM64/);
    assert.equal(
      legacyArm64.stderr.trim(),
      'this release carries no linux-arm64 Linux server payload; set VSCODE_LINUX_SERVER_TAR_ARM64',
      'the arm64 hint must not name the x64-only generic override'
    );
    // Both architectures from the new linuxServers map.
    manifest = {
      version: good.version,
      artifact: good.artifact,
      upstream: { version: '1.151.1', commit: upstream },
      linuxServers: {
        'linux-x64': { file: wslFile, bytes: wslPayload.length, sha256: wslDigest },
        'linux-arm64': { file: arm64File, bytes: arm64Payload.length, sha256: arm64Digest },
      },
      wslServer: { file: wslFile, bytes: wslPayload.length, sha256: wslDigest },
    };
    for (const [arch, expected, out] of [
      ['linux-x64', wslDigest, 'x64.tar.gz'],
      ['linux-arm64', arm64Digest, 'arm.tar.gz'],
    ]) {
      const answer = await run(['wsl-server', '--arch', arch, '--repo', repo, '--api-base', base, '--upstream-commit', upstream, '--out', out], directory);
      assert.equal(answer.status, 0, answer.stderr);
      assert.equal(JSON.parse(answer.stdout).sha256, expected);
      fs.rmSync(path.join(directory, out), { force: true });
    }
    const badArch = await run(['wsl-server', '--arch', 'linux-armv7l', '--repo', repo, '--api-base', base, '--upstream-commit', upstream], directory);
    assert.notEqual(badArch.status, 0, 'an unsupported arch fails');
    // A release built from another upstream commit would install a mismatched server.
    const mismatch = await run(['wsl-server', '--repo', repo, '--api-base', base, '--upstream-commit', 'f'.repeat(40), '--out', 'wsl.tar.gz'], directory);
    assert.notEqual(mismatch.status, 0, 'a different upstream commit fails');
    assert.match(mismatch.stderr, /different vscode commit/);
    manifest = { version: good.version, artifact: good.artifact };
    const missing = await run(['wsl-server', '--repo', repo, '--api-base', base, '--upstream-commit', upstream, '--out', 'wsl.tar.gz'], directory);
    assert.notEqual(missing.status, 0, 'a release without the WSL payload fails');
    assert.match(missing.stderr, /VSCODE_WSL_SERVER_TAR/);

    // Windows ARM64 host updates: fail cleanly on x64-only manifests and pick
    // the win32-arm64 entry when present in manifest.artifacts.
    const arm64Missing = await run(['check', '--current', '9.9.8', '--platform', 'win32-arm64', '--repo', repo, '--api-base', base], directory);
    assert.notEqual(arm64Missing.status, 0, 'arm64 check must fail on x64-only manifest');
    assert.match(arm64Missing.stderr, /win32-arm64/);
    manifest = {
      version: good.version,
      artifact: good.artifact,
      artifacts: {
        'win32-x64': good.artifact,
        'win32-arm64': { file: 'native-vscode-9.9.9-win32-arm64.zip', bytes: winArm64Payload.length, sha256: winArm64Digest },
      },
    };
    const arm64Check = await answer(await run(['check', '--current', '9.9.8', '--platform', 'win32-arm64', '--repo', repo, '--api-base', base], directory));
    assert.equal(arm64Check.update, true);
    assert.equal(arm64Check.sha256, winArm64Digest);
    assert.match(arm64Check.url, /artifact-arm64[.]zip$/);
    const arm64Dl = await answer(await run(['download', '--current', '9.9.8', '--platform', 'win32-arm64', '--repo', repo, '--api-base', base, '--out', 'arm64.zip'], directory));
    assert.equal(arm64Dl.sha256, winArm64Digest);
    assert.equal(arm64Dl.bytes, winArm64Payload.length);
    assert.equal(arm64Dl.artifact, 'native-vscode-9.9.9-win32-arm64.zip');
    fs.rmSync(path.join(directory, 'arm64.zip'), { force: true });
  } finally {
    server.close();
    fs.rmSync(directory, { recursive: true, force: true });
  }
  console.log('Update check, manifest authority and fail-closed download checks passed');
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});