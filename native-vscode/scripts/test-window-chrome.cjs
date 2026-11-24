'use strict';
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(path.join(process.env.VSCODE_REFERENCE, 'node_modules/playwright'));

async function main() {
  const browser = await chromium.connectOverCDP(process.env.VSCODE_CDP || 'http://127.0.0.1:9227');
  try {
    const page = browser.contexts().flatMap(context => context.pages()).find(page => page.url().startsWith('http://localhost:') && page.url().endsWith('/'));
    assert(page, 'Native Workbench page missing');
    page.setDefaultTimeout(10000);
    await page.locator('.native-window-controls button').first().waitFor();
    assert.equal(await page.locator('.part.titlebar [role=menubar]').count(), 1, 'Native Workbench must retain its top menu bar');
    const controls = page.locator('.part.titlebar .window-controls-container button');
    assert.equal(await controls.count(), 3, 'Workbench must contain the three native window controls');
    for (const control of await controls.all()) {
      const box = await control.boundingBox();
      const viewport = await page.evaluate(() => ({ width: innerWidth, height: innerHeight }));
      assert(box && box.width >= 40 && box.height > 0 && box.x >= 0 && box.x + box.width <= viewport.width + 1, 'Native control must fit inside the titlebar');
    }
    const maximize = page.getByRole('button', { name: 'Maximize', exact: true });
    const initialRestore = page.getByRole('button', { name: 'Restore', exact: true });
    if (await initialRestore.count()) await initialRestore.click();
    await maximize.click();
    const restore = page.getByRole('button', { name: 'Restore', exact: true });
    await restore.waitFor({ timeout: 5000 });
    const fileMenu = page.locator('.part.titlebar').getByRole('menuitem', { name: 'File', exact: true });
    await fileMenu.click();
    await page.getByRole('menu').first().waitFor();
    console.log('Top File menu opened');
    if (process.env.VSCODE_SCREENSHOT) await page.screenshot({ path: process.env.VSCODE_SCREENSHOT });
    await page.keyboard.press('Escape');
    assert.equal(await page.locator('.native-window-edge:visible').count(), 0);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await restore.waitFor();
    assert.equal(await controls.count(), 3, 'Reload must not duplicate window controls');
    await fileMenu.waitFor({ state: 'visible' });
    await restore.click();
    await maximize.waitFor({ timeout: 5000 });
    const edges = page.locator('.native-window-edge');
    assert.equal(await edges.count(), 8);
    for (const edge of await edges.all()) {
      const box = await edge.boundingBox();
      assert(box && box.width > 0 && box.height > 0, 'Resize handle needs a hit area');
    }
    console.log('Native controls fit, maximize/restore, reload state and eight resize hit areas passed');
    if (process.argv[2] === 'aux') {
      const pages = () => browser.contexts().flatMap(context => context.pages());
      const opened = await page.evaluate(() => {
        const child = window.open('about:blank', undefined, 'popup=yes,width=640,height=480');
        window.__nativeAuxiliaryChild = child;
        return { returned: !!child, hasDocument: !!child?.document };
      });
      assert(opened.returned, 'Auxiliary window.open must return a child');
      assert(opened.hasDocument, 'Auxiliary child must expose a real same-origin document');
      await page.evaluate(() => {
        window.__nativeAuxiliaryChild.document.body.innerHTML = '<h1 id="native-auxiliary-probe">native auxiliary DOM</h1>';
      });
      let child;
      for (let step = 0; step < 40 && !child; step++) {
        child = pages().find(candidate => candidate !== page && candidate.url() === 'about:blank');
        if (!child) await page.waitForTimeout(250);
      }
      assert(child, 'Auxiliary window must create a second native CDP target');
      await child.locator('#native-auxiliary-probe').waitFor();
      assert.equal(await child.locator('#native-auxiliary-probe').textContent(), 'native auxiliary DOM');
      const closed = child.waitForEvent('close');
      await page.evaluate(() => {
        window.__nativeAuxiliaryChild.close();
        delete window.__nativeAuxiliaryChild;
      });
      await closed;
      assert.equal(await page.locator('.monaco-workbench').count(), 1, 'Closing the child must preserve the main Workbench');
      console.log('Auxiliary popup exposed a writable child DOM and closed independently');
    }
    if (process.argv[2] === 'newwin') {
      const pages = () => browser.contexts().flatMap(context => context.pages()).filter(page => /^http:\/\/localhost:[0-9]+\//.test(page.url()));
      const openSecond = async () => {
        await page.bringToFront();
        await page.evaluate(() => document.body.focus());
        await page.keyboard.press('Control+Shift+P');
        await page.waitForTimeout(700);
        await page.keyboard.type('New Window');
        await page.waitForTimeout(900);
        const rows = await page.$$eval('.quick-input-list .monaco-list-row', nodes => nodes.map(node => node.textContent.replace(/\s+/g, ' ').trim()));
        const index = rows.findIndex(row => row.startsWith('New Window'));
        assert(index >= 0, 'Command palette must offer New Window: ' + JSON.stringify(rows.slice(0, 6)));
        for (let step = 0; step < index; step++) await page.keyboard.press('ArrowDown');
        await page.keyboard.press('Enter');
        for (let step = 0; step < 40 && pages().length < 2; step++) await page.waitForTimeout(250);
        return pages().find(page => page.url().includes('ew=true'));
      };
      const second = await openSecond();
      assert(second, 'New Window must create a second Workbench page');
      await second.waitForFunction(() => !!document.querySelector('.monaco-workbench'), null, { timeout: 20000 });
      assert.equal(await second.locator('.native-window-controls button').count(), 3, 'Second window needs its own native controls');
      console.log('File > New Window opened a second native window at ' + second.url());
      await second.locator('[data-window-action="close"]').click();
      for (let step = 0; step < 40 && pages().length > 1; step++) await page.waitForTimeout(250);
      assert.equal(pages().length, 1, 'Closing the second window must leave the first one');
      await page.bringToFront();
      await page.keyboard.press('Control+Shift+P');
      await page.waitForTimeout(600);
      assert.equal(await page.locator('.quick-input-widget').count(), 1, 'First window must still answer the command palette');
      await page.keyboard.press('Escape');
      console.log('Closing the second window kept the first window usable');
    }
    if (process.argv[2] === 'close') {
      assert.match(process.env.VSCODE_HOST_PID || '', /^[0-9]+$/, 'Set VSCODE_HOST_PID to the disposable test host');
      await page.keyboard.press('Control+n');
      await page.keyboard.type('native chrome unsaved edit');
      const dirty = page.locator('.tabs-container .tab.active.dirty');
      await dirty.waitFor();
      await page.evaluate(() => { window.onbeforeunload = event => event.preventDefault(); });
      for (const source of ['button', 'os']) {
        const dialog = page.waitForEvent('dialog');
        let click;
        if (source === 'button') click = page.getByRole('button', { name: 'Close', exact: true }).click();
        else {
          const result = require('node:child_process').spawnSync('pwsh.exe', ['-NoProfile', '-Command',
            '$p = Get-Process -Id $env:VSCODE_HOST_PID; if ($p.ProcessName -ne "native-vscode-host" -or !$p.CloseMainWindow()) { exit 1 }'
          ], { windowsHide: true, timeout: 5000 });
          assert.equal(result.status, 0, String(result.stderr || result.error));
        }
        const prompt = await dialog;
        assert.equal(prompt.type(), 'beforeunload');
        await prompt.dismiss();
        if (click) await click;
        await dirty.waitFor();
        console.log(source + ' close veto preserved the unsaved editor');
      }
      await page.evaluate(() => { window.onbeforeunload = null; });
      await page.keyboard.press('Control+a');
      await page.keyboard.press('Backspace');
      await dirty.waitFor({ state: 'hidden' });
      const closed = page.waitForEvent('close');
      await page.getByRole('button', { name: 'Close', exact: true }).click();
      await closed;
      console.log('Clean titlebar close exited the native page');
    }
  } finally {
    await browser.close();
  }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
