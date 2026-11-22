'use strict';
const assert = require('node:assert/strict');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { load } = require('./terminal-host.cjs');
const root = path.resolve(process.argv[2]);
const state = path.resolve(process.argv[3]);
(async () => {
  const m = await load(root);
  const child = spawn(path.join(root, 'node.exe'), [path.join(__dirname, 'terminal-host.cjs'), root, state], { stdio: ['pipe', 'pipe', 'inherit'] });
  const watchdog = setTimeout(() => { child.kill(); throw new Error('terminal helper timed out'); }, 30000);
  const messages = new m.Emitter();
  let pending = Buffer.alloc(0);
  child.stdout.on('data', data => {
    pending = Buffer.concat([pending, data]);
    while (pending.length >= 4 && pending.length >= 4 + pending.readUInt32LE()) {
      const size = pending.readUInt32LE();
      messages.fire(m.VSBuffer.wrap(pending.subarray(4, 4 + size)));
      pending = pending.subarray(4 + size);
    }
  });
  const client = new m.ChannelClient({ onMessage: messages.event, send: bytes => {
    const header = Buffer.alloc(4); header.writeUInt32LE(bytes.byteLength);
    child.stdin.write(Buffer.concat([header, bytes.buffer]));
  }});
  const channel = client.getChannel('remoteterminal');
  const subscriptions = [];
  try {
    assert.match(await channel.call('$getDefaultSystemShell', []), /[.]exe$/i);
    subscriptions.push(channel.listen('$onPtyHostRequestResolveVariablesEvent')(e => channel.call('$acceptPtyHostResolvedVariables', [e.requestId, e.originalText])));
    const profiles = await channel.call('$getProfiles', ['test', {}, undefined, true]);
    assert.ok(profiles.length > 0);
    let output = '';
    let resolveOutput;
    const received = new Promise(resolve => { resolveOutput = resolve; });
    subscriptions.push(channel.listen('$onProcessDataEvent')(e => {
      output += typeof e.event === 'string' ? e.event : e.event.data;
      if (output.includes('TERMINAL_HELPER_OK')) resolveOutput();
    }));
    const created = await channel.call('$createProcess', {
      shellLaunchConfig: { executable: process.env.SystemRoot + '/System32/WindowsPowerShell/v1.0/powershell.exe', args: ['-NoLogo', '-NoProfile', '-NoExit', '-Command', 'Remove-Module PSReadLine -ErrorAction SilentlyContinue'], cwd: state, useShellEnvironment: false },
      resolverEnv: {}, workspaceFolders: [], resolvedVariables: {}, configuration: {}, envVariableCollections: [], cols: 80, rows: 24, unicodeVersion: '11', options: { shellIntegration: { enabled: false }, windowsEnableConpty: true }, shouldPersistTerminal: false, workspaceId: 'test', workspaceName: 'test'
    });
    const id = created.persistentTerminalId;
    await channel.call('$start', [id]);
    await channel.call('$input', [id, "Write-Output ('TERMINAL_'+'HELPER_OK')\r"]);
    await received;
    await channel.call('$resize', [id, 100, 30]);
    await channel.call('$acknowledgeDataEvent', [id, output.length]);
    await channel.call('$shutdown', [id, true]);
    console.log('PASS official IPC: profiles, PowerShell execution, resize, acknowledge, shutdown');
  } finally {
    for (const subscription of subscriptions) subscription.dispose();
    client.dispose(); child.stdin.end();
    const [code] = await once(child, 'exit');
    clearTimeout(watchdog);
    assert.equal(code, 0, 'helper exits cleanly on EOF');
  }
})().catch(error => { console.error(error.message); process.exitCode = 1; });
