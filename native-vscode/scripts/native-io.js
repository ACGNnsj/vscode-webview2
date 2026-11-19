/* Injected in every frame; also served as the fs extension's CommonJS entry. */
(function () {
  'use strict';
  const channelName = '__NATIVE_IO_CHANNEL__';
  const origin = '__NATIVE_IO_ORIGIN__';
  const authority = new URL(origin).host;
  const iframePath = '/static/build/out/vs/workbench/services/extensions/worker/webWorkerExtensionHostIframe.html';
  const maxWrite = 64 * 1024 * 1024;
  const message = (kind, fields) => ({ ...fields, kind, channel: channelName });
  const matches = (data, kind) => data?.kind === kind && data.channel === channelName;
  const timeout = 30000;

  function workerUrl(href) {
    try {
      const url = new URL(href);
      const suffix = '.' + authority;
      if (url.protocol === 'http:' && url.host.endsWith(suffix) &&
          /^v--[a-z0-9]{1,60}$/.test(url.host.slice(0, -suffix.length)) &&
          url.pathname === iframePath && url.searchParams.get('parentOrigin') === origin) return url;
    } catch { /* Not the pinned Workbench extension-host frame. */ }
  }

  if (typeof module !== 'undefined' && module.exports) {
    module.exports.activate = function (context) {
      const vscode = require('vscode');
      const { FileChangeType, FileSystemError } = vscode;
      const channel = new BroadcastChannel(channelName);
      const changes = new vscode.EventEmitter();
      const pending = new Map();
      const workerId = crypto.randomUUID();
      let sequence = 0;
      let closed = false;
      function request(op, path, options) {
        if (closed) return Promise.reject(FileSystemError.Unavailable('Native I/O is closed'));
        const id = workerId + '-' + ++sequence;
        return new Promise((resolve, reject) => {
          const timer = setTimeout(() => {
            pending.delete(id);
            reject(FileSystemError.Unavailable('Native I/O timed out'));
          }, timeout);
          pending.set(id, { resolve, reject, timer });
          channel.postMessage(message('request', { ...options, id, op, path }));
        });
      }
      channel.onmessage = ({ data }) => {
        if (matches(data, 'drop')) {
          if (!data.paths.length) void vscode.window.showWarningMessage('Drop an existing file from the current workspace.');
          for (const path of data.paths) {
            const uri = vscode.Uri.from({ scheme: 'vscode-test-web', authority: 'mount', path: '/' + path });
            void vscode.commands.executeCommand('vscode.open', uri);
          }
          return;
        }
        if (!matches(data, 'response')) return;
        const item = pending.get(data.id);
        if (!item) return;
        pending.delete(data.id);
        clearTimeout(item.timer);
        if (!data.error) { item.resolve(data.value); return; }
        const names = { 403: 'NoPermissions', 404: 'FileNotFound', 409: 'FileExists',
          422: 'FileIsADirectory', 424: 'FileNotADirectory' };
        item.reject(FileSystemError[names[data.status] || 'Unavailable'](data.error));
      };
      const path = uri => {
        if (uri.scheme !== 'vscode-test-web' || uri.authority !== 'mount' || !uri.path.startsWith('/')) {
          throw FileSystemError.NoPermissions(uri);
        }
        return uri.path.slice(1);
      };
      const changed = (type, uri) => ({ type, uri });
      context.subscriptions.push(changes, { dispose() {
        closed = true;
        channel.close();
        for (const item of pending.values()) {
          clearTimeout(item.timer);
          item.reject(FileSystemError.Unavailable('Native I/O is closed'));
        }
        pending.clear();
      } }, vscode.workspace.registerFileSystemProvider('vscode-test-web', {
        onDidChangeFile: changes.event,
        // ponytail: emit our own successful edits only; add a native watcher for external edits.
        watch: () => ({ dispose() {} }),
        stat: uri => request('stat', path(uri)),
        readDirectory: uri => request('readdir', path(uri)),
        readFile: async uri => new Uint8Array(await request('read', path(uri))),
        async writeFile(uri, bytes, { create, overwrite }) {
          if (bytes.byteLength > maxWrite) throw FileSystemError.Unavailable('File exceeds native write limit');
          const created = await request('write', path(uri), { bytes, create, overwrite });
          changes.fire([changed(created ? FileChangeType.Created : FileChangeType.Changed, uri)]);
        },
        async rename(from, to, { overwrite }) {
          const moved = await request('rename', path(from), { to: path(to), overwrite });
          if (moved) changes.fire([changed(FileChangeType.Deleted, from), changed(FileChangeType.Created, to)]);
        },
        async delete(uri, { recursive }) {
          await request('delete', path(uri), { recursive });
          changes.fire([changed(FileChangeType.Deleted, uri)]);
        },
        async createDirectory(uri) {
          const created = await request('mkdir', path(uri));
          if (created) changes.fire([changed(FileChangeType.Created, uri)]);
        }
      }, { isCaseSensitive: false, isReadonly: false }));
    };
    return;
  }

  if (typeof window === 'undefined') return;
  if (window !== window.top) {
    if (parent !== window.top || !workerUrl(location.href)) return;
    // BroadcastChannel is scoped to the isolated worker/iframe origin. Only this
    // frame relays requests across the origin boundary, to the Workbench parent.
    const channel = new BroadcastChannel(channelName);
    channel.onmessage = ({ data }) => {
      if (matches(data, 'request')) parent.postMessage(data, origin);
    };
    addEventListener('message', event => {
      if (event.source !== parent || event.origin !== origin ||
          !(matches(event.data, 'response') || matches(event.data, 'drop'))) return;
      // The official iframe forwards parent messages to its worker itself.
      event.stopImmediatePropagation();
      channel.postMessage(event.data);
    }, true);
    return;
  }
  if (location.origin !== origin || !window.chrome?.webview) return;
  const webview = window.chrome.webview;
  const large = new Map();
  const frames = () => Array.from(document.querySelectorAll('iframe'), frame => ({
    source: frame.contentWindow, target: workerUrl(frame.src)?.origin
  })).filter(frame => frame.source && frame.target);
  function takeLarge(id) {
    const item = large.get(id);
    if (!item) return;
    clearTimeout(item.timer);
    large.delete(id);
    return item.reply;
  }
  webview.addEventListener('message', ({ data }) => {
    if (matches(data, 'native-io-error')) takeLarge(data.id)?.(undefined, data.error, data.status);
    if (matches(data, 'native-io-empty')) takeLarge(data.id)?.(new ArrayBuffer(0));
    if (matches(data, 'native-io-drop')) {
      for (const { source, target } of frames()) source.postMessage(message('drop', { paths: data.paths }), target);
    }
  });
  webview.addEventListener('sharedbufferreceived', event => {
    const data = event.additionalData;
    if (!matches(data, 'native-io-read')) return;
    const buffer = event.getBuffer();
    const reply = takeLarge(data.id);
    try {
      // Copy before releasing the WebView2 mapping; transfer the copy to the iframe.
      reply?.(new Uint8Array(buffer).slice().buffer);
    } catch (error) { reply?.(undefined, String(error)); }
    finally { webview.releaseBuffer(buffer); }
  });
  addEventListener('message', async event => {
    const { data, source, origin: target } = event;
    if (!matches(data, 'request') || typeof data.id !== 'string' || data.id.length >= 128 ||
        !frames().some(frame => frame.source === source && frame.target === target)) return;
    event.stopImmediatePropagation();
    const { id, op, path, bytes, to, create, overwrite, recursive } = data;
    const reply = (value, error, status) => source.postMessage(message('response', { id, value, error, status }),
      target, value instanceof ArrayBuffer ? [value] : []);
    try {
      const metadata = JSON.stringify({ op, path, to, create, overwrite, recursive });
      let body = metadata;
      let contentType = 'application/json';
      if (op === 'write') {
        if (!(bytes instanceof Uint8Array) || bytes.byteLength > maxWrite) throw new Error('Invalid native write payload');
        const json = new TextEncoder().encode(metadata);
        const size = new DataView(new ArrayBuffer(4));
        size.setUint32(0, json.byteLength, true);
        body = new Blob([size.buffer, json, bytes]);
        contentType = 'application/octet-stream';
      }
      const response = await fetch('http://nativeio.localhost/io/' + channelName, {
        method: 'POST', headers: { 'Content-Type': contentType }, body
      });
      if (response.status === 413 && op === 'read') {
        if (large.has(id)) return;
        const timer = setTimeout(() => takeLarge(id)?.(undefined, 'Native I/O timed out'), timeout);
        large.set(id, { reply, timer });
        try { webview.postMessage(message('native-io-read', { id, path })); }
        catch (error) { takeLarge(id)?.(undefined, String(error)); }
      } else if (!response.ok) reply(undefined, await response.text(), response.status);
      else reply(op === 'read' ? await response.arrayBuffer() : await response.json());
    } catch (error) { reply(undefined, String(error)); }
  }, true);

  // External Files only. Workbench's internal tab drags remain entirely HTML DnD.
  document.addEventListener('drop', event => {
    const files = Array.from(event.dataTransfer?.files || []);
    if (!files.length || !webview.postMessageWithAdditionalObjects) return;
    event.preventDefault(); event.stopImmediatePropagation();
    webview.postMessageWithAdditionalObjects(message('native-io-drop'), files);
  }, true);
})();
