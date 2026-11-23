'use strict';
// Drive the real "Install from VSIX..." flow against the disposable native host.
// VSCODE_EXTENSION_INDEX must point at that host's official extensions.json.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(path.join(process.env.VSCODE_REFERENCE, 'node_modules/playwright'));
const vsix = process.argv[2];
const id = 'probe.parity-vsix';

function index() {
  assert(process.env.VSCODE_EXTENSION_INDEX, 'Set VSCODE_EXTENSION_INDEX to the disposable host index');
  try { return JSON.parse(fs.readFileSync(process.env.VSCODE_EXTENSION_INDEX, 'utf8')); }
  catch (error) { if (error.code === 'ENOENT') return []; throw error; }
}

async function main() {
  const browser = await chromium.connectOverCDP(process.env.VSCODE_CDP || 'http://127.0.0.1:9227');
  try {
    const page = browser.contexts().flatMap(c => c.pages()).find(p => /^http:\/\/localhost:\d+\/$/.test(p.url()));
    assert(page, 'Native Workbench page missing');
    page.setDefaultTimeout(30000);
    page.on('console', e => { if (/vsix|extension/i.test(e.text())) console.log('console:', e.text()); });
    await page.locator('.monaco-workbench').waitFor();
    // Startup auto-update holds the single extension-operation slot; let it settle.
    await page.waitForTimeout(8000);
    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+Shift+p');
    const input = page.locator('.quick-input-widget input:visible').first();
    await input.waitFor({ state: 'visible' });
    await input.fill('>Install from VSIX');
    await page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: 'Install from VSIX' }).first().click();
    await page.waitForTimeout(1500);
    console.log('AFTER PICKER:', (await page.locator('body').innerText()).slice(-1200));
    const row = page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: path.basename(vsix) }).first();
    await row.waitFor({ state: 'visible', timeout: 20000 });
    await row.click();
    await page.waitForTimeout(500);
    const install = page.getByRole('button', { name: 'Install', exact: true });
    if (await install.isVisible().catch(() => false)) await install.click();
    else await page.keyboard.press('Enter');
    // The completion toast is transient, so sample it while the install runs.
    let toast = '';
    const deadline = Date.now() + 180000;
    while (!index().some(e => e.identifier.id.toLowerCase() === id)) {
      if (Date.now() > deadline) throw Error('VSIX install never reached the official index');
      toast = (await page.locator('.notifications-toasts').innerText().catch(() => '')) || toast;
      await page.waitForTimeout(250);
    }
    const local = index().find(e => e.identifier.id.toLowerCase() === id);
    assert.equal(local.metadata?.source, 'vsix', 'Installed entry must record the vsix source');
    console.log(JSON.stringify({ installed: { id: local.identifier.id, version: local.version, source: local.metadata.source } }));

    // The VSIX action reports completion in a notification; the installed list and
    // activation only follow a reload, so verify each acceptance step separately.
    const marker = process.env.VSCODE_VSIX_MARKER;
    assert(marker, 'Set VSCODE_VSIX_MARKER to the file the sample extension writes');
    fs.rmSync(marker, { force: true });
    // The completion toast lands after the CLI has already written the index entry.
    const toastDeadline = Date.now() + 20000;
    while (!/install/i.test(toast) && Date.now() < toastDeadline) {
      toast = (await page.locator('.notifications-toasts').innerText().catch(() => '')) || toast;
      await page.waitForTimeout(250);
    }
    assert(/install/i.test(toast), 'Install completion notification missing: ' + toast);
    console.log('TOAST:', toast.replace(/\s+/g, ' ').slice(0, 300));

    await page.keyboard.press('Control+Shift+p');
    const palette = page.locator('.quick-input-widget input:visible').first();
    await palette.waitFor({ state: 'visible' });
    await palette.fill('>Reload Window');
    await page.locator('.quick-input-widget .monaco-list-row').filter({ hasText: 'Reload Window' }).first().click();
    await page.waitForTimeout(3000);
    await page.locator('.monaco-workbench').waitFor();
    const deadline2 = Date.now() + 60000;
    while (!fs.existsSync(marker)) {
      if (Date.now() > deadline2) throw Error('Installed VSIX never activated');
      await page.waitForTimeout(250);
    }
    await page.keyboard.press('Control+Shift+p');
    const palette2 = page.locator('.quick-input-widget input:visible').first();
    await palette2.waitFor({ state: 'visible' });
    await palette2.fill('>Parity: Probe VSIX');
    await page.waitForTimeout(1000);
    const contributed = await page.locator('.quick-input-widget').innerText();
    assert(/Parity: Probe VSIX/.test(contributed), 'Contributed command missing: ' + contributed);
    console.log(JSON.stringify({ activated: true, command: 'parity.probe', toast: true }));
  } finally { await browser.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
