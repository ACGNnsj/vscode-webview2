'use strict';
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { createRequire, builtinModules } = require('node:module');
const { pathToFileURL } = require('node:url');
const { once } = require('node:events');
const MAX_FRAME = 16 * 1024 * 1024;

async function load(serverRoot) {
  const root = fs.realpathSync(serverRoot);
  const original = path.join(root, 'out/server-main.js');
  const req = createRequire(original);
  const source = fs.readFileSync(original, 'utf8');
  // ponytail: two bundle flavors share this seam — the minified official server and our
  // unminified OSS build — with different cut points and export names. Both are checked
  // by name; update them together with the vendor build.
  const minified = 'WR();ui();Jt("code/server/start")';
  const oss = 'mark("code/server/start");';
  const marker = source.split(minified).length === 2 ? minified : oss;
  if (source.split(marker).length !== 2) throw new Error('unsupported terminal server bundle');
  const messagesFile = path.join(root, 'out/nls.messages.json');
  process.env.VSCODE_NLS_CONFIG = JSON.stringify({ userLocale: 'en', osLocale: 'en', resolvedLanguage: 'en', defaultMessagesFile: messagesFile, locale: 'en', availableLanguages: {} });
  globalThis._VSCODE_NLS_MESSAGES = JSON.parse(fs.readFileSync(messagesFile, 'utf8'));
  let code = source.slice(0, source.indexOf(marker))
    .replace(/import\.meta\.dirname/g, JSON.stringify(path.dirname(original)))
    .replace(/import\.meta\.filename/g, JSON.stringify(original))
    .replace(/import\.meta\.url/g, JSON.stringify(pathToFileURL(original).href));
  code = code.replace(/(from\s*|import\(\s*)(["'])([@a-zA-Z0-9_./:-]+)\2/g, (all, before, quote, specifier) => {
    if (specifier.startsWith('node:') || builtinModules.includes(specifier)) return all;
    return before + quote + pathToFileURL(req.resolve(specifier)).href + quote;
  });
  // The OSS build keeps module names, so its modules are pulled in by their init functions.
  code += marker === minified
    ? '\nW$();bW();s8();ha();export { nE as RemoteTerminalChannel, zp as PtyHostService, Ym as NodePtyHostStarter, S as URI, qr as product, $b as ChannelServer, Cp as ChannelClient, R as Emitter, O as VSBuffer };'
    : '\ninit_uri();init_buffer();init_ipc();init_event();init_product();init_ptyHostService();init_nodePtyHostStarter();init_remoteTerminalChannel();export { RemoteTerminalChannel, PtyHostService, NodePtyHostStarter, URI, product, ChannelServer, ChannelClient, Emitter, VSBuffer };';
  return import('data:text/javascript;base64,' + Buffer.from(code).toString('base64'));
}

async function main(serverRoot, state) {
  // stdout is exclusively binary IPC, including when official dependencies log to console.
  console.log = console.info = console.warn = console.error.bind(console);
  const m = await load(serverRoot);
  const noop = () => {};
  const none = () => ({ dispose: noop });
  const log = { trace: noop, debug: noop, info: noop, warn: console.error, error: console.error, flush: noop, dispose: noop, getLevel: () => 3, onDidChangeLogLevel: none };
  const config = { getValue: key => key === 'terminal.integrated.ignoreProcessNames' ? [] : undefined, onDidChangeConfiguration: none };
  const logger = { ...log, getLogLevel: () => 3, getRegisteredLoggers: () => [], onDidChangeLoggers: none, registerLogger: noop, deregisterLogger: noop, setLogLevel: noop, createLogger: () => log };
  const env = { args: {}, isBuilt: true, logsHome: m.URI.file(path.join(state, 'logs/terminal')), appRoot: serverRoot, userHome: m.URI.file(os.homedir()), userDataPath: state, builtinExtensionsPath: path.join(serverRoot, 'extensions') };
  const starter = new m.NodePtyHostStarter({ graceTime: 0, shortGraceTime: 0, scrollback: 100 }, env);
  const pty = new m.PtyHostService(starter, config, log, logger);
  const extensions = { getInstalled: async () => {
    const directory = path.join(state, 'extensions');
    let entries;
    try { entries = fs.readdirSync(directory, { withFileTypes: true }); }
    catch (error) { if (error.code === 'ENOENT') return []; throw error; }
    return entries.filter(e => e.isDirectory()).flatMap(e => {
      try { return [{ manifest: JSON.parse(fs.readFileSync(path.join(directory, e.name, 'package.json'), 'utf8')), location: m.URI.file(path.join(directory, e.name)) }]; }
      // One broken extension manifest must not take the terminal channel down.
      catch (error) { console.error('terminal-host: skipping extension ' + e.name + ': ' + error.message); return []; }
    });
  }};
  const channel = new m.RemoteTerminalChannel(env, log, pty, m.product, extensions, config);
  const incoming = new m.Emitter();
  const server = new m.ChannelServer({ onMessage: incoming.event, send: bytes => {
    if (bytes.byteLength > MAX_FRAME || process.stdout.writableLength + bytes.byteLength > MAX_FRAME) throw new Error('terminal output backlog exceeded');
    const header = Buffer.alloc(4); header.writeUInt32LE(bytes.byteLength);
    process.stdout.write(Buffer.concat([header, bytes.buffer]));
  }}, { remoteAuthority: 'native' });
  server.registerChannel('remoteterminal', channel);
  let pending = Buffer.alloc(0);
  try {
    for await (const data of process.stdin) {
      pending = Buffer.concat([pending, data]);
      while (pending.length >= 4) {
        const size = pending.readUInt32LE();
        if (!size || size > MAX_FRAME) throw new Error('invalid terminal frame length');
        if (pending.length < size + 4) break;
        incoming.fire(m.VSBuffer.wrap(pending.subarray(4, size + 4)));
        pending = pending.subarray(size + 4);
      }
      if (pending.length > MAX_FRAME + 4) throw new Error('terminal input backlog exceeded');
    }
    if (pending.length) throw new Error('truncated terminal frame');
  } finally {
    server.dispose(); incoming.dispose(); channel.dispose();
    // Rust owns the helper and its entire descendant tree via a kill-on-close Job.
    if (pty.__connection) await pty.shutdownAll();
    pty.dispose();
  }
}
module.exports = { load };
if (require.main === module) {
  // Keep data-URL source out of diagnostics: stack locations otherwise contain the whole bundle.
  const fail = error => { console.error(String(error.stack || error).replace(/data:text\/javascript;base64,[A-Za-z0-9+/=]+/g, '<server bundle>')); process.exit(1); };
  // RequestStore cancels its timeout on reply without a rejection handler (upstream behavior).
  process.on('unhandledRejection', error => {
    if (error?.name !== 'Canceled' || error?.message !== 'Canceled') fail(error);
  });
  main(path.resolve(process.argv[2]), path.resolve(process.argv[3])).then(() => process.exit(0), fail);
}
