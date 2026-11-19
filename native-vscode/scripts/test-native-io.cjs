'use strict';
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { runInNewContext } = require('node:vm');
const { webcrypto: crypto } = require('node:crypto');

async function main() {
  const origin = 'http://localhost:12345';
  const workerOrigin = 'http://v--abc.localhost:12345';
  const channel = 'native-io-test';
  const source = readFileSync(require.resolve('./native-io.js'), 'utf8')
    .replace('__NATIVE_IO_ORIGIN__', origin).replace('__NATIVE_IO_CHANNEL__', channel);
  const frameUrl = workerOrigin + '/static/build/out/vs/workbench/services/extensions/worker/webWorkerExtensionHostIframe.html?parentOrigin=' + encodeURIComponent(origin);
  const listeners = [{}, {}];
  const send = (index, data, source, origin) => listeners[index].message?.({
    data, source, origin, stopImmediatePropagation() {}
  });
  const top = { postMessage(data, target) { assert.equal(target, origin); send(0, data, frame, workerOrigin); } };
  const frame = { postMessage(data, target) { assert.equal(target, workerOrigin); send(1, data, top, origin); } };
  top.top = top;
  frame.top = top;
  const channels = [];
  const makeContext = (href, extra) => ({
    location: new URL(href), URL, Uint8Array, ArrayBuffer, DataView, TextEncoder, Blob, crypto,
    setTimeout, clearTimeout, BroadcastChannel: class {
      constructor(name) { this.key = new URL(href).origin + '/' + name; channels.push(this); }
      postMessage(data) { for (const other of channels) if (other !== this && other.key === this.key) queueMicrotask(() => other.onmessage?.({ data })); }
      close() { this.onmessage = null; }
    }, ...extra
  });
  const bytes = new Uint8Array([0, 255, 128, 65]);
  let calls = 0;
  const webviewListeners = {};
  const webview = { addEventListener(name, fn) { webviewListeners[name] = fn; },
    postMessage(data) {
      assert.equal(data.channel, channel);
      assert.equal(data.kind, 'native-io-read');
      const buffer = new ArrayBuffer(65537);
      new Uint8Array(buffer)[65536] = 255;
      webviewListeners.sharedbufferreceived({ additionalData: data, getBuffer: () => buffer });
    },
    releaseBuffer(buffer) { new Uint8Array(buffer).fill(0); }
  };
  top.chrome = { webview };
  runInNewContext(source, makeContext(origin, {
    window: top, parent: top, addEventListener: (name, fn) => listeners[0][name] = fn,
    document: { addEventListener() {}, querySelectorAll: () => [{ contentWindow: frame, src: frameUrl }] },
    async fetch(url, opts) {
      ++calls;
      assert.equal(url, 'http://nativeio.localhost/io/' + channel);
      assert.equal(opts.method, 'POST');
      if (opts.body instanceof Blob) {
        const wire = await opts.body.arrayBuffer();
        const len = new DataView(wire).getUint32(0, true);
        assert.deepEqual(JSON.parse(new TextDecoder().decode(new Uint8Array(wire, 4, len))),
          { op: 'write', path: 'test.bin', create: true, overwrite: false });
        assert.deepEqual(new Uint8Array(wire, 4 + len), bytes);
        return new Response('true');
      }
      const { path, op } = JSON.parse(opts.body);
      return path === '../outside' ? new Response('denied', { status: 403 })
        : path === 'large.bin' ? new Response(null, { status: 413 })
        : new Response(op === 'read' ? bytes : 'null');
    }
  }));
  runInNewContext(source, makeContext(frameUrl, {
    window: frame, parent: top, addEventListener: (name, fn) => listeners[1][name] = fn
  }));
  let provider;
  const events = [];
  const warnings = [];
  const vscode = {
    window: { showWarningMessage(text) { warnings.push(text); } },
    EventEmitter: class { fire(value) { events.push(...value); } dispose() {} },
    FileChangeType: { Changed: 1, Created: 2, Deleted: 3 },
    FileSystemError: { NoPermissions: msg => new Error('denied: ' + msg), Unavailable: msg => new Error(msg) },
    workspace: { registerFileSystemProvider(_scheme, value, options) { assert.equal(options.isReadonly, false); provider = value; } }
  };
  const module = { exports: {} };
  runInNewContext(source, makeContext(workerOrigin, { module, require: () => vscode }));
  const context = { subscriptions: [] };
  module.exports.activate(context);
  const uri = path => ({ scheme: 'vscode-test-web', authority: 'mount', path });
  try {
    const request = { channel, kind: 'request', id: 'forged', op: 'read', path: 'test.bin' };
    send(0, request, {}, workerOrigin);
    send(0, request, frame, 'http://other.localhost:12345');
    send(0, { ...request, channel: 'wrong' }, frame, workerOrigin);
    assert.equal(calls, 0);
    assert.deepEqual(await provider.readFile(uri('/test.bin')), bytes);
    assert.equal((await provider.readFile(uri('/large.bin')))[65536], 255);
    await provider.writeFile(uri('/test.bin'), bytes, { create: true, overwrite: false });
    assert.equal(events.length, 1);
    assert.equal(events[0].type, vscode.FileChangeType.Created);
    await assert.rejects(provider.readFile(uri('/../outside')), /denied/);
    assert.equal(calls, 4);
    webviewListeners.message({ data: { kind: 'native-io-drop', channel, paths: [] } });
    await new Promise(queueMicrotask);
    assert.match(warnings[0] || '', /workspace/);
  } finally {
    for (const item of context.subscriptions) item?.dispose?.();
  }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
