# Console Stability and Terminal/Task Acceptance Design

**Date:** 2026-11-24
**Status:** Recommended approach A; user said 继续 after the proposal

## Evidence and scope

A repeatable real-Workbench capture found two steady-state error families: expected native-file probes logged as HTTP 404, and four failed `agentHostProxy.connect` attempts. Real terminal and Shell-task acceptance then exposed a third error: a queued xterm viewport refresh reads `dimensions` after its renderer has been disposed.

Terminal and Shell tasks themselves already work through the existing implementation. A real PowerShell terminal wrote `NATIVE_TERMINAL_OK`, and `Tasks: Run Task` wrote `NATIVE_TASK_OK`; this batch fixes their console lifecycle error rather than replacing terminal infrastructure.

## Approaches

### A. Preserve semantics and disable only unavailable behavior (selected)

- Return expected `NotFound` outcomes without browser HTTP-error noise, while preserving the existing `EntryNotFound` provider exception.
- Default `chat.disableAIFeatures` to true because this host has no Agent Host management channel. Users can still override the normal VS Code setting when a future implementation exists.
- Rewrite the one unsafe getter in the pinned xterm asset at the maintained host HTTP seam.

### B. Implement Agent Host management

Implementing the full protocol would remove its warning without disabling AI, but it is a separate feature with process, lifecycle and security scope. It is not necessary for a console-stability fix.

### C. Suppress console messages or edit vendor output

Filtering browser errors would hide regressions and would not fix provider or lifecycle behavior. Editing `native-vscode/vendor` directly would be overwritten and bypass maintained rewrite tests. Both rejected.

## Design

### Native I/O expected misses

Only `io::ErrorKind::NotFound` changes wire representation: HTTP 200 with `native-io-status: 404` and the original text body. Expose that header to the Workbench. `native-io.js` reads the marker and throws the existing `providerError` before parsing a success payload. Permission, size, method and other failures retain their current HTTP statuses; successful reads and operations are unchanged.

### Agent Host default

Add `configurationDefaults['chat.disableAIFeatures'] = true` alongside the existing native menu default. This uses VS Code's supported enablement path and does not add a management-call stub that falsely claims an Agent Host exists.

### Native MCP discovery DTO

The generic management `load => {}` fallback also matched `NativeMcpDiscoveryHelper.load`, but that channel requires `platform` and `homedir`. Upstream revived the malformed object and `URI.joinPath` threw on the missing path. Return the existing null reply for this exact channel before the generic fallback, meaning no native discovery data. Do not invent home paths or expand file access outside the workspace.

### xterm disposal compatibility

The pinned bundle contains exactly `get dimensions(){return this._renderer.value.dimensions}`. Replace it with `get dimensions(){return this._renderer.value?.dimensions??(0,i(6181).createRenderDimensions)()}`. Live renderers keep their real dimensions; a disposed renderer returns xterm's own zero-dimension object so an already queued viewport callback can finish harmlessly.

Apply the replacement only for the exact native xterm URL through `workbench_http.rs`. Require exactly one old getter and reject an unrecognized or changed bundle. Do not modify vendor files.

## Verification

1. Watch focused Rust and JavaScript tests fail before each implementation, then pass after it.
2. Rebuild the host and rerun the same real console capture: zero nativeio 404 responses and zero Agent Host connect errors, with no broad console allowlist.
3. Rerun real terminal and Shell-task acceptance: both workspace proof files are recreated, terminals close through the official command, and the captured xterm `dimensions` page error is absent.
4. Run the full Rust suite, inspect the complete diff, obtain one fresh read-only review, fix any Critical/Important finding test-first, and commit locally without pushing.

## Explicit non-goals

- Implementing Agent Host, Settings Sync, or another roadmap feature.
- Rewriting terminal/task infrastructure that already passed real acceptance.
- Hiding arbitrary console errors, accepting shutdown noise as steady-state success, or patching upstream/reference source.

## Completion evidence

- Task commits: `cb1f710d62e9a1798912ea0008e5dd2ae585f2dc`, `e9ffa190c8d54366ca4c8f9f064d3571a55c6083`, and `1ca2d535196915d98a06078adc3d92ae7c997ea2`.
- The original console capture exits 0 with `nativeIo404=0` and `agentHost=0`. A fresh terminal/task run recreates both proof tokens, closes terminals through the official command, and records empty page-error and console-error arrays. The MCP `joinPath` exception is absent.
- Full Cargo suite: 55 passed, 0 failed, 8 vendor-dependent tests ignored. JavaScript syntax checks and the whole-branch whitespace check pass.
- Fresh independent whole-branch review: **Yes**, with no Critical or Important finding. Three Minor hardening suggestions are deferred in the plan; none identifies a current correctness or security failure.
