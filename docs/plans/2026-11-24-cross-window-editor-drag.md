# Plan: Native cross-window editor drag

**Done means:** a real native mouse drag moves a dirty editor into a WebView2 auxiliary window and back without content loss; the main window survives child close; focused Rust and Workbench tests plus the full host suite pass; the reviewed change is committed locally without a push.

**Not doing:** custom auxiliary chrome/native I/O, ordinary new-window redesign, same-window drop protocol changes, generic external popups, Workbench fork changes, or Settings Sync.

**Base:** `da43da0004977941c8ce2b149f29d3bcaf581d75`

## Task 1: Route native auxiliary popups

1. RED: add unit tests in `native-vscode/src-host/src/main.rs` for `allow_auxiliary_popup(url)`, accepting exact `about:blank` and rejecting empty, mixed-case, query/suffix, Workbench and external URLs. Run `cargo test --bin native-vscode-host auxiliary_popup`; Expected: compile failure because the predicate does not exist.
2. RED: extend `native-vscode/scripts/test-window-chrome.cjs` with an `aux` mode. Against the real Workbench, call `window.open('about:blank')`, require a non-null child with a writable same-origin document, write a marker into the child, and close only the child. Build/run the unchanged baseline host with the pinned environment and run `node scripts/test-window-chrome.cjs aux`; Expected: assertion failure because the fake target has no document.
3. GREEN: capture the original browser `window.open` in `window-chrome.js`; pass only exact `about:blank` through with `(url, target, features)`, preserving reserved-empty and ordinary IPC behavior. Add the exact predicate and `with_new_window_req_handler` in `main.rs`, returning `Allow` only for that URL and `Deny` otherwise. Expected: focused Rust test passes.
4. Rebuild and run `node scripts/test-window-chrome.cjs aux`; Expected: the child marker is readable in a second CDP target, child close leaves the main page alive. Run `node scripts/test-window-chrome.cjs newwin`; Expected: ordinary native new-window and close checks pass. Commit `feat(native-vscode): support auxiliary editor windows` with the approved design and plan.

## Task 2: Verify real cross-window editor transfer

1. Launch the rebuilt host using the established pinned vendor/reference environment and a disposable workspace. Create a dirty untitled editor containing a unique token. Use native OS mouse input, not synthetic DOM events, to drag its tab outside the main window; Expected: an auxiliary Workbench appears with the same token and dirty tab.
2. Drag the tab back into the main editor area with native OS input; Expected: the main editor contains the same token and dirty state. Close the auxiliary native window and open the main command palette; Expected: the main Workbench remains responsive and content is not lost.
3. Save probe source, JSON results, screenshots and host logs under `D:/vscode-webview2/.scratch`. Stop owned host jobs and clean up disposable windows/workspace state. Do not commit scratch probes.

## Task 3: Final verification and whole-branch review

1. Run `cargo test` and `git diff --check`; Expected: all non-vendor tests pass and the diff has no whitespace errors. Inspect the complete diff from `da43da0`.
2. Generate the review package and request one fresh read-only whole-branch review. Expected: no unresolved correctness or security finding. Any reproduced in-scope Critical/Important fix follows its own RED→GREEN cycle and reruns the suite.
3. Update design/plan completion evidence and commit remaining documentation locally. Expected: clean tracked worktree, reported commit IDs, no push.

## Interfaces and risks

- Task 1 produces only exact `about:blank` native popup support; Task 2 must exercise the real auxiliary Workbench, not a hand-built DOM clone. If `.monaco-workbench` does not appear or style/editor cloning throws, stop and reassess the approved route rather than patching upstream.
- Empty/reserved workspace windows and nonempty same-origin URLs retain the existing JS bridge. Early signal: `newwin` fails or creates an unmanaged popup. Reaction: restore exact-URL gating and rerun both modes.
- Native mouse coordinates may be wrong under DPI/window offsets. Early signal: no drag starts, text selection occurs, or the drop lands inside the same window. Reaction: inspect native bounds/scaling and correct the conversion; never substitute a synthetic `dragend` and call it real acceptance.
- The native URL fallback is a trust boundary. Any accepted URL other than exact `about:blank` blocks completion.

**Stop conditions:** no production code before observed RED; no generic popup allowlist; no Workbench fork patch; no weakened assertion, hidden red test, or push. If the approved `Allow` route cannot host the real auxiliary Workbench, stop and request a design decision.

## Completion evidence (2026-11-24)

- Task 1 commit: `a22fa305844bf167d41f530dc7dd03257d7111d3`.
- Focused Rust predicate: RED before implementation, then 1 passed / 0 failed.
- Browser popup gate: `test-window-chrome.cjs aux` and `newwin` both exited 0 against rebuilt assets.
- Task 2 native acceptance: `D:/vscode-webview2/.scratch/probe-native-editor-drag.cjs` exited 0 after real Win32 drag-out/back, dirty-state preservation, auxiliary close, responsive main palette, and disposable-content cleanup.
- Native evidence: `D:/vscode-webview2/.scratch/native-editor-drag-acceptance.json`, `native-drag-auxiliary.png`, `native-drag-returned.png`, and `host-cross-window-drag.log`.
- Full suite: 53 passed, 0 failed, 8 vendor-dependent ignored; output is in `D:/vscode-webview2/.scratch/cross-window-editor-drag-cargo-test.txt`.
- Exact reviewed diff: `D:/vscode-webview2/.scratch/cross-window-editor-drag-review.diff`.
- Independent review: no Critical or Important finding; one Minor close-listener race in `test-window-chrome.cjs` was fixed. Fresh host verification then passed both `aux` and `newwin` (exit 0).
