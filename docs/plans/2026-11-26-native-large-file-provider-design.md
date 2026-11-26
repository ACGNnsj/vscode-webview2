# Native large-file open and provider disposal

**Status:** restore revision A approved by the user's "A" on 2026-11-27. The scheme-aware native fallback below supersedes the earlier broad default-value predicate and is authorized for TDD, real verification, independent review, and a local commit without pushing.

## Outcome

A 50 MiB workspace file opens without the large-file confirmation, without an HTTP 413 control-flow error, and with one current-open native read plus one SharedBuffer transfer. Reload no longer throws `TypeError: e.dispose is not a function`.

**Done means:** the focused and full suites pass; three real cold-open runs meet the transfer, console, and timing gates below; reload disposal is verified; independent review has no unresolved Critical/Important finding; evidence is written back and the change is committed locally without pushing.

## Measured baseline

- Three 50 MiB openings took 2738.7 / 2754.0 / 2825.3 ms to visible text.
- A traced current open issued two reads and two SharedBuffer transfers around the 50.00MB confirmation.
- `native-vscode/src-host/src/native_io.rs:397-402` intentionally returns 413 for a large ordinary read; `native-vscode/scripts/native-io.js:126-134` then requests the SharedBuffer. The browser logs the 413 even though it is control flow.
- Fresh-document capture has no settings/mcp/launch/tasks fetch failure. Those failures are cancelled requests in the outgoing document. The disposal TypeError is also on outgoing-document shutdown.
- `native-vscode/src-host/src/workbench_html.rs:47` passes the provider through `n.add(...)`, but the wrapper returned by `native-vscode/scripts/native-io.js:201-243` has no `dispose()`. Runtime capture identified the invalid disposable as `{"capabilities":2}`.

## Minimal design

1. **Use the existing configuration-defaults seam.** In `native-vscode/src-host/src/workbench_html.rs`, set `workbench.editorLargeFileConfirmation` to 64 (MiB). This is a user-overridable default, not a forced setting: 50 MiB opens directly while larger files retain the official guard.
2. **Make the existing large-read fallback non-error control flow.** Return 204 No Content instead of 413 only when `native-vscode/src-host/src/native_io.rs` declines an ordinary read because `SMALL` was exceeded. In `native-vscode/scripts/native-io.js`, recognize `204 + op === "read"` before the generic `response.ok` handling and use the existing SharedBuffer request. Small reads, real native errors, and request-size 413 validation remain unchanged.
3. **Honor the pinned disposable contract.** Add an idempotent `dispose()` to the composite provider. It clears native listeners/watches, disconnects its `receiveChanges` callback, and calls the pinned original provider's `dispose()` exactly once. Do not change FileService or upstream disposal code.

## TDD and delivery

| Step | Action | Required evidence |
|---|---|---|
| 1 | Add failing JS assertions for the 204 SharedBuffer fallback, original-disposal propagation, idempotence, and no native change events after disposal. Add Rust assertions for the 204 large-read response and the 64 MiB configuration default. | Focused tests fail on the current implementation for the intended missing behavior. |
| 2 | Implement only the three changes above. | Focused tests pass; `node --check native-vscode/scripts/native-io.js` and changed-Rust `rustfmt --check` pass. |
| 3 | Run three real cold opens in separate new Workbench documents, starting with no editors and excluding restored-editor traffic. | Each opens the correct 50 MiB text with no confirmation or 413, exactly one current-open read and one buffer; visible-text median <= 2754.0 ms and every run < 3000 ms on the same host. Save traces, JSON, and one screenshot. |
| 4 | Reload with the large editor restored, separating outgoing and fresh documents by loader/context id. | No `e.dispose` TypeError; no fresh-document 413 or large-file-gate error. Keep other warnings visible and classify them rather than filtering them away. |
| 5 | Run the complete Rust suite/build, JS harness, syntax check, and `git diff --check`; request independent read-only whole-diff review. | All gates pass and no Critical/Important remains. Record any Minor separately. |
| 6 | Write evidence into this design, stop owned hosts, remove temporary diagnostic hooks, review the final diff, and commit locally. | Clean tree after commit; no push. |

## Not doing / stop conditions

- No SharedBuffer-pool redesign, streaming editor, Monaco changes, or broad upstream shutdown refactor.
- No console suppression, no ignoring failed tests, and no changes under `vendor` or `reference`.
- Outgoing-document cancellation and long-running shutdown participants are not relabeled as cold-start bugs; any remaining independent product defect gets its own design.
- If 204 cannot reliably trigger the existing SharedBuffer path, or the configuration default does not preserve user overrides and the official >64 MiB guard, stop and revise the design instead of patching upstream.

## Stop-condition evidence and proposed revision

