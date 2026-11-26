# Plan: Open and save workspace-external files through native grants

**Done means:** a real Ctrl+O → Show Local → Windows picker opens an external file, editing and Ctrl+S change that exact file in place, and a real OS drop opens another external file; picker cancellation is harmless, unselected siblings stay denied, grants vanish after process restart, focused tests and the full suite pass, and the reviewed changes are committed locally without a push.

**Not doing:** external directory/workspace grants, external rename/delete/mkdir or Save As, persistent grants, renderer-declared arbitrary paths, UNC workspace support, broad browser-file-picker changes, new dependencies, upstream/reference edits, or unrelated roadmap items.

**Base:** ddcc2f754f8e49158c28a9691aaff80ff93b5b18

**Design:** docs/plans/2026-11-25-workspace-external-files-design.md (A approved by the user)

## Task 1: Authorize only exact native-returned files [x]

1. RED: add native_io tests requiring a selected regular file to return the existing vscode-remote URI components and register only its canonical final path; nonexistent, directory and duplicate selections must not create grants. Add service_data tests requiring exact-grant read/stat/writeFile/watch paths while unselected sibling, parent, directory, rename/delete/mkdir and unselected write paths remain denied. Run the focused native_io and service_data tests; Expected: compile/assertion failures because grants do not exist.
2. GREEN: add one shared in-memory exact-file grant set to NativeIo/Data, defaulting empty in existing Data constructors and assigned from the ready NativeIo in bridge::run. Register through LockedPath + open_no_follow + final_path; compare canonical grants through the existing uri(path, authority) serializer, preserving root containment and operation-specific write rules. Expected: all focused grant, root and existing service_data tests pass.
3. Run cargo test --test service_data and the native_io test target; Expected: green with no changes to unrelated protocols. Commit feat(native-vscode): grant exact external files with the approved design and this plan.

## Task 2: Route Show Local through the real Windows picker [x]

1. RED: extend native-vscode/src-host/tests/workbench_html.rs for a rewrite_native_file_dialog seam that replaces only the pinned showOpenDialog boundary, preserves folder/default/browser behavior, revives native results with A.revive, and fails closed on zero/multiple/old seams. Add desktop/controller tests or narrowly factored native dialog result conversion tests for cancellation, one file and multiple files. Run cargo test --test workbench_html and the focused desktop tests; Expected: failures because the rewrite and picker are absent.
2. GREEN: enable only the existing locked windows/webview2-com features, implement the parented IFileOpenDialog in desktop.rs, and expose select_files over the trusted management channel. Show must return an empty selection on user cancellation; only returned regular files call Task 1 registration. Expected: focused Rust tests compile and pass without new crates.
3. GREEN: invoke the rewrite only for the native Workbench HTML path, wire the renderer native picker helper, and add/adjust native-vscode/scripts/test-native-io.cjs coverage for cancel and URI revival data while retaining the browser fallback. Run cargo test --test workbench_html --test workbench_http and node native-vscode/scripts/test-native-io.cjs; Expected: green. Commit feat(native-vscode): open external files with native picker.

## Task 3: Open external OS drops without changing workspace drops [x]

1. RED: extend native_io drop tests so a mixed drop retains root-relative workspace paths and adds external regular-file URI resources, while external directories/nonexistent entries add neither. Extend native-vscode/scripts/test-native-extensions.cjs (or the existing extension-host test that owns this source) to require external resources to use vscode.Uri.from + vscode.open and workspace paths to retain joinPath. Run focused tests; Expected: failures because resources are filtered or not opened.
2. GREEN: register native external drop files through Task 1, include resources only in the trusted native payload, relay both arrays in native-vscode/scripts/native-io.js, and open each external resource in the extension host. Expected: focused Rust and JavaScript tests pass and legacy workspace drops are unchanged.
3. Run the focused native_io test target and relevant JavaScript suites; Expected: green. Commit feat(native-vscode): open external files from OS drops.

