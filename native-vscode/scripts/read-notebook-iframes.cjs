'use strict';
// Print the text of every nested webview content document as JSON.
//
// Notebook output renders in an out-of-process webview iframe, not in the
// Workbench page. A process that holds a Playwright CDP connection cannot read
// those iframes reliably, so the acceptance script spawns this helper instead.
const endpoint = new URL(process.argv[2] || 'http://127.0.0.1:9227');
if (endpoint.protocol !== 'http:' || !['127.0.0.1', 'localhost', '[::1]'].includes(endpoint.hostname)) {
  console.error('endpoint must be a loopback http URL');
  process.exit(2);
}
const NESTED_BODY = `(() => {
  const frame = document.querySelector('iframe');
  const nested = frame && frame.contentDocument;
  return nested && nested.body ? nested.body.innerText : '';
})()`;

(async () => {
  // NOSONAR: the endpoint is restricted to loopback http above.
  const targets = (await (await fetch(endpoint.origin + '/json', { signal: AbortSignal.timeout(5000) })).json())
    .filter(target => target.type === 'iframe' && target.webSocketDebuggerUrl);
  const bodies = [];
  for (const target of targets) {
    const socket = new WebSocket(target.webSocketDebuggerUrl);
    try {
      await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(Error('iframe CDP open timed out')), 5000);
        socket.onopen = () => { clearTimeout(timer); resolve(); };
        socket.onerror = () => { clearTimeout(timer); reject(Error('iframe CDP connect failed')); };
      });
      const body = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(Error('iframe CDP evaluate timed out')), 5000);
        socket.onmessage = event => {
          let message;
          try { message = JSON.parse(event.data); } catch { return; }
          if (message.id !== 1) return;
          clearTimeout(timer);
          resolve(message.result?.result?.value);
        };
        socket.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression: NESTED_BODY, returnByValue: true } }));
      });
      if (typeof body === 'string') bodies.push({ id: target.id, body });
    } catch {
      // A webview can disappear between the target listing and the connect.
    } finally {
      socket.close();
    }
  }
  console.log(JSON.stringify(bodies));
})().catch(error => { console.error(error); process.exit(1); });
