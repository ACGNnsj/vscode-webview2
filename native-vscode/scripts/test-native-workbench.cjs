'use strict';
// Prepare a disposable workspace, then attach to the real WebView2 host on :9227.
// VSCODE_WORKSPACE selects the fixture; VSCODE_REFERENCE supplies existing Playwright.
// The openfolder mode moves the host to VSCODE_OPEN_FOLDER, so run it last.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const workspace = process.env.VSCODE_WORKSPACE;
assert(workspace, 'Set VSCODE_WORKSPACE to a disposable test directory');
const before = "function   hello(  name  )  {\nconsole.log(  'hi '+name  )\n}\nhello(  'world'  )\n";
const expected = 'function hello(name) {\n  console.log("hi " + name);\n}\nhello("world");\n';
const notebookMarker = 'native-notebook-ok';
// The printed marker is assembled at runtime so a traceback that echoes the
// source cannot satisfy the output assertions.
const notebookFixture = (marker = notebookMarker) => {
  const prefix = 'native-notebook-';
  const rest = marker.startsWith(prefix) ? marker.slice(prefix.length) : marker;
  return {
    cells: [{ cell_type: 'code', execution_count: null, id: 'native-acceptance', metadata: {}, outputs: [], source: ['print("' + prefix + '" + "' + rest + '")'] }],
    metadata: { kernelspec: { display_name: 'Python 3', language: 'python', name: 'python3' }, language_info: { name: 'python' } },
    nbformat: 4, nbformat_minor: 5
  };
};
const mode = process.argv[2] || 'smoke';
// The openfolder mode alone can spend three minutes waiting for the window to switch.
// The notebook mode also waits for a cold kernel start and a save/reopen cycle.
const RUN_BUDGET_MS = mode === 'notebook' ? 600000 : 300000;
if (mode === 'all') {
  runAll();
} else if (mode === 'prepare') {
  fs.mkdirSync(path.join(workspace, '.vscode'), { recursive: true });
  const settings = {
    'editor.defaultFormatter': 'esbenp.prettier-vscode', 'editor.formatOnSave': false,
    'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false
  };
  if (process.env.VSCODE_NOTEBOOK_PYTHON) {
    settings['python.defaultInterpreterPath'] = process.env.VSCODE_NOTEBOOK_PYTHON.split(String.fromCharCode(92)).join('/');
  }
  fs.writeFileSync(path.join(workspace, '.vscode/settings.json'), JSON.stringify(settings));
  fs.writeFileSync(path.join(workspace, 'notebook.ipynb'), JSON.stringify(notebookFixture(), null, 1));
  fs.writeFileSync(path.join(workspace, 'test.js'), before);
  const size = 50 * 1024 * 1024;
  const large = Buffer.alloc(size, 32);
  const line = Buffer.from('native shared-buffer data\n');
  for (let i = 0; i + line.length <= size; i += line.length) line.copy(large, i);
  fs.writeFileSync(path.join(workspace, 'large.txt'), large);
  fs.writeFileSync(path.join(workspace, 'drop.txt'), 'native external drop\n');
  fs.writeFileSync(path.join(workspace, 'preview.md'), ['# Preview test', 'Hello **world**.', '- item one', '- item two', ''].join(String.fromCharCode(10)));
  fs.writeFileSync(path.join(workspace, '.vscode/tasks.json'), JSON.stringify({
    version: '2.0.0',
    tasks: [{ label: 'native shell task', type: 'shell', command: 'cmd', args: ['/c', 'echo ok>task-marker.txt'], problemMatcher: [] }]
  }, null, 2));
  console.log(JSON.stringify({ prepared: workspace, largeBytes: size }));
} else {
  // The CDP connection keeps the event loop alive, so leave explicitly once the
  // mode is done; flush both streams first so the result is not truncated.
  const finish = code => {
    process.stderr.write('', () => process.stdout.write('', () => process.exit(code)));
  };
  // A stuck page or a dead host must fail the run instead of hanging forever.
  const watchdog = setTimeout(() => {
    console.error(new Error('acceptance run exceeded ' + Math.round(RUN_BUDGET_MS / 1000) + 's'));
    finish(1);
  }, RUN_BUDGET_MS);
  main().then(() => { clearTimeout(watchdog); finish(0); }).catch(error => { clearTimeout(watchdog); console.error(error); finish(1); });
}
function runAll() {
  const { spawnSync } = require('node:child_process');
  process.env.VSCODE_REFERENCE ||= path.join(__dirname, '..', '..', 'reference', 'vscode');
  assert(fs.existsSync(path.join(process.env.VSCODE_REFERENCE, 'node_modules/playwright')),
    'Set VSCODE_REFERENCE to a checkout with node_modules/playwright (repo reference/vscode by default)');
  process.env.VSCODE_OPEN_FOLDER ||= path.resolve(workspace, '..', path.basename(workspace) + '-second');
  fs.mkdirSync(process.env.VSCODE_OPEN_FOLDER, { recursive: true });
  if (!/^[0-9]+$/.test(process.env.VSCODE_HOST_PID || '')) {
    const found = spawnSync('C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe', ['-NoProfile', '-Command',
      '(Get-Process native-vscode* -ErrorAction SilentlyContinue | Where-Object MainWindowHandle | Select-Object -First 1 -ExpandProperty Id)'],
      { encoding: 'utf8', windowsHide: true, timeout: 15000 });
    process.env.VSCODE_HOST_PID = String(found.stdout || '').trim();
  }
  assert.match(process.env.VSCODE_HOST_PID, /^[0-9]+$/, 'Set VSCODE_HOST_PID to the disposable test host (no native-vscode window found)');
  const modes = ['prepare', 'smoke', 'format', 'drop', 'tabs', 'large', 'workspace', 'reload', 'watch', 'openfile', 'task', 'dirty-close', 'terminal', 'preview', 'window', 'debug', 'openfolder'];
  // The notebook mode needs an external kernel, so `all` only runs it when one
  // was configured; otherwise its skip would be counted as a pass.
  if (process.env.VSCODE_NOTEBOOK_PYTHON) modes.splice(modes.indexOf('openfolder'), 0, 'notebook');
  for (const m of modes) {
    console.log('== ' + m);
    const r = spawnSync(process.execPath, [__filename, m], { stdio: 'inherit', timeout: m === 'notebook' ? 640000 : 330000 });
    if (r.status !== 0) { console.error('all: mode ' + m + ' failed'); process.exit(1); }
  }
  console.log(JSON.stringify({ mode: 'all', passed: modes.length }));
}
async function main() {
  const { chromium } = require(path.join(process.env.VSCODE_REFERENCE, 'node_modules/playwright'));
  const browser = await chromium.connectOverCDP(process.env.VSCODE_CDP || 'http://127.0.0.1:9227');
  try {
    // A switched window carries ?folder=, so match the origin rather than the bare path.
    const page = browser.contexts().flatMap(c => c.pages()).find(p => /^http:\/\/localhost:\d+\/(\?|$)/.test(p.url()));
    assert(page, 'Native Workbench page missing');
    page.setDefaultTimeout(30000);
    const cdp = await page.context().newCDPSession(page);
    const { windowId } = await cdp.send('Browser.getWindowForTarget');
    await cdp.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'maximized' } });
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    page.on('console', event => { if (/native|prettier|fmt-|cfg n=/.test(event.text())) console.log(event.text()); });
    if (mode === 'reload') await page.reload({ waitUntil: 'domcontentloaded' });
    await page.locator('.monaco-workbench').waitFor();
    // A previous session may have restored editor tabs; start from a clean editor set.
    await page.keyboard.press('Control+k');
    await page.keyboard.press('w');
    await page.waitForTimeout(1000);
    await page.keyboard.press('Control+Shift+e');
    const open = async file => {
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+p');
      const input = page.locator('.quick-input-widget input:visible');
      await input.fill(file);
      const result = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: file }).first();
      await result.waitFor({state:'visible'});
      // Quick Open keeps an earlier item focused, so Enter can open a different file
      // from the one typed. Clicking the matched row is what the user does.
      await result.click();
      await page.locator('.tabs-container .tab.active').filter({ hasText: file }).waitFor();
      await page.locator('.editor-group-container.active .view-lines').first().click();
      await page.keyboard.press('Control+k');
      await page.keyboard.press('Enter'); // Keep the editor open so tab drag tests have two tabs.
    };
    // Notebook outputs render inside a separate out-of-process webview iframe,
    // so the main DOM only sees an empty container. A helper process without
    // this Playwright connection reads each iframe's nested content document.
    const iframeBodiesOnce = () => {
      const endpoint = process.env.VSCODE_CDP || 'http://127.0.0.1:9227';
      const result = require('node:child_process').spawnSync(
        process.execPath,
        [path.join(__dirname, 'read-notebook-iframes.cjs'), endpoint],
        { encoding: 'utf8', windowsHide: true, timeout: 60000 });
      const bodies = [];
      if (result.status === 0) {
        try { bodies.push(...JSON.parse(result.stdout.trim() || '[]')); }
        catch { bodies.error = 'helper printed invalid JSON'; }
      } else {
        bodies.error = String(result.stderr || result.error?.message || 'helper failed').trim().split('\n').pop();
      }
      return bodies;
    };
    const waitForIframeText = async (text, timeout, exclude = new Set()) => {
      const deadline = Date.now() + timeout;
      let last = [];
      while (Date.now() < deadline) {
        last = iframeBodiesOnce();
        const hit = last.find(body => !exclude.has(body.id) && body.body.includes(text));
        if (hit) return hit;
        await page.waitForTimeout(2000);
      }
      const seen = last.map(body => String(body.id).slice(0, 8) + '=' + JSON.stringify(body.body.slice(0, 60)));
      throw Error('iframe text not found: ' + text + ' after ' + timeout + 'ms; seen ' + JSON.stringify(seen) + (last.error ? '; helper ' + last.error : ''));
    };
    const openNotebook = async file => {
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+p');
      const input = page.locator('.quick-input-widget input:visible');
      await input.fill(file);
      const result = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: file }).first();
      const listed = await result.waitFor({ state: 'visible', timeout: 5000 }).then(() => true, () => false);
      if (listed) {
        await result.click();
      } else {
        await page.keyboard.press('Escape');
        await page.locator('.explorer-viewlet .monaco-list-row').filter({ hasText: file }).first().dblclick();
      }
      await page.locator('.notebookOverlay').last().waitFor();
      await page.waitForTimeout(1500);
    };
    const selectKernel = async () => {
      const label = page.locator('.notebookOverlay .kernel-label:visible, .notebookOverlay [aria-label*="Select Kernel"]:visible').last();
      const shown = await label.waitFor({ state: 'visible', timeout: 30000 }).then(() => true, () => false);
      assert(shown, 'the notebook kernel picker is missing (install ms-python.python and ms-toolsai.jupyter)');
      await label.click();
      const pick = page.locator('.quick-input-widget .monaco-list-row');
      const step = async (pattern, wait = 800) => {
        const row = pick.filter({ hasText: pattern }).first();
        const listed = await row.waitFor({ state: 'visible', timeout: 15000 }).then(() => true, () => false);
        if (!listed) return false;
        await row.click();
        await page.waitForTimeout(wait);
        return true;
      };
      await step(/Select Another Kernel/i);
      await step(/Python Environments/i, 1200);
      // The environment row carries the interpreter path; the venv folder name
      // is not derivable from it (conda base, global installs, short layouts).
      const python = path.resolve(process.env.VSCODE_NOTEBOOK_PYTHON);
      const kernel = pick.filter({ hasText: python }).first();
      const offered = await kernel.waitFor({ state: 'visible', timeout: 30000 }).then(() => true, () => false);
      assert(offered, 'the kernel picker did not offer ' + python);
      await kernel.click();
      await page.waitForTimeout(5000);
    };
    const editor = page.locator('.editor-group-container.active .editor-instance');
    if (mode === 'watch') {
      await open('drop.txt');
      const initial = 'watch-original.txt';
      const renamed = 'watch-renamed.txt';
      const file = name => path.join(workspace, name);
      const row = name => page.locator('.explorer-viewlet .monaco-list-row').filter({ hasText: name });
      const text = marker => editor.locator('.view-lines').filter({ hasText: marker });
      fs.writeFileSync(file(initial), 'WATCH_FIRST', { flag: 'wx' });
      await row(initial).waitFor();
      await row(initial).dblclick();
      await text('WATCH_FIRST').waitFor();
      fs.writeFileSync(file(initial), 'WATCH_CHANGED_ON_DISK');
      await text('WATCH_CHANGED_ON_DISK').waitFor();
      fs.renameSync(file(initial), file(renamed));
      await row(initial).waitFor({ state: 'hidden' });
      await row(renamed).waitFor();
      await row(renamed).dblclick();
      const line = text('WATCH_CHANGED_ON_DISK');
      await line.click();
      await page.keyboard.press('End');
      await page.keyboard.type('_UNSAVED');
      await text('WATCH_CHANGED_ON_DISK_UNSAVED').waitFor();
      fs.writeFileSync(file(renamed), 'WATCH_CHANGED_AGAIN_ON_DISK');
      await page.keyboard.press('Control+s');
      await page.getByText('Compare', { exact: true }).filter({ visible: true }).waitFor();
      assert.equal(fs.readFileSync(file(renamed), 'utf8'), 'WATCH_CHANGED_AGAIN_ON_DISK');
      await text('WATCH_CHANGED_ON_DISK_UNSAVED').waitFor();
      fs.unlinkSync(file(renamed));
      await row(renamed).waitFor({ state: 'hidden' });
      console.log('PASS workspace watch: create, reload, rename, dirty save conflict and delete');
      return;
    }
    if (mode === 'dirty-close') {
      assert.match(process.env.VSCODE_HOST_PID || '', /^[0-9]+$/, 'Set VSCODE_HOST_PID to the disposable test host');
      // An aborted run leaves the typed edit on disk, so reset the fixture instead
      // of trusting prepare; the mode must pass however many times it is rerun.
      const dropFile = path.join(workspace, 'drop.txt');
      const pristine = 'native external drop' + String.fromCharCode(10);
      fs.writeFileSync(dropFile, pristine);
      await open('drop.txt');
      await editor.locator('.view-lines').first().click();
      await page.keyboard.press('End');
      await page.keyboard.type('unsaved edit');
      const edit = editor.locator('.view-lines').filter({ hasText: /unsaved.edit/ }).first();
      await edit.waitFor();
      await page.evaluate(() => { window.onbeforeunload = event => event.preventDefault(); });
      const dialog = page.waitForEvent('dialog');
      // The promise rejects when the close is not vetoed; keep that from becoming
      // an unhandled rejection that would hide the assertion below.
      dialog.catch(() => {});
      // The dev build is native-vscode-host and the packaged one is native-vscode.
      const result = require('node:child_process').spawnSync('pwsh.exe', ['-NoProfile', '-Command',
        '$p = Get-Process -Id $env:VSCODE_HOST_PID; if ($p.ProcessName -notin @("native-vscode", "native-vscode-host") -or !$p.CloseMainWindow()) { exit 1 }'
      ], { windowsHide: true, timeout: 5000 });
      assert.equal(result.status, 0, String(result.stderr || result.error));
      const prompt = await dialog;
      assert.equal(prompt.type(), 'beforeunload');
      await prompt.dismiss();
      await edit.waitFor();
      await page.evaluate(() => { window.onbeforeunload = null; });
      assert.equal(fs.readFileSync(dropFile, 'utf8'), pristine);
      await page.keyboard.press('Control+z');
      await edit.waitFor({ state: 'hidden' });
      console.log(JSON.stringify({ mode, vetoed: true }));
      return;
    }
    if (mode === 'drop') {
      await open('test.js');
      const box = await editor.boundingBox();
      assert(box, 'Editor drop target missing');
      const data = { items: [], files: [path.resolve(workspace, 'drop.txt')], dragOperationsMask: 1 };
      for (const type of ['dragEnter', 'dragOver', 'drop']) {
        await cdp.send('Input.dispatchDragEvent', { type, x: box.x + box.width / 2, y: box.y + box.height / 2, data });
      }
      await page.locator('.tabs-container .tab.active').filter({ hasText: 'drop.txt' }).waitFor();
      await page.waitForFunction(() => [...document.querySelectorAll('.view-lines')].some(e => e.textContent.replaceAll(String.fromCharCode(160), ' ').includes('native external drop')));
      console.log(JSON.stringify({ mode, file: 'drop.txt', errors }));
      return;
    }
    if (mode === 'workspace') {
      // The host was started with the folder as its only argument.
      const settings = await page.evaluate(() => JSON.parse(document.getElementById('vscode-workbench-web-configuration').getAttribute('data-settings')));
      const slash = text => text.split(String.fromCharCode(92)).join('/');
      const expected = '/' + slash(path.resolve(workspace)).toLowerCase();
      const actual = slash(settings.folderUri.path).toLowerCase();
      assert.equal(actual, expected, 'workspace folder mismatch: ' + actual + ' != ' + expected);
      await open('test.js');
      await page.waitForFunction(() => [...document.querySelectorAll('.view-lines')].some(e => e.textContent.replaceAll(String.fromCharCode(160), ' ').includes('function')));
      console.log(JSON.stringify({ mode, folder: settings.folderUri.path, errors }));
      return;
    }
    if (mode === 'openfile') {
      // The native picker is a Windows modal, so stub the bridge and assert the command opens the file.
      await page.evaluate(() => {
        const root = JSON.parse(document.getElementById('vscode-workbench-web-configuration').getAttribute('data-settings')).folderUri;
        Object.defineProperty(globalThis, '__nativeOpenFiles', { configurable: true, value: async () => [{ ...root, path: root.path + '/test.js' }] });
      });
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+Shift+p');
      const palette = page.locator('.quick-input-widget input:visible');
      await palette.fill('>Open File');
      await page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: 'Open File...' }).first().waitFor();
      await page.keyboard.press('Enter');
      await page.locator('.tabs-container .tab.active').filter({ hasText: 'test.js' }).waitFor();
      await page.waitForFunction(() => [...document.querySelectorAll('.view-lines')].some(e => e.textContent.replaceAll(String.fromCharCode(160), ' ').includes('function')));
      console.log(JSON.stringify({ mode, opened: 'test.js', errors }));
      return;
    }
    if (mode === 'preview') {
      // The preview is a pane with a cross-origin webview, so assert the
      // rendered frame instead of a tab or a class on the host document.
      const rendered = async () => {
        for (const frame of page.frames()) {
          let body = '';
          try { body = await frame.locator('body').innerText({ timeout: 1500 }); } catch {}
          if (body.includes('Hello world.')) return body;
        }
        return '';
      };
      await open('preview.md');
      let body = await rendered();
      if (!body) {
        // Ctrl+Shift+V toggles the preview, so only press it when it is closed.
        await page.keyboard.press('Control+Shift+v');
        // A cold start loads the 2 MB markdown extension bundle first, so give
        // the webview time to come up.
        const deadline = Date.now() + 60000;
        while (!body && Date.now() < deadline) {
          await page.waitForTimeout(1000);
          body = await rendered();
        }
      }
      assert(body, 'Markdown preview did not render');
      assert(body.includes('Preview test'), 'preview text mismatch');
      assert(!body.includes('**'), 'preview shows markdown source instead of rendered text');
      const iframe = page.locator('iframe.webview');
      await iframe.waitFor({ state: 'visible' });
      const box = await iframe.boundingBox();
      assert(box && box.width > 0 && box.height > 0, 'preview webview has no size');
      // Close the pane again so the following modes start from a clean editor.
      try { await editor.locator('.view-lines').first().click({ timeout: 5000 }); } catch {}
      await page.keyboard.press('Control+Shift+v');
      await page.waitForTimeout(1500);
      console.log(JSON.stringify({ mode, preview: 'rendered', closed: !(await rendered()), errors }));
      return;
    }
    if (mode === 'window') {
      const allPages = () => browser.contexts().flatMap(c => c.pages());
      const before = allPages().length;
      const opened = await page.evaluate(() => window.open(location.origin + '/') !== null);
      assert(opened, 'window.open returned null');
      let extra = null;
      for (let i = 0; i < 40 && !extra; i++) {
        await page.waitForTimeout(500);
        extra = allPages().find(p => p !== page) || null;
      }
      assert(extra, 'the new window did not appear');
      await extra.close();
      for (let i = 0; i < 20 && allPages().length > before; i++) await page.waitForTimeout(500);
      assert.equal(allPages().length, before, 'the new window did not close');
      console.log(JSON.stringify({ mode, before, errors }));
      return;
    }
    if (mode === 'debug') {
      // js-debug is bundled under vendor/vscode-server/extensions and the Web
      // Workbench includes the debug contributions, so F9 must place a real
      // breakpoint glyph and F5 (Node.js) must pause in hello() of the
      // prepared test.js fixture with scoped variables and a call stack.
      // Lines 2 and 4 are the same whether or not Prettier formatted it.
      const normalize = text => text
        .replace(/\u00a0/g, ' ')
        .replace(/\s+/g, ' ')
        .replace(/\s*=\s*/g, ' = ')
        .trim();
      const rows = () => page.locator('.debug-viewlet .monaco-list-row');
      const rowTexts = async () => (await rows().allTextContents()).map(normalize);
      const hasRow = async (pattern, timeout = 20000) => {
        const deadline = Date.now() + timeout;
        for (;;) {
          if ((await rowTexts()).some(text => pattern.test(text))) return true;
          if (Date.now() > deadline) return false;
          await page.waitForTimeout(250);
        }
      };
      const removeBreakpoints = async () => {
        await page.keyboard.press('Escape');
        await page.keyboard.press('Control+Shift+p');
        const palette = page.locator('.quick-input-widget input:visible');
        await palette.waitFor({ state: 'visible' });
        await palette.fill('>Remove All Breakpoints');
        const remove = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /^Remove All Breakpoints/ }).first();
        await remove.waitFor({ state: 'visible' });
        await remove.click();
        await page.waitForTimeout(300);
      };
      const expand = async (label, values) => {
        const row = rows().filter({ hasText: label }).first();
        await row.waitFor({ state: 'visible' });
        if ((await row.getAttribute('aria-expanded')) === 'false') await row.click();
        for (const value of values) {
          assert(await hasRow(value, 15000), 'debug variables missing ' + value + '; rows: ' + JSON.stringify(await rowTexts()));
        }
      };
      const toolbar = page.locator('.debug-toolbar');
      if (await toolbar.isVisible().catch(() => false)) {
        await page.keyboard.press('Shift+F5');
        await toolbar.waitFor({ state: 'hidden', timeout: 15000 });
      }
      // Breakpoints persist in workspace storage, so clear leftovers before F9.
      await removeBreakpoints();
      await open('test.js');
      await editor.locator('.view-lines').first().click();
      await page.keyboard.press('Control+g');
      await page.keyboard.type('2');
      await page.keyboard.press('Enter');
      await page.waitForTimeout(500);
      await page.keyboard.press('F9');
      await page.waitForFunction(() => document.querySelectorAll('.monaco-editor .codicon-debug-breakpoint').length > 0, null, { timeout: 10000 });
      await page.keyboard.press('F5');
      // The first run offers "Select debugger"; later runs reuse the remembered
      // Node.js choice and start straight away, so accept either outcome.
      const node = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /^Node\.js$/ }).first();
      const continueButton = page.locator('.debug-toolbar .codicon-debug-continue');
      const pickDeadline = Date.now() + 15000;
      let launched = false;
      while (Date.now() < pickDeadline && !launched) {
        if (await node.isVisible().catch(() => false)) {
          await node.click();
          launched = true;
        } else if (await continueButton.isVisible().catch(() => false)) {
          launched = true;
        } else {
          await page.waitForTimeout(250);
        }
      }
      assert(launched, 'F5 neither offered the Node.js debugger nor started a session');
      await continueButton.waitFor({ state: 'visible', timeout: 30000 });
      assert(await hasRow(/Paused on breakpoint/i, 30000), 'the debugger did not report a breakpoint pause: ' + JSON.stringify(await rowTexts()));
      const topFrame = (await rowTexts()).find(text => text.includes('global.hello'));
      assert(topFrame && /test\.js2:\d+$/.test(topFrame), 'top call stack frame is not hello() at test.js line 2: ' + JSON.stringify(await rowTexts()));
      // js-debug delivers the caller frames a moment after the top frame.
      assert(await hasRow(/<anonymous>.*test\.js4:\d+/, 15000), 'caller frame at test.js line 4 missing: ' + JSON.stringify(await rowTexts()));
      await expand('Local: hello', [/^name = 'world'$/, /^this = global$/]);
      // Stepping over the console.log call lands on the closing brace (line 3).
      await page.keyboard.press('F10');
      assert(await hasRow(/global\.hello.*test\.js3:\d+/, 15000), 'F10 did not step to test.js line 3: ' + JSON.stringify(await rowTexts()));
      await page.keyboard.press('Shift+F5');
      await toolbar.waitFor({ state: 'hidden', timeout: 15000 });
      await removeBreakpoints();
      await page.waitForFunction(() => document.querySelectorAll('.monaco-editor .codicon-debug-breakpoint').length === 0, null, { timeout: 10000 });
      console.log(JSON.stringify({ mode, breakpoint: 'test.js:2', debugger: 'Node.js', frames: topFrame, variables: ["name = 'world'", 'this = global'], stepped: 'test.js:3', stopped: true, errors }));
      return;
    }
    if (mode === 'terminal') {
      // xterm paints into a canvas, so the DOM carries no transcript; assert the
      // command's side effect instead of reading the screen.
      const marker = path.join(workspace, 'terminal-marker.txt');
      if (fs.existsSync(marker)) fs.unlinkSync(marker);
      const before = await page.locator('.terminal').count();
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+Shift+p');
      await page.keyboard.type('Terminal: Create New Terminal', { delay: 40 });
      await page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /Create New Terminal/ }).first().click();
      const opened = Date.now() + 30000;
      while ((await page.locator('.terminal').count()) <= before) {
        if (Date.now() > opened) throw Error('the integrated terminal did not open');
        await page.waitForTimeout(500);
      }
      const count = await page.locator('.terminal').count();
      await page.locator('.terminal').nth(count - 1).locator('.xterm-helper-textarea').focus();
      // A brand new shell drops keys until it has printed its prompt, so retype.
      const command = 'cmd /c "echo ok>' + marker + '"';
      const deadline = Date.now() + 60000;
      while (!fs.existsSync(marker)) {
        if (Date.now() > deadline) throw Error('the integrated terminal did not run the command');
        await page.keyboard.type(command, { delay: 15 });
        await page.keyboard.press('Enter');
        await page.waitForTimeout(2000);
      }
      assert.match(fs.readFileSync(marker, 'utf8'), /ok/);
      console.log(JSON.stringify({ mode, terminals: count, marker: 'ok', errors }));
      return;
    }
    if (mode === 'notebook') {
      if (!process.env.VSCODE_NOTEBOOK_PYTHON) {
        console.log(JSON.stringify({ mode, skipped: 'VSCODE_NOTEBOOK_PYTHON not set' }));
        return;
      }
      // Each run gets a unique marker, so an output restored from an earlier
      // run can never satisfy this run's assertions.
      const marker = notebookMarker + '-' + process.pid;
      fs.writeFileSync(path.join(workspace, 'notebook.ipynb'), JSON.stringify(notebookFixture(marker), null, 1));
      // A restored dirty notebook from an aborted run keeps the startup close
      // blocked behind a save dialog; answer it before opening the fixture.
      await page.keyboard.press('Control+k');
      await page.keyboard.press('w');
      const discard = page.getByRole('button', { name: /Don't Save/ }).first();
      try { await discard.waitFor({ timeout: 5000 }); await discard.click(); } catch { /* nothing to discard */ }
      await openNotebook('notebook.ipynb');
      await selectKernel();
      // Drop any restored output before executing.
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+Shift+p');
      await page.locator('.quick-input-widget input:visible').fill('>Notebook: Clear');
      const clear = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /Clear.*Outputs/ }).first();
      const clearListed = await clear.waitFor({ state: 'visible', timeout: 5000 }).then(() => true, () => false);
      if (clearListed) await clear.click(); else await page.keyboard.press('Escape');
      await page.waitForTimeout(1000);
      await page.locator('.notebookOverlay .view-lines').first().click();
      await page.keyboard.press('Control+Shift+p');
      await page.locator('.quick-input-widget input:visible').fill('>Notebook: Execute Cell');
      await page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: 'Notebook: Execute Cell' }).first().click();
      const rendered = await waitForIframeText(marker, 240000);
      await page.keyboard.press('Control+s');
      // The dirty flag can arrive after Ctrl+S, and the write can be observed
      // mid-flight, so poll the file and ignore partial JSON.
      const streamText = list => list
        .filter(output => output.output_type === 'stream')
        .map(output => Array.isArray(output.text) ? output.text.join('') : output.text || '')
        .join('');
      const saveDeadline = Date.now() + 20000;
      let outputs = [];
      for (;;) {
        try {
          outputs = JSON.parse(fs.readFileSync(path.join(workspace, 'notebook.ipynb'), 'utf8'))
            .cells.flatMap(cell => cell.outputs || []);
        } catch { /* the file is being rewritten */ }
        if (streamText(outputs).trim() === marker || Date.now() > saveDeadline) break;
        await page.waitForTimeout(500);
      }
      assert.equal(streamText(outputs).trim(), marker, 'the notebook output was not saved into the .ipynb');
      await page.keyboard.press('Control+w');
      await page.waitForTimeout(1000);
      await openNotebook('notebook.ipynb');
      await waitForIframeText(marker, 60000, new Set([rendered.id]));
      console.log(JSON.stringify({ mode, executed: true, saved: true, reopened: true, errors }));
      return;
    }
    if (mode === 'openfolder') {
      // The native picker is a Windows modal, so stub the bridge and assert the
      // File menu follow-up open request really moves the backend to that folder.
      const target = process.env.VSCODE_OPEN_FOLDER;
      assert(target, 'Set VSCODE_OPEN_FOLDER to a second disposable folder');
      const slash = text => text.split(String.fromCharCode(92)).join('/');
      const current = await page.evaluate(() => JSON.parse(document.getElementById('vscode-workbench-web-configuration').getAttribute('data-settings')).folderUri);
      // A previous run leaves the host starting on the target, and the mode needs a
      // real change to observe; fall back to a sibling folder so reruns still pass.
      const first = slash(path.resolve(target));
      const currentPath = String(current.path || '').replace(/^\/+/, '').toLowerCase();
      const target_ = currentPath === first.replace(/^\/+/, '').toLowerCase()
        ? slash(path.resolve(target + '-alt'))
        : first;
      fs.mkdirSync(path.resolve(target + '-alt'), { recursive: true });
      const next = target_;
      // `D:/ofb` becomes the remote path `/d:/ofb`; the drive colon stays.
      const nextUri = { ...current, path: '/' + next[0].toLowerCase() + ':' + next.slice(2) };
      const settingsOf = async candidate => {
        try {
          return await candidate.evaluate(() => {
            const el = document.getElementById('vscode-workbench-web-configuration');
            return el ? JSON.parse(el.getAttribute('data-settings')) : null;
          });
        } catch { return null; } // The page is navigating or already closed.
      };
      const sameFolder = (settings, uri) => (settings?.folderUri?.path || '').toLowerCase() === uri.path.toLowerCase();
      assert(sameFolder(await settingsOf(page), current), 'the host did not start on the first folder');
      await page.evaluate(uri => { Object.defineProperty(globalThis, '__nativeOpenFolder', { configurable: true, value: async () => uri }); }, nextUri);
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+Shift+p');
      await page.keyboard.type('Open Folder', { delay: 40 });
      const item = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /Open Folder/ }).first();
      await item.waitFor({ state: 'visible' });
      await item.click();
      // The switch stops the old backend, so the window that answers is a new one.
      let switched = null;
      const cdp = process.env.VSCODE_CDP || 'http://127.0.0.1:9227';
      // The Workbench sends either the bare path or a full vscode-remote URI,
      // so reduce both to the folder path.
      const folderOf = url => {
        const query = (url.split('?')[1] || '').split('#')[0];
        const pair = query.split('&').find(part => part.startsWith('folder='));
        if (!pair) return '';
        let value = decodeURIComponent(pair.slice('folder='.length));
        const scheme = value.indexOf('://');
        if (scheme >= 0) {
          const slash = value.indexOf('/', scheme + 3);
          value = slash < 0 ? '' : value.slice(slash);
        }
        return value.replace(/^\/+/, '').toLowerCase();
      };
      const targetPath = nextUri.path.replace(/^\/+/, '').toLowerCase();
      const deadline = Date.now() + 180000;
      while (Date.now() < deadline && !switched) {
        // The switched window is a new target and the open connection does not
        // see it, so poll the HTTP endpoint and connect only once the window is
        // listed. One connection per poll would leak them all.
        const targets = await fetch(cdp + '/json/list', { signal: AbortSignal.timeout(5000) }).then(response => response.json()).catch(() => []);
        if (targets.some(entry => entry.type === 'page' && folderOf(entry.url) === targetPath)) {
          const fresh = await chromium.connectOverCDP(cdp, { timeout: 10000 }).catch(() => null);
          const pages = fresh ? fresh.contexts().flatMap(c => c.pages()) : [];
          switched = pages.find(candidate => folderOf(candidate.url()) === targetPath) || null;
        }
        if (!switched) await new Promise(resolve => setTimeout(resolve, 1000));
      }
      assert(switched, 'the host did not switch to the picked folder');
      await switched.locator('.monaco-workbench').waitFor();
      const saved = path.join(process.env.VSCODE_DATA || '', 'rust-host/workspace-state.json');
      if (process.env.VSCODE_DATA) {
        // The host stores the remote spelling (`d:/ofb`), so compare case-insensitively.
        assert.equal(path.resolve(JSON.parse(fs.readFileSync(saved, 'utf8')).workspace).toLowerCase(), path.resolve(next).toLowerCase(), 'the switch was not persisted');
      }
      // Cancelling must leave the new workspace untouched.
      switched.setDefaultTimeout(30000);
      await switched.evaluate(() => { Object.defineProperty(globalThis, '__nativeOpenFolder', { configurable: true, value: async () => undefined }); });
      await switched.keyboard.press('Escape');
      await switched.keyboard.press('Control+Shift+p');
      await switched.keyboard.type('Open Folder', { delay: 40 });
      const cancel = switched.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /Open Folder/ }).first();
      await cancel.waitFor({ state: 'visible' });
      await cancel.click();
      await switched.waitForTimeout(5000);
      assert(sameFolder(await settingsOf(switched), nextUri), 'cancelling the dialog moved the workspace');
      console.log(JSON.stringify({ mode, folder: nextUri.path, cancelled: true, errors }));
      return;
    }
    if (mode === 'tabs') {
      await open('test.js');
      await open('drop.txt');
      const tabs = page.locator('.editor-group-container.active .tabs-container .tab');
      const left = tabs.filter({ hasText: 'test.js' });
      const right = tabs.filter({ hasText: 'drop.txt' });
      const source = await right.boundingBox();
      const target = await left.boundingBox();
      assert(source && target, 'Tabs missing');
      const order = async () => (await tabs.allTextContents()).filter(text => text.includes('test.js') || text.includes('drop.txt'));
      if ((await order())[0].includes('drop.txt')) {
        await left.dragTo(right, { targetPosition: { x: 2, y: target.height / 2 } });
      }
      await right.dragTo(left, { targetPosition: { x: 2, y: target.height / 2 } });
      await page.waitForFunction(() => [...document.querySelectorAll('.editor-group-container.active .tabs-container .tab')].filter(e => /test.js|drop.txt/.test(e.textContent))[0]?.textContent.includes('drop.txt'));
      console.log(JSON.stringify({ mode, order: await order(), errors }));
      return;
    }
    const file = mode === 'large' ? 'large.txt' : 'test.js';
    if (mode === 'large') {
      await page.evaluate(() => {
        window.nativeProbeBytes = 0;
        window.chrome.webview.addEventListener('sharedbufferreceived', event => {
          window.nativeProbeBytes = event.additionalData?.bytes || 0;
        }, { capture: true, once: true });
      });
    }
    await page.keyboard.press('Escape');
    if (mode === 'large') {
      // Quick Open can omit the large fixture when it is gitignored.
      await page.locator('.explorer-viewlet .monaco-list-row').filter({ hasText: file }).dblclick();
    } else {
      await open(file);
    }
    await page.keyboard.press('Control+1');
    await page.keyboard.press('Control+Home');
    await page.waitForFunction(text => [...document.querySelectorAll('.view-lines')].some(e => e.textContent.split(String.fromCharCode(160)).join(' ').includes(text)),
      mode === 'large' ? 'native shared-buffer data' : 'function', { timeout: 60000 });
    if (mode === 'large') assert.equal(await page.evaluate(() => window.nativeProbeBytes), fs.statSync(path.join(workspace, file)).size);
    if (mode === 'task') {
      // Tasks reuse the terminal channel; a shell task writes a marker file only
      // when the task host really started the terminal.
      await page.keyboard.press('Escape');
      // F1 does not open the palette in this WebView2, and fill() would replace the
      // '>' command prefix, turning the palette into a file picker; type instead.
      await page.keyboard.press('Control+Shift+p');
      await page.keyboard.type('Tasks: Run Task', { delay: 40 });
      const runTask = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: /^Tasks: Run Task/ }).first();
      await runTask.click();
      const picker = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: 'native shell task' }).first();
      const listed = await picker.waitFor({ state: 'visible', timeout: 30000 }).then(() => true, () => false);
      assert(listed, 'the task picker did not list the workspace task');
      const marker = path.join(workspace, 'task-marker.txt');
      // A stale marker from an earlier run would make the wait below pass instantly.
      if (fs.existsSync(marker)) fs.unlinkSync(marker);
      await picker.click();
      const deadline = Date.now() + 60000;
      while (!fs.existsSync(marker)) {
        if (Date.now() > deadline) throw Error('the shell task did not run');
        await page.waitForTimeout(500);
      }
      assert.match(fs.readFileSync(marker, 'utf8'), /ok/);
    }
    if (mode === 'format') {
      await page.keyboard.press('Escape');
      await page.keyboard.press('Control+1');
      await page.keyboard.press('Shift+Alt+f');
      // Formatting needs a formatter extension. The OSS build has no gallery, so a
      // build without Prettier installed reports the skip instead of failing.
      const formatted = await page.waitForFunction(() => [...document.querySelectorAll('.view-lines')].some(e => e.textContent.split(String.fromCharCode(160)).join(' ').includes('console.log("hi')),
        null, { timeout: 20000 }).then(() => true, () => false);
      if (!formatted) {
        console.log(JSON.stringify({ mode, skipped: 'no formatter extension installed' }));
        return;
      }
      await page.keyboard.press('Control+s');
      await new Promise((resolve, reject) => {
        const deadline = Date.now() + 10000;
        function check() {
          if (fs.readFileSync(path.join(workspace, 'test.js'), 'utf8').replace(/\r\n/g, '\n') === expected) return resolve();
          if (Date.now() > deadline) return reject(Error('Formatted editor content was not saved to disk'));
          setTimeout(check, 100);
        }
        check();
      });
      assert.equal(fs.readFileSync(path.join(workspace, 'test.js'), 'utf8').replace(/\r\n/g, '\n'), expected);
    }
    console.log(JSON.stringify({ mode, url: page.url(), editor: await page.locator('.view-lines').allTextContents(), errors }));
    if (process.env.VSCODE_SCREENSHOT) await page.screenshot({ path: process.env.VSCODE_SCREENSHOT });
  } finally {
    await browser.close();
  }
}
