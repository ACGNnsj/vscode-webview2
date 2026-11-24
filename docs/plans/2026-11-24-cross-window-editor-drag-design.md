# Cross-Window Editor Drag Design

**Date:** 2026-11-24
**Status:** Approved by the user on 2026-11-24 (方案 A：原生辅助弹窗)

## Problem

Dragging an editor tab outside the current window asks Workbench to create an auxiliary editor part. `BrowserAuxiliaryWindowService` calls `window.open('about:blank', undefined, features)` and immediately clones Workbench containers, styles and editor DOM into the returned window's `document`.

The desktop bridge currently replaces `window.open` with a fake target containing only `closed`, `focus`, `close` and `location`. It has no `window` or `document`, so auxiliary editor creation cannot complete. Existing in-window editor drops already use native `DataTransfer` and do not need a new serialization protocol.

## Approaches

### A. Native WebView2 auxiliary popup (recommended and approved)

Pass only the auxiliary `about:blank` request to the original browser `window.open`. A wry `NewWindowRequested` handler returns `NewWindowResponse::Allow` for that exact URL, allowing WebView2 to create its native popup and return a real same-origin `WindowProxy`.

A scratch wry 0.57.2 spike proved that this route returns a non-null window with an accessible, writable document and creates a second native CDP target. Evidence is in `.scratch/wry-popup-spike/`; it is not product code.

### B. Custom winit/wry popup

Return `NewWindowResponse::Create` with a synchronously created winit window and WebView2 controller. This would allow custom native chrome and native I/O registration, but auxiliary windows only need the DOM supplied by their opener. The synchronous window creation and extra lifecycle ownership are unnecessary for this feature.

### C. JavaScript DOM/window emulation

Emulate an auxiliary window in the existing page or manufacture a richer fake target. This would not be a real native window and would have to reproduce browser window, focus, DOM and lifecycle behavior. Rejected.

## Design

- In `native-vscode/scripts/window-chrome.js`, capture and bind the original `window.open` before installing the Workbench bridge. Extend the override to accept the browser's `(url, target, features)` arguments.
- When `url === 'about:blank'`, call the captured browser function with all three arguments and return its result directly. Keep the existing fake reserved-blank behavior for an omitted/empty URL because workspace opening can defer navigation by assigning `location.href`.
- Keep nonempty same-origin Workbench URLs on the existing `window:open` IPC path and keep external URLs blocked. Do not change ordinary File > New Window behavior.
- In `native-vscode/src-host/src/main.rs`, add one exact-URL predicate and a `with_new_window_req_handler`: `about:blank` returns `Allow`; every other native request returns `Deny`. This is a fail-closed native fallback, not a second workspace-opening route.
- Let WebView2 own the auxiliary popup. Do not add it to the winit `Page` map or attach native I/O: Workbench's opener creates and owns its UI and editor DOM. Native `window.close`, focus and popup bounds remain browser operations.
- Preserve the existing wry environment and debugging endpoint. No new dependency, wire protocol, editor transfer format, or Workbench fork patch is needed.

## Verification

1. RED: the existing host's `window.open('about:blank')` probe fails because the fake target has no document. Rust predicate tests fail before the helper exists.
2. GREEN: the same probe obtains a real window/document, writes and reads child DOM, and closes only the child. Exact URL predicate tests accept only `about:blank`; ordinary new-window chrome tests remain green.
3. Real desktop acceptance uses native mouse input to drag an editor tab outside the main window. Verify a second Workbench editor part appears with the same content and dirty state, drag it back into the main window, and close the auxiliary window without losing the main window.
4. Run the complete host test suite, inspect the final diff and commit locally. Do not push unless separately requested.

## Explicit Non-Goals

- Custom titlebar/native-I/O support inside WebView2-owned auxiliary popups.
- Same-window drag/drop changes or a new editor serialization format.
- External-link opening, general-purpose popup support, or arbitrary native URL allowance.
- Cross-device Settings Sync or unrelated roadmap items.

## Completion evidence (2026-11-24)

- `window-chrome.js` passes only exact `about:blank` to the captured browser primitive; `main.rs` allows only that same URL in `NewWindowRequested` and denies every other native popup request.
- The rebuilt `aux` probe proved a writable second native DOM and independent close; `newwin` proved the existing explicit native window bridge still works.
- Real per-monitor-v2 Win32 `SendInput` moved a dirty untitled editor containing `NATIVE_DRAG_TOKEN_20261124_SIMPLE` to an auxiliary Workbench and back, preserved its content and dirty marker, closed the auxiliary after transfer, and left the main Workbench responsive. The successful probe and its JSON/screenshots are under `D:/vscode-webview2/.scratch/`.
- Full Rust verification finished with 53 passed, 0 failed, and 8 vendor-dependent ignored tests.
- Independent whole-branch review found no Critical or Important issue. Its sole Minor close-listener ordering finding was fixed; the real `aux` and `newwin` probes were rerun against a fresh host and both exited 0.
