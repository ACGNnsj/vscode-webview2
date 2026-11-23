# Plan: Per-Profile Extension Isolation

**Done means:** named profiles list, scan, install, and uninstall extensions in their own directories; Default is unchanged; real WebView2 restart/delete checks pass; the full host suite passes; changes are committed locally without pushing.

**Status:** Completed locally on 2026-11-23; not pushed.

**Not doing:** shared payload deduplication, reference counting, workspace association, profile rename/transient cleanup, new dependencies, or a push.

## Task 1: Isolate extension reads and scans

1. RED: add `named_profiles_advertise_nested_extension_indexes` and `profile_extension_reads_and_scans_are_isolated` to `native-vscode/src-host/tests/service_data.rs`. Run `cargo test --test service_data profile_extension -- --nocapture` and the named-profile test; Expected: failures because the old flat URI is advertised and both profiles read the shared index.
2. GREEN: implement the approved nested named-profile URI and one validating profile-to-directory resolver. Select it in `getInstalled` and `remoteExtensionsScanner.scanExtensions`; extend `Extensions` minimally to read a selected root. Expected: the new tests and `cargo test --test service_data --test extensions` pass.
3. Review the slice and commit `feat(native-vscode): isolate profile extension scans`.

## Task 2: Isolate extension writes

1. RED: add `profile_extension_installs_and_uninstalls_are_isolated` using the cancelled-CLI service flow, plus command-argument coverage in `native-vscode/src-host/tests/extension_cli.rs`. Run the focused tests; Expected: failure because every CLI call targets `state/extensions`.
2. GREEN: pass the resolved directory to gallery, batch, uninstall, and VSIX CLI calls. Use the same profile for before/after inventory, returned locals, and events. Expected: focused tests and `cargo test --test service_data --test extension_cli` pass.
3. Run `cargo test`; Expected: all non-vendor tests pass. Commit `feat(native-vscode): isolate profile extension installs`.

## Task 3: Real desktop acceptance and final review

1. Build and launch the host with the established pinned vendor/reference environment. Use Playwright against the real WebView2 CDP endpoint. Expected: installing in a named profile creates only `profiles/<id>/extensions/extensions.json`; Default does not gain the extension; restart preserves the isolation; uninstall and profile deletion affect only that profile.
2. Save probe output under `D:/vscode-webview2/.scratch`, stop owned host jobs, run `cargo test` and `git diff --check`. Expected: success and no unrelated edits.
3. Review the complete diff from the plan base, update the design/plan status, and commit any remaining verification documentation. Do not push.

## Completion evidence

- Implementation commits: `87daf6a` (read/scan isolation) and `0bc971a` (write isolation).
- Real WebView2 acceptance installed ESLint only in named profile `-781a48e4`, preserved it across a full host restart, uninstalled it without changing Default, and deleted the profile directory. Probe and measured results: `D:/vscode-webview2/.scratch/probe-extension-isolation.cjs`, `cleanup-extension-isolation.cjs`, and `profile-extension-isolation-acceptance.json`.
- The named-profile write regression covers single and batch gallery install/uninstall plus VSIX. It proves selected-profile results/events and leaves a deliberately corrupt Default index untouched.
- Full `cargo test`: 52 passed, 0 failed, 8 vendor-dependent ignored. `git diff --check` passed.

## Interfaces and risks

- Task 1 produces a validated profile-location resolver; Task 2 must reuse it rather than parse URIs again. If the resolver cannot preserve the existing authority/path checks, stop and correct Task 1 first.
- The official CLI must accept an independent `--extensions-dir`. Early signal: its index or payload still lands in Default. Reaction: stop writes, inspect the CLI fixture and command arguments, and do not add manual index reconciliation.
- Existing callers may omit `profileLocation`; they must continue to select Default.
- A real UI call may use a different argument shape. Early signal: Unsupported/InvalidInput or a foreign path. Reaction: trace the actual channel call and adjust only the protocol adapter, preserving the approved storage design.

**Stop conditions:** no production code before a failing test; no arbitrary filesystem profile paths; no manual shared-index/reference-count design; no push; no unrelated cleanup.
