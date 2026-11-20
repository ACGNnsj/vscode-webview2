'use strict';
// Attach to the disposable native host. VSCODE_EXTENSION_INDEX is its official extensions.json.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(path.join(process.env.VSCODE_REFERENCE, 'node_modules/playwright'));
const mode = process.argv[2] || 'smoke';
const id = process.argv[3] || 'esbenp.prettier-vscode';
const examples = ['esbenp.prettier-vscode', 'dbaeumer.vscode-eslint', 'EditorConfig.EditorConfig',
  'eamodio.gitlens', 'ms-python.python', 'ms-python.vscode-pylance', 'ms-vscode.cpptools',
  'rust-lang.rust-analyzer', 'redhat.java', 'ms-toolsai.jupyter'];
function installed() {
  assert(process.env.VSCODE_EXTENSION_INDEX, 'Set VSCODE_EXTENSION_INDEX to the disposable host index');
  return JSON.parse(fs.readFileSync(process.env.VSCODE_EXTENSION_INDEX, 'utf8'));
}
async function main() {
  const browser = await chromium.connectOverCDP(process.env.VSCODE_CDP || 'http://127.0.0.1:9227');
  try {
    const page = browser.contexts().flatMap(c => c.pages()).find(p => p.url().startsWith('http://localhost:') && p.url().endsWith('/'));
    assert(page, 'Native Workbench missing');
    page.setDefaultTimeout(30000);
    async function search(extension) {
      await page.keyboard.press('Escape');
      const extensionsAction = page.locator('.activitybar [aria-label^=\"Extensions (Ctrl+Shift+X)\"]:visible').first();
      await extensionsAction.click({ force: true });
      const searchBox = page.locator('[role=\"textbox\"][aria-label=\"Search Extensions in Marketplace\"]:visible').last();
      await searchBox.waitFor({state:'visible'});
      await searchBox.focus();
      await page.keyboard.press('Control+a');
      await page.keyboard.insertText('@id:' + extension);
      await page.waitForFunction(extension => [...document.querySelectorAll('.extensions-list .monaco-list-row')].some(e =>
        e.getAttribute('data-extension-id')?.toLowerCase() === extension.toLowerCase()), extension);
      const found = page.locator('.extensions-list .monaco-list-row[data-extension-id=' + JSON.stringify(extension) + ' i]');
      await found.click();
      await page.waitForFunction(extension => document.body.innerText.includes(extension.split('.')[0]) || document.querySelector('.extension-editor'), extension);
      return (await found.innerText()).trim();
    }
    if (mode === 'smoke') {
      for (const extension of examples) console.log(JSON.stringify({ id: extension, result: await search(extension) }));
      return;
    }
    await search(id);
    if (mode === 'install') {
      await page.getByRole('button', { name: 'Install', exact: true }).first().click();
      const deadline = Date.now() + 180000;
      while (!installed().some(e => e.identifier.id.toLowerCase() === id.toLowerCase())) {
        if (Date.now() > deadline) throw Error('Extension install did not reach the official index: ' + id);
        const trust = page.getByRole('button', { name: 'Trust Publisher & Install', exact: true });
        if (await trust.isVisible()) await trust.click();
        await page.waitForTimeout(200);
      }
      const local = installed().find(e => e.identifier.id.toLowerCase() === id.toLowerCase());
      assert(local, 'Missing from remote official index');
      assert.notEqual(local.metadata?.pinned, true, 'Ordinary install must remain auto-updatable');
    } else if (mode === 'uninstall') {
      await page.getByRole('button', { name: 'Uninstall', exact: true }).click();
      await page.getByRole('button', { name: 'Install', exact: true }).first().waitFor({timeout:180000});
      assert(!installed().some(e => e.identifier.id.toLowerCase() === id.toLowerCase()), 'Remote index still contains uninstalled extension');
    } else if (mode === 'version-menu' || mode === 'version') {
      await page.keyboard.press('Escape');
      await page.locator('.extension-editor').getByRole('button', {name:'More Actions...',exact:true}).last().click();
      if (mode === 'version') {
        await page.getByText('Install Specific Version...', {exact:true}).click();
        await page.locator('.quick-input-list .monaco-list-row').first().waitFor();
        const version = process.argv[4];
        if (version) {
          await page.locator('.quick-input-list .monaco-list-row').filter({hasText: version}).first().click();
          await page.waitForFunction(() => document.body.innerText.includes('Installing'));
          await page.getByRole('button', {name:'Installing',exact:true}).first().waitFor({state:'hidden',timeout:180000});
          const local = installed().find(e=>e.identifier.id.toLowerCase()===id.toLowerCase() && e.version===version);
          assert(local, 'Selected version missing from official index');
          assert.equal(local.metadata?.pinned, true, 'Explicit version must remain pinned');
        }
      }
      console.log((await page.locator('body').innerText()).slice(-5000));
      return;
    } else throw Error('Unknown mode: ' + mode);
    console.log(JSON.stringify({mode,id,index:installed().map(e=>({id:e.identifier.id,version:e.version}))}));
  } finally { await browser.close(); }
}
main().catch(error => {console.error(error);process.exitCode=1;});
