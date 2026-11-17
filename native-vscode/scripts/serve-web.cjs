const { runServer } = require('../../reference/vscode-test-web/out/server/main.js');
runServer('localhost', 8012, {
  build: { type: 'static', location: 'D:\\vscode-webview2\\native-vscode\\vendor\\vscode-web', quality: 'stable', version: '69047191fc427f2f92828279aae1d90d8eeda7ab' },
  folderUri: undefined,
  folderMountPath: 'D:\\vscode-webview2\\native-vscode\\demo-workspace',
  extensionPaths: ['D:\\vscode-webview2\\native-vscode\\vendor\\extensions\\prettier-vscode\\extension'],
  extensionDevelopmentPath: undefined,
  extensionIds: undefined,
  printServerLog: true
}).then(() => console.log('ready')).catch((e) => { console.error(e); process.exit(1); });
