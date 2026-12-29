/* Injected in every frame; also served as the fs extension's CommonJS entry. */
/* global __NATIVE_IO_ROOTS__ */
(function () {
  'use strict';
  const channelName = '__NATIVE_IO_CHANNEL__';
  const origin = '__NATIVE_IO_ORIGIN__';
  const authority = new URL(origin).host;
  // Workspace roots, in the order the host opened them. Each request names one
  // by index so a multi-root window never widens into the whole disk.
  const roots = (typeof __NATIVE_IO_ROOTS__ === 'undefined' ? [] : __NATIVE_IO_ROOTS__)
    .map(root => ({ index: Number(root.index), path: String(root.path), folded: String(root.path).toLowerCase() }));
  const iframePath = '/static/build/out/vs/workbench/services/extensions/worker/webWorkerExtensionHostIframe.html';
  const maxWrite = 64 * 1024 * 1024;
  const maxRead = 1024 * 1024 * 1024;
  const message = (kind, fields) => ({ ...fields, kind, channel: channelName });
  const matches = (data, kind) => data?.kind === kind && data.channel === channelName;
  const timeout = 30000;

  function workerUrl(href) {
    try {
      const url = new URL(href);
      if (url.protocol !== 'http:' || url.pathname !== iframePath) return undefined;
      // The pinned client hosts the extension host in a same-origin frame; the
      // official client isolates it under a v-- host pinned by parentOrigin.
      if (url.origin === origin) return url;
      const suffix = '.' + authority;
      if (url.host.endsWith(suffix) &&
          /^v--[a-z0-9]{1,60}$/.test(url.host.slice(0, -suffix.length)) &&
          url.searchParams.get('parentOrigin') === origin) return url;
    } catch { /* Not the pinned Workbench extension-host frame. */ }
    return undefined;
  }

  if (typeof module !== 'undefined' && module.exports) {
    module.exports.activate = function (context) {
      const vscode = require('vscode');
      // The extension host worker is created per window, so its blob URL scopes
      // this channel to one window and drops never leak into another window.
      const channel = new BroadcastChannel(channelName);
      // `--wait` markers: the host blocks the launcher until these documents close.
      // The injected root table is a startup snapshot; the Workbench can add or
      // remove folders later, so the extension host is the live source.
      const workspaceRoots = () => (vscode.workspace.workspaceFolders || [])
        .map((folder, index) => ({ index, path: String(folder.uri.path) }));
      channel.postMessage(message('roots', { roots: workspaceRoots() }));
      context.subscriptions.push(vscode.workspace.onDidChangeWorkspaceFolders(
        () => channel.postMessage(message('roots', { roots: workspaceRoots() }))));
      const waits = new Map();
      // A diff tab carries original/modified instead of one uri.
      const tabPaths = tab => [tab.input?.uri, tab.input?.original, tab.input?.modified]
        .filter(Boolean)
        .map(uri => String(uri.path).toLowerCase());
      const openPaths = () => new Set(vscode.window.tabGroups.all
        .flatMap(group => group.tabs)
        .flatMap(tabPaths)
        .filter(Boolean));
      function checkWaits() {
        const open = openPaths();
        for (const [id, wait] of waits) {
          for (const path of wait.remaining) {
            if (open.has(path)) wait.seen.add(path);
            else if (wait.seen.has(path)) wait.remaining.delete(path);
          }
          // A diff opens two tabs: the wait ends only after all targets close.
          // An empty target set waits for the window to go away instead.
          if (!wait.expected || wait.remaining.size) continue;
          waits.delete(id);
          channel.postMessage(message('wait-done', { id }));
        }
      }
      context.subscriptions.push(vscode.window.tabGroups.onDidChangeTabs(checkWaits));
      let updateItem;
      let announced = '';
      function showUpdate(data) {
        const version = String(data.version || '');
        const url = String(data.url || '');
        const sha256 = String(data.sha256 || '');
        if (!version || !url) return;
        if (!updateItem) {
          updateItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
          context.subscriptions.push(updateItem);
        }
        updateItem.text = '$(cloud-download) Update ' + version;
        updateItem.tooltip = 'native-vscode ' + version + ' is available';
        // A status bar item has no argument field, so the release URI
        // travels inside the command object.
        updateItem.command = {
          command: 'vscode.open',
          title: 'Open release page',
          arguments: [vscode.Uri.parse(url)]
        };
        updateItem.show();
        // The host may announce the same release twice, so one release
        // raises one toast while the status bar keeps the latest state.
        const identity = version + '@' + sha256;
        if (announced === identity) return;
        announced = identity;
        void vscode.window.showInformationMessage(
          'native-vscode ' + version + ' is available (sha256 ' + sha256.slice(0, 12) + ').',
          'Download', 'Copy SHA-256').then(choice => {
            if (choice === 'Download') { channel.postMessage(message('update-download')); return undefined; }
            if (choice === 'Copy SHA-256') return vscode.env.clipboard.writeText(sha256);
            return undefined;
          });
      }
      const reveal = (resource) => {
        // The Command Palette invokes this without a resource, so fall back to the
        // editor the user is looking at.
        const target = resource ?? vscode.window.activeTextEditor?.document?.uri;
        const path = target?.path ?? target?.fsPath;
        if (!path) return;
        // The page owns the native channel; the extension host only forwards.
        channel.postMessage(message('reveal', { path: String(path) }));
      };
      function showUpdateProgress(data) {
        const state = String(data.state || '');
        const version = String(data.version || '');
        const file = String(data.file || '');
        const detail = String(data.message || '');
        if (state === 'checking') void vscode.window.showInformationMessage('Checking for native-vscode updates\u2026');
        else if (state === 'downloading') void vscode.window.showInformationMessage('Downloading native-vscode ' + version + '\u2026');
        else if (state === 'staging') vscode.window.showInformationMessage(`Preparing to install native-vscode ${version}\u2026`).then(() => undefined, () => undefined);
        else if (state === 'up-to-date') void vscode.window.showInformationMessage('native-vscode is up to date.');
        else if (state === 'downloaded') {
          if (data.canApply) {
            vscode.window.showInformationMessage(
              `native-vscode ${version} is ready to install.`,
              'Restart to Update', 'Later').then(choice => {
                if (choice === 'Restart to Update') channel.postMessage(message('update-apply'));
                return undefined;
              }, () => undefined);
          } else {
            vscode.window.showInformationMessage(`native-vscode ${version} downloaded to ${file}. Close native-vscode and run the downloaded installer to upgrade.`)
              .then(() => undefined, () => undefined);
          }
        }
        else if (state === 'failed' && detail) void vscode.window.showWarningMessage('native-vscode update: ' + detail);
      }
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.checkForUpdate', () => {
        channel.postMessage(message('update-check'));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openHostLog', () => {
        channel.postMessage(message('open-host-log'));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openLogsFolder', () => {
        channel.postMessage(message('open-logs-folder'));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.revealFileInOS', reveal));
      // WSL commands: the host owns wsl.exe and lists distros (default first).
      const wslLists = new Map();
      const requestWslDistros = async () => {
        const id = crypto.randomUUID();
        const answer = await new Promise(resolve => {
          const timer = setTimeout(() => {
            wslLists.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          wslLists.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('wsl-list', { id }));
        });
        if (answer.error) { void vscode.window.showErrorMessage('WSL: ' + answer.error); return null; }
        const distros = Array.isArray(answer.distros) ? answer.distros : [];
        if (!distros.length) { void vscode.window.showErrorMessage('WSL: No installed WSL distros found.'); return null; }
        return distros;
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.connectWsl', async () => {
        const distros = await requestWslDistros();
        if (!distros) return;
        channel.postMessage(message('open-wsl', { distro: distros[0], folder: '' }));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.connectWslDistro', async () => {
        const distros = await requestWslDistros();
        if (!distros) return;
        const distro = await vscode.window.showQuickPick(distros, { placeHolder: 'Select a WSL distro to connect' });
        if (!distro) return;
        channel.postMessage(message('open-wsl', { distro, folder: '' }));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openWslFolder', async () => {
        const distros = await requestWslDistros();
        if (!distros) return;
        const distro = await vscode.window.showQuickPick(distros, { placeHolder: 'Select a WSL distro' });
        if (!distro) return;
        const folder = (await vscode.window.showInputBox({
          prompt: 'Linux folder in ' + distro,
          placeHolder: '/home/me/project',
          validateInput: value => value && !value.startsWith('/') ? 'Use an absolute Linux path' : undefined
        }))?.trim();
        if (!folder) return;
        channel.postMessage(message('open-wsl', { distro, folder }));
      }));
      const windowsPathToWsl = raw => {
        const trimmed = String(raw || '').trim();
        if (!trimmed) return null;
        const normalized = trimmed.replace(/^(\\\\\?\\|\/\/\?\/)/, '');
        if (normalized.startsWith('\\\\') || normalized.startsWith('//')) return null;
        const stripped = /^\/[A-Za-z]:/.test(normalized) ? normalized.slice(1) : normalized;
        if (!/^[A-Za-z]:($|[\\/])/.test(stripped)) return null;
        const drive = stripped[0].toLowerCase();
        const segments = [];
        for (const seg of stripped.slice(2).split(/[\\/]/)) {
          if (!seg || seg === '.') continue;
          if (seg === '..') return null;
          segments.push(seg);
        }
        return segments.length ? '/mnt/' + drive + '/' + segments.join('/') : '/mnt/' + drive;
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.reopenInWsl', async () => {
        const first = (vscode.workspace.workspaceFolders || [])[0];
        if (!first || /^(wsl|ssh-remote|attached-container)\+/i.test(first.uri.authority || '')) {
          void vscode.window.showInformationMessage('Open a local Windows folder first.');
          return;
        }
        const wslFolder = windowsPathToWsl(first.uri.fsPath || first.uri.path);
        if (!wslFolder) {
          void vscode.window.showErrorMessage('WSL: Current folder is not on a local Windows drive.');
          return;
        }
        const distros = await requestWslDistros();
        if (!distros) return;
        const distro = await vscode.window.showQuickPick(distros, {
          placeHolder: 'Select a WSL distro to reopen ' + wslFolder
        });
        if (!distro) return;
        channel.postMessage(message('open-wsl', { distro, folder: wslFolder }));
      }));
      // SSH commands: the host reads ~/.ssh/config and owns ssh.exe.
      const sshLists = new Map();
      const pickSshHost = async () => {
        const id = crypto.randomUUID();
        const answer = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshLists.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshLists.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-list', { id }));
        });
        if (answer.error) { void vscode.window.showErrorMessage('SSH: ' + answer.error); return null; }
        const choice = await vscode.window.showQuickPick(
          [...(Array.isArray(answer.hosts) ? answer.hosts : []).map(host => ({ label: host })),
            { label: '$(edit) Enter SSH host manually' }],
          { placeHolder: 'Select an SSH host' }
        );
        if (!choice) return null;
        return (choice.label.startsWith('$(edit)')
          ? (await vscode.window.showInputBox({
              prompt: 'SSH host (user@host)',
              placeHolder: 'user@example.com',
              validateInput: value => !value || value.startsWith('-') || value.endsWith('@') || !/^[A-Za-z0-9._@:[\]-]+$/.test(value)
                ? 'Invalid SSH host' : undefined
            }))?.trim()
          : choice.label) || null;
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.connectSshHost', async () => {
        const host = await pickSshHost();
        if (!host) return;
        channel.postMessage(message('open-ssh', { host, folder: '' }));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openSshFolder', async () => {
        const host = await pickSshHost();
        if (!host) return;
        const folder = (await vscode.window.showInputBox({
          prompt: 'Linux folder on ' + host,
          placeHolder: '/home/me/project',
          validateInput: value => value && !value.startsWith('/') ? 'Use an absolute Linux path' : undefined
        }))?.trim();
        if (!folder) return;
        channel.postMessage(message('open-ssh', { host, folder }));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openSshConfig', () => {
        channel.postMessage(message('open-ssh-config'));
      }));
      const sshAddRequests = new Map();
      const sshReconnectRequests = new Map();
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.addSshHost', async () => {
        const command = (await vscode.window.showInputBox({
          prompt: 'Enter SSH connection command',
          placeHolder: 'ssh user@example.com -p 2222'
        }))?.trim();
        if (!command) return;
        const alias = (await vscode.window.showInputBox({
          prompt: 'Host alias for ~/.ssh/config (leave blank to use hostname)',
          placeHolder: 'my-devbox'
        }))?.trim() || '';
        const id = crypto.randomUUID();
        const answer = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshAddRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshAddRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-add-host', { id, command, alias }));
        });
        if (answer.error) { void vscode.window.showErrorMessage('SSH: ' + answer.error); return; }
        const action = await vscode.window.showInformationMessage(
          'Added SSH host "' + answer.host + '" to ~/.ssh/config.',
          'Connect',
          'Open Config'
        );
        if (action === 'Connect') channel.postMessage(message('open-ssh', { host: answer.host, folder: '' }));
        else if (action === 'Open Config') channel.postMessage(message('open-ssh-config'));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.reconnectSsh', async () => {
        const id = crypto.randomUUID();
        const answer = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshReconnectRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshReconnectRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-reconnect', { id }));
        });
        if (answer.error) { void vscode.window.showWarningMessage('SSH: ' + answer.error); return; }
        if (answer.reconnected) {
          void vscode.window.showInformationMessage('Reconnecting SSH tunnel for ' + answer.host + '...');
        } else {
          void vscode.window.showWarningMessage('No active SSH tunnel found for ' + answer.host + '.');
        }
      }));
      const sshRemoveRequests = new Map();
      const sshPubkeyRequests = new Map();
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.removeSshHost', async () => {
        const listId = crypto.randomUUID();
        const listRes = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshLists.delete(listId);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshLists.set(listId, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-list', { id: listId }));
        });
        if (listRes.error) { void vscode.window.showErrorMessage('SSH: ' + listRes.error); return; }
        const hosts = Array.isArray(listRes.hosts) ? listRes.hosts : [];
        if (hosts.length === 0) {
          void vscode.window.showInformationMessage('No SSH hosts found in ~/.ssh/config.');
          return;
        }
        const host = await vscode.window.showQuickPick(hosts, { placeHolder: 'Select an SSH host to remove from ~/.ssh/config' });
        if (!host) return;
        const confirmed = await vscode.window.showWarningMessage(
          'Remove SSH host "' + host + '" from ~/.ssh/config?',
          { modal: true },
          'Remove'
        );
        if (confirmed !== 'Remove') return;
        const id = crypto.randomUUID();
        const res = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshRemoveRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshRemoveRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-remove-host', { id, host }));
        });
        if (res.error) { void vscode.window.showErrorMessage('SSH: ' + res.error); return; }
        void vscode.window.showInformationMessage('Removed SSH host "' + (res.host || host) + '" from ~/.ssh/config.');
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.copySshPublicKey', async () => {
        const id = crypto.randomUUID();
        const res = await new Promise(resolve => {
          const timer = setTimeout(() => {
            sshPubkeyRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          sshPubkeyRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('ssh-read-pubkey', { id }));
        });
        if (res.error || !res.key) {
          const action = await vscode.window.showWarningMessage(
            'SSH: ' + (res.error || 'No SSH public key found in ~/.ssh.'),
            'Open Local Terminal'
          );
          if (action === 'Open Local Terminal') {
            void vscode.commands.executeCommand('native-vscode.newLocalTerminal');
          }
          return;
        }
        await vscode.env.clipboard.writeText(res.key);
        void vscode.window.showInformationMessage('Copied SSH public key (' + (res.name || '~/.ssh') + ') to clipboard.');
      }));
      // Local Windows ConPTY integrated terminal backed by /terminal/ws.
      const localTerminalInfoRequests = new Map();
      const localTerminals = new Map();
      const fetchLocalTerminalInfo = () => new Promise(resolve => {
        const id = crypto.randomUUID();
        const timer = setTimeout(() => {
          localTerminalInfoRequests.delete(id);
          resolve({ error: 'the host did not answer' });
        }, 10000);
        localTerminalInfoRequests.set(id, value => { clearTimeout(timer); resolve(value); });
        channel.postMessage(message('local-terminal-info', { id }));
      });
      const sanitizeOscTitle = raw => {
        let clean = '';
        for (let i = 0; i < raw.length; i++) {
          const codeUnit = raw.charCodeAt(i);
          if (codeUnit >= 0x20 && codeUnit !== 0x7f) clean += raw.charAt(i);
        }
        return clean.trim().slice(0, 120);
      };
      const findOscTerminator = (data, start) => {
        const bel = data.indexOf('\x07', start);
        const st = data.indexOf('\x1b\\', start);
        if (bel >= 0 && (st < 0 || bel < st)) return { end: bel, next: bel + 1 };
        if (st >= 0) return { end: st, next: st + 2 };
        return null;
      };
      const extractOscTitles = (state, chunk) => {
        const titles = [];
        const data = (state.oscBuf || '') + chunk;
        state.oscBuf = '';
        let pos = 0;
        while (pos < data.length) {
          const esc = data.indexOf('\x1b]', pos);
          if (esc < 0) {
            if (data.endsWith('\x1b')) state.oscBuf = '\x1b';
            break;
          }
          if (esc + 4 > data.length) {
            state.oscBuf = data.slice(esc);
            break;
          }
          const isTitle = (data[esc + 2] === '0' || data[esc + 2] === '2') && data[esc + 3] === ';';
          if (!isTitle) {
            pos = esc + 2;
            continue;
          }
          const term = findOscTerminator(data, esc + 4);
          if (!term) {
            if (data.length - esc <= 512) state.oscBuf = data.slice(esc);
            break;
          }
          const title = sanitizeOscTitle(data.slice(esc + 4, term.end));
          if (title) titles.push(title);
          pos = term.next;
        }
        return titles;
      };
      const openLocalTerminal = (shellId, shellLabel, cwdOverride) => {
        const termId = crypto.randomUUID();
        const writeEmitter = new vscode.EventEmitter();
        const closeEmitter = new vscode.EventEmitter();
        const nameEmitter = new vscode.EventEmitter();
        const firstFolder = vscode.workspace.workspaceFolders?.[0]?.uri;
        const cwd = (typeof cwdOverride === 'string' && cwdOverride)
          ? cwdOverride
          : (firstFolder && firstFolder.scheme === 'file' ? firstFolder.fsPath : '');
        const pty = {
          onDidWrite: writeEmitter.event,
          onDidClose: closeEmitter.event,
          onDidChangeName: nameEmitter.event,
          open: initialDimensions => {
            const cols = initialDimensions?.columns || 100;
            const rows = initialDimensions?.rows || 30;
            localTerminals.set(termId, { writeEmitter, closeEmitter, nameEmitter, oscBuf: '' });
            channel.postMessage(message('local-terminal-open', {
              id: termId,
              shell: shellId || '',
              cwd,
              cols,
              rows
            }));
          },
          close: () => {
            localTerminals.delete(termId);
            channel.postMessage(message('local-terminal-close', { id: termId }));
            writeEmitter.dispose();
            closeEmitter.dispose();
            nameEmitter.dispose();
          },
          handleInput: data => {
            channel.postMessage(message('local-terminal-input', { id: termId, data }));
          },
          setDimensions: dimensions => {
            channel.postMessage(message('local-terminal-resize', {
              id: termId,
              cols: dimensions.columns,
              rows: dimensions.rows
            }));
          }
        };
        const terminal = vscode.window.createTerminal({
          name: shellLabel || 'Local Terminal',
          pty
        });
        terminal.show();
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.newLocalTerminal', async () => {
        openLocalTerminal('', 'Local Terminal');
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.newLocalTerminalWithProfile', async () => {
        const info = await fetchLocalTerminalInfo();
        if (info.error) { void vscode.window.showErrorMessage('Terminal: ' + info.error); return; }
        const shells = Array.isArray(info.shells) ? info.shells : [];
        if (shells.length === 0) {
          void vscode.window.showWarningMessage('No supported local shells found.');
          return;
        }
        const pick = await vscode.window.showQuickPick(
          shells.map(sh => ({
            label: sh.label,
            description: (info.defaultShell === sh.id ? '(default) ' : '') + sh.executable,
            shellId: sh.id
          })),
          { placeHolder: 'Select a local shell profile' }
        );
        if (!pick) return;
        openLocalTerminal(pick.shellId, pick.label);
      }));
      const localTerminalSetDefaultRequests = new Map();
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.setDefaultLocalShell', async () => {
        const info = await fetchLocalTerminalInfo();
        if (info.error) { void vscode.window.showErrorMessage('Terminal: ' + info.error); return; }
        const shells = Array.isArray(info.shells) ? info.shells : [];
        if (shells.length === 0) {
          void vscode.window.showWarningMessage('No supported local shells found.');
          return;
        }
        const pick = await vscode.window.showQuickPick(
          shells.map(sh => ({
            label: sh.label,
            description: (info.defaultShell === sh.id ? '(current default) ' : '') + sh.executable,
            shellId: sh.id
          })),
          { placeHolder: 'Select default local shell profile' }
        );
        if (!pick) return;
        const id = crypto.randomUUID();
        const saved = await new Promise(resolve => {
          const timer = setTimeout(() => {
            localTerminalSetDefaultRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          localTerminalSetDefaultRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('local-terminal-set-default', { id, shell: pick.shellId }));
        });
        if (saved.error) { void vscode.window.showErrorMessage('Terminal: ' + saved.error); return; }
        void vscode.window.showInformationMessage('Default local terminal shell set to ' + pick.label + '.');
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openInLocalTerminal', async resource => {
        const uri = resource instanceof vscode.Uri
          ? resource
          : (vscode.window.activeTextEditor?.document?.uri || vscode.workspace.workspaceFolders?.[0]?.uri);
        if (!uri || uri.scheme !== 'file') {
          openLocalTerminal('', 'Local Terminal');
          return;
        }
        let targetDir = uri.fsPath;
        try {
          const stat = await vscode.workspace.fs.stat(uri);
          if (Math.floor(stat.type / vscode.FileType.Directory) % 2 === 0) {
            const parent = targetDir.replace(/[\\/][^\\/]+$/, '');
            if (parent) targetDir = parent;
          }
        } catch { /* fall back to URI fsPath */ }
        openLocalTerminal('', 'Local Terminal', targetDir);
      }));
      const localTerminalProfilesPathRequests = new Map();
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.configureLocalShellProfiles', async () => {
        const id = crypto.randomUUID();
        const result = await new Promise(resolve => {
          const timer = setTimeout(() => {
            localTerminalProfilesPathRequests.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          localTerminalProfilesPathRequests.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('local-terminal-profiles-path', { id }));
        });
        if (result.error || !result.path) {
          void vscode.window.showErrorMessage('Terminal: ' + (result.error || 'could not open profiles file'));
          return;
        }
        try {
          const doc = await vscode.workspace.openTextDocument(vscode.Uri.file(result.path));
          await vscode.window.showTextDocument(doc);
        } catch (err) {
          void vscode.window.showErrorMessage('Terminal: ' + String(err));
        }
      }));
      // Attach to Running Container: the host runs `docker ps` and owns `docker exec`.
      const containerLists = new Map();
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.attachContainer', async () => {
        const id = crypto.randomUUID();
        const answer = await new Promise(resolve => {
          const timer = setTimeout(() => {
            containerLists.delete(id);
            resolve({ error: 'the host did not answer' });
          }, 10000);
          containerLists.set(id, value => { clearTimeout(timer); resolve(value); });
          channel.postMessage(message('container-list', { id }));
        });
        if (answer.error) { void vscode.window.showErrorMessage('Docker: ' + answer.error); return; }
        const containers = Array.isArray(answer.containers) ? answer.containers : [];
        if (containers.length === 0) {
          void vscode.window.showInformationMessage('No running Docker containers found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          containers.map(c => ({
            label: c.name,
            description: c.image || '',
            detail: c.status ? (c.id + ' · ' + c.status) : c.id,
            container: c.name
          })),
          { placeHolder: 'Select a running Docker container' }
        );
        if (!choice) return;
        const folder = (await vscode.window.showInputBox({
          prompt: 'Linux folder in container ' + choice.container,
          value: '/',
          placeHolder: '/workspace',
          validateInput: value => !value || !value.startsWith('/') ? 'Use an absolute Linux path' : undefined
        }))?.trim();
        if (!folder) return;
        channel.postMessage(message('open-container', { container: choice.container, folder }));
      }));
      const containerManageRequests = new Map();
      const requestContainerList = includeAll => new Promise(resolve => {
        const id = crypto.randomUUID();
        const timer = setTimeout(() => {
          containerLists.delete(id);
          resolve({ error: 'the host did not answer' });
        }, 10000);
        containerLists.set(id, value => { clearTimeout(timer); resolve(value); });
        channel.postMessage(message(includeAll ? 'container-list-all' : 'container-list', { id }));
      });
      const requestContainerManage = (kind, payload) => new Promise(resolve => {
        const id = crypto.randomUUID();
        const timer = setTimeout(() => {
          containerManageRequests.delete(id);
          resolve({ error: 'the host did not answer' });
        }, 35000);
        containerManageRequests.set(id, value => { clearTimeout(timer); resolve(value); });
        channel.postMessage(message(kind, { id, ...payload }));
      });
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.stopDevContainer', async () => {
        const answer = await requestContainerList(false);
        if (answer.error) { void vscode.window.showErrorMessage('Docker: ' + answer.error); return; }
        const containers = Array.isArray(answer.containers) ? answer.containers : [];
        if (containers.length === 0) {
          void vscode.window.showInformationMessage('No running Docker containers found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          containers.map(c => ({
            label: c.name,
            description: c.image || '',
            detail: c.status ? (c.id + ' · ' + c.status) : c.id,
            container: c.name
          })),
          { placeHolder: 'Select a running container to stop' }
        );
        if (!choice) return;
        const result = await requestContainerManage('container-stop', { container: choice.container });
        if (result.error) { void vscode.window.showErrorMessage('Docker: ' + result.error); return; }
        void vscode.window.showInformationMessage('Stopped container ' + choice.container + '.');
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.removeDevContainer', async () => {
        const answer = await requestContainerList(true);
        if (answer.error) { void vscode.window.showErrorMessage('Docker: ' + answer.error); return; }
        const containers = Array.isArray(answer.containers) ? answer.containers : [];
        if (containers.length === 0) {
          void vscode.window.showInformationMessage('No Docker containers found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          containers.map(c => ({
            label: c.name,
            description: c.image || '',
            detail: c.status ? (c.id + ' · ' + c.status) : c.id,
            container: c.name,
            running: typeof c.status === 'string' && c.status.toLowerCase().startsWith('up')
          })),
          { placeHolder: 'Select a container to remove' }
        );
        if (!choice) return;
        const confirmLabel = choice.running ? 'Force Remove' : 'Remove';
        const confirmed = await vscode.window.showWarningMessage(
          'Remove container "' + choice.container + '"?' + (choice.running ? ' It is currently running.' : ''),
          { modal: true },
          confirmLabel
        );
        if (confirmed !== confirmLabel) return;
        const result = await requestContainerManage('container-remove', {
          container: choice.container,
          force: choice.running
        });
        if (result.error) { void vscode.window.showErrorMessage('Docker: ' + result.error); return; }
        void vscode.window.showInformationMessage('Removed container ' + choice.container + '.');
      }));
      // Dev Containers: Reopen local workspace in its configured devcontainer.json container.
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.reopenInContainer', async () => {
        const folders = vscode.workspace.workspaceFolders || [];
        if (folders.length === 0) {
          void vscode.window.showInformationMessage('Open a local folder with .devcontainer/devcontainer.json first.');
          return;
        }
        void vscode.window.showInformationMessage('Starting Dev Container...');
        channel.postMessage(message('reopen-devcontainer', {}));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.rebuildContainer', async () => {
        const folders = vscode.workspace.workspaceFolders || [];
        if (folders.length === 0) {
          void vscode.window.showInformationMessage('Open a local folder with .devcontainer/devcontainer.json first.');
          return;
        }
        void vscode.window.showInformationMessage('Rebuilding Dev Container (no cache)...');
        channel.postMessage(message('rebuild-devcontainer', {}));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.reopenLocally', async () => {
        channel.postMessage(message('reopen-locally', {}));
      }));
      const recentWorkspaceRequests = new Map();
      const requestRecentWorkspaces = (kind, payload) => new Promise(resolve => {
        const id = crypto.randomUUID();
        const timer = setTimeout(() => {
          recentWorkspaceRequests.delete(id);
          resolve({ error: 'the host did not answer' });
        }, 10000);
        recentWorkspaceRequests.set(id, value => { clearTimeout(timer); resolve(value); });
        channel.postMessage(message(kind, { id, ...payload }));
      });
      const formatRecentWorkspaceTag = entry => {
        if (entry.kind === 'wsl') return 'WSL: ' + (entry.distro || '');
        if (entry.kind === 'ssh') return 'SSH: ' + (entry.host || '');
        if (entry.kind === 'container') return 'Container: ' + (entry.container || '');
        return entry.exists === false ? 'Local (missing)' : 'Local';
      };
      const formatRecentWorkspaceItem = entry => ({
        label: entry.label || entry.path || '',
        description: formatRecentWorkspaceTag(entry),
        detail: entry.path || '',
        entry
      });
      const openRecentWorkspaceEntry = (entry, newWindow) => {
        const flag = Boolean(newWindow);
        if (entry.kind === 'wsl' && entry.distro && entry.path) {
          channel.postMessage(message('open-wsl', { distro: entry.distro, folder: entry.path, newWindow: flag }));
          return;
        }
        if (entry.kind === 'ssh' && entry.host && entry.path) {
          channel.postMessage(message('open-ssh', { host: entry.host, folder: entry.path, newWindow: flag }));
          return;
        }
        if (entry.kind === 'container' && entry.container && entry.path) {
          channel.postMessage(message('open-container', { container: entry.container, folder: entry.path, newWindow: flag }));
          return;
        }
        if (entry.kind === 'local' && entry.path) {
          channel.postMessage(message('open-local', { path: entry.path, newWindow: flag }));
        }
      };
      const pickAndOpenRecentWorkspace = async newWindow => {
        const answer = await requestRecentWorkspaces('recent-workspaces-list');
        if (answer.error) { void vscode.window.showErrorMessage('Recent Workspaces: ' + answer.error); return; }
        const entries = Array.isArray(answer.entries) ? answer.entries : [];
        if (entries.length === 0) {
          void vscode.window.showInformationMessage('No recent native workspaces found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          entries.map(formatRecentWorkspaceItem),
          {
            placeHolder: newWindow
              ? 'Select a recent workspace to open in a new window'
              : 'Select a recent workspace to open'
          }
        );
        if (!choice) return;
        if (choice.entry.kind === 'local' && choice.entry.exists === false) {
          const action = await vscode.window.showWarningMessage(
            'Recent workspace no longer exists: ' + choice.entry.path,
            'Remove from Recent'
          );
          if (action === 'Remove from Recent') {
            const removed = await requestRecentWorkspaces('recent-workspaces-remove', { entry: choice.entry });
            if (removed.error) {
              void vscode.window.showErrorMessage('Recent Workspaces: ' + removed.error);
            } else {
              void vscode.window.showInformationMessage('Removed missing workspace from recent list.');
            }
          }
          return;
        }
        openRecentWorkspaceEntry(choice.entry, newWindow);
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openRecentWorkspace', () => pickAndOpenRecentWorkspace(false)));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openRecentWorkspaceNewWindow', () => pickAndOpenRecentWorkspace(true)));
      const pruneMissingRecentWorkspaces = async () => {
        const result = await requestRecentWorkspaces('recent-workspaces-clear', { missingOnly: true });
        if (result.error) { void vscode.window.showErrorMessage('Recent Workspaces: ' + result.error); return; }
        const count = typeof result.removed === 'number' ? result.removed : 0;
        void vscode.window.showInformationMessage(
          count > 0 ? ('Removed ' + count + ' missing recent workspace(s).') : 'No missing local workspaces found.'
        );
      };
      const removeSingleRecentWorkspace = async () => {
        const answer = await requestRecentWorkspaces('recent-workspaces-list');
        if (answer.error) { void vscode.window.showErrorMessage('Recent Workspaces: ' + answer.error); return; }
        const entries = Array.isArray(answer.entries) ? answer.entries : [];
        if (entries.length === 0) {
          void vscode.window.showInformationMessage('No recent native workspaces found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          entries.map(formatRecentWorkspaceItem),
          { placeHolder: 'Select a recent workspace to remove' }
        );
        if (!choice) return;
        const result = await requestRecentWorkspaces('recent-workspaces-remove', { entry: choice.entry });
        if (result.error) { void vscode.window.showErrorMessage('Recent Workspaces: ' + result.error); return; }
        void vscode.window.showInformationMessage('Removed ' + (choice.label || choice.detail) + ' from recent workspaces.');
      };
      const clearAllRecentWorkspaces = async () => {
        const confirm = await vscode.window.showWarningMessage(
          'Clear all recent native workspaces from Command Palette and taskbar Jump List?',
          'Clear All'
        );
        if (confirm !== 'Clear All') return;
        const result = await requestRecentWorkspaces('recent-workspaces-clear', { missingOnly: false });
        if (result.error) { void vscode.window.showErrorMessage('Recent Workspaces: ' + result.error); return; }
        const count = typeof result.removed === 'number' ? result.removed : 0;
        void vscode.window.showInformationMessage(
          count > 0 ? ('Cleared ' + count + ' recent workspace(s).') : 'Recent workspaces list is already empty.'
        );
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.clearRecentWorkspaces', async () => {
        const mode = await vscode.window.showQuickPick(
          [
            {
              label: 'Remove Missing Local Entries',
              description: 'Prune local folders or workspace files that no longer exist',
              action: 'prune'
            },
            {
              label: 'Remove a Single Entry...',
              description: 'Choose one recent local or remote workspace to remove',
              action: 'remove-one'
            },
            {
              label: 'Clear All Recent Workspaces',
              description: 'Clear the entire recent list and taskbar Jump List',
              action: 'clear-all'
            }
          ],
          { placeHolder: 'Manage recent native workspaces' }
        );
        if (!mode) return;
        if (mode.action === 'prune') { await pruneMissingRecentWorkspaces(); return; }
        if (mode.action === 'remove-one') { await removeSingleRecentWorkspace(); return; }
        await clearAllRecentWorkspaces();
      }));
      let devContainerLogChannel;
      const getDevContainerLogChannel = () => {
        if (!devContainerLogChannel && typeof vscode.window.createOutputChannel === 'function') {
          devContainerLogChannel = vscode.window.createOutputChannel('Dev Containers');
          context.subscriptions.push(devContainerLogChannel);
        }
        return devContainerLogChannel;
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.showDevContainerLog', () => {
        getDevContainerLogChannel()?.show(true);
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.startStoppedContainer', async () => {
        const answer = await requestContainerList(true);
        if (answer.error) { void vscode.window.showErrorMessage('Docker: ' + answer.error); return; }
        const containers = (Array.isArray(answer.containers) ? answer.containers : []).filter(
          c => typeof c.status === 'string' && /^(exited|created)\b/i.test(c.status.trim())
        );
        if (containers.length === 0) {
          void vscode.window.showInformationMessage('No stopped Docker containers found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          containers.map(c => ({
            label: c.name,
            description: c.image || '',
            detail: c.status ? (c.id + ' · ' + c.status) : c.id,
            container: c.name
          })),
          { placeHolder: 'Select a stopped container to start and attach' }
        );
        if (!choice) return;
        const result = await requestContainerManage('container-start', { container: choice.container });
        if (result.error) { void vscode.window.showErrorMessage('Docker: ' + result.error); return; }
        const folder = (await vscode.window.showInputBox({
          prompt: 'Linux folder in container ' + choice.container,
          value: '/',
          placeHolder: '/workspace',
          validateInput: value => !value || !value.startsWith('/') ? 'Use an absolute Linux path' : undefined
        }))?.trim();
        if (!folder) return;
        channel.postMessage(message('open-container', { container: choice.container, folder }));
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.viewContainerLogs', async () => {
        const answer = await requestContainerList(true);
        if (answer.error) { void vscode.window.showErrorMessage('Docker: ' + answer.error); return; }
        const containers = Array.isArray(answer.containers) ? answer.containers : [];
        if (containers.length === 0) {
          void vscode.window.showInformationMessage('No Docker containers found.');
          return;
        }
        const choice = await vscode.window.showQuickPick(
          containers.map(c => ({
            label: c.name,
            description: c.image || '',
            detail: c.status ? (c.id + ' · ' + c.status) : c.id,
            container: c.name
          })),
          { placeHolder: 'Select a container to view recent logs' }
        );
        if (!choice) return;
        const result = await requestContainerManage('container-logs', { container: choice.container, tail: 200 });
        if (result.error) { void vscode.window.showErrorMessage('Docker: ' + result.error); return; }
        const output = getDevContainerLogChannel();
        if (output) {
          output.appendLine('--- Logs: ' + choice.container + ' (last 200 lines) ---');
          output.appendLine(result.logs ? String(result.logs) : '(no logs)');
          output.show(true);
        }
      }));
      const devContainerTemplates = [
        {
          label: 'Node.js & TypeScript',
          description: 'mcr.microsoft.com/devcontainers/typescript-node:1-22-bookworm',
          config: {
            name: 'Node.js & TypeScript',
            image: 'mcr.microsoft.com/devcontainers/typescript-node:1-22-bookworm',
            forwardPorts: [3000],
            postCreateCommand: 'npm install'
          }
        },
        {
          label: 'Rust',
          description: 'mcr.microsoft.com/devcontainers/rust:1-1-bookworm',
          config: {
            name: 'Rust',
            image: 'mcr.microsoft.com/devcontainers/rust:1-1-bookworm',
            customizations: { vscode: { extensions: ['rust-lang.rust-analyzer'] } }
          }
        },
        {
          label: 'Python 3',
          description: 'mcr.microsoft.com/devcontainers/python:1-3.12-bookworm',
          config: {
            name: 'Python 3',
            image: 'mcr.microsoft.com/devcontainers/python:1-3.12-bookworm',
            customizations: { vscode: { extensions: ['ms-python.python'] } }
          }
        },
        {
          label: 'Go',
          description: 'mcr.microsoft.com/devcontainers/go:1-1.23-bookworm',
          config: {
            name: 'Go',
            image: 'mcr.microsoft.com/devcontainers/go:1-1.23-bookworm',
            customizations: { vscode: { extensions: ['golang.go'] } }
          }
        },
        {
          label: 'C++',
          description: 'mcr.microsoft.com/devcontainers/cpp:1-debian-12',
          config: {
            name: 'C++',
            image: 'mcr.microsoft.com/devcontainers/cpp:1-debian-12'
          }
        }
      ];
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.addDevContainerConfig', async () => {
        const folders = vscode.workspace.workspaceFolders || [];
        const first = folders[0];
        if (!first || /^(wsl|ssh-remote|attached-container)\+/i.test(first.uri.authority || '')) {
          void vscode.window.showInformationMessage('Open a local workspace folder first.');
          return;
        }
        const picked = await vscode.window.showQuickPick(devContainerTemplates, {
          placeHolder: 'Select a Dev Container configuration template'
        });
        if (!picked) return;
        const dirUri = vscode.Uri.joinPath(first.uri, '.devcontainer');
        const fileUri = vscode.Uri.joinPath(dirUri, 'devcontainer.json');
        const rootFileUri = vscode.Uri.joinPath(first.uri, '.devcontainer.json');
        let existingLabel = null;
        for (const [candidate, label] of [
          [fileUri, '.devcontainer/devcontainer.json'],
          [rootFileUri, '.devcontainer.json']
        ]) {
          try {
            await vscode.workspace.fs.stat(candidate);
            existingLabel = label;
            break;
          } catch { /* not present */ }
        }
        if (existingLabel) {
          const confirm = await vscode.window.showWarningMessage(
            existingLabel + ' already exists. Create/overwrite .devcontainer/devcontainer.json?',
            'Overwrite',
            'Cancel'
          );
          if (confirm !== 'Overwrite') return;
        }
        try {
          await vscode.workspace.fs.createDirectory(dirUri);
          const payload = new TextEncoder().encode(JSON.stringify(picked.config, null, 2) + '\n');
          await vscode.workspace.fs.writeFile(fileUri, payload);
          await vscode.commands.executeCommand('vscode.open', fileUri);
        } catch (err) {
          void vscode.window.showErrorMessage('Dev Containers: Failed to write configuration: ' + String(err));
        }
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.openDevContainerConfig', async () => {
        const folders = vscode.workspace.workspaceFolders || [];
        const first = folders[0];
        if (!first || /^(wsl|ssh-remote|attached-container)\+/i.test(first.uri.authority || '')) {
          void vscode.window.showInformationMessage('Open a local workspace folder first.');
          return;
        }
        const nested = vscode.Uri.joinPath(vscode.Uri.joinPath(first.uri, '.devcontainer'), 'devcontainer.json');
        const rootCfg = vscode.Uri.joinPath(first.uri, '.devcontainer.json');
        for (const candidate of [nested, rootCfg]) {
          try {
            await vscode.workspace.fs.stat(candidate);
            await vscode.commands.executeCommand('vscode.open', candidate);
            return;
          } catch { /* try next */ }
        }
        const choice = await vscode.window.showInformationMessage(
          'No devcontainer.json found in this workspace.',
          'Add Configuration Files...'
        );
        if (choice === 'Add Configuration Files...') {
          await vscode.commands.executeCommand('native-vscode.addDevContainerConfig');
        }
      }));
      // Gently offer "Reopen in Container" when a local workspace contains a devcontainer.json.
      void (async () => {
        const first = (vscode.workspace.workspaceFolders || [])[0];
        if (!first || /^(wsl|ssh-remote|attached-container)\+/i.test(first.uri.authority || '')) return;
        const candidates = [
          vscode.Uri.joinPath(first.uri, '.devcontainer', 'devcontainer.json'),
          vscode.Uri.joinPath(first.uri, '.devcontainer.json')
        ];
        for (const candidate of candidates) {
          try {
            await vscode.workspace.fs.stat(candidate);
            const action = await vscode.window.showInformationMessage(
              'Folder contains a Dev Container configuration file. Reopen folder to develop in a container.',
              'Reopen in Container'
            );
            if (action === 'Reopen in Container') {
              await vscode.commands.executeCommand('native-vscode.reopenInContainer');
            }
            return;
          } catch {}
        }
      })();
      // SSH port forwarding: the page owns sshKey and talks to the host's
      // authenticated /ssh/forwards endpoint on behalf of the extension host.
      const sshForwards = new Map();
      let sshPortsItem;
      const refreshSshPortsStatus = list => {
        if (!Array.isArray(list) || list.length === 0) {
          sshPortsItem?.hide();
          return;
        }
        if (!sshPortsItem) {
          sshPortsItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 50);
          sshPortsItem.command = 'native-vscode.manageSshPorts';
          context.subscriptions.push(sshPortsItem);
        }
        sshPortsItem.text = '$(plug) ' + list.length + (list.length === 1 ? ' port' : ' ports');
        sshPortsItem.tooltip = list
          .map(entry => {
            const lbl = portAttrLabel(entry.remotePort);
            return 'localhost:' + entry.localPort + ' -> ' + entry.host + ':' + entry.remotePort + (lbl ? (' (' + lbl + ')') : '');
          })
          .join('\n');
        sshPortsItem.show();
      };
      const promptedSshPorts = new Set();
      let detectedSshPorts = [];
      let lastPortAttrs = {};
      let lastPortTarget = null;
      const savedPortsKey = target => target && target.host
        ? ('native-vscode.savedPorts.' + (target.backend || 'ssh') + ':' + target.host)
        : null;
      const loadSavedPorts = target => {
        const key = savedPortsKey(target);
        if (!key || !context.globalState) return [];
        const raw = context.globalState.get(key);
        return Array.isArray(raw)
          ? raw.filter(p => p && Number.isInteger(p.remotePort) && p.remotePort >= 1 && p.remotePort <= 65535)
          : [];
      };
      const rememberSavedPort = async (target, remotePort, localPort) => {
        const key = savedPortsKey(target);
        if (!key || !context.globalState) return;
        const current = loadSavedPorts(target).filter(p => p.remotePort !== remotePort);
        current.push({ remotePort, localPort: localPort ?? null });
        await context.globalState.update(key, current.slice(-32));
      };
      const forgetSavedPort = async (target, remotePort) => {
        const key = savedPortsKey(target);
        if (!key || !context.globalState) return;
        const next = loadSavedPorts(target).filter(p => p.remotePort !== remotePort);
        await context.globalState.update(key, next);
      };
      const portAttrLabel = port => {
        const attr = lastPortAttrs[String(port)];
        return attr && attr.label ? attr.label : '';
      };
      let detectSshInFlight = false;
      let detectSshTimer;
      const pollDetectedSshPorts = async () => {
        if (detectSshInFlight) return;
        detectSshInFlight = true;
        try {
          const answer = await requestSshForward('ssh-forward-detect');
          if (!answer || answer.error) return;
          const ports = Array.isArray(answer.ports) ? answer.ports : [];
          detectedSshPorts = ports;
          const host = answer.host || 'remote';
          const backend = answer.backend || 'ssh';
          const portAttrs = (answer.portAttributes && typeof answer.portAttributes === 'object')
            ? answer.portAttributes
            : {};
          lastPortAttrs = portAttrs;
          if (answer.host) lastPortTarget = { backend, host: answer.host };
          for (const port of ports) {
            if (promptedSshPorts.has(port)) continue;
            promptedSshPorts.add(port);
            if (backend === 'wsl') {
              void vscode.window.showInformationMessage(
                'WSL port ' + port + ' is listening in ' + host + '.',
                'Open in Browser'
              ).then(async choice => {
                if (choice === 'Open in Browser') {
                  await vscode.env.openExternal(vscode.Uri.parse('http://localhost:' + port));
                }
              });
              continue;
            }
            const attr = portAttrs[String(port)] || {};
            const mode = attr.onAutoForward || 'notify';
            if (mode === 'ignore') continue;
            if (mode === 'silent' || mode === 'openBrowser') {
              void requestSshForward('ssh-forward-add', { remotePort: port, localPort: null }).then(async added => {
                if (added.error) { void vscode.window.showErrorMessage('Port forward: ' + added.error); return; }
                syncSshPortsStatus();
                if (mode === 'openBrowser') {
                  await vscode.env.openExternal(vscode.Uri.parse('http://localhost:' + added.localPort));
                }
              });
              continue;
            }
            const label = backend === 'docker' ? 'Container' : 'Remote';
            const portDesc = attr.label ? (port + ' (' + attr.label + ')') : String(port);
            void vscode.window.showInformationMessage(
              label + ' port ' + portDesc + ' is listening on ' + host + '.',
              'Forward & Open',
              'Forward'
            ).then(async choice => {
              if (choice !== 'Forward & Open' && choice !== 'Forward') return;
              const added = await requestSshForward('ssh-forward-add', { remotePort: port, localPort: null });
              if (added.error) { void vscode.window.showErrorMessage('Port forward: ' + added.error); return; }
              syncSshPortsStatus();
              if (choice === 'Forward & Open') {
                await vscode.env.openExternal(vscode.Uri.parse('http://localhost:' + added.localPort));
              }
            });
          }
        } finally {
          detectSshInFlight = false;
        }
      };
      const startSshPortDetection = () => {
        if (detectSshTimer) return;
        void pollDetectedSshPorts();
        detectSshTimer = setInterval(() => { void pollDetectedSshPorts(); }, 8000);
        context.subscriptions.push({ dispose: () => { clearInterval(detectSshTimer); detectSshTimer = undefined; } });
      };
      const syncSshPortsStatus = () => {
        void requestSshForward('ssh-forward-list').then(answer => {
          if (answer && !answer.error) {
            refreshSshPortsStatus(answer.forwards);
            startSshPortDetection();
          }
        });
      };
      const requestSshForward = (kind, fields = {}) => new Promise(resolve => {
        const id = crypto.randomUUID();
        const timer = setTimeout(() => {
          sshForwards.delete(id);
          resolve({ error: 'the host did not answer' });
        }, 30000);
        sshForwards.set(id, value => { clearTimeout(timer); resolve(value); });
        channel.postMessage(message(kind, { id, ...fields }));
      });
      const parsePortSpec = raw => {
        const trimmed = String(raw || '').trim();
        if (!trimmed) return null;
        const parts = trimmed.split(':');
        if (parts.length > 2) return null;
        const validPort = text => /^\d{1,5}$/.test(text) && Number(text) >= 1 && Number(text) <= 65535;
        if (parts.length === 1) {
          return validPort(parts[0]) ? { localPort: null, remotePort: Number(parts[0]) } : null;
        }
        return validPort(parts[0]) && validPort(parts[1])
          ? { localPort: Number(parts[0]), remotePort: Number(parts[1]) }
          : null;
      };
      const showForwardedActions = async (host, localPort, remotePort) => {
        const url = 'http://localhost:' + localPort;
        const picked = await vscode.window.showInformationMessage(
          'Forwarded SSH port ' + remotePort + ' on ' + host + ' to ' + url,
          'Open in Browser',
          'Copy URL'
        );
        if (picked === 'Open in Browser') {
          await vscode.env.openExternal(vscode.Uri.parse(url));
        } else if (picked === 'Copy URL') {
          await vscode.env.clipboard.writeText(url);
        }
      };
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.forwardSshPort', async () => {
        const spec = await vscode.window.showInputBox({
          prompt: 'Remote port (e.g. 3000) or local:remote (e.g. 8080:3000)',
          placeHolder: '3000',
          validateInput: value => parsePortSpec(value) ? undefined : 'Enter a port (1-65535) or local:remote'
        });
        const parsed = parsePortSpec(spec);
        if (!parsed) return;
        const answer = await requestSshForward('ssh-forward-add', parsed);
        if (answer.error) { void vscode.window.showErrorMessage('SSH port forward: ' + answer.error); return; }
        if (answer.host) {
          const target = lastPortTarget && lastPortTarget.host === answer.host
            ? lastPortTarget
            : { backend: lastPortTarget?.backend || 'ssh', host: answer.host };
          lastPortTarget = target;
          await rememberSavedPort(target, answer.remotePort, parsed.localPort);
        }
        syncSshPortsStatus();
        await showForwardedActions(answer.host || 'SSH', answer.localPort, answer.remotePort);
      }));
      context.subscriptions.push(vscode.commands.registerCommand('native-vscode.manageSshPorts', async () => {
        const answer = await requestSshForward('ssh-forward-list');
        if (answer.error) { void vscode.window.showErrorMessage('SSH port forward: ' + answer.error); return; }
        const list = Array.isArray(answer.forwards) ? answer.forwards : [];
        refreshSshPortsStatus(list);
        const target = lastPortTarget || (list[0]?.host ? { backend: 'ssh', host: list[0].host } : null);
        const activeSet = new Set(list.map(entry => entry.remotePort));
        const savedRestorable = loadSavedPorts(target).filter(entry => !activeSet.has(entry.remotePort));
        if (list.length === 0 && savedRestorable.length === 0 && detectedSshPorts.length === 0) {
          const action = await vscode.window.showInformationMessage('No active port forwards.', 'Forward Port...');
          if (action === 'Forward Port...') {
            await vscode.commands.executeCommand('native-vscode.forwardSshPort');
          }
          return;
        }
        const detectedItems = detectedSshPorts
          .filter(port => !activeSet.has(port))
          .map(port => {
            const lbl = portAttrLabel(port);
            return {
              label: '$(radio-tower) Forward detected port ' + port + (lbl ? (' (' + lbl + ')') : ''),
              description: 'Listening on remote',
              detectedPort: port
            };
          });
        const items = [
          ...list.map(entry => {
            const lbl = portAttrLabel(entry.remotePort);
            return {
              label: '$(plug) localhost:' + entry.localPort + ' -> ' + entry.host + ':' + entry.remotePort,
              description: (lbl ? (lbl + ' · ') : '') + 'http://localhost:' + entry.localPort,
              entry
            };
          }),
          ...detectedItems,
          ...(savedRestorable.length > 0
            ? [{
                label: '$(history) Restore Saved Ports (' + savedRestorable.map(p => p.remotePort).join(', ') + ')',
                description: 'Re-forward previously used ports',
                restoreSaved: savedRestorable
              }]
            : []),
          ...(list.length >= 2
            ? [{ label: '$(close-all) Stop All Forwarded Ports', description: list.length + ' active', stopAll: true }]
            : []),
          { label: '$(add) Forward a New Port...', addNew: true }
        ];
        const chosen = await vscode.window.showQuickPick(items, { placeHolder: 'Select a forwarded port' });
        if (!chosen) return;
        if (chosen.addNew) {
          await vscode.commands.executeCommand('native-vscode.forwardSshPort');
          return;
        }
        if (chosen.restoreSaved) {
          for (const saved of chosen.restoreSaved) {
            const added = await requestSshForward('ssh-forward-add', {
              remotePort: saved.remotePort,
              localPort: saved.localPort ?? null
            });
            if (added.error) {
              void vscode.window.showErrorMessage('Port forward ' + saved.remotePort + ': ' + added.error);
            }
          }
          syncSshPortsStatus();
          return;
        }
        if (chosen.stopAll) {
          const failed = [];
          for (const entry of list) {
            const stopped = await requestSshForward('ssh-forward-stop', { remotePort: entry.remotePort });
            if (stopped.error) {
              failed.push(entry.remotePort);
            } else if (stopped.stopped && target) {
              await forgetSavedPort(target, entry.remotePort);
            }
          }
          syncSshPortsStatus();
          if (failed.length) {
            void vscode.window.showErrorMessage('Could not stop ports: ' + failed.join(', '));
          } else {
            void vscode.window.showInformationMessage('Stopped all forwarded ports.');
          }
          return;
        }
        if (chosen.detectedPort) {
          const added = await requestSshForward('ssh-forward-add', { remotePort: chosen.detectedPort, localPort: null });
          if (added.error) { void vscode.window.showErrorMessage('Port forward: ' + added.error); return; }
          if (target) await rememberSavedPort(target, chosen.detectedPort, null);
          syncSshPortsStatus();
          await showForwardedActions(added.host || 'Remote', added.localPort, added.remotePort);
          return;
        }
        const url = 'http://localhost:' + chosen.entry.localPort;
        const action = await vscode.window.showQuickPick(
          [
            { label: '$(link-external) Open in Browser', action: 'open' },
            { label: '$(copy) Copy URL', description: url, action: 'copy' },
            { label: '$(debug-disconnect) Stop Forwarding', action: 'stop' }
          ],
          { placeHolder: 'Action for localhost:' + chosen.entry.localPort + ' -> ' + chosen.entry.remotePort }
        );
        if (!action) return;
        if (action.action === 'open') {
          await vscode.env.openExternal(vscode.Uri.parse(url));
        } else if (action.action === 'copy') {
          await vscode.env.clipboard.writeText(url);
        } else if (action.action === 'stop') {
          const stopped = await requestSshForward('ssh-forward-stop', { remotePort: chosen.entry.remotePort });
          if (stopped.error) { void vscode.window.showErrorMessage('SSH port forward: ' + stopped.error); return; }
          if (stopped.stopped) {
            if (target) await forgetSavedPort(target, chosen.entry.remotePort);
            void vscode.window.showInformationMessage('Stopped forwarding port ' + chosen.entry.remotePort);
          } else {
            void vscode.window.showInformationMessage('SSH port ' + chosen.entry.remotePort + ' was not actively forwarded.');
          }
          syncSshPortsStatus();
        }
      }));
      syncSshPortsStatus();
      channel.onmessage = ({ data }) => {
        if (matches(data, 'ssh-forward-result')) {
          sshForwards.get(data.id)?.(data);
          sshForwards.delete(data.id);
          return;
        }
        if (matches(data, 'ssh-list-result')) {
          sshLists.get(data.id)?.({ hosts: Array.isArray(data.hosts) ? data.hosts : [], error: data.error });
          sshLists.delete(data.id);
          return;
        }
        if (matches(data, 'ssh-add-host-result')) {
          sshAddRequests.get(data.id)?.({ host: data.host, error: data.error });
          sshAddRequests.delete(data.id);
          return;
        }
        if (matches(data, 'ssh-remove-host-result')) {
          sshRemoveRequests.get(data.id)?.({ host: data.host, error: data.error });
          sshRemoveRequests.delete(data.id);
          return;
        }
        if (matches(data, 'ssh-read-pubkey-result')) {
          sshPubkeyRequests.get(data.id)?.({ name: data.name, key: data.key, error: data.error });
          sshPubkeyRequests.delete(data.id);
          return;
        }
        if (matches(data, 'ssh-reconnect-result')) {
          sshReconnectRequests.get(data.id)?.({ host: data.host, reconnected: Boolean(data.reconnected), error: data.error });
          sshReconnectRequests.delete(data.id);
          return;
        }
        if (matches(data, 'local-terminal-info-result')) {
          localTerminalInfoRequests.get(data.id)?.({
            shells: Array.isArray(data.shells) ? data.shells : [],
            defaultShell: typeof data.defaultShell === 'string' ? data.defaultShell : '',
            error: data.error
          });
          localTerminalInfoRequests.delete(data.id);
          return;
        }
        if (matches(data, 'local-terminal-set-default-result')) {
          localTerminalSetDefaultRequests.get(data.id)?.({
            defaultShell: typeof data.defaultShell === 'string' ? data.defaultShell : '',
            error: data.error
          });
          localTerminalSetDefaultRequests.delete(data.id);
          return;
        }
        if (matches(data, 'local-terminal-profiles-path-result')) {
          localTerminalProfilesPathRequests.get(data.id)?.({
            path: typeof data.path === 'string' ? data.path : '',
            error: data.error
          });
          localTerminalProfilesPathRequests.delete(data.id);
          return;
        }
        if (matches(data, 'local-terminal-data')) {
          const entry = localTerminals.get(data.id);
          if (entry && typeof data.data === 'string') {
            for (const title of extractOscTitles(entry, data.data)) {
              entry.nameEmitter.fire(title);
            }
            entry.writeEmitter.fire(data.data);
          }
          return;
        }
        if (matches(data, 'local-terminal-exit')) {
          const entry = localTerminals.get(data.id);
          if (entry) {
            if (typeof data.error === 'string' && data.error) {
              entry.writeEmitter.fire('\r\n[' + data.error + ']\r\n');
            }
            localTerminals.delete(data.id);
            entry.closeEmitter.fire(typeof data.code === 'number' ? data.code : 0);
          }
          return;
        }
        if (matches(data, 'container-list-result')) {
          containerLists.get(data.id)?.({ containers: Array.isArray(data.containers) ? data.containers : [], error: data.error });
          containerLists.delete(data.id);
          return;
        }
        if (matches(data, 'container-manage-result')) {
          containerManageRequests.get(data.id)?.({ container: data.container, logs: data.logs, error: data.error });
          containerManageRequests.delete(data.id);
          return;
        }
        if (matches(data, 'recent-workspaces-result')) {
          recentWorkspaceRequests.get(data.id)?.({
            entries: Array.isArray(data.entries) ? data.entries : [],
            removed: typeof data.removed === 'number' ? data.removed : undefined,
            error: data.error
          });
          recentWorkspaceRequests.delete(data.id);
          return;
        }
        if (matches(data, 'wsl-list-result')) {
          wslLists.get(data.id)?.({ distros: Array.isArray(data.distros) ? data.distros : [], error: data.error });
          wslLists.delete(data.id);
          return;
        }
        if (matches(data, 'wait')) {
          if (typeof data.id === 'string' && data.id.length < 128) {
            const paths = Array.isArray(data.paths) ? data.paths.map(String) : [];
            waits.set(data.id, {
              remaining: new Set(paths),
              seen: new Set(),
              expected: paths.length > 0
            });
            checkWaits();
          }
          return;
        }
        if (matches(data, 'update')) { showUpdate(data); return; }
        if (matches(data, 'update-progress')) { showUpdateProgress(data); return; }
        if (matches(data, 'devcontainer-progress') && typeof data.stage === 'string') {
          if (data.stage.trim()) vscode.window.setStatusBarMessage?.('$(sync~spin) Dev Container: ' + data.stage, 30000);
          return;
        }
        if (matches(data, 'devcontainer-log') && typeof data.line === 'string') {
          getDevContainerLogChannel()?.appendLine(data.line);
          return;
        }
        if (!matches(data, 'drop')) return;
        if (data.error) { void vscode.window.showWarningMessage(data.error); return; }
        const resources = Array.isArray(data.resources) ? data.resources : [];
        if (!data.paths.length && !resources.length) void vscode.window.showWarningMessage('Drop an existing file.');
        if (data.folderUri) {
          const root = vscode.Uri.from(data.folderUri);
          for (const path of data.paths) void vscode.commands.executeCommand('vscode.open', vscode.Uri.joinPath(root, path), { preview: false });
        }
        for (const resource of resources) void vscode.commands.executeCommand('vscode.open', vscode.Uri.from(resource), { preview: false });
      };
      channel.postMessage(message('ready'));
      context.subscriptions.push({ dispose() {
        // A restart disposes the extension without closing its editors, so
        // waits are not released here; the host releases them on window close.
        waits.clear();
        channel.postMessage(message('dispose'));
        channel.close();
      } });
    };
    return;
  }

  if (typeof window === 'undefined') return;
  if (window !== window.top) {
    if (!workerUrl(location.href)) return;
    // The extension host worker is created per window; its blob URL scopes the
    // BroadcastChannel to this window, so a drop stays where it was dropped.
    let channel;
    const pendingRelay = [];
    const NativeWorker = window.Worker;
    window.Worker = class extends NativeWorker {
      constructor(url, options) {
        super(url, options);
        if (channel) return;
        channel = new BroadcastChannel(channelName);
        for (const data of pendingRelay.splice(0)) channel.postMessage(data);
        channel.onmessage = ({ data }) => {
          if (matches(data, 'request') || matches(data, 'ready') || matches(data, 'dispose') ||
              matches(data, 'reveal') || matches(data, 'update-download') ||
              matches(data, 'update-check') || matches(data, 'update-apply') ||
              matches(data, 'wait-done') || matches(data, 'roots') ||
              matches(data, 'wsl-list') || matches(data, 'open-wsl') ||
              matches(data, 'ssh-list') || matches(data, 'ssh-add-host') || matches(data, 'ssh-remove-host') || matches(data, 'ssh-read-pubkey') || matches(data, 'ssh-reconnect') || matches(data, 'open-ssh') ||
              matches(data, 'container-list') || matches(data, 'container-list-all') || matches(data, 'container-stop') || matches(data, 'container-remove') || matches(data, 'container-start') || matches(data, 'container-logs') || matches(data, 'open-container') ||
              matches(data, 'reopen-devcontainer') || matches(data, 'rebuild-devcontainer') || matches(data, 'reopen-locally') ||
              matches(data, 'ssh-forward-add') || matches(data, 'ssh-forward-list') ||
              matches(data, 'ssh-forward-stop') || matches(data, 'ssh-forward-detect') ||
              matches(data, 'local-terminal-info') || matches(data, 'local-terminal-set-default') || matches(data, 'local-terminal-profiles-path') || matches(data, 'local-terminal-open') ||
              matches(data, 'local-terminal-input') || matches(data, 'local-terminal-resize') || matches(data, 'local-terminal-close') ||
              matches(data, 'recent-workspaces-list') || matches(data, 'recent-workspaces-remove') || matches(data, 'recent-workspaces-clear') || matches(data, 'open-local') ||
              matches(data, 'open-host-log') || matches(data, 'open-logs-folder') || matches(data, 'open-ssh-config')) parent.postMessage(data, origin);
        };
      }
    };
    // BroadcastChannel is scoped to the isolated worker/iframe origin. Only this
    // frame relays requests across the origin boundary, to the Workbench parent.
    addEventListener('message', event => {
      if (event.source !== parent || event.origin !== origin ||
          !(matches(event.data, 'response') || matches(event.data, 'drop') ||
            matches(event.data, 'update') || matches(event.data, 'update-progress') || matches(event.data, 'devcontainer-progress') || matches(event.data, 'devcontainer-log') ||
            matches(event.data, 'wait') || matches(event.data, 'wsl-list-result') ||
            matches(event.data, 'ssh-list-result') || matches(event.data, 'ssh-add-host-result') || matches(event.data, 'ssh-remove-host-result') || matches(event.data, 'ssh-read-pubkey-result') || matches(event.data, 'ssh-reconnect-result') ||
            matches(event.data, 'container-list-result') || matches(event.data, 'container-manage-result') ||
            matches(event.data, 'recent-workspaces-result') ||
            matches(event.data, 'ssh-forward-result') ||
            matches(event.data, 'local-terminal-info-result') || matches(event.data, 'local-terminal-set-default-result') || matches(event.data, 'local-terminal-profiles-path-result') ||
            matches(event.data, 'local-terminal-data') ||
            matches(event.data, 'local-terminal-exit'))) return;
      // The official iframe forwards parent messages to its worker itself; only
      // channel traffic stays in this frame.
      event.stopImmediatePropagation();
      if (channel) channel.postMessage(event.data); else pendingRelay.push(event.data);
    }, true);
    return;
  }
  if (location.origin !== origin || !window.chrome?.webview) return;
  const webview = window.chrome.webview;
  // `--wait` markers carried by the URL the host opened.
  const waitParams = new URL(location.href).searchParams;
  const waitIds = waitParams.getAll('nativeWait');
  const waitPaths = waitParams.getAll('nativeWaitPath');
  // The extension host reports the live folder list; validate it before it
  // reaches both the router and the host.
  let pendingRoots = null;
  // The host applies root lists in order, so send one at a time and keep only
  // the latest waiting list: a stale answer must never desync the two tables.
  let waitingRoots = null;
  const validateRoots = value => {
    if (!Array.isArray(value) || value.length > 32) return null;
    const next = [];
    for (const entry of value) {
      const raw = entry?.path;
      // A drive root arrives as `/d:/`; matching and slicing use `/d:`.
      const path = typeof raw === 'string' ? raw.replace(/\/+$/, '') : raw;
      if (typeof path !== 'string' || !/^\/[a-zA-Z]:(\/|$)/.test(path) ||
          path.indexOf(':', 3) !== -1 || path.includes('\\') ||
          path.split('/').some(part => part === '..')) return null;
      next.push({ index: next.length, path, folded: path.toLowerCase() });
    }
    return next.length ? next : null;
  };
  const sendRoots = () => {
    if (pendingRoots || !waitingRoots) return;
    // The router switches only after the host confirms this exact list, so a
    // rejected update cannot leave the two sides disagreeing.
    pendingRoots = { id: crypto.randomUUID(), roots: waitingRoots };
    waitingRoots = null;
    webview.postMessage(JSON.stringify(message('native-io-roots', {
      id: pendingRoots.id,
      roots: pendingRoots.roots.map(({ index, path }) => ({ index, path }))
    })));
  };
  const applyRoots = value => {
    const next = validateRoots(value);
    if (!next) return;
    waitingRoots = next;
    sendRoots();
  };
  const large = new Map();
  const pendingDrops = [];
  let dropRelay;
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
  function armLarge(id, item) {
    clearTimeout(item.timer);
    item.timer = setTimeout(() => failLarge(id, 'Native I/O timed out'), timeout);
  }
  function failLarge(id, error) {
    const item = large.get(id);
    if (!item) return;
    if (item.read) {
      try { webview.postMessage(JSON.stringify(message('native-io-read-cancel', { id }))); } catch { /* Preserve the original failure. */ }
    }
    takeLarge(id)?.(undefined, error);
  }
  function cancelReads(error) {
    for (const [id, item] of large) if (item.read) failLarge(id, error);
  }
  let receiveChanges;
  webview.addEventListener('message', ({ data }) => {
    if (matches(data, 'native-io-changes')) receiveChanges?.(data.changes);
    if (matches(data, 'native-io-error')) failLarge(data.id, data.error);
    if (matches(data, 'native-io-empty')) {
      const item = large.get(data.id);
      if (item?.read && data.offset === 0 && data.size === 0 && data.done === true) takeLarge(data.id)?.(new ArrayBuffer(0));
      else if (item?.read) failLarge(data.id, 'Invalid native empty read');
    }
    if (matches(data, 'native-io-open-files-result')) takeLarge(data.id)?.(data.resources, data.error);
    if (matches(data, 'native-io-open-folder-result')) takeLarge(data.id)?.(data.path, data.error);
    if (matches(data, 'native-io-save-file-result')) takeLarge(data.id)?.(data.resource, data.error);
    if (matches(data, 'native-io-secret-result')) takeLarge(data.id)?.(data, data.error);
    if (matches(data, 'native-io-roots-result')) {
      // Only the answer to the request in flight may change the router.
      if (!pendingRoots || data.id !== pendingRoots.id) return;
      if (data.ok) {
        roots.length = 0;
        roots.push(...pendingRoots.roots);
      }
      pendingRoots = null;
      // A newer list may have arrived while this one was in flight.
      sendRoots();
    }
    if (matches(data, 'native-io-drop')) {
      const drop = message('drop', { paths: data.paths || [], resources: data.resources || [], error: data.error, folderUri: workspaceRoot() });
      if (dropRelay && !frames().some(frame => frame.source === dropRelay.source && frame.target === dropRelay.target)) dropRelay = undefined;
      if (dropRelay) dropRelay.source.postMessage(drop, dropRelay.target);
      else pendingDrops.push(drop);
    }
    if (matches(data, 'native-io-update')) {
      const update = message('update', { version: data.version, sha256: data.sha256, bytes: data.bytes, url: data.url });
      if (dropRelay && !frames().some(frame => frame.source === dropRelay.source && frame.target === dropRelay.target)) dropRelay = undefined;
      if (dropRelay) dropRelay.source.postMessage(update, dropRelay.target);
      else pendingDrops.push(update);
    }
    if (matches(data, 'native-io-update-progress')) {
      const progress = message('update-progress', { state: data.state, version: data.version, file: data.file, message: data.message, canApply: Boolean(data.canApply) });
      if (dropRelay && !frames().some(frame => frame.source === dropRelay.source && frame.target === dropRelay.target)) dropRelay = undefined;
      if (dropRelay) dropRelay.source.postMessage(progress, dropRelay.target);
      else pendingDrops.push(progress);
    }
    if (matches(data, 'native-io-devcontainer-progress')) {
      const progress = message('devcontainer-progress', { stage: String(data.stage || '') });
      if (dropRelay && !frames().some(frame => frame.source === dropRelay.source && frame.target === dropRelay.target)) dropRelay = undefined;
      if (dropRelay) dropRelay.source.postMessage(progress, dropRelay.target);
    }
    if (matches(data, 'native-io-devcontainer-log')) {
      const logMsg = message('devcontainer-log', { line: String(data.line || '') });
      if (dropRelay && !frames().some(frame => frame.source === dropRelay.source && frame.target === dropRelay.target)) dropRelay = undefined;
      if (dropRelay) dropRelay.source.postMessage(logMsg, dropRelay.target);
    }
  });
  webview.addEventListener('sharedbufferreceived', event => {
    const data = event.additionalData;
    if (!matches(data, 'native-io-read')) return;
    const buffer = event.getBuffer();
    const item = large.get(data.id);
    try {
      if (!item?.read) return;
      const { offset, size, done } = data;
      const state = item.read;
      if (!Number.isSafeInteger(offset) || !Number.isSafeInteger(size) || typeof done !== 'boolean' ||
          offset < 0 || size < 0 || size > maxRead || buffer.byteLength > maxWrite ||
          (state.size !== undefined && state.size !== size) || offset !== state.offset ||
          (buffer.byteLength === 0 && size !== 0)) throw new Error('Invalid native read chunk');
      const end = offset + buffer.byteLength;
      if (end > size || done !== (end === size)) throw new Error('Invalid native read boundary');
      state.size = size;
      state.buffer ??= new Uint8Array(size);
      state.buffer.set(new Uint8Array(buffer), offset);
      state.offset = end;
    } catch (error) { failLarge(data.id, String(error)); }
    finally { webview.releaseBuffer(buffer); }
    if (!large.has(data.id)) return;
    if (data.done) {
      const result = item.read.buffer.buffer;
      takeLarge(data.id)?.(result);
      return;
    }
    armLarge(data.id, item);
    try { webview.postMessage(JSON.stringify(message('native-io-read-next', { id: data.id, offset: item.read.offset }))); }
    catch (error) { failLarge(data.id, String(error)); }
  });
  function providerError(text, status) {
    const code = { 403: 'NoPermissions', 404: 'EntryNotFound', 409: 'EntryExists',
      422: 'EntryIsADirectory', 424: 'EntryNotADirectory' }[status] || 'Unavailable';
    return Object.assign(new Error(text), { name: code + ' (FileSystemError)' });
  }
  function workspaceRoot() {
    return JSON.parse(document.getElementById('vscode-workbench-web-configuration').getAttribute('data-settings')).folderUri;
  }
  async function request(op, path, { bytes, rootIndex, ...rest } = {}) {
    try {
      const metadata = JSON.stringify({ op, path, rootIndex, ...rest });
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
        method: 'POST', headers: { 'Content-Type': contentType }, body, signal: AbortSignal.timeout(timeout)
      });
      const nativeStatus = response.headers.get('native-io-status');
      if (nativeStatus) throw providerError(await response.text(), Number(nativeStatus));
      if (response.status === 204 && op === 'read') {
        const id = crypto.randomUUID();
        return await new Promise((resolve, reject) => {
          const reply = (value, error, status) => error ? reject(providerError(error, status)) : resolve(value);
          const item = { reply, timer: 0, read: { buffer: undefined, offset: 0, size: undefined } };
          large.set(id, item);
          armLarge(id, item);
          try { webview.postMessage(JSON.stringify(message('native-io-read', { id, path, rootIndex }))); }
          catch (error) { failLarge(id, String(error)); }
        });
      }
      if (!response.ok) throw providerError(await response.text(), response.status);
      return op === 'read' ? await response.arrayBuffer() : await response.json();
    } catch (error) {
      if (error.name.endsWith(' (FileSystemError)')) throw error;
      throw providerError(String(error));
    }
  }

  // A remote (WSL) window opens Linux folders, which a Windows picker cannot
  // name: there the patched dialog seam falls back to the Workbench's own
  // remote-aware pickers. The check is lazy because the page config may not
  // be parsed yet when this script runs.
  const localDialogs = () => {
    try {
      const tag = document.getElementById('vscode-workbench-web-configuration');
      const settings = tag && JSON.parse(tag.getAttribute('data-settings'));
      const host = new URL(origin).host;
      return !settings || !settings.remoteAuthority || settings.remoteAuthority === host;
    } catch { return true; }
  };
  const nativeDialog = (name, impl) => Object.defineProperty(globalThis, name, {
    configurable: true,
    get: () => (localDialogs() ? impl : undefined)
  });

  nativeDialog('__nativeSaveFile', options => new Promise((resolve, reject) => {
    const id = crypto.randomUUID();
    // A native modal picker has no renderer-side deadline; the page owns cancellation.
    large.set(id, { reply: (resource, error) => error ? reject(new Error(error)) : resolve(resource), timer: 0 });
    try { webview.postMessage(JSON.stringify(message('native-io-save-file', { id, defaultUri: options?.defaultUri, title: options?.title, filters: options?.filters }))); }
    catch (error) { takeLarge(id)?.(undefined, String(error)); }
  }));

  globalThis.__nativeUpdateDownload = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-update-download'))); }
    catch { /* Best effort: the host answers with progress messages. */ }
  };

  globalThis.__nativeUpdateCheck = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-update-check'))); }
    catch { /* Best effort. */ }
  };

  globalThis.__nativeUpdateApply = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-update-apply'))); }
    catch { /* Best effort: the host answers with progress messages. */ }
  };

  globalThis.__nativeReveal = path => {
    try { webview.postMessage(JSON.stringify(message('native-io-reveal', { path: String(path) }))); }
    catch { /* Revealing is best effort. */ }
  };

  globalThis.__nativeOpenHostLog = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-open-host-log'))); }
    catch { /* Best effort. */ }
  };

  globalThis.__nativeOpenLogsFolder = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-open-logs-folder'))); }
    catch { /* Best effort. */ }
  };

  globalThis.__nativeOpenSshConfig = () => {
    try { webview.postMessage(JSON.stringify(message('native-io-open-ssh-config'))); }
    catch { /* Best effort. */ }
  };

  nativeDialog('__nativeOpenFolder', options => new Promise((resolve, reject) => {
    const id = crypto.randomUUID();
    const fields = typeof options === 'object' && options
      ? { defaultUri: options.defaultUri, title: options.title }
      : {};
    // A native modal picker has no renderer-side deadline; the page owns cancellation.
    large.set(id, { reply: (path, error) => {
      if (error) { reject(new Error(error)); return; }
      if (!path) { resolve(undefined); return; }
      // The dialog seam revives this into a vscode-remote URI; fold the
      // Windows drive into the /d:/ form the Workbench expects.
      const slash = String(path).replace(/\\/g, '/');
      const rooted = /^[a-zA-Z]:\//.test(slash)
        ? '/' + slash[0].toLowerCase() + slash.slice(1)
        : slash.startsWith('/') ? slash : '/' + slash;
      resolve({ scheme: 'vscode-remote', authority, path: rooted });
    }, timer: 0 });
    try { webview.postMessage(JSON.stringify(message('native-io-open-folder', { id, ...fields }))); }
    catch (error) { takeLarge(id)?.(undefined, String(error)); }
  }));

  nativeDialog('__nativeOpenFiles', options => new Promise((resolve, reject) => {
    const id = crypto.randomUUID();
    const multiple = typeof options === 'boolean' ? options : options?.canSelectMany ?? false;
    const fields = typeof options === 'object' && options
      ? { filters: options.filters, defaultUri: options.defaultUri, title: options.title }
      : {};
    // A native modal picker has no renderer-side deadline; the page owns cancellation.
    large.set(id, { reply: (resources, error) => error ? reject(new Error(error)) : resolve(resources?.length ? resources : undefined), timer: 0 });
    try { webview.postMessage(JSON.stringify(message('native-io-open-files', { id, multiple, ...fields }))); }
    catch (error) { takeLarge(id)?.(undefined, String(error)); }
  }));

  const secretRequest = (kind, fields) => new Promise((resolve, reject) => {
    const id = crypto.randomUUID();
    large.set(id, { reply: (data, error) => error ? reject(new Error(error)) : resolve(data || {}), timer: 0 });
    try { webview.postMessage(JSON.stringify(message(kind, { id, ...fields }))); }
    catch (error) { takeLarge(id)?.(undefined, String(error)); }
  });
  // Injected into the Workbench bootstrap by the host; the values are
  // DPAPI-encrypted by the native side before they touch the disk.
  globalThis.__nativeSecretStorageProvider = {
    type: 'persisted',
    get: key => secretRequest('native-io-secret-get', { key }).then(data => data.value),
    set: (key, value) => secretRequest('native-io-secret-set', { key, value }).then(() => undefined),
    delete: key => secretRequest('native-io-secret-delete', { key }).then(() => undefined),
    keys: () => secretRequest('native-io-secret-keys', {}).then(data => data.keys || [])
  };

  // Pinned internal embedding seam: called before the stock remote provider is registered.
  globalThis.__nativeWorkspaceProvider = (original, parseGlob) => {
    // An empty root list still registers the wrapper: every method falls back
    // to the stock provider per path, and a later Add Folder update can take
    // over without a reload.
    // Longest matching root wins, so a nested folder root is not shadowed by
    // its parent.
    const resolve = uri => {
      if (uri?.scheme !== 'vscode-remote' || uri.authority !== authority ||
          typeof uri.path !== 'string') return undefined;
      const path = uri.path.toLowerCase();
      let best = null;
      for (const root of roots) {
        const prefix = `${root.folded}/`;
        if (path !== root.folded && !path.startsWith(prefix)) continue;
        if (!best || root.folded.length > best.folded.length) best = root;
      }
      if (!best) return undefined;
      return {
        root: best,
        rootIndex: best.index,
        relative: uri.path.length === best.path.length ? '' : uri.path.slice(best.path.length + 1)
      };
    };
    const listeners = new Set();
    const watches = new Set();
    let disposed = false;
    const emit = changes => { for (const { listener, thisArgs } of listeners) listener.call(thisArgs, changes); };
    const compile = (base, patterns) => patterns?.map(pattern => parseGlob(
      typeof pattern === 'string' && !pattern.startsWith('**') && !/^(?:[a-z]:)?[\\/]/i.test(pattern)
        ? { base, pattern } : pattern, { ignoreCase: true }));
    receiveChanges = entries => {
      if (!watches.size || !Array.isArray(entries)) return;
      const batches = new Map();
      for (const entry of entries) {
        if (!Array.isArray(entry)) continue;
        const [rootIndex, path, type] = entry;
        const root = roots.find(candidate => candidate.index === rootIndex);
        if (!root || ![0, 1, 2].includes(type) || typeof path !== 'string' ||
            path.split('/').some(part => !part || part === '.' || part === '..' || /[\x00\\:]/.test(part))) continue;
        const candidate = path.toLowerCase();
        const matched = new Set();
        for (const watch of watches) {
          // The root table can be reordered; the watch follows the folder,
          // not its position.
          if (watch.rootPath !== root.folded) continue;
          const prefix = watch.path ? `${watch.path}/` : '';
          if (candidate !== watch.path && (!candidate.startsWith(prefix) ||
              (!watch.recursive && candidate.slice(prefix.length).includes('/')))) continue;
          const { cId, filter, excludes, includes } = watch;
          if (matched.has(cId) || (filter !== undefined && !(filter & (2 << type)))) continue;
          const resource = watch.uri.with({ path: `${root.path}/${path}`, query: '', fragment: '' });
          if (excludes?.some(match => match(resource.fsPath)) ||
              (includes && !includes.some(match => match(resource.fsPath)))) continue;
          matched.add(cId);
          if (!batches.has(cId)) batches.set(cId, []);
          batches.get(cId).push({ resource, type, cId });
        }
      }
      for (const batch of batches.values()) emit(batch);
    };
    const mutate = async (op, uri, options, type) => {
      const target = resolve(uri);
      if (!target) throw providerError('Cannot mutate outside the native workspace', 403);
      const result = await request(op, target.relative, { ...options, rootIndex: target.rootIndex });
      emit([{ resource: uri, type: typeof type === 'function' ? type(result) : type }]);
    };
    return {
      capabilities: 2 | (1 << 12), // FileReadWrite | Trash: reads use SharedBuffer; delete supports Windows Recycle Bin.
      dispose() {
        if (disposed) return;
        disposed = true;
        listeners.clear();
        watches.clear();
        receiveChanges = undefined;
        cancelReads('Native I/O disposed');
        original.dispose();
      },
      onDidChangeCapabilities: original.onDidChangeCapabilities,
      onDidChangeFile(listener, thisArgs, disposables) {
        const entry = { listener, thisArgs };
        listeners.add(entry);
        const remote = original.onDidChangeFile(listener, thisArgs);
        const subscription = { dispose() { listeners.delete(entry); remote.dispose(); } };
        disposables?.push(subscription);
        return subscription;
      },
      watch(uri, options) {
        const target = resolve(uri);
        if (!target) return original.watch(uri, options);
        const watch = { uri, rootPath: target.root.folded, path: target.relative.toLowerCase(), recursive: options.recursive,
          cId: options.correlationId, filter: options.filter,
          excludes: compile(uri.fsPath, options.excludes), includes: compile(uri.fsPath, options.includes) };
        watches.add(watch);
        return { dispose() { watches.delete(watch); } };
      },
      stat(uri) { const target = resolve(uri); return target ? request('stat', target.relative, target) : original.stat(uri); },
      readdir(uri) { const target = resolve(uri); return target ? request('readdir', target.relative, target) : original.readdir(uri); },
      async readFile(uri, options) {
        const target = resolve(uri);
        return target ? new Uint8Array(await request('read', target.relative, target)) : original.readFile(uri, options);
      },
      writeFile(uri, bytes, options) {
        const target = resolve(uri);
        return target ? mutate('write', uri, { bytes, create: options.create, overwrite: options.overwrite }, created => created ? 1 : 0)
          : original.writeFile(uri, bytes, options);
      },
      mkdir(uri) { const target = resolve(uri); return target ? mutate('mkdir', uri, {}, 1) : original.mkdir(uri); },
      delete(uri, options) {
        const target = resolve(uri);
        return target
          ? mutate('delete', uri, { recursive: options.recursive, useTrash: Boolean(options && options.useTrash) }, 2)
          : original.delete(uri, options);
      },
      async rename(from, to, options) {
        const source = resolve(from), target = resolve(to);
        if (!source && !target) return original.rename(from, to, options);
        if (!source || !target) throw providerError('Cannot rename across the native workspace boundary', 403);
        if (await request('rename', source.relative, { to: target.relative, overwrite: options.overwrite, rootIndex: source.rootIndex, toRootIndex: target.rootIndex })) {
          emit([{ resource: from, type: 2 }, { resource: to, type: 1 }]);
        }
      }
    };
  };
  // Frame-checked messages: each one only runs for the extension-host iframe
  // and after the browser's own dispatch was stopped.
  const frameAction = data => {
    const postToFrames = payload => {
      for (const frame of frames()) frame.source.postMessage(payload, frame.target);
    };
    if (matches(data, 'update-download')) return () => globalThis.__nativeUpdateDownload?.();
    if (matches(data, 'update-check')) return () => globalThis.__nativeUpdateCheck?.();
    if (matches(data, 'update-apply')) return () => globalThis.__nativeUpdateApply?.();
    if (matches(data, 'reveal')) return () => globalThis.__nativeReveal(data.path);
    if (matches(data, 'open-host-log')) return () => globalThis.__nativeOpenHostLog?.();
    if (matches(data, 'open-logs-folder')) return () => globalThis.__nativeOpenLogsFolder?.();
    if (matches(data, 'open-ssh-config')) return () => globalThis.__nativeOpenSshConfig?.();
    if (matches(data, 'roots')) return () => applyRoots(data.roots);
    if (matches(data, 'wsl-list')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const answer = result => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('wsl-list-result', { id: data.id, distros: result.distros, error: result.error }),
            frame.target);
        }
      };
      // The host owns wsl.exe; its protocol pool answers off the UI thread.
      request('wsl-list', '').then(
        value => answer({ distros: value?.distros }),
        error => answer({ error: String(error) }));
    };
    if (matches(data, 'ssh-list')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const answer = result => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('ssh-list-result', { id: data.id, hosts: result.hosts, error: result.error }),
            frame.target);
        }
      };
      request('ssh-list', '').then(
        value => answer({ hosts: value?.hosts }),
        error => answer({ error: String(error) }));
    };
    if (matches(data, 'container-list') || matches(data, 'container-list-all')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const op = matches(data, 'container-list-all') ? 'container-list-all' : 'container-list';
      const answer = result => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('container-list-result', { id: data.id, containers: result.containers, error: result.error }),
            frame.target);
        }
      };
      request(op, '').then(
        value => answer({ containers: value?.containers }),
        error => answer({ error: String(error) }));
    };
    if (matches(data, 'recent-workspaces-list') || matches(data, 'recent-workspaces-remove') || matches(data, 'recent-workspaces-clear')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const op = matches(data, 'recent-workspaces-list') ? 'recent-workspaces-list'
        : matches(data, 'recent-workspaces-remove') ? 'recent-workspaces-remove' : 'recent-workspaces-clear';
      const payload = op === 'recent-workspaces-remove'
        ? { entry: data.entry }
        : op === 'recent-workspaces-clear'
          ? { missingOnly: Boolean(data.missingOnly) }
          : undefined;
      request(op, '', payload).then(
        value => postToFrames(message('recent-workspaces-result', {
          id: data.id,
          entries: Array.isArray(value?.entries) ? value.entries : [],
          removed: typeof value?.removed === 'number' ? value.removed : undefined
        })),
        error => postToFrames(message('recent-workspaces-result', {
          id: data.id,
          error: String(error)
        }))
      );
    };
    if (matches(data, 'container-stop') || matches(data, 'container-remove') || matches(data, 'container-start') || matches(data, 'container-logs')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const op = matches(data, 'container-stop') ? 'container-stop'
        : matches(data, 'container-start') ? 'container-start'
        : matches(data, 'container-logs') ? 'container-logs' : 'container-remove';
      const payload = {
        container: typeof data.container === 'string' ? data.container : '',
        force: Boolean(data.force),
        tail: typeof data.tail === 'number' ? data.tail : undefined
      };
      request(op, '', payload).then(
        value => postToFrames(message('container-manage-result', {
          id: data.id,
          container: value?.container || payload.container,
          logs: typeof value?.logs === 'string' ? value.logs : undefined
        })),
        error => postToFrames(message('container-manage-result', {
          id: data.id,
          error: String(error)
        }))
      );
    };
    if (matches(data, 'ssh-forward-add') || matches(data, 'ssh-forward-list') || matches(data, 'ssh-forward-stop') || matches(data, 'ssh-forward-detect')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const answer = payload => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('ssh-forward-result', { id: data.id, ...payload }),
            frame.target);
        }
      };
      const params = new URL(location.href).searchParams;
      const sshHost = params.get('ssh');
      const sshKey = params.get('sshKey');
      const container = params.get('container');
      const containerKey = params.get('containerKey');
      const distro = params.get('wsl');
      const wslKey = params.get('wslKey');
      const isList = matches(data, 'ssh-forward-list');
      const isDetect = matches(data, 'ssh-forward-detect');
      const isStop = matches(data, 'ssh-forward-stop');
      if (distro && wslKey) {
        if (isList) {
          answer({ backend: 'wsl', forwards: [] });
          return;
        }
        if (!isDetect) {
          answer({ error: 'WSL2 forwards localhost ports automatically' });
          return;
        }
        fetch(origin + '/wsl/detected-ports?distro=' + encodeURIComponent(distro), {
          method: 'GET',
          headers: { 'X-Native-Wsl-Key': wslKey }
        })
          .then(async response => {
            const json = await response.json().catch(() => ({}));
            if (!response.ok) { answer({ error: json.error || ('HTTP ' + response.status) }); return; }
            answer(json);
          })
          .catch(error => answer({ error: String(error) }));
        return;
      }
      let host, url, headerName, headerValue;
      if (sshHost && sshKey) {
        host = sshHost;
        headerName = 'X-Native-Ssh-Key';
        headerValue = sshKey;
        url = isDetect
          ? origin + '/ssh/detected-ports?host=' + encodeURIComponent(host)
          : origin + '/ssh/forwards' + (isList ? '?host=' + encodeURIComponent(host) : '');
      } else if (container && containerKey) {
        host = container;
        headerName = 'X-Native-Container-Key';
        headerValue = containerKey;
        url = isDetect
          ? origin + '/docker/detected-ports?container=' + encodeURIComponent(host)
          : origin + '/docker/forwards' + (isList ? '?container=' + encodeURIComponent(host) : '');
      } else {
        answer({ error: 'Open an SSH remote window first (or attach to a Docker container)' });
        return;
      }
      const init = {
        method: (isList || isDetect) ? 'GET' : isStop ? 'DELETE' : 'POST',
        headers: { [headerName]: headerValue }
      };
      if (!isList && !isDetect) {
        init.headers['Content-Type'] = 'application/json';
        init.body = JSON.stringify(
          isStop
            ? { host, remotePort: data.remotePort }
            : { host, remotePort: data.remotePort, localPort: data.localPort ?? null }
        );
      }
      fetch(url, init)
        .then(async response => {
          const json = await response.json().catch(() => ({}));
          if (!response.ok) {
            answer({ error: json.error || ('HTTP ' + response.status) });
            return;
          }
          answer(json);
        })
        .catch(error => answer({ error: String(error) }));
    };
    if (matches(data, 'ssh-add-host')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const answer = result => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('ssh-add-host-result', { id: data.id, host: result.host, error: result.error }),
            frame.target);
        }
      };
      request('ssh-add-host', '', {
        command: typeof data.command === 'string' ? data.command : '',
        alias: typeof data.alias === 'string' ? data.alias : ''
      }).then(
        value => answer({ host: value?.host }),
        error => answer({ error: String(error) }));
    };
    if (matches(data, 'ssh-remove-host')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      request('ssh-remove-host', '', {
        host: typeof data.host === 'string' ? data.host : ''
      }).then(
        value => postToFrames(message('ssh-remove-host-result', { id: data.id, host: value?.host })),
        error => postToFrames(message('ssh-remove-host-result', { id: data.id, error: String(error) }))
      );
    };
    if (matches(data, 'ssh-read-pubkey')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      request('ssh-read-pubkey', '').then(
        value => postToFrames(message('ssh-read-pubkey-result', { id: data.id, name: value?.name, key: value?.key })),
        error => postToFrames(message('ssh-read-pubkey-result', { id: data.id, error: String(error) }))
      );
    };
    const localTermSockets = globalThis.__nativeLocalTerminals || (globalThis.__nativeLocalTerminals = new Map());
    if (matches(data, 'local-terminal-info')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      request('terminal-info', '').then(
        value => postToFrames(message('local-terminal-info-result', {
          id: data.id,
          shells: value?.shells || [],
          defaultShell: value?.defaultShell || ''
        })),
        error => postToFrames(message('local-terminal-info-result', { id: data.id, error: String(error) }))
      );
    };
    if (matches(data, 'local-terminal-set-default')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      request('terminal-set-default', '', {
        shell: typeof data.shell === 'string' ? data.shell : ''
      }).then(
        value => postToFrames(message('local-terminal-set-default-result', {
          id: data.id,
          defaultShell: value?.defaultShell || ''
        })),
        error => postToFrames(message('local-terminal-set-default-result', { id: data.id, error: String(error) }))
      );
    };
    if (matches(data, 'local-terminal-profiles-path')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      request('terminal-profiles-path', '').then(
        value => postToFrames(message('local-terminal-profiles-path-result', {
          id: data.id,
          path: value?.path || ''
        })),
        error => postToFrames(message('local-terminal-profiles-path-result', { id: data.id, error: String(error) }))
      );
    };
    if (matches(data, 'local-terminal-open')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const termId = data.id;
      request('terminal-info', '').then(info => {
        const token = typeof info?.key === 'string' ? info.key : '';
        if (!token) {
          postToFrames(message('local-terminal-exit', { id: termId, code: 1, error: 'missing terminal token' }));
          return;
        }
        const wsProto = origin.startsWith('https:') ? 'wss:' : 'ws:';
        const wsUrl = wsProto + origin.slice(origin.indexOf('//')) + '/terminal/ws';
        const ws = new WebSocket(wsUrl);
        localTermSockets.set(termId, ws);
        ws.addEventListener('open', () => {
          ws.send(JSON.stringify({
            type: 'open',
            token,
            shell: typeof data.shell === 'string' ? data.shell : '',
            cwd: typeof data.cwd === 'string' ? data.cwd : '',
            cols: typeof data.cols === 'number' ? data.cols : 100,
            rows: typeof data.rows === 'number' ? data.rows : 30
          }));
        });
        ws.addEventListener('message', ev => {
          let msg;
          try { msg = JSON.parse(String(ev.data)); } catch { return; }
          if (msg.type === 'data' && typeof msg.data === 'string') {
            postToFrames(message('local-terminal-data', { id: termId, data: msg.data }));
          } else if (msg.type === 'exit') {
            localTermSockets.delete(termId);
            postToFrames(message('local-terminal-exit', { id: termId, code: typeof msg.code === 'number' ? msg.code : 0 }));
          } else if (msg.type === 'error') {
            localTermSockets.delete(termId);
            postToFrames(message('local-terminal-exit', { id: termId, code: 1, error: String(msg.error || 'terminal error') }));
          }
        });
        ws.addEventListener('close', () => {
          if (localTermSockets.has(termId)) {
            localTermSockets.delete(termId);
            postToFrames(message('local-terminal-exit', { id: termId, code: 0 }));
          }
        });
        ws.addEventListener('error', () => {
          if (localTermSockets.has(termId)) {
            localTermSockets.delete(termId);
            postToFrames(message('local-terminal-exit', { id: termId, code: 1, error: 'terminal connection failed' }));
          }
        });
      }, error => {
        postToFrames(message('local-terminal-exit', { id: termId, code: 1, error: String(error) }));
      });
    };
    if (matches(data, 'local-terminal-input')) return () => {
      const ws = localTermSockets.get(data.id);
      if (ws && ws.readyState === 1 && typeof data.data === 'string') {
        ws.send(JSON.stringify({ type: 'input', data: data.data }));
      }
    };
    if (matches(data, 'local-terminal-resize')) return () => {
      const ws = localTermSockets.get(data.id);
      if (ws && ws.readyState === 1 && typeof data.cols === 'number' && typeof data.rows === 'number') {
        ws.send(JSON.stringify({ type: 'resize', cols: data.cols, rows: data.rows }));
      }
    };
    if (matches(data, 'local-terminal-close')) return () => {
      const ws = localTermSockets.get(data.id);
      if (ws) {
        localTermSockets.delete(data.id);
        try { ws.close(); } catch {}
      }
    };
    if (matches(data, 'ssh-reconnect')) return () => {
      if (typeof data.id !== 'string' || data.id.length >= 128) return;
      const answer = result => {
        for (const frame of frames()) {
          frame.source.postMessage(
            message('ssh-reconnect-result', { id: data.id, host: result.host, reconnected: result.reconnected, error: result.error }),
            frame.target);
        }
      };
      const params = new URL(location.href).searchParams;
      const sshHost = (typeof globalThis.__nativeSshHost === 'string' && globalThis.__nativeSshHost) || params.get('ssh') || '';
      const sshKey = (typeof globalThis.__nativeSshKey === 'string' && globalThis.__nativeSshKey) || params.get('sshKey') || '';
      if (!sshHost || !sshKey) {
        answer({ error: 'Open an SSH remote window first' });
        return;
      }
      fetch(origin + '/ssh/reconnect', {
        method: 'POST',
        headers: { 'X-Native-Ssh-Key': sshKey, 'Content-Type': 'application/json' },
        body: JSON.stringify({ host: sshHost })
      })
        .then(async response => {
          const json = await response.json().catch(() => ({}));
          if (!response.ok) { answer({ error: json.error || ('HTTP ' + response.status) }); return; }
          answer(json);
        })
        .catch(error => answer({ error: String(error) }));
    };
    if (matches(data, 'open-local')) return () => {
      if (typeof data.path === 'string' && data.path.length > 0) {
        webview.postMessage(JSON.stringify(message('native-io-open-local', { path: data.path, newWindow: Boolean(data.newWindow) })));
      }
    };
    if (matches(data, 'open-ssh')) return () => {
      if (typeof data.host === 'string' && typeof data.folder === 'string') {
        webview.postMessage(JSON.stringify(message('native-io-open-ssh', { host: data.host, folder: data.folder, newWindow: Boolean(data.newWindow) })));
      }
    };
    if (matches(data, 'open-container')) return () => {
      if (typeof data.container === 'string' && typeof data.folder === 'string') {
        webview.postMessage(JSON.stringify(message('native-io-open-container', { container: data.container, folder: data.folder, newWindow: Boolean(data.newWindow) })));
      }
    };
    if (matches(data, 'reopen-devcontainer')) return () => {
      webview.postMessage(JSON.stringify(message('native-io-reopen-devcontainer', {})));
    };
    if (matches(data, 'rebuild-devcontainer')) return () => {
      webview.postMessage(JSON.stringify(message('native-io-rebuild-devcontainer', {})));
    };
    if (matches(data, 'reopen-locally')) return () => {
      webview.postMessage(JSON.stringify(message('native-io-reopen-locally', {})));
    };
    if (matches(data, 'open-wsl')) return () => {
      if (typeof data.distro === 'string' && typeof data.folder === 'string') {
        webview.postMessage(JSON.stringify(message('native-io-open-wsl', { distro: data.distro, folder: data.folder, newWindow: Boolean(data.newWindow) })));
      }
    };
    if (matches(data, 'wait-done')) return () => {
      if (typeof data.id === 'string' && data.id.length < 128) {
        webview.postMessage(JSON.stringify(message('native-io-wait-done', { id: data.id })));
      }
    };
    return null;
  };
  addEventListener('message', async event => {
    const { data, source, origin: target } = event;
    const action = frameAction(data);
    if (action) {
      if (!frames().some(frame => frame.source === source && frame.target === target)) return;
      event.stopImmediatePropagation();
      action();
      return;
    }
    if (matches(data, 'dispose')) {
      cancelReads('Native I/O disposed');
      if (dropRelay?.source === source && dropRelay.target === target) {
        event.stopImmediatePropagation();
        dropRelay = undefined;
      }
      return;
    }
    if (matches(data, 'ready')) {
      if (!frames().some(frame => frame.source === source && frame.target === target)) return;
      event.stopImmediatePropagation();
      dropRelay = { source, target };
      for (const id of waitIds) source.postMessage(message('wait', { id, paths: waitPaths }), target);
      for (const drop of pendingDrops.splice(0)) source.postMessage(drop, target);
      return;
    }
    if (!matches(data, 'request') || typeof data.id !== 'string' || data.id.length >= 128 ||
        !frames().some(frame => frame.source === source && frame.target === target)) return;
    event.stopImmediatePropagation();
    const reply = (value, error) => source.postMessage(message('response', { id: data.id, value, error }),
      target, value instanceof ArrayBuffer ? [value] : []);
    try { reply(await request(data.op, data.path, data)); }
    catch (error) { reply(undefined, String(error)); }
  }, true);

  addEventListener('pagehide', () => cancelReads('Native I/O navigation'));
  // External Files only. Workbench's internal tab drags remain entirely HTML DnD.
  // Workbench-internal drags (explorer moves, editor drops) start in this window
  // and stay HTML DnD. OS files and drags from another native window never
  // deliver a dragstart here, so those are the only ones we take over.
  let internalDrag = false;
  document.addEventListener('dragstart', () => { internalDrag = true; }, true);
  document.addEventListener('dragend', () => { internalDrag = false; }, true);
  function droppedUris(transfer) {
    const list = transfer.getData('application/vnd.code.uri-list') || transfer.getData('text/uri-list') || '';
    return list.split(/\r?\n/).map(line => line.trim()).filter(line => line && !line.startsWith('#')).slice(0, 256);
  }
  document.addEventListener('drop', event => {
    const transfer = event.dataTransfer;
    if (!transfer) return;
    const files = Array.from(transfer.files || []);
    const uris = files.length || internalDrag ? [] : droppedUris(transfer);
    if (!files.length && !uris.length) return;
    if (files.length && !webview.postMessageWithAdditionalObjects) return;
    event.preventDefault(); event.stopImmediatePropagation();
    if (uris.length) webview.postMessage(JSON.stringify(message('native-io-drop-uri', { uris })));
    if (files.length) webview.postMessageWithAdditionalObjects(JSON.stringify(message('native-io-drop')), files);
    // The capture listener prevents the overlay's own drop handler; use its official dragend cleanup.
    document.getElementById('monaco-workbench-editor-drop-overlay')?.dispatchEvent(new DragEvent('dragend', { bubbles: true, dataTransfer: transfer }));
  }, true);
})();
