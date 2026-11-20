'use strict';
// Run after normal workspace/editor actions in the disposable native host.
// Requires VSCODE_REFERENCE, VSCODE_WORKSPACE, VSCODE_EXTENSION_INDEX and VSCODE_NODE_EH_LOG.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const candidates = {
  'esbenp.prettier-vscode': 'Prettier - Code formatter',
  'dbaeumer.vscode-eslint': 'ESLint',
  'editorconfig.editorconfig': 'EditorConfig for VS Code',
  'eamodio.gitlens': 'GitLens',
  'ms-python.python': 'Python',
  'ms-python.vscode-pylance': 'Pylance',
  'ms-vscode.cpptools': 'C/C++',
  'rust-lang.rust-analyzer': 'rust-analyzer',
  'redhat.java': 'Language Support for Java(TM) by Red Hat',
  'ms-toolsai.jupyter': 'Jupyter'
};

function latestHost(log) {
  const starts = [...log.matchAll(/Extension host with pid (\d+) started/g)];
  const host = starts.at(-1);
  assert(host, 'Node extension host startup missing from log');
  const current = log.slice(host.index);
  const events = new Map([...current.matchAll(/ExtensionService#_doActivateExtension ([\w.-]+), startup: (?:true|false), activationEvent: '([^']+)'/g)]
    .map(([, id, event]) => [id.toLowerCase(), event]));
  const failures = new Set([...current.matchAll(/Activating extension ([\w.-]+) failed due to an error:/g)]
    .map(([, id]) => id.toLowerCase()));
  return { pid: Number(host[1]), events, failures };
}

function outcome(installed, row, event, failed) {
  if (!installed) return 'not-installed';
  if (failed) return 'activation-error';
  if (!event || event === 'api') return 'no-natural-node-activation';
  if (!row || !/^(?:Startup )?Activation: \d+ms$/.test(row.time)) return 'no-activation-success';
  if (/\buncaught errors\b/.test(row.messages)) return 'activated-with-runtime-errors';
  return 'activated';
}

function required(name) {
  assert(process.env[name], 'Set ' + name);
  return process.env[name];
}
function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, ''));
}

