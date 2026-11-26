# Workspace-external file editing design

**Status:** Approved — user selected A (native picker + OS drops) on 2026-11-25
**Date:** 2026-11-25
**Roadmap:** GitHub issue #9, workspace-external files
**Base:** ddcc2f754f8e49158c28a9691aaff80ff93b5b18

## Observed baseline

D:/vscode-webview2/.scratch/probe-external-file-baseline.cjs drives the real Ctrl+O dialog and enters an existing file outside the workspace. It exits 1 after the quick input shows "0 Results / Please select a file" and the editor never opens. The same run records console=[] and pageerrors=[], so this is a capability gap rather than a console regression.

Evidence: D:/vscode-webview2/.scratch/external-file-baseline.json and external-file-baseline.png.

## Goals

1. Reuse **Open File → Show Local** to present the real Windows file picker and open the selected existing file in place.
2. Allow real OS file drops from outside the workspace to open in place.
3. Grant only the exact files returned by those native OS interactions. Read, save, and file-watch those grants through the existing remote-filesystem flow.
4. Support drive-letter paths and UNC single-file paths without allowing a UNC workspace.
5. Keep grants in memory for the native host process. Auxiliary windows share the host grant set; process exit clears it.
6. Preserve existing workspace containment, no-follow/reparse protections, remote URI authority checks, and provider error semantics.

## Non-goals

- No arbitrary absolute-path API for page scripts, extensions, or the simplified quick input.
- No directory grants, external-folder workspace, recursive external search, external Save As, or persistent grants.
- No external rename/delete/mkdir. Dropping or selecting a directory does not authorize its descendants.
- No new Rust crate, custom HTML file dialog, Electron/Tauri layer, or edits to reference/vscode.
- No Settings Sync, Agent Host, Notebook, or other roadmap item in this change.
- No per-window security isolation: the existing host already shares one Arc<Data> with auxiliary windows.
- No new large-file transport. External reads retain the existing remoteFilesystem response limit.

## Why this approach

The current gap has two halves:

- native-vscode/scripts/native-io.js returns undefined outside the workspace and falls back to the stock remoteFilesystem provider.
- native-vscode/src-host/src/service_data.rs Data::path accepts only state and vendor roots. External native drops are filtered by native_io.rs as well.

Allowing arbitrary renderer paths would remove the useful security boundary. Instead, only native picker results and WebView2-reported OS drop paths can create grants. The renderer can request a picker, but cannot name a new path to authorize.

Alternative B, drag-only authorization, remains smaller but leaves Ctrl+O unable to open an external file. A custom dialog or general path allowlist is rejected as unnecessary UI and a larger security surface.

## Integration design

### 1. Native picker behind the official Show Local action

The pinned Workbench already routes SimpleFileDialog's Show Local action through fileDialogService.showOpenDialog and then through its normal editor-open path (reference/vscode/src/vs/workbench/services/dialogs/browser/simpleFileDialog.ts:376-385 and :423-442).

workbench_html.rs will rewrite one unique, pinned showOpenDialog bundle seam before shouldUseSimplified and the browser showOpenFilePicker path. Show Local uses the remote schema, which would otherwise select the simplified dialog before reaching the native branch:

- only canSelectFiles calls enter the native branch;
- the branch calls the injected __nativeOpenFiles bridge;
- returned URI components are restored with the bundle's existing A.revive, not plain-object URI substitutes;
- cancellation resolves as no selection;
- unexpected native failures reject the official dialog promise rather than silently opening a different picker;
- directory selection and all simplified-dialog behavior remain unchanged.

The first version supports existing files and canSelectMany. File-type filters are UI hints, not an authorization boundary; leaving the native filter list empty does not grant any additional path.

The native Windows implementation uses the already locked windows 0.62.2 and webview2-com 0.39.1 APIs: CoCreateInstance, IFileOpenDialog, IModalWindow::Show with ICoreWebView2Controller::ParentWindow as owner, and GetResult/GetResults. Only the required Cargo features are enabled. The modal dialog runs on the native UI thread and reuses the existing per-window AppEvent IPC/evaluate-script reply path.

### 2. One shared, exact-file grant set

native_io.rs owns a small cloneable ExternalFiles collection backed by Arc<Mutex<Vec<PathBuf>>>. A grant is added only after native code:

1. receives a path from the Windows picker or an OS drop;
2. opens the leaf with the existing no-follow handle policy;
3. verifies it is a regular file;
4. obtains the handle's final_path and stores that canonical file path.

NativeIo creates the empty collection. desktop.rs clones it for native UI use before publishing NativeIo. bridge::run receives the clone and assigns it to Data before wrapping Data in Arc. Existing Data::load tests keep an empty grant set by default.

There is no renderer-declared grant operation and no persisted grant file.

### 3. Enforce grants inside Data::path

Data::path remains the single authorization gate. Existing state/vendor prefix rules run unchanged. If neither root matches:

- serialize each granted canonical path with the existing uri(path, authority) helper;
- compare the decoded request path to that normalized URI path exactly, using the same Windows ASCII case-insensitive comparison as existing roots;
- return the stored PathBuf only on an exact match.

This avoids a second Windows/UNC path parser. Siblings, parent directories, descendants, wrong authorities, query/fragment variants, and ungranted paths remain denied.

read/stat/readdir/watch call the normal read path. readdir on a granted file naturally fails as not-a-directory. watch observes the parent through the existing native watcher but filters events to the granted leaf.

