// CDP observer for the OLE probe: inject a drop listener, read the recorded drop, or locate an element.
// Usage: node native-vscode/scripts/ole-probe-cdp.cjs inject|read|rect <selector>
const [, , command = 'inject', selector = ''] = process.argv;

async function targets() {
  const list = await (await fetch('http://127.0.0.1:9227/json/list')).json();
  return list.filter((t) => t.type === 'page' && t.webSocketDebuggerUrl);
}

function connect(url) {
  return new Promise((resolve, reject) => {
    const socket = new WebSocket(url);
    const pending = new Map();
    let id = 0;
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(event.data);
      const entry = pending.get(message.id);
      if (entry) { pending.delete(message.id); entry(message); }
    });
    socket.addEventListener('open', () => resolve({
      send: (method, params = {}) => new Promise((res) => {
        const next = ++id;
        pending.set(next, res);
        socket.send(JSON.stringify({ id: next, method, params }));
      }),
      close: () => socket.close(),
    }));
    socket.addEventListener('error', reject);
  });
}

const script = {
  inject: `window.__oleProbe = null;
    window.__dragProbe = null;
    window.__mouseProbe = null;
    window.__moveProbe = null;
    window.__overProbe = null;
    {
      window.addEventListener('drop', (event) => {
        const data = event.dataTransfer;
        window.__oleProbe = {
          types: data ? Array.from(data.types) : [],
          uri: data ? data.getData('text/uri-list') : '',
          plain: data ? data.getData('text/plain') : '',
          files: data && data.files ? Array.from(data.files).map((f) => f.name) : [],
        };
      }, true);
      window.addEventListener('mousemove', (event) => { if (!window.__moveProbe) window.__moveProbe = { x: event.clientX, y: event.clientY }; }, true);
      window.addEventListener('mousedown', (event) => {
        window.__mouseProbe = { x: event.clientX, y: event.clientY, target: String(event.target && (event.target.className || event.target.tagName)).slice(0, 80) };
      }, true);
      window.addEventListener('dragstart', (event) => {
        const data = event.dataTransfer;
        window.__dragProbe = { types: data ? Array.from(data.types) : [], text: data ? data.getData('text/plain') : '' };
      }, true);
      window.addEventListener('dragenter', (event) => {
        const data = event.dataTransfer;
        window.__overProbe = { enter: true, x: event.clientX, y: event.clientY, types: data ? Array.from(data.types) : [] };
        event.preventDefault();
      }, true);
      window.addEventListener('dragover', (event) => {
        const data = event.dataTransfer;
        window.__overProbe = { enter: false, x: event.clientX, y: event.clientY, types: data ? Array.from(data.types) : [] };
        event.preventDefault();
      }, true);
    }
    'probe-installed'`,
  read: `((window.__oleProbe || window.__dragProbe || window.__overProbe || window.__mouseProbe || window.__moveProbe) ? JSON.stringify({ drop: window.__oleProbe, drag: window.__dragProbe, over: window.__overProbe, mouse: window.__mouseProbe, move: window.__moveProbe }) : 'null')`,
  draginfo: `(() => { const el = document.querySelector('.explorer-folders-view .monaco-list-row'); if (!el) return 'none'; return JSON.stringify({ label: el.getAttribute('aria-label'), draggable: el.getAttribute('draggable'), cls: String(el.className).slice(0, 120) }); })()`,
  move: `(() => { const el = document.querySelector('.explorer-folders-view .monaco-list-row'); if (!el) return 'none'; const r = el.getBoundingClientRect(); return JSON.stringify({ x: Math.round(r.left + 20), y: Math.round(r.top + r.height / 2) }); })()`,
  sel: `(() => { const el = document.querySelector('.explorer-folders-view .monaco-list-row[aria-selected="true"]'); return el ? el.getAttribute('aria-label') : 'none'; })()`,
  newwindow: `(() => { window.open(location.href, '_blank'); return 'opened'; })()`,
  rectall: `(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return 'null';
    const r = el.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    return JSON.stringify({ left: r.left, top: r.top, width: r.width, height: r.height, dpr, screenX: window.screenX, screenY: window.screenY, outerWidth: window.outerWidth });
  })()`,
  rect: `(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return 'null';
    const r = el.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    return JSON.stringify({ left: r.left, top: r.top, width: r.width, height: r.height, dpr, screenX: window.screenX, screenY: window.screenY, outerWidth: window.outerWidth });
  })()`,
};

async function cdrag(spec) {
  const [sx, sy, tx, ty] = spec.split(',').map(Number);
  const list = await targets();
  list.sort((a, b) => (b.url.includes('localhost') ? 1 : 0) - (a.url.includes('localhost') ? 1 : 0));
  const source = await connect(list[0].webSocketDebuggerUrl);
  const target = await connect(list[1 % list.length].webSocketDebuggerUrl);
  await source.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: sx, y: sy, button: 'none', buttons: 0 });
  await source.send('Input.dispatchMouseEvent', { type: 'mousePressed', x: sx, y: sy, button: 'left', buttons: 1, clickCount: 1 });
  for (let i = 1; i <= 20; i++) {
    const x = sx + (tx - sx) * i / 20;
    const y = sy + (ty - sy) * i / 20;
    await source.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y, button: 'left', buttons: 1 });
    await new Promise((r) => setTimeout(r, 50));
  }
  await target.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: tx, y: ty, button: 'left', buttons: 1 });
  await target.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: tx, y: ty, button: 'left', buttons: 0, clickCount: 1 });
  source.close();
  target.close();
  console.log(JSON.stringify({ command: 'cdrag', source: [sx, sy], target: [tx, ty] }));
}

async function cmove(spec) {
  const [x, y] = spec.split(',').map(Number);
  const list = await targets();
  list.sort((a, b) => (b.url.includes('localhost') ? 1 : 0) - (a.url.includes('localhost') ? 1 : 0));
  const client = await connect(list[0].webSocketDebuggerUrl);
  const reply = await client.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y, button: 'none', buttons: 0 });
  client.close();
  console.log(JSON.stringify({ command: 'move', x, y, reply: reply?.error || 'ok' }));
}

async function main() {
  if (command === 'move') { await cmove(selector); process.exit(0); }
  if (command === 'cdrag') { await cdrag(selector); process.exit(0); }
  const list = await targets();
  if (!list.length) { console.error('no cdp page target'); process.exit(2); }
  list.sort((a, b) => (b.url.includes('localhost') ? 1 : 0) - (a.url.includes('localhost') ? 1 : 0));
  const results = [];
  for (const target of list) {
    const client = await connect(target.webSocketDebuggerUrl);
    const reply = await client.send('Runtime.evaluate', { expression: script[command], returnByValue: true });
    const value = reply?.result?.result?.value;
    results.push({ url: target.url, value });
    client.close();
    if (command === 'rectall') continue;
    if (command !== 'inject' && value !== undefined && value !== null && value !== 'null') {
      console.log(JSON.stringify({ url: target.url, value }));
      process.exit(0);
    }
  }
  console.log(JSON.stringify({ command, results }));
  process.exit(command === 'inject' || command === 'rectall' ? 0 : 1);
}

main();