- The 204 path works in the real host: the failed cold-open trace contains exactly one `large.txt` read with status 204 and one 52,428,800-byte SharedBuffer. Provider disposal has passed its focused regression but still needs reload acceptance.
- The 64 MiB configuration default does **not** remove the confirmation. `reference/vscode/src/vs/platform/configuration/common/configuration.ts:133-139` defines `isConfigured()` using only application/user/workspace values, not `defaultValue`; `resourceEditorInput.ts:200-209` therefore falls back to the scheme limit. The failure screenshot still shows `Open Anyway` for 50.00MB.
- Proposed minimal revision: retain the native 64 MiB `configurationDefaults` entry and add one exact-once native Workbench bundle rewrite in `native-vscode/src-host/src/workbench_html.rs` so the resource-editor limit check also accepts its environment-provided `defaultValue`. Explicit user/workspace settings keep precedence and the official guard remains above 64 MiB. No settings files, vendor files, or reference files are modified.
- The new seam must be covered by a focused RED→GREEN rewrite test and fail closed if the pinned expression is absent or ambiguous. All original cold-open, reload, suite, review, and no-push requirements remain unchanged.
- Read-only CDP inspection of the loaded bundle proves the exact old expression `return eC(n)&&(i=n.value*Fc.MB),{size:i??t}` occurs once and the replacement `return (eC(n)||n.defaultValue!==void 0)&&(i=n.value*Fc.MB),{size:i??t}` occurs zero times. At the large-file call frame, `defaultValue=value=64`, `eC(n)=false`, and the scheme fallback is 10 MiB. The displayed 50.00MB is `TooLargeFileOperationError.size` (the file size), not the threshold. Evidence: `.scratch/native-large-seam.json` and `.scratch/probe-native-limit-callframe.cjs`.
- Preflight confirms `rewrite_native_bundle` already fails closed on missing or duplicate pinned expressions. The implementation needs only one additional exact match plus one replacement in that function; the two valid test fixtures gain the large-file seam, one assertion checks the replacement, and one duplicate-seam assertion checks rejection. No new helper, dependency, settings write, or vendor/reference edit is needed. All diagnostic host jobs are stopped.

## Approved restore revision A

- Real reload evidence and independent prereview showed that the broad `defaultValue` predicate neither fixes early restore nor preserves scheme-specific upstream limits. Replace it with exactly `return (eC(n)||this.resource.scheme===Z.vscodeRemote)&&(i=(n.value??64)*Fc.MB),{size:i??t}`.
- Explicit application/user/workspace settings retain the original `eC(n)` path. Only native remote resources without an explicit setting use the merged value or 64 MiB when that value is absent during early restore. File, web, and other schemes retain their original fallback `t`.
- Add real acceptance for a restored 50 MiB editor, the 65 MiB guard, and a temporary 32 MiB workspace setting that must restore the official confirmation for 50 MiB. Evaluate the loaded replacement against remote/file/web and configured/unconfigured inputs as a focused semantic matrix; this complements rather than replaces the real Workbench checks.
- The previous prereview Critical/Important findings must be closed by evidence before commit. Full-suite success alone is not acceptance for the restored-editor flow.

## Real acceptance evidence

- Cold-open probe: D:/vscode-webview2/.scratch/probe-native-large-acceptance.cjs. It waits 6 s after Workbench startup so the upstream 5 s authentication-provider race does not contaminate file-open timing, then measures from the explorer double-click to visible text with the same immediate timing boundary as the original baseline probe. Three fresh-document opens took **2418.0 / 2326.9 / 2179.2 ms**, median **2326.9 ms**. Every run had exactly one large.txt read with status 204, one 52,428,800-byte SharedBuffer, no Open Anyway button, and no open-stage console or page errors. Evidence: D:/vscode-webview2/.scratch/native-large-acceptance.json, native-large-acceptance.log, and native-large-acceptance.png.
- Fresh reload acceptance passed with restored 50 MiB text, no fresh-document console errors or exceptions, no provider-disposal TypeError, no fresh 413, and no 50 MiB confirmation. The 65 MiB oversize.txt retained exactly one Open Anyway confirmation. Outgoing-document cancellation errors remain separately classified. Evidence: D:/vscode-webview2/.scratch/native-large-reload-acceptance.json, native-large-reload-acceptance.log, and native-large-reload-acceptance.png.
- The semantic matrix evaluated the exact shipped replacement: remote default 64 MiB; remote merged/configured 32 MiB; file default 1024 MiB; file configured 32 MiB; web default 50 MiB; other-scheme default 10 MiB. A real temporary 32 MiB workspace setting restored one Open Anyway confirmation for the 50 MiB file with no page errors; the settings file was restored afterward. Evidence: D:/vscode-webview2/.scratch/native-large-settings-matrix.json, native-large-settings-matrix.log, and native-large-settings-matrix.png.
- The JS harness, native-io.js syntax check, and git diff --check passed in the final verification round. The real host was stopped before the full Rust suite/build. Diagnostic probes and evidence remain under .scratch and are not product changes.
- Final Rust verification from native-vscode/src-host exited 0: targeted rustfmt --check, cargo test --locked (every test target reported 0 failed), and cargo build --locked. Evidence logs: .superpowers/sdd/2026-11-26-native-large-file-provider-design/final-rustfmt.log, final-cargo-test.log, and final-cargo-build.log. The first root-directory cargo attempt exited 101 only because no root Cargo.toml exists; it was rerun from the actual crate directory.

## Independent final review

- native-large-final-reviewer reported **no Critical or Important findings** and confirmed that approved A closes the early-restore and scheme-fallback findings. The reviewer statically verified the 204/SharedBuffer path, idempotent disposal, exact-once rewrite, and preservation of file/web/other-scheme limits; it did not rerun tests or runtime probes.
- The sole Minor finding was a disposal-test gap: every native watch had been disposed before composite disposal. The test now keeps the recursive nested watch active and delivers a matching nested/disposed.txt event after disposal. An isolated mutation removing listener/watch/receiveChanges cleanup failed at the new assertion with the expected cId 3 event, and the real test then passed. Evidence: .superpowers/sdd/2026-11-26-native-large-file-provider-design/final-disposal-test-red.log and final-disposal-test-green.log. No review finding remains open.
- The reviewer explicitly left successful opening after choosing Open Anyway above 64 MiB outside this design; the approved criterion was preservation of that guard, not changing the separate MAX_TRANSFER limit.
