(() => {
  if (window !== window.top || location.origin !== '__WORKBENCH_ORIGIN__' || location.pathname !== '/') return;
  const send = action => window.ipc.postMessage('window:' + action);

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
      ".monaco-workbench.web .part.titlebar .titlebar-right .window-controls-container.native-window-controls { display: flex; width: auto; flex: none; height: 100%; z-index: 1; }" +
      ".native-window-controls button { display: grid; place-items: center; width: 44px; height: 100%; padding: 0; border: 0; background: transparent; color: inherit; }" +
      ".native-window-controls button:hover { background: var(--vscode-toolbar-hoverBackground); }" +
      ".native-window-controls button:focus-visible { outline: 1px solid var(--vscode-focusBorder); outline-offset: -2px; }" +
      ".native-window-controls button[data-window-action=close]:hover { background: #c42b1c; color: white; }" +
      ".native-window-controls .codicon { font-size: 12px; }" +
      ".native-window-edge { position: fixed; z-index: 10000; touch-action: none; }" +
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
