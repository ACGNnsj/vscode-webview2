'use strict';
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { runInNewContext } = require('node:vm');
const { webcrypto: crypto } = require('node:crypto');

async function main() {
  const origin = 'http://localhost:12345';
  const workerOrigin = 'http://v--abc.localhost:12345';
  const channel = 'native-io-test';
  const root = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/workspace' };
  // The page configuration is mutable so the remote-window behavior can be
  // checked after the local one.
  const pageConfig = { folderUri: root };
  const source = readFileSync(require.resolve('./native-io.js'), 'utf8')
    .replaceAll('__NATIVE_IO_ORIGIN__', origin)
    .replaceAll('__NATIVE_IO_CHANNEL__', channel)
    .replaceAll('__NATIVE_IO_ROOTS__', JSON.stringify([{ index: 0, path: '/d:/workspace' }]));
  const frameUrl = workerOrigin + '/static/build/out/vs/workbench/services/extensions/worker/webWorkerExtensionHostIframe.html?parentOrigin=' + encodeURIComponent(origin);
  const listeners = [{}, {}];
  const documentListeners = {};
  let overlayDisposed = false;
  const overlay = { dispatchEvent(event) { if (event.type === 'dragend') overlayDisposed = true; } };
  const send = (index, data, source, origin) => listeners[index].message?.({ data, source, origin, stopImmediatePropagation() {} });
  const top = { postMessage(data, target) { assert.equal(target, origin); send(0, data, frame, workerOrigin); } };
  const frame = { Worker: class { constructor() {} }, postMessage(data, target) { assert.equal(target, workerOrigin); send(1, data, top, origin); } };
  top.top = top;
  frame.top = top;
  const channels = [];
  const makeContext = (href, extra) => ({
    location: new URL(href), URL, Uint8Array, ArrayBuffer, DataView, TextEncoder, Blob, crypto, AbortSignal,
    setTimeout, clearTimeout, BroadcastChannel: class {
      constructor(name) { this.key = new URL(href).origin + '/' + name; channels.push(this); }
      postMessage(data) { for (const other of channels) if (other !== this && other.key === this.key) queueMicrotask(() => other.onmessage?.({ data })); }
      close() { this.onmessage = null; }
    }, ...extra
  });
  const bytes = new Uint8Array([0, 255, 128, 65]);
  const calls = [], delegated = [], events = [], opened = [], warnings = [], pickerCalls = [], openOptions = [], waitDone = [], tabListeners = [], rootUpdates = [], rootListeners = [];
  const workspaceFolders = [{ uri: { path: '/d:/workspace' } }];
  const workspaceDirs = new Set(), workspaceFiles = new Map();
  const tabGroups = { all: [], onDidChangeTabs(listener) { tabListeners.push(listener); return { dispose() { /* mock */ } }; } };
  const saveCalls = [], saveResults = [], revealed = [], hostLogActions = [], devContainerActions = [], registered = [], updateRequests = [], secretCalls = [], wslOpened = [], sshOpened = [], localOpened = [], containerOpened = [];
  const pickerResults = [], folderResults = [];
  const webviewListeners = {};
  const manualReads = new Map(), controls = [], timers = new Map();
  let released = 0, chunkedId, nextTimer = 1;
  const fakeSetTimeout = (fn, ms) => { const id = nextTimer++; timers.set(id, { fn, ms }); return id; };
  const fakeClearTimeout = id => timers.delete(id);
  top.chrome = { webview: {
    addEventListener(name, fn) { webviewListeners[name] = fn; },
    postMessage(data) {
      assert.equal(typeof data, 'string');
      data = JSON.parse(data);
      assert.equal(data.channel, channel);
      if (data.kind === 'native-io-save-file') {
        saveCalls.push(data);
        webviewListeners.message({ data: { kind: 'native-io-save-file-result', channel, id: data.id, resource: saveResults.shift() } });
        return;
      }
      if (data.kind === 'native-io-reveal') { revealed.push(data.path); return; }
      if (data.kind === 'native-io-open-host-log' || data.kind === 'native-io-open-logs-folder' || data.kind === 'native-io-open-ssh-config') { hostLogActions.push(data.kind); return; }
      if (data.kind === 'native-io-reopen-devcontainer' || data.kind === 'native-io-rebuild-devcontainer' || data.kind === 'native-io-reopen-locally') { devContainerActions.push(data.kind); return; }
      if (data.kind === 'native-io-wait-done') { waitDone.push(data.id); return; }
      if (data.kind === 'native-io-roots') {
        rootUpdates.push(data.roots);
        // The router switches only after this acknowledgement.
        webviewListeners.message({ data: { kind: 'native-io-roots-result', channel, id: data.id, ok: true } });
        return;
      }
      if (data.kind === 'native-io-update-download' || data.kind === 'native-io-update-check' || data.kind === 'native-io-update-apply') { updateRequests.push(data.kind); return; }
      if (data.kind === 'native-io-wsl-list') {
        webviewListeners.message({ data: { kind: 'native-io-wsl-list-result', channel, id: data.id, distros: ['Ubuntu-26.04', 'Debian'] } });
        return;
      }
      if (data.kind === 'native-io-open-wsl') { wslOpened.push(data); return; }
      if (data.kind === 'native-io-ssh-list') {
        webviewListeners.message({ data: { kind: 'native-io-ssh-list-result', channel, id: data.id, hosts: ['user@example.com'] } });
        return;
      }
      if (data.kind === 'native-io-open-ssh') { sshOpened.push(data); return; }
      if (data.kind === 'native-io-open-local') { localOpened.push(data); return; }
      if (data.kind === 'native-io-open-container') { containerOpened.push(data); return; }
      if (data.kind === 'native-io-open-files') {
        pickerCalls.push(data);
        webviewListeners.message({ data: { kind: 'native-io-open-files-result', channel, id: data.id, resources: pickerResults.shift() } });
        return;
      }
      if (data.kind === 'native-io-open-folder') {
        webviewListeners.message({ data: { kind: 'native-io-open-folder-result', channel, id: data.id, path: folderResults.shift() } });
        return;
      }
      if (data.kind.startsWith('native-io-secret-')) {
        secretCalls.push(data);
        webviewListeners.message({ data: { kind: 'native-io-secret-result', channel, id: data.id, value: 'stored', keys: ['a'] } });
        return;
      }
      if (data.kind === 'native-io-read-next') {
        controls.push(data);
        if (data.id !== chunkedId) return;
        assert.equal(data.offset, 2);
        const buffer = Uint8Array.from([3, 4]).buffer;
        webviewListeners.sharedbufferreceived({ additionalData: { kind: 'native-io-read', channel, id: data.id, offset: 2, size: 4, done: true }, getBuffer: () => buffer });
        return;
      }
      if (data.kind === 'native-io-read-cancel') { controls.push(data); return; }
      assert.equal(data.kind, 'native-io-read');
      if (data.path === 'chunked.bin') {
        chunkedId = data.id;
        const buffer = Uint8Array.from([1, 2]).buffer;
        webviewListeners.sharedbufferreceived({ additionalData: { kind: 'native-io-read', channel, id: data.id, offset: 0, size: 4, done: false }, getBuffer: () => buffer });
        return;
      }
      if (data.path.startsWith('chunk/')) { manualReads.set(data.path, data.id); return; }
      const buffer = new ArrayBuffer(65537);
      new Uint8Array(buffer)[65536] = 255;
      webviewListeners.sharedbufferreceived({ additionalData: { ...data, offset: 0, size: 65537, done: true }, getBuffer: () => buffer });
    },
    postMessageWithAdditionalObjects(data, files) { assert.equal(typeof data, 'string'); assert.equal(files.length, 1); },
    releaseBuffer(buffer) { ++released; new Uint8Array(buffer).fill(0); }
  } };
  const sandbox = makeContext(origin, {
    window: top, parent: top, addEventListener: (name, fn) => listeners[0][name] = fn,
    setTimeout: fakeSetTimeout, clearTimeout: fakeClearTimeout,
    DragEvent: class { constructor(type, options) { this.type = type; Object.assign(this, options); } },
    document: { addEventListener(name, fn) { documentListeners[name] = fn; }, querySelectorAll: () => [{ contentWindow: frame, src: frameUrl }],
      getElementById(id) { if (id === 'monaco-workbench-editor-drop-overlay') return overlay; assert.equal(id, 'vscode-workbench-web-configuration'); return { getAttribute: () => JSON.stringify(pageConfig) }; } },
    async fetch(url, opts) {
      assert.equal(url, 'http://nativeio.localhost/io/' + channel);
      assert.equal(opts.method, 'POST');
      if (opts.body instanceof Blob) {
        const wire = await opts.body.arrayBuffer();
        const len = new DataView(wire).getUint32(0, true);
        calls.push(JSON.parse(new TextDecoder().decode(new Uint8Array(wire, 4, len))));
        assert.deepEqual(new Uint8Array(wire, 4 + len), bytes);
        return new Response('true');
      }
      const request = JSON.parse(opts.body);
      calls.push(request);
      if (request.op === 'wsl-list') return new Response(JSON.stringify({ distros: ['Ubuntu-26.04', 'Debian'] }));
      if (request.op === 'ssh-list') return new Response(JSON.stringify({ hosts: ['user@example.com'] }));
      if (request.op === 'ssh-remove-host') return new Response(JSON.stringify({ host: request.host }));
      if (request.op === 'ssh-read-pubkey') return new Response(JSON.stringify({ name: 'id_ed25519.pub', key: 'ssh-ed25519 AAAAC3NzaC1 sample@host' }));
      if (request.op === 'container-list' || request.op === 'container-list-all') {
        return new Response(JSON.stringify({
          containers: [
            { id: 'aaa111', name: 'web-running', image: 'node:22', status: 'Up 2 hours' },
            { id: 'bbb222', name: 'db-stopped', image: 'postgres:16', status: 'Exited (0) 5 minutes ago' }
          ]
        }));
      }
      if (request.op === 'container-stop' || request.op === 'container-remove' || request.op === 'container-start') {
        return new Response(JSON.stringify({ container: request.container }));
      }
      if (request.op === 'container-logs') {
        return new Response(JSON.stringify({ container: request.container, logs: 'line-1\nline-2' }));
      }
      if (request.op === 'recent-workspaces-list') {
        return new Response(JSON.stringify({
          entries: [
            { kind: 'local', path: 'D:\\work\\app', label: 'app', exists: true },
            { kind: 'ssh', host: 'prod', path: '/srv/web', label: 'web', exists: true }
          ]
        }));
      }
      if (request.op === 'recent-workspaces-remove') {
        return new Response(JSON.stringify({ entries: [] }));
      }
      if (request.op === 'recent-workspaces-clear') {
        return new Response(JSON.stringify({ removed: request.missingOnly ? 1 : 2, entries: [] }));
      }
      if (request.op === 'terminal-info') {
        return new Response(JSON.stringify({
          key: 'term-key',
          defaultShell: 'pwsh',
          shells: [
            { id: 'pwsh', label: 'PowerShell 7', executable: 'pwsh.exe', custom: false },
            { id: 'custom-bash', label: 'Custom Bash', executable: 'bash.exe', custom: true }
          ]
        }));
      }
      if (request.op === 'terminal-set-default') {
        return new Response(JSON.stringify({ defaultShell: request.shell }));
      }
      if (request.op === 'terminal-profiles-path') {
        return new Response(JSON.stringify({ path: 'D:\\data\\local-terminal-profiles.json' }));
      }
      if (request.path === '../outside') return new Response('denied', { status: 403 });
      if (request.path === 'missing') return new Response('missing', { status: 200, headers: { 'native-io-status': '404' } });
      if (request.path === 'large.bin' || request.path === 'chunked.bin' || request.path.startsWith('chunk/')) return new Response(null, { status: 204 });
      const value = request.op === 'stat' ? { type: 1, ctime: 2, mtime: 3, size: 4 }
        : request.op === 'readdir' ? [['test.bin', 1]] : true;
      return new Response(request.op === 'read' ? bytes : JSON.stringify(value));
    }
  });
  runInNewContext(source, sandbox);
  runInNewContext(source, makeContext(frameUrl, { window: frame, parent: top, addEventListener: (name, fn) => listeners[1][name] = fn }));
  // The frame only opens its relay channel when a worker is created, and the
  // worker scopes that channel by its own location.
  new frame.Worker(workerOrigin + '/');
  const tick = () => new Promise(resolve => setImmediate(resolve));
  const emit = (id, content, fields) => {
    const buffer = Uint8Array.from(content).buffer;
    webviewListeners.sharedbufferreceived({ additionalData: { kind: 'native-io-read', channel, id, offset: 0, size: content.length, done: true, ...fields }, getBuffer: () => buffer });
  };
  const manualId = path => { const id = manualReads.get(path); assert(id, 'missing manual read id for ' + path); return id; };
  pickerResults.push([root], []);
  assert.deepEqual(await sandbox.__nativeOpenFiles(true), [root]);
  assert.equal(await sandbox.__nativeOpenFiles(false), undefined);
  assert.deepEqual(pickerCalls.map(call => call.multiple), [true, false]);
  folderResults.push('D:\\work app\\project', undefined);
  // The sandbox object has a different realm's prototype, so compare plain fields.
  assert.deepEqual({ ...await sandbox.__nativeOpenFolder() },
    { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/work app/project' });
  assert.equal(await sandbox.__nativeOpenFolder(), undefined);
  // A remote (WSL) window must not get Windows pickers: the dialog seam falls
  // back to the Workbench's remote-aware pickers when the authority differs.
  pageConfig.remoteAuthority = 'localhost:54321';
  assert.equal(sandbox.__nativeOpenFolder, undefined, 'native folder picker must be off in a remote window');
  assert.equal(sandbox.__nativeOpenFiles, undefined, 'native file picker must be off in a remote window');
  assert.equal(sandbox.__nativeSaveFile, undefined, 'native save picker must be off in a remote window');
  // The host's own authority keeps them on.
  pageConfig.remoteAuthority = 'localhost:12345';
  assert.equal(typeof sandbox.__nativeOpenFolder, 'function');
  assert.equal(await sandbox.__nativeSecretStorageProvider.get('k'), 'stored');
  assert.deepEqual(await sandbox.__nativeSecretStorageProvider.keys(), ['a']);
  await sandbox.__nativeSecretStorageProvider.set('k', 'v');
  await sandbox.__nativeSecretStorageProvider.delete('k');
  assert.deepEqual(secretCalls.map(call => call.kind),
    ['native-io-secret-get', 'native-io-secret-keys', 'native-io-secret-set', 'native-io-secret-delete']);
  assert.equal(secretCalls[2].value, 'v');
  const remoteListeners = new Set();
  let originalDisposals = 0;
  const original = {
    dispose() { ++originalDisposals; },
    onDidChangeCapabilities() { return { dispose() {} }; },
    onDidChangeFile(fn, thisArgs) { const entry = value => fn.call(thisArgs, value); remoteListeners.add(entry); return { dispose() { remoteListeners.delete(entry); } }; }
  };
  for (const method of ['stat', 'readdir', 'readFile', 'writeFile', 'mkdir', 'rename', 'delete', 'watch']) {
    original[method] = (...args) => { delegated.push([method, ...args]); return method === 'watch' ? { dispose() {} } : 'remote'; };
  }
  const patterns = [];
  const provider = sandbox.__nativeWorkspaceProvider(original, (pattern, options) => {
    assert.equal(options.ignoreCase, true);
    patterns.push(pattern);
    return path => path.endsWith(pattern.pattern === '*.log' ? '.log' : '.txt');
  });
  const uri = path => ({ ...root, path: root.path + path });
  const subscription = provider.onDidChangeFile(value => events.push(...value));
  assert.equal(provider.capabilities, 2 | (1 << 12));
  assert.equal(provider.readFileStream, undefined);
  assert.deepEqual(await provider.readFile(uri('/test.bin')), bytes);
  assert.equal((await provider.readFile(uri('/large.bin')))[65536], 255);
  assert.equal(released, 1);
  assert.deepEqual(await provider.readFile(uri('/chunked.bin')), new Uint8Array([1, 2, 3, 4]));
  assert.equal(released, 3, 'both chunks must be copied and released');
  const readA = provider.readFile(uri('/chunk/a')), readB = provider.readFile(uri('/chunk/b'));
  await tick();
  const a = manualId('chunk/a'), b = manualId('chunk/b');
  emit(a, [1, 2], { size: 4, done: false });
  emit(b, [5, 6], { size: 4, done: false });
  emit(a, [3, 4], { offset: 2, size: 4 });
  emit(b, [7, 8], { offset: 2, size: 4 });
  assert.deepEqual(await readA, new Uint8Array([1, 2, 3, 4]));
  assert.deepEqual(await readB, new Uint8Array([5, 6, 7, 8]));
  assert.equal(controls.filter(call => call.kind === 'native-io-read-next' && call.id === a).length, 1);
  const malformed = [
    ['out-of-order', [[1], { offset: 1, size: 2 }]],
    ['overlap', [[1, 2], { size: 4, done: false }, [3], { offset: 1, size: 4, done: false }]],
    ['duplicate', [[1, 2], { size: 4, done: false }, [1, 2], { size: 4, done: false }]],
    ['wrong-size', [[1, 2], { size: 4, done: false }, [3, 4], { offset: 2, size: 5 }]],
    ['missing-final', [[1, 2], { size: 4, done: true }]],
    ['over-bound', [[1, 2, 3], { size: 2, done: false }]],
    ['too-large', [[1], { size: 1024 * 1024 * 1024 + 1, done: false }]]
  ];
  for (const [name, steps] of malformed) {
    const pending = provider.readFile(uri('/chunk/' + name));
    await tick();
    const id = manualId('chunk/' + name), beforeRelease = released;
    for (let index = 0; index < steps.length; index += 2) emit(id, steps[index], steps[index + 1]);
    await assert.rejects(pending, /Invalid native read/, name);
    assert.equal(released - beforeRelease, steps.length / 2, name + ' releases every delivered buffer');
    assert(controls.some(call => call.kind === 'native-io-read-cancel' && call.id === id), name + ' cancels native session');
  }
  const failed = provider.readFile(uri('/chunk/native-error'));
  await tick();
  const failedId = manualId('chunk/native-error');
  emit(failedId, [1, 2], { size: 4, done: false });
  webviewListeners.message({ data: { kind: 'native-io-error', channel, id: failedId, error: 'injected mid-stream error', done: true } });
  await assert.rejects(failed, /injected mid-stream error/);
  assert(controls.some(call => call.kind === 'native-io-read-cancel' && call.id === failedId));
  const lateBefore = released, lateControls = controls.length;
  emit(a, [9, 9], { offset: 4, size: 4 });
  emit('unknown-read-id', [9], { size: 1024 * 1024 * 1024 + 1, done: false });
  assert.equal(released - lateBefore, 2, 'late and unknown buffers release without reassembly');
  assert.equal(controls.length, lateControls, 'late and unknown ids do not recreate native sessions');
  const expiring = provider.readFile(uri('/chunk/timeout'));
  await tick();
  const expiringId = manualId('chunk/timeout');
  emit(expiringId, [1], { size: 2, done: false });
  const active = [...timers.entries()].filter(([, timer]) => timer.ms === 30000);
  assert.equal(active.length, 1, 'each delivered chunk rearms the idle timeout');
  const [timerId, timer] = active[0];
  timers.delete(timerId); timer.fn();
  await assert.rejects(expiring, /timed out/);
  assert(controls.some(call => call.kind === 'native-io-read-cancel' && call.id === expiringId));
  emit(expiringId, [2], { offset: 1, size: 2 });
  const navigating = provider.readFile(uri('/chunk/navigation'));
  await tick();
  const navigatingId = manualId('chunk/navigation');
  listeners[0].pagehide();
  await assert.rejects(navigating, /navigation/);
  assert(controls.some(call => call.kind === 'native-io-read-cancel' && call.id === navigatingId));
  assert.deepEqual(await provider.stat(uri('')), { type: 1, ctime: 2, mtime: 3, size: 4 });
  assert.equal(calls.at(-1).path, '');
  assert.deepEqual(await provider.readdir(uri('')), [['test.bin', 1]]);
  await provider.writeFile(uri('/test.bin'), bytes, { create: true, overwrite: false });
  assert.deepEqual(calls.at(-1), { op: 'write', path: 'test.bin', create: true, overwrite: false, rootIndex: 0 });
  assert.equal(events.at(-1).type, 1); // Internal ADDED, not extension API Created=2.
  assert.equal(events.at(-1).resource.path, uri('/test.bin').path);
  await assert.rejects(provider.readFile(uri('/../outside')), error => error.name === 'NoPermissions (FileSystemError)');
  await assert.rejects(provider.readFile(uri('/missing')), error => error.name === 'EntryNotFound (FileSystemError)');
  const before = calls.length;
  assert.equal(await provider.readFile(uri('-sibling/test.bin')), 'remote');
  assert.equal(await provider.stat({ ...uri('/test.bin'), authority: 'localhost:1' }), 'remote');
  assert.equal(await provider.readFile({ ...uri('/test.bin'), scheme: 'file' }), 'remote');
  assert.equal(calls.length, before);
  await provider.stat({ ...uri('/test.bin'), path: '/D:/WORKSPACE/test.bin' });
  assert.equal(calls.at(-1).path, 'test.bin');
  await assert.rejects(provider.rename(uri('/test.bin'), uri('-sibling/test.bin'), {}), /boundary/);
  await assert.rejects(provider.rename(uri('-sibling/test.bin'), uri('/test.bin'), {}), /boundary/);
  await provider.rename(uri('/test.bin'), uri('/renamed.bin'), { overwrite: true });
  assert.deepEqual(calls.at(-1), { op: 'rename', path: 'test.bin', to: 'renamed.bin', overwrite: true, rootIndex: 0, toRootIndex: 0 });
  assert.deepEqual(events.slice(-2).map(x => x.type), [2, 1]);
  await provider.mkdir(uri('/new'));
  await provider.delete(uri('/new'), { recursive: true });
  assert.equal(calls.at(-1).recursive, true);
  const nativeCalls = calls.length;
  const watch = provider.watch({ ...uri(''), with(change) { return { ...uri(''), ...change }; } }, { recursive: true });
  const deliverChanges = changes => webviewListeners.message({ data: { kind: 'native-io-changes', channel, changes } });
  const beforeChanges = events.length;
  deliverChanges([[0, 'nested/new.txt', 1], [0, 'nested/new.txt', 0], [0, 'nested/new.txt', 2], [0, '../outside', 0]]);
  assert.deepEqual(events.slice(beforeChanges).map(({ resource, type }) => [resource.path, type]), [
    [root.path + '/nested/new.txt', 1], [root.path + '/nested/new.txt', 0], [root.path + '/nested/new.txt', 2]
  ]);
  watch.dispose();
  deliverChanges([[0, 'ignored.txt', 1]]);
  assert.equal(events.length, beforeChanges + 3);
  const watchUri = { ...uri('/nested'), get fsPath() { return this.path.slice(1); }, with(change) { return Object.assign(Object.create(this), change); } };
  const global = provider.watch(watchUri, { recursive: false, excludes: ['*.log'] });
  const scoped = provider.watch(watchUri, { recursive: false, correlationId: 0, includes: ['*.txt'], filter: 4 });
  const other = provider.watch(watchUri, { recursive: true, correlationId: 3, filter: 2 });
  const batches = [];
  const batchListener = provider.onDidChangeFile(batch => batches.push(Array.from(batch, ({ resource, type, cId }) => [resource.path, type, cId])));
  deliverChanges([[0, 'nested/a.txt', 1], [0, 'nested/b.log', 1], [0, 'nested/a.txt', 0], [0, 'nested/deep/c.txt', 0]]);
  assert.deepEqual(batches, [
    [[root.path + '/nested/a.txt', 1, undefined], [root.path + '/nested/a.txt', 0, undefined]],
    [[root.path + '/nested/a.txt', 1, 0]],
    [[root.path + '/nested/a.txt', 0, 3], [root.path + '/nested/deep/c.txt', 0, 3]]
  ]);
  assert.deepEqual(patterns.map(p => [p.base, p.pattern]), [['d:/workspace/nested', '*.log'], ['d:/workspace/nested', '*.txt']]);
  for (const item of [global, scoped, batchListener]) item.dispose();
  provider.watch(uri('-sibling'), {}).dispose();
  assert.equal(calls.length, nativeCalls);
  for (const listener of remoteListeners) listener([{ resource: uri('-sibling'), type: 0 }]);
  assert.equal(events.at(-1).type, 0);
  subscription.dispose();
  assert.equal(remoteListeners.size, 0);
  for (const method of ['stat', 'readdir', 'writeFile', 'mkdir', 'delete']) await provider[method](uri('-sibling'), bytes, {});
  await provider.rename(uri('-sibling/a'), uri('-sibling/b'), {});
  assert.equal(delegated.at(-1)[0], 'rename');
  const earlyExternal = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/early.txt' };
  webviewListeners.message({ data: { kind: 'native-io-drop', channel, paths: ['early.bin'], resources: [earlyExternal] } });
  await new Promise(queueMicrotask);
  assert.deepEqual(opened, []);
  const module = { exports: {} };
  const fromCalls = [], parsed = [], infos = [], statusItems = [], statusMessages = [], outputChannels = [], openedExternally = [], copied = [];
  let updateChoice = 'Download';
  const vscode = { Uri: { from(value) { fromCalls.push(value); return value; }, joinPath: (value, path) => ({ ...value, path: value.path + '/' + path }), parse(value) { parsed.push(value); return value; } },
    commands: { executeCommand(name, value, options) { assert.equal(name, 'vscode.open'); opened.push(value); openOptions.push(options); },
      registerCommand(name, handler) { registered.push([name, handler]); return { dispose() {} }; } },
    env: { openExternal(value) { openedExternally.push(value); }, clipboard: { writeText(value) { copied.push(value); } } },
    StatusBarAlignment: { Right: 2 },
    window: { showWarningMessage(text) { warnings.push(text); },
      showErrorMessage(text) { warnings.push(text); },
      showQuickPick(items) { return Promise.resolve(items[0]); },
      showInputBox() { return Promise.resolve('/home/me/project'); },
      showInformationMessage(text, ...actions) { infos.push([text, actions]); return Promise.resolve(updateChoice); },
      setStatusBarMessage(text) { statusMessages.push(text); return { dispose() {} }; },
      createOutputChannel(name) {
        const ch = { name, lines: [], shown: 0, appendLine(l) { this.lines.push(l); }, show() { this.shown += 1; }, dispose() {} };
        outputChannels.push(ch);
        return ch;
      },
      createStatusBarItem(alignment, priority) { const item = { alignment, priority, shown: false, text: '', tooltip: '', command: undefined, args: undefined, show() { this.shown = true; }, dispose() {} }; statusItems.push(item); return item; },
      tabGroups },
    workspace: { registerFileSystemProvider() { assert.fail('Extension must not register a filesystem provider'); },
      fs: {
        stat(u) { return workspaceFiles.has(u.path) ? Promise.resolve({ type: 1 }) : Promise.reject(new Error('not found')); },
        createDirectory(u) { workspaceDirs.add(u.path); return Promise.resolve(); },
        writeFile(u, data) { workspaceFiles.set(u.path, Buffer.from(data).toString('utf8')); return Promise.resolve(); }
      },
      get workspaceFolders() { return workspaceFolders; },
      onDidChangeWorkspaceFolders(listener) { rootListeners.push(listener); return { dispose() { /* mock */ } }; } } };
  runInNewContext(source, makeContext(workerOrigin, { module, require: () => vscode, self: { location: new URL(workerOrigin) } }));
  const context = { subscriptions: [] };
  module.exports.activate(context);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(opened.slice(0, 2), [uri('/early.bin'), earlyExternal]);
  const external = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/outside.txt' };
  webviewListeners.message({ data: { kind: 'native-io-drop', channel, paths: ['test.bin'], resources: [external] } });
  await new Promise(queueMicrotask);
  assert.deepEqual(opened.slice(2, 4), [uri('/test.bin'), external]);
  assert(openOptions.every(options => options?.preview === false), 'mixed drops must not replace each other in a preview tab');
  assert(fromCalls.includes(external));
  webviewListeners.message({ data: { kind: 'native-io-drop', channel, paths: [], resources: [] } });
  await new Promise(queueMicrotask);
  assert.match(warnings[0], /existing file/);
  documentListeners.drop({ dataTransfer: { files: [{}] }, preventDefault() {}, stopImmediatePropagation() {} });
  assert.equal(overlayDisposed, true, 'native drop must run the official overlay cleanup');
  for (const item of context.subscriptions) item.dispose();
  await new Promise(resolve => setImmediate(resolve));
  const restartedExternal = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/restart.txt' };
  webviewListeners.message({ data: { kind: 'native-io-drop', channel, paths: ['restart.bin'], resources: [restartedExternal] } });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(opened.length, 4, 'a disposed extension must not receive a stale-relay drop');
  module.exports.activate(context);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(opened.slice(4), [uri('/restart.bin'), restartedExternal], 'a drop queued during extension restart must open after the next ready');
  const update = { kind: 'native-io-update', channel, version: '9.9.9', sha256: 'a'.repeat(64), bytes: 321, url: 'https://example.invalid/native-vscode.zip', command: 'node.exe update.cjs download' };
  webviewListeners.message({ data: update });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(statusItems.length, 1, 'a newer release must leave one status bar entry');
  assert.match(statusItems[0].text, /9[.]9[.]9/);
  assert.equal(statusItems[0].shown, true);
  assert.equal(statusItems[0].command.command, 'vscode.open');
  assert.equal(statusItems[0].command.arguments.length, 1);
  assert.equal(statusItems[0].command.arguments[0], update.url);
  assert.equal(infos.length, 1, 'a newer release must raise exactly one toast');
  assert.match(infos[0][0], /9[.]9[.]9/);
  assert.equal(infos[0][1].length, 2);
  assert.equal(infos[0][1][0], 'Download');
  assert.deepEqual(updateRequests, ['native-io-update-download'], 'Download must ask the host to download instead of opening the release page');
  assert.deepEqual(openedExternally, [], 'Download no longer opens the release page externally');
  const checkCommand = registered.find(([name]) => name === 'native-vscode.checkForUpdate');
  assert(checkCommand, 'a manual recheck command must be registered');
  checkCommand[1]();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(updateRequests, ['native-io-update-download', 'native-io-update-check'], 'manual recheck must ask the host to check again');
  webviewListeners.message({ data: update });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(infos.length, 1, 'the same release must not raise a second toast');
  updateChoice = 'Copy SHA-256';
  webviewListeners.message({ data: { ...update, sha256: 'b'.repeat(64) } });
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(copied, ['b'.repeat(64)]);
  // Progress hints reach the live worker through the shared channel.
  webviewListeners.message({ data: { kind: 'native-io-update-progress', channel, state: 'checking', version: '' } });
  await new Promise(resolve => setImmediate(resolve));
  assert(infos.some(([text]) => text.includes('Checking for native-vscode updates')), 'progress hint must toast in the worker');
  // canApply survives the relay: the toast offers the in-place restart.
  updateChoice = 'Restart to Update';
  webviewListeners.message({ data: { kind: 'native-io-update-progress', channel, state: 'downloaded', version: '9.9.9', file: 'x.zip', canApply: true } });
  await new Promise(resolve => setImmediate(resolve));
  const readyToast = infos.at(-1);
  assert.match(readyToast[0], /ready to install/, 'an installable download must say so');
  assert.deepEqual(readyToast[1], ['Restart to Update', 'Later']);
  assert.equal(updateRequests.at(-1), 'native-io-update-apply', 'Restart to Update must reach the host');
  const disposedEvents = [];
  provider.onDidChangeFile(value => disposedEvents.push(...value));
  const disposing = provider.readFile(uri('/chunk/dispose'));
  await tick();
  const disposingId = manualId('chunk/dispose');
  provider.dispose();
  await assert.rejects(disposing, /disposed/);
  assert(controls.some(call => call.kind === 'native-io-read-cancel' && call.id === disposingId));
  emit(disposingId, [1], { size: 1 });
  provider.dispose();
  assert.equal(originalDisposals, 1, 'composite disposal must reach the original provider exactly once');
  deliverChanges([[0, 'nested/disposed.txt', 0]]);
  assert.deepEqual(disposedEvents, [], 'disposal must disconnect native change delivery');
  // Save As: the page asks the host for one path and hands back the same URI.
  const saveTarget = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/saved.txt' };
  saveResults.push(saveTarget, undefined);
  assert.deepEqual(await sandbox.__nativeSaveFile({ defaultUri: external, title: 'Save As' }), saveTarget);
  assert.equal(await sandbox.__nativeSaveFile({}), undefined);
  assert.deepEqual(saveCalls.map(call => call.title), ['Save As', undefined]);
  assert.deepEqual(saveCalls[0].defaultUri, external);
  // Reveal in File Explorer: the extension host forwards the path to the page.
  // The restart case activates the extension twice, so only the last one matters.
  const revealCommand = registered.findLast(([name]) => name === 'native-vscode.revealFileInOS');
  assert(revealCommand, 'reveal command must be registered');
  revealCommand[1](external);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(revealed, [external.path]);
  // The Command Palette passes no resource, so the active editor is revealed.
  const activeEditor = { scheme: 'vscode-remote', authority: 'localhost:12345', path: '/d:/active.txt' };
  vscode.window.activeTextEditor = { document: { uri: activeEditor } };
  revealCommand[1]();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(revealed, [external.path, activeEditor.path]);
  // Host log commands: both forward a parameterless message to the host.
  const openHostLog = registered.findLast(([name]) => name === 'native-vscode.openHostLog');
  const openLogsFolder = registered.findLast(([name]) => name === 'native-vscode.openLogsFolder');
  assert(openHostLog, 'Open Host Log command must be registered');
  assert(openLogsFolder, 'Open Logs Folder command must be registered');
  openHostLog[1]();
  openLogsFolder[1]();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(hostLogActions, ['native-io-open-host-log', 'native-io-open-logs-folder']);
  // Open Folder in WSL: distro list from the host, then the chosen folder is
  // sent back as an open request.
  const openWsl = registered.findLast(([name]) => name === 'native-vscode.openWslFolder');
  assert(openWsl, 'Open Folder in WSL command must be registered');
  await openWsl[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(
    wslOpened.map(({ distro, folder }) => ({ distro, folder })),
    [{ distro: 'Ubuntu-26.04', folder: '/home/me/project' }]);
  // WSL: Reopen Folder in WSL maps local drive workspace to /mnt/<drive>/...
  const reopenInWsl = registered.findLast(([name]) => name === 'native-vscode.reopenInWsl');
  assert(reopenInWsl, 'WSL: Reopen Folder in WSL command must be registered');
  await reopenInWsl[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(
    wslOpened.slice(1).map(({ distro, folder }) => ({ distro, folder })),
    [{ distro: 'Ubuntu-26.04', folder: '/mnt/d/workspace' }]);
  const savedWslFolders = workspaceFolders.splice(0, workspaceFolders.length);
  try {
    await reopenInWsl[1]();
    for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
    assert.equal(wslOpened.length, 2, 'reopenInWsl must not post when no local folder is open');
  } finally {
    workspaceFolders.push(...savedWslFolders);
  }
  // Open Folder in SSH: host list from ~/.ssh/config, then the chosen folder.
  const openSsh = registered.findLast(([name]) => name === 'native-vscode.openSshFolder');
  assert(openSsh, 'Open Folder in SSH command must be registered');
  await openSsh[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(
    sshOpened.map(({ host, folder }) => ({ host, folder })),
    [{ host: 'user@example.com', folder: '/home/me/project' }]);
  // Connect to WSL (default distro), Connect to WSL using Distro, Connect to SSH Host, Open SSH Config.
  const connectWsl = registered.findLast(([name]) => name === 'native-vscode.connectWsl');
  const connectWslDistro = registered.findLast(([name]) => name === 'native-vscode.connectWslDistro');
  const connectSshHost = registered.findLast(([name]) => name === 'native-vscode.connectSshHost');
  const openSshConfig = registered.findLast(([name]) => name === 'native-vscode.openSshConfig');
  assert(connectWsl, 'WSL: Connect to WSL must be registered');
  assert(connectWslDistro, 'WSL: Connect to WSL using Distro must be registered');
  assert(connectSshHost, 'Remote-SSH: Connect to Host must be registered');
  assert(openSshConfig, 'Remote-SSH: Open SSH Configuration File must be registered');
  const wslCountBefore = wslOpened.length;
  await connectWsl[1]();
  await connectWslDistro[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(
    wslOpened.slice(wslCountBefore).map(({ distro, folder }) => ({ distro, folder })),
    [{ distro: 'Ubuntu-26.04', folder: '' }, { distro: 'Ubuntu-26.04', folder: '' }]);
  const sshCountBefore = sshOpened.length;
  await connectSshHost[1]();
  openSshConfig[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(
    sshOpened.slice(sshCountBefore).map(({ host, folder }) => ({ host, folder })),
    [{ host: 'user@example.com', folder: '' }]);
  assert(hostLogActions.includes('native-io-open-ssh-config'), 'openSshConfig must forward native-io-open-ssh-config');
  // SSH port forwarding commands: registered and report when not in an SSH window.
  const forwardSshPort = registered.findLast(([name]) => name === 'native-vscode.forwardSshPort');
  const manageSshPorts = registered.findLast(([name]) => name === 'native-vscode.manageSshPorts');
  assert(forwardSshPort, 'Forward SSH Port command must be registered');
  assert(manageSshPorts, 'Manage Forwarded SSH Ports command must be registered');
  const warningsBefore = warnings.length;
  await manageSshPorts[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert(
    warnings.slice(warningsBefore).some(msg => String(msg).includes('Open an SSH remote window first')),
    'manageSshPorts outside an SSH window must tell the user to open an SSH window'
  );
  // Dev Containers commands: register and bridge reopen/rebuild/reopen-locally to WebView2.
  const reopenInContainer = registered.findLast(([name]) => name === 'native-vscode.reopenInContainer');
  const rebuildContainer = registered.findLast(([name]) => name === 'native-vscode.rebuildContainer');
  const reopenLocally = registered.findLast(([name]) => name === 'native-vscode.reopenLocally');
  assert(reopenInContainer, 'Dev Containers: Reopen in Container must be registered');
  assert(rebuildContainer, 'Dev Containers: Rebuild Container must be registered');
  assert(reopenLocally, 'Dev Containers: Reopen Folder Locally must be registered');
  await reopenInContainer[1]();
  await rebuildContainer[1]();
  await reopenLocally[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(devContainerActions, [
    'native-io-reopen-devcontainer',
    'native-io-rebuild-devcontainer',
    'native-io-reopen-locally'
  ]);
  const savedFolders = workspaceFolders.splice(0, workspaceFolders.length);
  try {
    await reopenInContainer[1]();
    await rebuildContainer[1]();
    for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
    assert.equal(devContainerActions.length, 3, 'reopen/rebuild must not post when no local folder is open');
    webviewListeners.message({ data: { kind: 'native-io-devcontainer-progress', channel, stage: 'Building Dev Container image...' } });
    for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
    assert(statusMessages.includes('$(sync~spin) Dev Container: Building Dev Container image...'), 'devcontainer-progress must update the status bar');
    webviewListeners.message({ data: { kind: 'native-io-devcontainer-log', channel, line: 'Step 1/3 : FROM ubuntu:24.04' } });
    for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
    assert.equal(outputChannels.length, 1, 'Dev Containers output channel must be created');
    assert.equal(outputChannels[0].name, 'Dev Containers');
    assert(outputChannels[0].lines.includes('Step 1/3 : FROM ubuntu:24.04'), 'devcontainer-log must append to output channel');
    const showLogCmd = registered.findLast(([name]) => name === 'native-vscode.showDevContainerLog');
    assert(showLogCmd, 'Dev Containers: Show Container Log must be registered');
    showLogCmd[1]();
    assert.equal(outputChannels[0].shown, 1, 'showDevContainerLog must reveal the output channel');
  } finally {
    workspaceFolders.push(...savedFolders);
  }
  const addDcCmd = registered.findLast(([name]) => name === 'native-vscode.addDevContainerConfig');
  assert(addDcCmd, 'Dev Containers: Add Dev Container Configuration Files must be registered');
  await addDcCmd[1]();
  assert(workspaceDirs.has('/d:/workspace/.devcontainer'), 'addDevContainerConfig must create .devcontainer');
  const createdJson = workspaceFiles.get('/d:/workspace/.devcontainer/devcontainer.json');
  assert(createdJson && createdJson.includes('typescript-node'), 'addDevContainerConfig must write template JSON');
  assert.equal(opened.at(-1).path, '/d:/workspace/.devcontainer/devcontainer.json', 'addDevContainerConfig must open created file');
  // Second run sees existing file; warning mock returns undefined so it must not overwrite.
  workspaceFiles.set('/d:/workspace/.devcontainer/devcontainer.json', '{"custom":true}');
  await addDcCmd[1]();
  assert.equal(workspaceFiles.get('/d:/workspace/.devcontainer/devcontainer.json'), '{"custom":true}', 'addDevContainerConfig must not overwrite without confirmation');
  // Root .devcontainer.json must also trigger confirmation before creating nested config.
  workspaceFiles.delete('/d:/workspace/.devcontainer/devcontainer.json');
  workspaceFiles.set('/d:/workspace/.devcontainer.json', '{"root":true}');
  await addDcCmd[1]();
  assert.equal(workspaceFiles.has('/d:/workspace/.devcontainer/devcontainer.json'), false, 'addDevContainerConfig must not supersede root .devcontainer.json without confirmation');
  // Empty stage devcontainer-progress must not push a spinner message.
  const statusCountBefore = statusMessages.length;
  webviewListeners.message({ data: { kind: 'native-io-devcontainer-progress', channel, stage: '' } });
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.equal(statusMessages.length, statusCountBefore, 'empty devcontainer-progress stage must not set a spinner status message');
  // Open Container Configuration File opens root .devcontainer.json when present.
  const openDcCfg = registered.findLast(([name]) => name === 'native-vscode.openDevContainerConfig');
  assert(openDcCfg, 'Dev Containers: Open Container Configuration File must be registered');
  await openDcCfg[1]();
  assert.equal(opened.at(-1).path, '/d:/workspace/.devcontainer.json', 'openDevContainerConfig must open existing root .devcontainer.json');
  // Remote-SSH: Add New SSH Host & Reconnect commands are registered and handle non-SSH window.
  const addSshHost = registered.findLast(([name]) => name === 'native-vscode.addSshHost');
  const reconnectSsh = registered.findLast(([name]) => name === 'native-vscode.reconnectSsh');
  assert(addSshHost, 'Remote-SSH: Add New SSH Host must be registered');
  assert(reconnectSsh, 'Remote-SSH: Reconnect must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.newLocalTerminal'), 'newLocalTerminal must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.newLocalTerminalWithProfile'), 'newLocalTerminalWithProfile must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.setDefaultLocalShell'), 'setDefaultLocalShell must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.openInLocalTerminal'), 'openInLocalTerminal must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.configureLocalShellProfiles'), 'configureLocalShellProfiles must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.stopDevContainer'), 'stopDevContainer must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.removeDevContainer'), 'removeDevContainer must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.startStoppedContainer'), 'startStoppedContainer must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.viewContainerLogs'), 'viewContainerLogs must be registered');
  // End-to-end iframe -> host fetch -> iframe round-trip for container management and local terminal profiles.
  const relayKey = channels[0].key;
  let rtSeq = 0;
  const sendToHost = (kind, extra) => new Promise((resolve, reject) => {
    const id = 'rt-' + kind + '-' + (++rtSeq);
    const resultKind = kind.startsWith('container-') ? 'container-manage-result' : kind.startsWith('recent-workspaces-') ? 'recent-workspaces-result' : kind + '-result';
    const timer = setTimeout(() => {
      const idx = channels.indexOf(peer);
      if (idx >= 0) channels.splice(idx, 1);
      reject(new Error('timeout waiting for ' + resultKind));
    }, 1000);
    const peer = {
      key: relayKey,
      onmessage(evt) {
        if (evt?.data?.kind === resultKind && evt?.data?.id === id) {
          clearTimeout(timer);
          const idx = channels.indexOf(peer);
          if (idx >= 0) channels.splice(idx, 1);
          resolve(evt.data);
        }
      }
    };
    channels.push(peer);
    for (const other of channels) {
      if (other !== peer && other.key === relayKey) {
        queueMicrotask(() => other.onmessage?.({ data: { kind, channel, id, ...extra } }));
      }
    }
  });
  const stopRes = await sendToHost('container-stop', { container: 'web-running' });
  assert.equal(stopRes.container, 'web-running');
  assert.equal(calls.at(-1).op, 'container-stop');
  assert.equal(calls.at(-1).container, 'web-running');
  const rmRes = await sendToHost('container-remove', { container: 'web-running', force: true });
  assert.equal(rmRes.container, 'web-running');
  assert.equal(calls.at(-1).force, true);
  const startRes = await sendToHost('container-start', { container: 'db-stopped' });
  assert.equal(startRes.container, 'db-stopped');
  const logsRes = await sendToHost('container-logs', { container: 'web-running', tail: 150 });
  assert.equal(logsRes.logs, 'line-1\nline-2');
  assert.equal(calls.at(-1).tail, 150);
  const termInfoRes = await sendToHost('local-terminal-info', {});
  assert.equal(termInfoRes.defaultShell, 'pwsh');
  assert.equal(termInfoRes.shells.length, 2);
  const termSetRes = await sendToHost('local-terminal-set-default', { shell: 'custom-bash' });
  assert.equal(termSetRes.defaultShell, 'custom-bash');
  assert.equal(calls.at(-1).shell, 'custom-bash');
  const termPathRes = await sendToHost('local-terminal-profiles-path', {});
  assert(termPathRes.path.endsWith('local-terminal-profiles.json'));
  assert(registered.findLast(([name]) => name === 'native-vscode.removeSshHost'), 'removeSshHost must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.copySshPublicKey'), 'copySshPublicKey must be registered');
  const sshRmRes = await sendToHost('ssh-remove-host', { host: 'my-devbox' });
  assert.equal(sshRmRes.host, 'my-devbox');
  assert.equal(calls.at(-1).host, 'my-devbox');
  const sshPubRes = await sendToHost('ssh-read-pubkey', {});
  assert.equal(sshPubRes.name, 'id_ed25519.pub');
  assert(sshPubRes.key.startsWith('ssh-ed25519 '));
  assert(registered.findLast(([name]) => name === 'native-vscode.openRecentWorkspace'), 'openRecentWorkspace must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.openRecentWorkspaceNewWindow'), 'openRecentWorkspaceNewWindow must be registered');
  assert(registered.findLast(([name]) => name === 'native-vscode.clearRecentWorkspaces'), 'clearRecentWorkspaces must be registered');
  const recentListRes = await sendToHost('recent-workspaces-list', {});
  assert.equal(recentListRes.entries.length, 2);
  assert.equal(recentListRes.entries[0].kind, 'local');
  const recentRmRes = await sendToHost('recent-workspaces-remove', { entry: { kind: 'ssh', host: 'prod', path: '/srv/web' } });
  assert.deepEqual(recentRmRes.entries, []);
  assert.equal(calls.at(-1).op, 'recent-workspaces-remove');
  const recentPruneRes = await sendToHost('recent-workspaces-clear', { missingOnly: true });
  assert.equal(recentPruneRes.removed, 1);
  assert.equal(calls.at(-1).missingOnly, true);
  // Relay open-local and open-container with newWindow flag through iframe -> page -> webview.
  for (const other of channels) {
    if (other.key === relayKey) {
      other.onmessage?.({ data: { kind: 'open-local', channel, path: 'D:\\work\\app', newWindow: true } });
      other.onmessage?.({ data: { kind: 'open-container', channel, container: 'web-running', folder: '/workspace', newWindow: true } });
    }
  }
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert.equal(localOpened.at(-1).path, 'D:\\work\\app');
  assert.equal(localOpened.at(-1).newWindow, true);
  assert.equal(containerOpened.at(-1).container, 'web-running');
  assert.equal(containerOpened.at(-1).newWindow, true);
  const warnBeforeReconnect = warnings.length;
  await reconnectSsh[1]();
  for (let round = 0; round < 5; round++) await new Promise(resolve => setImmediate(resolve));
  assert(
    warnings.slice(warnBeforeReconnect).some(msg => String(msg).includes('Open an SSH remote window first')),
    'reconnectSsh outside an SSH window must warn the user'
  );
  // `--wait`: the host blocks the launcher until the opened document closes.
  for (const instance of channels) instance.onmessage?.({ data: { kind: 'wait', channel, id: 'wait-1', paths: ['/d:/workspace/a.txt', '/d:/workspace/b.txt'] } });
  assert(tabListeners.length >= 1, 'the extension must observe tab changes');
  const tabsChanged = tabListeners.at(-1);
  const tabs = (...paths) => [{ tabs: paths.map(path => ({ input: { uri: { path } } })) }];
  tabGroups.all = tabs('/d:/workspace/a.txt', '/d:/workspace/b.txt');
  tabsChanged();
  await new Promise(queueMicrotask);
  assert.deepEqual(waitDone, [], 'open tabs must not release the launcher');
  tabGroups.all = tabs('/d:/workspace/b.txt');
  tabsChanged();
  await new Promise(queueMicrotask);
  assert.deepEqual(waitDone, [], 'one half of a diff must not release the launcher');
  tabGroups.all = [];
  tabsChanged();
  await new Promise(queueMicrotask);
  assert.deepEqual(waitDone, ['wait-1'], 'closing every waited tab must release the launcher');
  for (const instance of channels) instance.onmessage?.({ data: { kind: 'wait', channel, id: 'wait-2', paths: ['/d:/workspace/c.txt', '/d:/workspace/d.txt'] } });
  tabGroups.all = [{ tabs: [{ input: { original: { path: '/d:/workspace/c.txt' }, modified: { path: '/d:/workspace/d.txt' } } }] }];
  tabsChanged();
  await new Promise(queueMicrotask);
  assert.deepEqual(waitDone, ['wait-1'], 'a diff tab keeps both sides open');
  tabGroups.all = [];
  tabsChanged();
  await new Promise(queueMicrotask);
  assert.deepEqual(waitDone, ['wait-1', 'wait-2'], 'closing the diff tab releases its wait');
  await new Promise(queueMicrotask);
  assert.deepEqual(rootUpdates.at(-1), [{ index: 0, path: '/d:/workspace' }], 'activation must publish the live roots');
  workspaceFolders.push({ uri: { path: '/d:/second/' } });
  rootListeners.at(-1)();
  await new Promise(queueMicrotask);
  assert.deepEqual(rootUpdates.at(-1).map(entry => entry.path), ['/d:/workspace', '/d:/second']);
  workspaceFolders.push({ uri: { path: '/d:/bad/../escape' } });
  rootListeners.at(-1)();
  await new Promise(queueMicrotask);
  assert.deepEqual(rootUpdates.at(-1).map(entry => entry.path), ['/d:/workspace', '/d:/second'], 'invalid roots are rejected as a whole');
  process.stdout.write(`Native composite provider, SharedBuffer, boundary, delegation, events, save, reveal, wait, roots and drop checks passed${String.fromCharCode(10)}`);
}
main().catch(error => { console.error(error); process.exitCode = 1; });
