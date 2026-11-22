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