async function main(ids) {
  const indexPath = required('VSCODE_EXTENSION_INDEX');
  const logPath = required('VSCODE_NODE_EH_LOG');
  const workspace = fs.realpathSync(required('VSCODE_WORKSPACE'));
  const { chromium } = require(path.join(required('VSCODE_REFERENCE'), 'node_modules/playwright'));
  const packages = new Map(readJson(indexPath).map(entry => [entry.identifier.id.toLowerCase(), entry]));
  const targets = ids.map(id => {
    const entry = packages.get(id);
    if (!entry) return { id };
    const directory = path.join(path.dirname(indexPath), entry.relativeLocation || id + '-' + entry.version);
    const manifest = readJson(path.join(directory, 'package.json'));
    assert.equal((manifest.publisher + '.' + manifest.name).toLowerCase(), id);
    assert.equal(manifest.version, entry.version);
    assert(manifest.main, id + ' has no Node entry point');
    const names = [id, candidates[id], manifest.displayName];
    if (manifest.displayName?.startsWith('%')) {
      names.push(readJson(path.join(directory, 'package.nls.json'))[manifest.displayName.slice(1, -1)]);
    }
    return { id, version: entry.version, names: names.filter(Boolean).map(name => name.toLowerCase().slice(0, 50)) };
  });
  const browser = await chromium.connectOverCDP(process.env.VSCODE_CDP || 'http://127.0.0.1:9227');
  try {
    const pages = browser.contexts().flatMap(context => context.pages()).filter(page => /^http:\/\/localhost:\d+\/$/.test(page.url()));
    assert.equal(pages.length, 1, 'Expected one native Workbench on this CDP endpoint');
    const [page] = pages;
    page.setDefaultTimeout(15000);
    const root = await page.locator('#vscode-workbench-web-configuration').evaluate(element => {
      return JSON.parse(element.getAttribute('data-settings')).folderUri;
    });
    assert.equal(root?.scheme, 'vscode-remote', 'Open a real disk folder, not the virtual mount');
    const diskPath = root.path.replace(/^\/([A-Za-z]:)/, '$1');
    assert.equal(fs.realpathSync(diskPath).toLowerCase(), workspace.toLowerCase(), 'Workbench opened a different disk folder');
    assert(await page.evaluate(() => !!window.chrome?.webview), 'Target is not the native WebView2 Workbench');

    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+Shift+p');
    await page.locator('.quick-input-widget input:visible').fill('>Developer: Show Running Extensions');
    await page.getByText('Developer: Show Running Extensions', { exact: true }).click();
    const editor = page.locator('.runtime-extensions-editor:visible');
    await editor.waitFor();
    const list = editor.locator('.monaco-list');
    await list.hover();
    await page.mouse.wheel(0, -100000);
    const seen = new Map();
    // ponytail: bounded virtual-list scan; use Workbench status directly if the list outgrows this smoke run.
    for (let pass = 0; pass < 40; pass++) {
      const rows = await list.locator('.monaco-list-row .extension').evaluateAll(elements => elements.map(element => ({
        name: element.querySelector('.name')?.textContent.trim().toLowerCase(),
        version: element.querySelector('.version')?.textContent.trim(),
        time: element.querySelector('.activation-time')?.textContent.trim(),
        messages: element.querySelector('.msg')?.textContent.trim() || '',
        webWorker: !!element.querySelector('.msg .codicon-globe')
      })));
      for (const target of targets) {
        const row = rows.find(row => !row.webWorker && row.version === target.version && target.names?.includes(row.name));
        if (row) seen.set(target.id, row);
      }
      if (targets.every(target => !target.version || /Activation: \d+ms$/.test(seen.get(target.id)?.time || ''))) break;
      await page.mouse.wheel(0, 300);
      // Wait for the virtualized list to render after scrolling.
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    }
    const host = latestHost(fs.readFileSync(logPath, 'utf8'));
    const extensions = targets.map(({ id, version }) => {
      const event = host.events.get(id);
      const row = seen.get(id);
      return { id, version, event, time: row?.time, messages: row?.messages, status: outcome(version, row, event, host.failures.has(id)) };
    });
    console.log(JSON.stringify({ workspace, hostPid: host.pid, extensions }, null, 2));
    assert(extensions.every(row => row.status === 'activated'), 'Not all requested extensions activated successfully in Node EH');
  } finally {
    await browser.close();
  }
}

if (process.argv[2] === '--self-test') {
  const host = latestHost('Extension host with pid 1 started\nActivating extension test.ext failed due to an error:\n' +
    "Extension host with pid 2 started\nExtensionService#_doActivateExtension test.ext, startup: false, activationEvent: 'onLanguage:python'\n" +
    'Activating extension failed.ext failed due to an error:');
  assert.equal(host.pid, 2);
  assert.equal(host.events.get('test.ext'), 'onLanguage:python');
  assert.deepEqual([...host.failures], ['failed.ext']);
  assert.equal(outcome('1.0.0', { time: 'Activation: 0ms', messages: '' }, host.events.get('test.ext'), false), 'activated');
  assert.equal(outcome('1.0.0', { time: 'Activating...' }, 'onLanguage:python', false), 'no-activation-success');
  assert.equal(outcome('1.0.0', null, 'onLanguage:python', true), 'activation-error');
  assert.equal(outcome('1.0.0', { time: 'Activation: 1ms', messages: '' }, 'api', false), 'no-natural-node-activation');
  console.log('Node EH activation evidence checks passed');
} else {
  const ids = process.argv.slice(2).map(id => id.toLowerCase());
  main(ids.length ? [...new Set(ids)] : Object.keys(candidates)).catch(error => {
    console.error(error);
    process.exitCode = 1;
  });
}
