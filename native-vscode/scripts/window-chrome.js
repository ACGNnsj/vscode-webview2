(() => {
  if (window !== window.top || location.origin !== '__WORKBENCH_ORIGIN__' || location.pathname !== '/') return;
  const send = action => window.ipc.postMessage('window:' + action);
  const browserOpen = window.open.bind(window);

  // The Workbench opens its own windows with window.open; route those to the
  // native host so File > New Window really creates one. Same-origin only, and
  // a deferred href lets the Workbench reserve a blank window first.
  const nativeOpen = url => {
    if (!url || url === 'about:blank') return;
    if (!url.startsWith(location.origin + '/')) return;
    send('open ' + url);
  };
  // WebView2 does not close its native window on window.close(); the Workbench
  // uses it for auxiliary and chat windows.
  window.close = () => send('close');
  window.open = (url, targetName, features) => {
    if (url === 'about:blank') return browserOpen(url, targetName, features);
    if (url && !url.startsWith(location.origin + '/')) {
      // External links: the Workbench's default opener sends http/https here
      // (mailto: arrives via location.href and is caught host-side). Hand the
      // URL to the OS and fall through to the stub window below.
      if (!/^(?:https?:\/\/|mailto:)/i.test(url)) return null;
      send('open-external ' + url);
    }
    let href = url || 'about:blank';
    const target = {
      closed: false,
      opener: null,
      focus() {},
      // The opener's ipc channel would close the opener, so only the window
      // itself may close; reserved blank windows never became a real window.
      close() { this.closed = true; },
      location: {
        get href() { return href; },
        set href(value) { href = value; nativeOpen(value); },
      },
    };
    nativeOpen(url);
    return target;
  };

  // ponytail: pinned Workbench titlebar DOM. Recheck selectors when updating VS Code.
  const install = () => {
    const bar = document.querySelector('.part.titlebar');
    const slot = bar?.querySelector('.window-controls-container:empty');
    const right = bar?.querySelector('.titlebar-right');
    if (!slot || !right) return false;
    right.append(slot);
    slot.classList.add('native-window-controls');
    for (const [action, label] of [['minimize', 'Minimize'], ['maximize', 'Maximize'], ['close', 'Close']]) {
      const button = document.createElement('button');
      button.type = 'button';
      button.dataset.windowAction = action;
      button.title = label;
      button.setAttribute('aria-label', label);
      const icon = document.createElement('span');
      icon.className = 'codicon codicon-chrome-' + action;
      icon.setAttribute('aria-hidden', 'true');
      button.append(icon);
      button.addEventListener('click', () => send(action));
      slot.append(button);
    }
    const maximize = slot.querySelector('[data-window-action="maximize"]');
    const update = () => {
      const maximized = document.documentElement.hasAttribute('data-native-maximized');
      maximize.title = maximized ? 'Restore' : 'Maximize';
      maximize.setAttribute('aria-label', maximize.title);
      maximize.firstElementChild.className = 'codicon codicon-chrome-' + (maximized ? 'restore' : 'maximize');
    };
    const state = new MutationObserver(update);
    state.observe(document.documentElement, { attributes: true, attributeFilter: ['data-native-maximized'] });
    update();

    // Start the OS drag only after movement so an ordinary double-click stays in the page.
    let start;
    const isCaption = event => event.isTrusted && event.button === 0 && event.target.matches(
      '.titlebar, .titlebar-container, .titlebar-drag-region, .titlebar-left, .titlebar-right, .titlebar-center'
    );
    bar.addEventListener('pointerdown', event => { if (isCaption(event)) start = event; });
    bar.addEventListener('dblclick', event => {
      if (isCaption(event)) send('maximize');
    });
    window.addEventListener('pointermove', event => {
      if (!start || !event.isTrusted) return;
      if (!(event.buttons & 1)) { start = undefined; return; }
      if (Math.hypot(event.clientX - start.clientX, event.clientY - start.clientY) < 4) return;
      start = undefined;
      send('drag');
    });
    window.addEventListener('pointerup', () => { start = undefined; });
    window.addEventListener('pointercancel', () => { start = undefined; });

    const style = document.createElement('style');
    style.textContent =
      // With WebView2 non-client region support the caption is native: the
      // drag regions move the window, snap and maximize; controls stay no-drag.
      ".monaco-workbench.web .part.titlebar, .monaco-workbench.web .part.titlebar .titlebar-drag-region { app-region: drag; }" +
      // Everything clickable in the titlebar stays interactive: controls are
      // often links or role=button elements, not native buttons.
      ".monaco-workbench.web .part.titlebar .menubar," +
      ".monaco-workbench.web .part.titlebar .window-controls-container," +
      ".monaco-workbench.web .part.titlebar .command-center," +
      ".monaco-workbench.web .part.titlebar .monaco-action-bar," +
      ".monaco-workbench.web .part.titlebar button," +
      ".monaco-workbench.web .part.titlebar input," +
      ".monaco-workbench.web .part.titlebar a," +
      ".monaco-workbench.web .part.titlebar [role=button]," +
      ".monaco-workbench.web .part.titlebar .titlebar-right > :not(.titlebar-drag-region) { app-region: no-drag; }" +
      ".monaco-workbench.web .part.titlebar .titlebar-right .window-controls-container.native-window-controls { display: flex; width: auto; flex: none; height: 100%; z-index: 1; }" +
      ".native-window-controls button { display: grid; place-items: center; width: 44px; height: 100%; padding: 0; border: 0; background: transparent; color: inherit; }" +
      ".native-window-controls button:hover { background: var(--vscode-toolbar-hoverBackground); }" +
      ".native-window-controls button:focus-visible { outline: 1px solid var(--vscode-focusBorder); outline-offset: -2px; }" +
      ".native-window-controls button[data-window-action=close]:hover { background: #c42b1c; color: white; }" +
      ".native-window-controls .codicon { font-size: 12px; }" +
      // The resize strips sit above the caption, so they must not become it.
      ".native-window-edge { position: fixed; z-index: 10000; touch-action: none; app-region: no-drag; }" +
      "[data-native-maximized] .native-window-edge, :fullscreen .native-window-edge { display: none; }";
    document.head.append(style);
    const edge = '5px';
    for (const [direction, inset] of [
      ['n', '0 ' + edge + ' auto'], ['s', 'auto ' + edge + ' 0'],
      ['w', edge + ' auto ' + edge + ' 0'], ['e', edge + ' 0 ' + edge + ' auto'],
      ['nw', '0 auto auto 0'], ['ne', '0 0 auto auto'],
      ['sw', 'auto auto 0 0'], ['se', 'auto 0 0 auto'],
    ]) {
      const handle = document.createElement('div');
      handle.className = 'native-window-edge';
      handle.setAttribute('aria-hidden', 'true');
      handle.style.inset = inset;
      handle.style.cursor = direction + '-resize';
      if (direction.includes('n') || direction.includes('s')) handle.style.height = edge;
      if (direction.includes('w') || direction.includes('e')) handle.style.width = edge;
      handle.addEventListener('pointerdown', event => {
        if (event.button !== 0 || !event.isTrusted) return;
        event.preventDefault();
        send(direction);
      });
      document.body.append(handle);
    }
    send('ready');
    return true;
  };

  if (!install()) {
    const observer = new MutationObserver(() => { if (install()) observer.disconnect(); });
    observer.observe(document, { childList: true, subtree: true });
  }
})();
