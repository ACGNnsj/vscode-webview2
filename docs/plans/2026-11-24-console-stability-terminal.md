# Plan: Quiet native console and stabilize terminal disposal

**Done means:** the real Workbench emits no expected nativeio 404 responses, unsupported Agent Host connection errors, or xterm disposal `dimensions` exception; interactive PowerShell and Shell tasks still create their proof files; focused tests and the full suite pass; the reviewed changes are committed locally without a push.

**Not doing:** Agent Host protocol implementation, terminal/task rewrites, generic console suppression, vendor edits, upstream/reference edits, or unrelated roadmap items.

**Base:** `33998b4c04b6a6217c25a030b89076e2c3b43d83`

**Design:** `docs/plans/2026-11-24-console-stability-terminal-design.md`

## Task 1: Preserve native errors without steady-state console noise

1. RED: extend `native-vscode/src-host/src/native_io.rs` tests to require HTTP 200 plus `native-io-status: 404` for a missing read/stat, while retaining non-404 statuses for other failures. Extend `native-vscode/scripts/test-native-io.cjs` so its missing response uses that marker and still rejects with `EntryNotFound`. Run the focused Rust tests and `node native-vscode/scripts/test-native-io.cjs`; Expected: failures because the marker is not produced or consumed.
2. RED: in `native-vscode/src-host/tests/workbench_html.rs`, require native configuration defaults to contain `chat.disableAIFeatures: true`. Run `cargo test --test workbench_html`; Expected: assertion failure because the default is absent.
3. GREEN: add the narrow NotFound response mapping/header exposure and JavaScript marker handling; keep all other response statuses and provider errors unchanged. Add the AI-disabled default in `rewrite_native`. Expected: all focused tests pass.
4. Rebuild and run `node D:/vscode-webview2/.scratch/capture-workbench-console.cjs` against the pinned real host. Expected: exit 0 with `nativeIo404=0 agentHost=0`. Commit `fix(native-vscode): quiet expected console failures` with the design and plan.

## Task 2: Make queued xterm viewport disposal safe

1. RED: add `rewrite_xterm_bundle` tests in `native-vscode/src-host/tests/workbench_html.rs`: the exact old getter becomes the optional-chained `createRenderDimensions` fallback; missing or duplicate getters error. Run `cargo test --test workbench_html`; Expected: compile failure because the helper does not exist.
2. GREEN: implement the exact one-seam replacement in `workbench_html.rs` and route only the native `/static/build/node_modules/@xterm/xterm/lib/xterm.js` response through it in `workbench_http.rs`, retaining HEAD/cache/body-limit behavior. Expected: focused rewrite and existing HTTP tests pass.
3. Rebuild and run `node D:/vscode-webview2/.scratch/probe-terminal-task-acceptance.cjs`. Expected: exit 0; `native-terminal-proof.txt` contains `NATIVE_TERMINAL_OK`, `native-task-proof.txt` contains `NATIVE_TASK_OK`, official terminal cleanup completes, and page errors contain no `dimensions` exception. Commit `fix(native-vscode): guard disposed xterm renderer`.

## Task 3: Return an empty native MCP discovery result

1. RED: add a `service_data` route test requiring `NativeMcpDiscoveryHelper.load` to return null when no native home-directory discovery is implemented. Run `cargo test --test service_data native_mcp_discovery`; Expected: assertion failure because the generic `load` fallback returns `{}` and upstream dereferences its missing `homedir`.
2. GREEN: handle only `NativeMcpDiscoveryHelper.load` before the generic `load` fallback with the existing null reply; leave other load/ping behavior unchanged. Expected: focused service_data tests pass.
3. Rebuild and run the real console capture plus terminal/task probe. Expected: no `joinPath`/`path` error, no nativeio 404 or Agent Host error, and no xterm page error. Commit `fix(native-vscode): disable unsupported native MCP discovery`.

## Task 4: Final verification and whole-branch review

1. Run `cargo test`, JavaScript syntax checks and `git diff --check 33998b4c04b6a6217c25a030b89076e2c3b43d83..HEAD`; Expected: all non-vendor tests pass and the diff has no whitespace errors. Save outputs under `D:/vscode-webview2/.scratch`.
2. Generate the exact branch diff and request one fresh read-only whole-branch review. Expected: no unresolved Critical/Important correctness or security finding. Any in-scope fix follows RED→GREEN and reruns the suite.
3. Record acceptance, suite and review evidence in the design/plan; stop owned host jobs, remove disposable proof files, verify the tracked tree, and commit remaining documentation locally. Expected: reported commit IDs and no push.

## Interfaces and risks

- Task 1's nativeio marker must remain distinguishable from a genuine HTTP 200 success. Early signal: missing files resolve instead of throwing, or `stat` tests fail. Reaction: restore the provider error path before changing anything else.
- The xterm rewrite depends on the pinned minified getter and webpack `i(6181)` RendererUtils module. Early signal: zero/multiple matches or an upstream asset change. Reaction: fail closed and reassess; never rewrite an unrecognized bundle.
- Terminal canvas text is not a reliable assertion. Use real workspace side effects and official terminal commands; do not weaken them to DOM presence alone.
- Console capture reload can produce shutdown-only IndexedDB/lifecycle noise. Keep those separate from the three measured steady-state targets and report any new persistent page error rather than suppressing it.

**Stop conditions:** no production code before observed RED; no broad error filtering; no generic xterm/vendor patching; no stub Agent Host success response; no hidden red test or push. If the nativeio marker is not exposed by WebView2 or the exact xterm seam changes, stop and revise the design.

## Review focus

Review expected-miss semantics versus genuine transport failures, configuration override behavior, exact xterm URL/rewrite gating, HEAD and cache behavior, and whether real acceptance can miss an asynchronous disposal exception.

## Completion evidence

- All focused tests were watched RED before implementation and GREEN afterward. The original console regression command now exits 0; real terminal and Shell-task acceptance also exits 0 with both workspace proof tokens, official cleanup, and no captured errors.
- Full `cargo test`: 55 passed, 0 failed, 8 vendor-dependent tests ignored. JavaScript syntax and whole-branch `diff --check` pass.
- Independent review returned **Yes** with no Critical/Important finding. Minor follow-ups concern additional xterm asset guards, direct xterm HTTP route-matrix coverage, and a longer asynchronous probe observation window; they are deferred below.
- Evidence: `D:/vscode-webview2/.scratch/workbench-console-capture.json`, `D:/vscode-webview2/.scratch/terminal-task-acceptance.json`, and `D:/vscode-webview2/.scratch/console-stability-cargo-test.txt`.

## Deferred minors

- Add a module-6181 factory/export negative guard when the pinned xterm bundle changes. The current asset and real disposal path are verified; without the extra guard, a future asset could retain the getter while losing the factory.
- Add direct xterm GET/HEAD/cache route-matrix cases when that route or response policy changes. Current HTTP tests and end-to-end acceptance pass; until then, a route regression has less focused unit coverage.
- Extend the disposable terminal probe's post-cleanup observation window and assert its console array when terminal lifecycle coverage expands. The current run asserts zero page errors and recorded both arrays empty, but a later asynchronous error could escape its short observation window.