writeFile alone may use the granted-file write path. rename/delete/mkdir continue to treat external grants as denied. Extension installation and other existing remoteFilesystem readers benefit from the same read grant without a second read implementation.

### 4. External drops become real remote URIs

native_io.rs drop handling retains current workspace-relative paths. For each external regular file it grants the canonical path and adds the existing uri(...) components to a resources array.

native-io.js relays resources alongside paths. The extension-host activation opens resources with vscode.Uri.from(...) and vscode.open, while workspace drops keep their current joinPath behavior. Empty-drop warnings consider both arrays. No directory or ungrantable path is returned to the renderer.

## Test plan

### Rust RED → GREEN

1. ExternalFiles starts empty; only native grant creation adds an exact canonical regular file.
2. Data::path denies an external file before authorization and accepts it afterward.
3. Exact drive-letter and percent-encoded paths match; sibling, parent, child, wrong authority, query, and fragment paths fail.
4. UNC URI matching uses the same exact grant rule without opening a UNC workspace.
5. read/stat/watch are permitted for grants; writeFile is the only permitted mutation; rename/delete/mkdir stay denied.
6. Native drop serialization retains workspace paths and emits external resources only after successful grants.
7. The bundle rewrite requires exactly one old seam and restores returned components with A.revive.

### JavaScript checks

- Existing native-io tests remain green.
- External resources are relayed and opened independently of workspace paths.
- Empty-drop warnings and native picker cancellation remain correct.
- node --check covers every edited script.

### Real acceptance

Use a fresh owned host and real native input, not a mocked picker or synthetic DataTransfer:

1. Ctrl+O → Show Local → select D:/vscode-webview2/.scratch/external-file-target.txt in the actual Windows dialog; assert editor content contains NATIVE_EXTERNAL_FILE_BASELINE.
2. Edit and Ctrl+S; read the host file and assert in-place content, then restore the fixture.
3. Drag an actual external file from Explorer into the Workbench; assert content, edit/save, and no workspace copy.
4. Cancel the native picker; assert no editor or console error.
5. Attempt an ungranted sibling before and after a grant; assert denial and no directory-wide access.
6. Verify a real UNC single file if an accessible local SMB share already exists. If none is available, report UNC runtime acceptance as not verified; do not create a share or claim success from unit tests alone.
7. Restart the host and verify the old grant is gone.
8. Run the console capture and require no new error-level console messages or page errors.

Save the native picker, drag, and returned-editor evidence under D:/vscode-webview2/.scratch. Do not commit scratch files.

### Delivery gates

- Focused tests were observed RED before each implementation and GREEN afterward.
- Full cargo test, JavaScript syntax checks, and git diff --check pass.
- Fresh read-only whole-branch review covers the complete diff and explicitly lists declined-to-judge items.
- Update this design with actual evidence, commit locally in focused tasks, and leave the tracked tree clean.
- No push or tracker mutation without explicit user authorization.

## Implementation evidence — 2026-11-26

- Real acceptance: D:/vscode-webview2/.scratch/probe-external-file-acceptance.cjs completed opened, saved, picker-cancelled, and mixed-drop-opened with console=[] and pageerrors=[] against a fresh host. A separate CDP Runtime capture also had acceptanceConsoleStacks=[] for events timestamped after the fixture reset; older replayed startup denials were not counted as new acceptance events. D:/vscode-webview2/.scratch/external-file-acceptance.png shows selected.txt, inside.txt, and dropped.txt open together, with dropped.txt containing NATIVE_EXTERNAL_FILE_DROPPED. The selected external file was saved in place and its fixture restored.
- Authorization: a temporary ExtensionHostWorker-only reference to the real vscode API observed selected.txt readable, while sibling.txt returned NoPermissions (FileSystemError): resource outside advertised filesystem roots. After a host restart, selected.txt returned the same denial. The diagnostic reference was removed before the final acceptance run.
- UNC: runtime acceptance is not verified. Independent std::fs and OpenOptions probes failed for the pre-existing \\localhost\D$ fixture with os error 65 ("拒绝网络访问。") outside this product. No share was created and no UNC success is claimed.
- Review hardening: Data::path rejects file URIs with a non-empty authority and rechecks that an exactly matched grant still names a regular file. The drop relay discards a disposed worker and revalidates its frame before forwarding. Regression tests cover wrong-authority operations, file-to-directory replacement, and dispose/drop/reactivate ordering.
- Full suite: cargo test --locked completed with 77 passed, 0 failed, and 8 vendor/environment tests ignored. node native-vscode/scripts/test-native-io.cjs, node --check native-vscode/scripts/native-io.js, cargo build --locked, and git diff --check passed.
- Formatting: all changed Rust files except native-vscode/src-host/src/service_data.rs and native-vscode/src-host/tests/service_data.rs pass rustfmt --edition 2021 --check --config skip_children=true. The baseline versions of those two files fail the same whole-file check, so their drift was not reformatted as part of this task. Repository-wide cargo fmt --all -- --check also reports pre-existing drift in unchanged native-vscode/src-host/src/native_watch.rs.
- Independent whole-diff review: READY, with zero Critical and zero Important findings. Residual Minor limits accepted for this delivery: picker source is not revalidated after the modal dialog; pendingDrops is unbounded and abnormal renderer teardown can leave a stale relay; grant leaf-type revalidation has a local TOCTOU window before descendant metadata/watch use.