## Task 4: Prove real workflows and review the whole change [x]

1. Build the pinned host and run a repeatable real Windows acceptance probe: Ctrl+O → Show Local → native picker selection, edit/Ctrl+S with original-file bytes asserted, picker cancel, mixed real Explorer drop, unselected sibling denial, and process-restart grant loss. Capture console/pageerror arrays and a final screenshot under D:/vscode-webview2/.scratch. Expected: exit 0 with NATIVE_EXTERNAL_FILE_OK and no new errors. Probe failures remain product failures; do not weaken assertions.
2. Exercise UNC only if an existing accessible SMB share is discovered; otherwise record it explicitly as not verified and do not create a share. Run cargo test, JavaScript syntax/relevant suites and git diff --check ddcc2f754f8e49158c28a9691aaff80ff93b5b18..HEAD; Expected: all non-vendor tests pass and no whitespace errors. Save outputs under D:/vscode-webview2/.scratch.
3. Generate the exact branch diff and request one fresh read-only whole-branch review including security boundaries. Expected: no unresolved Critical/Important finding. Any in-scope fix follows RED→GREEN and reruns the suite.
4. Record acceptance, suite, UNC and review evidence in the design/plan; stop owned host jobs, remove disposable proof files, verify the tracked tree, and commit remaining documentation locally. Expected: reported commit IDs and no push.

## Interfaces and risks

- Task 1 produces NativeIo::register_external_file returning the existing URI components and Data's exact-grant path lookup; Tasks 2 and 3 are the only callers that may add grants. Pre-flight: both consume the same grant set; no conflicting renderer registration API is allowed.
- The picker depends on the locked COM signatures and exact minified showOpenDialog seam. Early signal: feature/compile mismatch or zero/multiple seams. Reaction: stop and revise the design; never rewrite an unrecognized bundle or add a new picker dependency.
- Auxiliary windows share the host process grant set. Early signal: a window-local grant design appears necessary. Reaction: retain the explicitly approved process scope and document it; do not promise per-window isolation.
- Native drops can mix workspace and external paths. Early signal: workspace relative paths become URIs or external directories acquire access. Reaction: keep the two arrays and exact regular-file registration separate.
- Real native picker automation is UI-owned and can be racy. Early signal: Workbench claims success without original-file bytes changing. Reaction: fix the product or probe synchronization, not the oracle.

**Stop conditions:** no production code before observed RED; no renderer-declared path grants, parent/directory grants, persistence, broad write mutation, vendor edits or push. If the locked dialog cannot be parented/shown or the exact bundle seam changes, stop and revise the design rather than substituting arbitrary absolute-path access.

## Review focus

Review canonicalization and symlink/UNC matching, exact-file versus sibling/directory authorization, all mutation methods, process-shared grant wiring, native-only picker/drop entry points, bundle gating, cancellation/error behavior, legacy drops, and whether real acceptance can miss an unauthorized write or post-save exception.

## Completion evidence

- Real picker open/edit-save/cancel and mixed OS drop passed on a fresh host; Playwright console/pageerror arrays and post-reset timestamped CDP error capture are empty. Screenshot and JSON evidence are under D:/vscode-webview2/.scratch.
- The real VS Code API allowed the selected external file, denied an unselected sibling, and denied the old selection after process restart. Grants are process-memory only.
- UNC remains not verified because the pre-existing \\localhost\D$ fixture returned Windows os error 65 outside the product too; no share was created.
- Review regressions cover wrong-authority file URIs, replacement of a granted file by a directory, and drop relay disposal/reactivation. Full cargo test: 77 passed, 0 failed, 8 vendor/environment ignored. JavaScript harness/syntax, cargo build --locked, and git diff --check passed.
- Independent whole-diff review: READY, with zero Critical/Important findings; residual Minor limits are documented in the design. Task 4 and the remaining documentation are included in the final local commit, with no push.
