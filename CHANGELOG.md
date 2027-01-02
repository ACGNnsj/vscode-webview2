# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.13.0] - 2027-01-02

### Added

- **Performance & Resource Efficiency**: Added a 4-dimension Windows benchmark suite against official Electron VS Code, persistent `vsda-stdio.cjs` worker, global `nativeio` thread pool, static/bundle caching, inactive window `MemoryUsageTargetLevel=Low` throttling, release thin LTO/strip profile tuning, and lazy `jupyter-zeromq.cjs` loading (#314).
- **Native Windows Integration**: Added zero-flash first frame (`with_background_color` + deferred window reveal), Windows 11 DWM rounded corners/dark border with `ScaleFactorChanged` handling, WebView2 `ProcessFailed` graded self-healing with circuit breaker, `ITaskbarList3` progress/overlay/Jump List integration, and protocol-activated Windows Toast notifications (`native-vscode://action/apply-update` & `focus-window`) (#321).
- **Remote Development (WSL / Docker / SSH)**: Added unified structured remote error diagnostics with secret redaction and `--status` live probes, WSL `start_dynamic` with reconnect supervisor and `/mnt/<drive>` cross-FS warning, Docker multiplexed TCP bridge (half-close + IPv4-to-IPv6 fallback) with container reconnect, SSH `PATH` fallback with Win32 password dialog and port-forward recovery, unified remote server directory, DevContainer NTFS warning, and WinGet manifest schema `1.28.0` (#328).
- **Open VSX & Zero-Friction Operations**: Added custom Open VSX mirror URL (`NATIVE_VSCODE_OPEN_VSX_URL` / `nativeVscode.openVsxUrl`) with server CLI preload override, local offline `.vsix` directory catalog, preflight `.vsix` compatibility checks (`engines.vscode` including spaced/hyphen ranges & `targetPlatform`), `--import-profile --install-extensions` and one-shot `--migrate-vscode`, WinGet/Inno/Scoop/Portable install channel awareness with automatic apply-on-exit updates, and `--doctor` / `--doctor --bundle <zip>` sanitized diagnostics (#335, #336).

## [0.12.1] - 2026-12-30

### Fixed

- Statically linked the MSVC C runtime (`-C target-feature=+crt-static` via `.cargo/config.toml`) for `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc` so `native-vscode.exe` no longer dynamically depends on `VCRUNTIME140.dll` / `VCRUNTIME140_1.dll` on clean Windows installations (including Windows Sandbox and WinGet unattended validation), with a CI PE import check (`check-pe-imports.cjs`) guarding against regressions.
- Made `--register-*` / `--unregister-*` CLI registration infallible in `cli_setup.rs` so errors log to `host.log` + stderr and exit cleanly instead of triggering `MessageBoxW`, added Inno Setup `Log(...)` diagnostics and `installer-smoke.yml`, and synced `generate-winget-manifest.cjs` with explicit silent switches (#296).

## [0.12.0] - 2026-12-30

### Added

- Added repeatable `--disable-extension <id>` (and `--disable-extension=<id>`), `--folder-uri` / `--file-uri` (`file://` and `vscode-remote://`, including remote root `/`), `--open-url`, `native-vscode://` custom URL protocol support, `--register-protocol` / `--unregister-protocol` (with HKCU ownership check), and Inno Setup `protocol` task (#293, #294).
- Added portable profile snapshot backup and restore via `--export-profile <file>` and `--import-profile <file>` (`settings.json`, `keybindings.json`, `snippets/*`, and installed extension list with missing-extension install hints, 16 MiB cap, and strict snippet filename validation) (#294).
- Persisted cold-start phase timings (`P2`..`P6`) to `<data_root>/rust-host/last-startup-perf.json` and surfaced them as `Last startup:` in `native-vscode --status` (#294).

### Fixed

- Redacted `?query` and `#fragment` from rejected URL/URI error diagnostics, rejected local `file://` URI flags combined with `--remote`, and moved Inno Setup `.protocol-registered` marker creation into `CurStepChanged(ssPostInstall)` on exit code 0 (#294).
- Prevented Inno Setup silent installs/uninstalls (`/SILENT` without `/SUPPRESSMSGBOXES`, e.g. WinGet `SilentWithProgress`) from showing modal message boxes or running interactive/network post-install prompts, and synced `README.md` with the new CLI options.

## [0.11.1] - 2026-12-30

### Fixed

- Fixed portable release packaging (`package-release.cjs`) silently emitting uncompressed POSIX `ustar` tarballs instead of Deflate-compressed ZIP archives when staging with a `.zip.tmp` extension under `bsdtar -a`, cutting portable `.zip` sizes by ~65% (~738 MiB → ~240 MiB) and restoring Windows Explorer extraction compatibility; added `.staging-<name>.zip` staging, explicit `--format zip`, and `PK\x03\x04` magic-byte verification (#291).
- Expanded mirrored non-runtime exclusions in `package-release.cjs` and `native-vscode.iss` (`*.tsbuildinfo`, `*.lib`, `*.exp`, `*.obj`, `*.ilk`, `*win32-ia32*`, `*linux-arm*`, `*alpine*`, `*musl*`, `*freebsd*`, `*sunos*`, `*openbsd*`) while preserving TypeScript `lib.*.d.ts` files (#291).

## [0.11.0] - 2026-12-30

### Added

- Added native **Windows ARM64** (`win32-arm64` / `aarch64-pc-windows-msvc`) support across the Rust host (dynamic `arch`, extension gallery `getTargetPlatform` / `canInstall`, WSL `linux-arm64` server selection, updater `--platform`), portable build (`build-native.cjs --arch arm64` with pinned Node.js `v24.22.3` `win-arm64` checksums and `vscode-reh-win32-arm64`), multi-arch release packager & manifest merge (`package-release.cjs --arch` / `--merge`), Inno Setup installer (`/DAppArch=arm64`), Scoop/WinGet manifest tooling, and native `windows-11-arm` CI & Release runners (#289).
- Added Command Palette recent workspaces management (`File: Open Recent Native Workspace...`, `File: Open Recent Native Workspace in New Window...`, `File: Clear Recent Native Workspaces...`) with Windows Jump List sync and remote `.code-workspace` support (#287).
- Added `--wait` (`-w`) support alongside `--remote` (`wsl+`, `ssh-remote+`, `attached-container+`) for `--goto`, `--diff`, folder, and `.code-workspace` opens, and enriched `native-vscode --status` with saved recent workspace count and remote CLI tool availability (`wsl`, `ssh`, `docker`) (#288).
- Added Dev Containers `Start & Attach Stopped Container...` and `View Container Logs...` commands (newest 2 MiB tail with chronological `--timestamps` stdout/stderr merge), hardened the Docker CLI runner, and expanded `${containerWorkspaceFolderBasename}` and `runArgs` `${localEnv:VAR[:default]}` (#284, #286).
- Added `Remote-SSH: Remove SSH Host...` and `Remote-SSH: Copy SSH Public Key` commands (#285).

## [0.10.0] - 2026-12-30

### Added

- Added `Remote-SSH: Add New SSH Host...` wizard (writing validated `Host` blocks to `~/.ssh/config`), `Remote: Reconnect Remote Window` command, and `Dev Containers: Open Container Configuration File` command (#276).
- Added native Windows ConPTY integrated local terminal (`conpty.rs`) over loopback WebSocket with `Terminal: Create New Local Terminal`, `Terminal: Select Default Local Shell Profile`, persisted default shell profile, UTF-8/truecolor environment injection (`TERM=xterm-256color`, `COLORTERM=truecolor`, `PYTHONUTF8=1`), Explorer context menu `Open in Local Terminal`, custom shell profiles via `local-terminal-profiles.json` (`Terminal: Configure Local Shell Profiles` with per-profile `args` and `env` overrides), and OSC 0 / OSC 2 dynamic terminal title sync (#278, #279, #281).
- Added Dev Container Features support (`features` in `devcontainer.json`): pulls OCI registry features (including private registries via `$DOCKER_CONFIG/config.json` / `~/.docker/config.json` `auths`, `credHelpers`, `credsStore`, and trusted token-realm Bearer/Basic exchange) and local relative features, merges `devcontainer-feature.json` metadata (`containerEnv`, `mounts`, `capAdd`, `securityOpt`, `privileged`, `init`, `customizations.vscode.extensions`/settings, lifecycle hooks), respects `installsAfter` / `overrideFeatureInstallOrder` topological ordering, and supports Docker Compose + Features via generated override YAML (#277, #280, #282).
- Added Dev Containers lifecycle management commands: `Dev Containers: Stop Container...` and `Dev Containers: Remove Container...` (with modal confirmation and force-remove option for running containers), plus Docker credential and Basic auth header redaction in `host_log.rs` (#282).

## [0.9.0] - 2026-12-29

### Added

- Added folder support for `Reveal in File Explorer` (`NativeIo::reveal` opens workspace roots directly and selects files/subdirectories via `explorer.exe /select`) and native Windows taskbar progress (`ITaskbarList3` in `taskbar.rs` with per-window concurrent tracking for self-update downloads and Dev Container startup) (#271).
- Added remote workflow quick-connect commands: `WSL: Connect to WSL` (default distro), `WSL: Connect to WSL using Distro...`, `Remote-SSH: Connect to Host...` (without requiring a folder path), and `Remote-SSH: Open SSH Configuration File` (creating `~/.ssh/config` if absent with reparse-point checks and opening in the default text editor) (#272).
- Added Dev Containers `${localEnv:VAR}` / `${localEnv:VAR:default}` expansion (across `containerEnv`, `remoteEnv`, `mounts`, and `workspaceMount`, reflected in container reuse identity hashing), `waitFor` lifecycle stage control (`initializeCommand` / `onCreateCommand` / `updateContentCommand` [default] / `postCreateCommand` / `postStartCommand`) with sequential background execution for deferred hooks, and `Dev Containers: Add Dev Container Configuration Files...` wizard with Node.js/TypeScript, Rust, Python 3, Go, and C++ templates (#273).
- Expanded Rust and JS regression test coverage for `trash_locked`, connect-only WSL/SSH messages, `ShutdownRegistry`, UTF-8 log truncation, `config_id` hashing, `workspace_state` edge cases, and Dev Containers wizard / progress handling (#274).

## [0.8.0] - 2026-12-29

### Added

- Added Windows Recycle Bin deletion support (`useTrash: true` via `SHFileOperationW` with `FOF_ALLOWUNDO` / `FOF_WANTNUKEWARNING`, reparse-point symlink guards, and `FileSystemProviderCapabilities.Trash`) so Explorer deletes can move local files and folders to the Recycle Bin instead of permanently unlinking them (#267).
- Added a live `Dev Containers` OutputChannel (`Dev Containers: Show Container Log` / `native-vscode.showDevContainerLog`) streaming sanitized Docker build, Compose, container startup, and lifecycle hook output in real time alongside status bar progress (#267).
- Added Dev Container runtime configuration support (`capAdd`, `securityOpt`, `privileged`, `init`, `overrideCommand`, and validated `runArgs`), full lifecycle hooks (`initializeCommand` on host, `onCreateCommand`, `updateContentCommand`, parallel object-form commands across all hooks), `otherPortsAttributes` fallback for port labels/`onAutoForward`, and `0.0.0.0:<port>` entries in `forwardPorts` (#268).
- Added Dev Container `shutdownAction` (`none` / `stopContainer` / `stopCompose`, defaulting to `stopContainer` for standalone containers and `stopCompose` for Compose) with per-container/Compose-project window reference counting, ID/sibling-service inspection before stop, detached stop on final-window exit, and transparent auto-restart of stopped containers in `DockerManager::ensure_session` for cold-start session restore (#269).
- Added non-destructive Dev Container Git config synchronization (allowlisting safe non-credential sections/keys from host `~/.gitconfig` into container `$HOME/.gitconfig` when absent) and mounted Unix `SSH_AUTH_SOCK` passthrough into `remoteEnv` (#269).

## [0.7.0] - 2026-12-29

### Added

- Added `~/.ssh/config` `Include` directive support (`~/`, relative `~/.ssh/`, quoted paths with `#`, `*`/`?` filename globs, cycle detection, and max recursion depth 8) so SSH host pickers and remote connections discover included hosts (#263).
- Added bidirectional Windows/WSL path translation (`windows_path_to_wsl` / `wsl_mnt_path_to_windows`), `WSL: Reopen Folder in WSL` (`native-vscode.reopenInWsl`), and unified `Reopen Folder Locally` (`native-vscode.reopenLocally`) supporting both Dev Containers and WSL `/mnt/<drive>/...` folders (#263).
- Added Dev Containers `remoteEnv` injection (passed over stdin with `${containerEnv:VAR}` expansion against `devcontainer.json` `containerEnv` and container environment), non-destructive `customizations.vscode.settings` merging into `$HOME/.vscode-server/data/Machine/settings.json`, and `portsAttributes` (`label` and `onAutoForward`: `notify` / `openBrowser` / `silent` / `ignore`) exposed on `/docker/detected-ports` (#264).
- Added remote port forwarding UX upgrades: `portsAttributes` labels in `Manage Forwarded Ports` and status bar tooltip, `Stop All Forwarded Ports` (when 2+ forwards are active), per-remote `globalState` persistence and `Restore Saved Ports`, plus live Dev Container startup stage feedback in the Workbench status bar (`reopen_in_container_with_progress` -> `native-io-devcontainer-progress`) (#265).

## [0.6.0] - 2026-12-29

### Added

- Added Docker Compose Dev Containers (`dockerComposeFile` + `service` + optional `runServices`) with stable workspace-scoped Compose project naming, `docker compose config --format json` mount containment validation (supporting missing in-workspace bind subdirs via nearest existing ancestor), and `docker compose up -d` / `build --no-cache` lifecycle management (#259).
- Added `Dev Containers: Rebuild Container` (`native-vscode.rebuildContainer`) to force-rebuild and recreate the active container (`--no-cache` for Dockerfile/Compose builds) and `Dev Containers: Reopen Folder Locally` (`native-vscode.reopenLocally`) to switch an attached Dev Container window back to its local Windows host folder (#259, #260).
- Added `postStartCommand` (on container create/start) and `postAttachCommand` (on each window attach) Dev Container lifecycle hooks alongside `postCreateCommand`, plus `/tmp/.nvsc-devcontainer-id` config-change detection for container reuse (#259).
- Added JS regression tests for Dev Containers command registration/bridging/empty-workspace guards in `test-native-io.cjs` and Rust unit tests for `DockerManager::set_container_user`, `docker_exec_cmd`, and `random_token` in `docker.rs` (#261).

### Changed

- Unified remote port forwarding Command Palette display titles across SSH and Docker windows to `Forward Port` and `Manage Forwarded Ports` (preserving command IDs `native-vscode.forwardSshPort` and `native-vscode.manageSshPorts`) and deduplicated extension command registration (#260).
- Allowed `Dev Containers: Reopen Folder Locally` on explicitly `native-vscode.devcontainer.workspace`-labeled containers even if `devcontainer.json` was subsequently removed (#261).

### Fixed

- Hardened Dev Container `env-file` permissions, workspace mount containment, Dockerfile hash calculation, and failed-run container cleanup (#258).

## [0.5.0] - 2026-12-28

### Added

- Added Dev Containers (`devcontainer.json`) support (`Dev Containers: Reopen in Container` command + automatic local workspace prompt): parses `.devcontainer/devcontainer.json` or `.devcontainer.json` (JSONC with comments and trailing commas), deterministically labels and reuses/restarts containers, builds images from `build.dockerfile` with workspace path containment checks, passes `containerEnv` via a temporary `--env-file` (blocking reserved Docker/OS/proxy keys), separates `containerUser` from `remoteUser` and propagates `remoteUser` into `DockerManager`, runs `postCreateCommand` (cleaning up failed containers so retry works), auto-forwards declared `forwardPorts`, and installs declared `customizations.vscode.extensions` (#256).
- Added Docker container port auto-detection and one-click local TCP forwarding (`/docker/forwards`, `/docker/detected-ports`) with IPv4/IPv6 loopback fallback and bounded relay shutdown, plus WSL2 listening port auto-detection (`/wsl/detected-ports`) with one-click **Open in Browser** notifications (#255).
- Added SSH and Docker lifecycle regression tests covering `upstream_port` offline-before-drain ordering, strict `container_query_full` validation, and remote access key header log redaction (#254, #255).

### Fixed

- Kept authenticated SSH starter cleanup active until both the SSH tunnel and loopback proxy are ready, with bounded process/stderr drain, remote watchdog cleanup, and taking `upstream_port` offline before tunnel shutdown (#253, #254).
- Fixed `host_log::sanitize` to redact `x-native-wsl-key:`, `x-native-ssh-key:`, and `x-native-container-key:` headers with or without whitespace after the colon (#255).

## [0.4.5] - 2026-12-28

### Added

- Added an SSH port forwarding status bar indicator (`$(plug) N port(s)`) linking directly to `Manage Forwarded SSH Ports`.

- Added Attach to Running Docker Container support (`--remote attached-container+<name|hex>`, `vscode://vscode-remote/attached-container+...`, and Command Palette `Attach to Running Container`): `DockerManager` probes/installs the commit-pinned Linux `vscode-reh` server inside running Linux containers via `docker exec`, bridges local loopback TCP into the container using the bundled Node runtime (no `-p` port publishing required), and integrates with recent workspaces, taskbar Jump List, and session restoration.
- Added interactive SSH authentication and host-key verification via `SSH_ASKPASS`: user-initiated SSH connections and port forwards invoke `native-vscode.exe` in askpass mode (`NATIVE_VSCODE_SSH_ASKPASS_MODE=1`) to show native Windows dialogs for first-time `known_hosts` confirmation and masked password/passphrase/2FA prompts, while background polling stays in `BatchMode=yes` (and `VSCODE_SSH_BATCH_MODE=1` forces batch mode globally).
- Added SSH listening port auto-detection: active SSH windows periodically inspect remote `/proc/net/tcp` and `/proc/net/tcp6` (via `/ssh/detected-ports`), filter out the internal code-server port and already-forwarded ports, toast newly listening ports with **Forward & Open** / **Forward**, and list them in `Manage Forwarded SSH Ports`.
- Added CLI & workspace flags: `--add` / `-a` (append local folders into an untitled multi-root `.code-workspace`), `--disable-extensions`, `--user-data-dir <dir>`, `--extensions-dir <dir>`, and `-` (read stdin up to 16 MiB into a new editor).

### Fixed

- Kept background SSH supervisor reconnects (`try_reconnect_tunnel` and Level-2 recovery) strictly non-interactive (`BatchMode=yes`) while preserving `SSH_ASKPASS` prompts for user-initiated connections, and cleaned up remote PID/token files on failed startup attempts.

## [0.4.4] - 2026-12-27

### Added

- Added `-v` / `--version` CLI flag to print the `native-vscode` host version, architecture, and embedded upstream VS Code version/commit.
- Added `--status` CLI flag to print host version, upstream VS Code version, install kind (`Installer`/`Scoop`/`Portable`/`Development`), install/runtime/data/log paths, and installed extension count.
- Added extension management CLI flags: `--list-extensions` (with `--show-versions`), `--install-extension <id[@version]|.vsix>` (with `--pre-release`), and `--uninstall-extension <id>`.
- Added a `debug` mode to `native-vscode/scripts/test-native-workbench.cjs` that verifies `F9` breakpoints and `F5` (Node.js) pauses with scoped variables and a call stack in the bundled Web Workbench, and removed the outdated README limitation claiming breakpoint debugging was unavailable.
- Configured Open VSX Registry (`https://open-vsx.org/vscode/gallery`) as the default extension marketplace for the Web Workbench, Windows server (`build-native.cjs`), and WSL/SSH Linux servers (`build-linux-server.cjs`), enabling online extension search and `--install-extension` out of the box while keeping `VSCODE_GALLERY_LOCAL=1` and local `.prepare/*.vsix` installs for offline use.
- Added SSH port forwarding UX: `SshManager` now manages user-requested `ssh -N -L` TCP tunnels (with automatic cleanup on stop/exit), exposed over the `X-Native-Ssh-Key`-authenticated `/ssh/forwards` loopback endpoint and Command Palette commands `Forward SSH Port` (`native-vscode.forwardSshPort`, accepting `remote` or `local:remote` with **Open in Browser** / **Copy URL**) and `Manage Forwarded SSH Ports` (`native-vscode.manageSshPorts`).

### Changed

- Routed remaining background `eprintln!` diagnostics across `main.rs`, `app/workers.rs`, `native_watch.rs`, `secrets.rs`, `permissions.rs`, `workspace.rs`, `workspace_state.rs`, `window_state.rs`, `extensions.rs`, `service_data.rs`, and `native_io` through `host_log!` so GUI launches persist them to `host.log`.

## [0.4.3] - 2026-12-27

### Added

- Added Command Palette commands `Open native-vscode Host Log` (`native-vscode.openHostLog`) and `Open native-vscode Logs Folder` (`native-vscode.openLogsFolder`) so users can open `host.log` (falling back to Notepad when `.log` has no default association) or jump directly to the host logs directory in File Explorer.

- Added `vscode://vscode-remote/` protocol URI support (`wsl+<distro>` and `ssh-remote+<host>`, including percent-encoded authorities, `.code-workspace` targets, `:line[:col]` goto links, and `?query` stripping) in `launch.rs`.

- Added Scoop bucket manifest (`bucket/native-vscode.json` with `.srv-data` persistence and `release-manifest.json` autoupdate), Scoop/WinGet manifest helper scripts (`update-scoop-manifest.cjs`, `generate-winget-manifest.cjs`), and Scoop install detection in `update::can_self_update` so in-app self-update defers to `scoop update`.

- `native-vscode.exe` now embeds a multi-size application icon and `VERSIONINFO` metadata (`ProductName`, `FileDescription`, `CompanyName`, `FileVersion`/`ProductVersion` from the crate version) via `build.rs` and `winresource`. The per-user installer uses the same icon for `setup.exe`, the uninstall entry, and the Add/Remove Programs display.
- The installer ships a bilingual English / Simplified Chinese wizard (bundled official `ChineseSimplified.isl`, so CI does not depend on Chocolatey language packs), enables Explorer context menu and user PATH registration by default, and offers to delete `.srv-data` on interactive uninstall while leaving it untouched on silent uninstall.
- After a successful in-place self-update of an installed copy, the host syncs `DisplayVersion` and `InstallDate` in the HKCU Inno Setup uninstall key (only when `InstallLocation` matches the updated install root; portable copies and mismatched installs are left untouched).

### Fixed

- Self-update uninstall metadata sync logs failures to `host.log` instead of discarding them, and `same_install_location` tolerates `\\?\` extended-length Windows path prefixes.

## [0.4.2] - 2026-12-26

### Added

- Remote `.code-workspace` files open over `--remote`: a `.code-workspace` positional under `--remote` is classified as the workspace file (Windows cannot `is_dir()` a Linux path, so the extension is the only signal) and validated with the same Linux path check as folders, on both WSL and SSH. Remote workspace URLs, cold-start history and the taskbar Jump List record the workspace path, and handoff `on_open` navigation already builds `wslWorkspace=`/`sshWorkspace=` URLs for them.
- Remote `--goto` and `--diff` positions open over `--remote`, alone or alongside a folder or workspace. Remote windows are constructed before the WSL/SSH proxy port exists, so payload URIs carry a `__native_remote__` placeholder authority that the page server validates (each path must pass the Linux path check) and substitutes with the live proxy authority before the Workbench bootstrap; the page swaps the `payload` query value in `location.search` via `history.replaceState` before the bootstrap reads it. A handoff that carries only a remote goto/diff position reuses the folder/workspace of an already-open window on the same remote, and never carries a remote payload into a window on another remote or a local one. `--wait` stays refused under `--remote`.
- SSH remote windows now support `linux-arm64` hosts (`Linux aarch64` / `Linux arm64`) alongside `linux-x64`. The release workflow builds both server payloads on native runners and records them under `linuxServers` in `release-manifest.json`, while keeping the top-level `wslServer` field pointing at `linux-x64` for `v0.4.0` / `v0.4.1` clients. The host probes the remote architecture, caches downloads per architecture with separate locks and architecture-scoped env overrides (`VSCODE_LINUX_SERVER_TAR_X64` / `VSCODE_LINUX_SERVER_TAR_ARM64`; `VSCODE_LINUX_SERVER_TAR` and legacy `VSCODE_WSL_SERVER_TAR` stay x64-only so an x64 override cannot hijack an ARM64 host), and installs into a per-commit-per-architecture remote directory so shared homes cannot mix binaries.

### Fixed

- SSH remote windows now self-heal after sleep or a network change: the local proxy's upstream port is dynamic (returning `503` and waking the supervisor while the tunnel is down), so the browser's `proxy_port` and VS Code Web's reconnection token stay valid. The remote `code-server` runs detached via `nohup` so a dropped SSH connection no longer kills it or its terminals/language servers, the `ssh -L` tunnel uses `ServerAliveInterval=10` / `ServerAliveCountMax=2` for ~20s dead-link detection, and a supervisor rebuilds the tunnel with exponential backoff, falling back to restarting the remote server (reusing the same connection token) when an HTTP probe through the new forward shows the remote server is gone.
- Remote page requests that carry both a folder and a workspace now validate each path on its own; previously a valid folder let an invalid workspace through, even though the renderer prefers the workspace. Applies to both WSL and SSH page URLs.
- SSH server installation streams the Linux server tarball instead of reading it whole into memory, and reports the remote exit status and stderr first when the remote side fails early, instead of surfacing a local `BrokenPipe` from the terminated stdin.
- `~/.ssh/config` host listing now accepts case-insensitive `host` keywords and `=` separators (`host=dev`, `HOST = dev`), matching what OpenSSH itself accepts.
- New-window cascade now refreshes the monitor list before placing the window. The cached list was only updated on event-loop resume and window resize, so right after hot-plugging a monitor a new window resolved onto the new screen could find that monitor missing from the stale list and skip the cascade entirely, landing on top of an existing window.

### Changed

- Host diagnostics are now persisted to `<data_root>/logs/host.log` (with one rotated backup `host.log.1`, 1 MiB cap each) in addition to stderr: startup failures before logger init append directly, high-value errors in the remote, bridge, update and window layers use the `host_log!` macro, and a panic hook records the panic location, payload and backtrace. Every line carries an ISO-8601 UTC timestamp and PID, redacts `wslKey=`/`sshKey=`/`tkn=`/`connectionToken=` values, strips control bytes and caps lines at 8 KiB.
- WSL and SSH backends now share one Linux server payload cache instance, so a cold start downloads the payload once and both transports serialize on the same download lock.
- Background window work runs on the backend's one long-lived Tokio runtime (`Desktop.runtime` handle) instead of creating temporary runtimes or one-off threads: update checks and downloads await new `update::check_async`/`update::download_async` on it, update staging and the pending-update record load/save use its blocking pool, and `extension_cli::run_command` reuses the current runtime when called from the blocking pool (only a multi-thread runtime is reused; a private current-thread runtime is built when there is no runtime context or only a current-thread one, e.g. standalone tests). The synchronous `update::check`/`download` stay as blocking wrappers for callers without a runtime context. The 30-second restore-settle fallback intentionally stays on its own thread: the UI can outlive a backend runtime that exits early, and that timer must still fire.
- New non-maximized windows opened without their own saved geometry now cascade diagonally when an existing live window already sits within half a step of the shared last-normal origin. The step is 28 logical pixels scaled by the owning monitor's DPI (28px at 100%, 42px at 150%), and wraps back to that monitor's top-left margin (one step in) instead of leaving the screen. When the diagonal and its wrap ring are full, placement continues on the next parallel diagonal lane rather than stacking on an occupied origin. Restored windows (which carry their saved geometry), maximized windows and the first window keep their geometry unchanged; minimized and maximized windows do not occupy a cascade slot.

## [0.4.1] - 2026-12-25

### Added

- Multi-window session restore: a separate `session-state.json` snapshot records every window's target (local folder, local workspace, WSL folder/workspace or empty), geometry and active flag. A cold start with no explicit folder/workspace restores those windows in order with the active window last, skips entries whose folder disappeared, attaches CLI file/goto/diff payloads to the restored active window (or the last remaining window if that entry was stale), and falls back to the existing single-window chain when nothing valid remains. Geometry writes are deferred to blur, explicit window closes remove only that window from the snapshot, and `Restart to Update` freezes the full snapshot before closing windows.

- SSH remote windows via Windows OpenSSH (`ssh.exe`): `native-vscode --remote ssh-remote+<host> /home/me/project` connects with `BatchMode=yes`, shares the commit-pinned Linux server cache and loopback proxy with WSL, supports `Open Folder in SSH` from the Command Palette using `~/.ssh/config` hosts or a typed `user@host`, restores SSH windows in multi-window sessions, and adds SSH entries to the taskbar Jump List. Only Linux x86_64 remotes with working key/agent authentication and an accepted `known_hosts` entry are supported; connection and install stderr is surfaced on failure.

### Changed

- Extracted the transport-independent loopback proxy (`remote_proxy.rs`) and commit-pinned Linux server cache (`remote_server.rs`) out of `wsl.rs`, generalized `RemoteOverride` and page remote identity in preparation for additional Linux remote backends. No behavior change.

### Fixed

- Workbench `Open Folder` and `Open Recent` navigation in a WSL window now translates the distro's loopback proxy authority back into a host-signed WSL URL. Opening another folder in the same distro reloads that window, local and WSL recent entries from either side open in a new window of the correct kind, and a remote `.code-workspace` file renders through the same proxy. Switching to another WSL distro from inside a remote window is refused with a message; malformed `wsl`/`wslFolder`/`wslWorkspace` values are refused, and a proxy port left over from an earlier host run is reported as stale instead of opening an empty local window. A `beforeunload` veto during a switch keeps the same behavior as local folder switches and does not roll back the host's pending target.

## [0.4.0] - 2026-12-24

### Changed

- One backend now serves every window. The Workbench page is rendered purely from its own URL (`?folder=`, `?workspace=` or `?wsl=`), each window owns a native file service with its own roots, watchers and read sessions, and opening another project no longer closes the windows that are already open. The two-phase backend switch is gone: a window changes workspace by reloading itself, and second-instance opens create (or, with `--reuse-window`, reload) a window instead of restarting the backend.
- A window's `native-io-roots` update is accepted only for folders it was allowed to serve (its target, a folder picked in a native dialog, or a folder it navigated to), so a page cannot widen the native file jail.

### Fixed

- A relaunch that names only a file (`native-vscode file.txt`) keeps the shown workspace of the window it reuses, while a folder request switches that window to the folder. A cold start with no explicit folder or workspace target restores the saved recent workspace.
- A WSL remote request handed to an already-running instance is no longer rejected by Windows `is_dir` checks on the Linux folder; the distro validates its own path, while missing local folders and workspace files are still refused before the handoff is acknowledged.

## [0.3.29] - 2026-12-23

### Added

- WSL remote windows: `native-vscode --remote wsl+<distro> /home/me/project` starts that distro's Linux `vscode-server` inside WSL and proxies its WebSocket and remote-resource traffic over a loopback port, while the Workbench page keeps the host origin (same theme, secrets and WebView2 profile). The Linux server payload comes from `VSCODE_WSL_SERVER_TAR` in this phase; the `Open Folder in WSL` command picks a distro and a Linux folder from the Command Palette.
- The release workflow now also builds the WSL Linux server (`vscode-reh-linux-x64`) on `ubuntu-latest` and publishes it with a `wslServer` entry in the manifest; the host downloads it, verifies its SHA-256 and streams it into WSL on the first WSL connect when `VSCODE_WSL_SERVER_TAR` is unset. A verified download is cached per commit and reused by further distros, and a malformed WSL server manifest fails the packaging in CI instead of silently dropping the payload.
- In a WSL window the Windows native file pickers stay off (the dialog seam falls back to the Workbench's remote-aware pickers), and the installer excludes non-`win32-x64` prebuilds and removes its shell-registration marker on uninstall.
- An optional per-user Windows installer (Inno Setup) is built by the release workflow: no administrator needed, WebView2 detection with the Microsoft download page, optional Explorer context-menu registration, and cleanup on uninstall. The workflow signs the host and installer when a certificate secret is configured.
- The CLI can be put on the user PATH (`native-vscode --register-path` / `--unregister-path`, an installer task, a thin `bin/native-vscode.cmd` shim); `.code-workspace` files get a default association only when nothing else claims them, and the Explorer entries carry the app icon. The taskbar jump list lists recent local and WSL workspaces plus a New Window task, backed by a fixed `AppUserModelID` shared with the installer shortcuts.
- `Restart to Update` installs a downloaded release in place: the host stages it under the program directory, closes every window (the unload veto aborts it), swaps the tree transactionally with rollback, and relaunches; `--apply-update <plan.json>` is the hidden updater entry point. Development overrides or a read-only directory keep the manual hint.
## [0.3.28] - 2026-12-23

### Added

- A `release` workflow builds the portable package on `v*` tags and publishes the zip with its manifest and SHA-256 to GitHub Releases.
- A pre-release acceptance checklist (`docs/acceptance-checklist.md`) maps every automated suite and the remaining manual GUI checks to the release flow; the packager test now asserts the zip carries `LICENSE`, `LICENSE.txt` and `ThirdPartyNotices.txt`.

### Changed

- Track VS Code 1.151.1 (commit `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d`): the Web and Windows x64 Server payloads come from the new upstream, pnpm moves to 12.26.0 (the version upstream pins), and the native Workbench seams are re-anchored to the renamed upstream identifiers.
- The Workbench is patched at build time: the runtime string rewrites of the minified bundle became source patches in `native-vscode/patches/vscode`, applied by `build-native.cjs`; the workspace provider is the last one (`0007`), so the host serves the bundle unchanged and rejects vendor bundles without the patch markers (#188).
- Root-table rebuilds for the native file service run on a serialized worker instead of the WebView2 message thread, and `user_event` plus the CLI handoff were split into smaller handlers (#189).
- The README quick start now leads with the Release download instead of a source build, and `launch.cmd` keeps its console open with a hint when the first-run runtime preparation fails.
- The Workbench bundle is read and validated on a blocking worker, so the marker check never runs on the async runtime.
- The titlebar is a native caption when the WebView2 runtime supports it (`app-region: drag` plus non-client region support), so the OS can drag, snap and maximize; the JS path remains as fallback.

## [0.3.27] - 2026-12-15

### Added

- `-n` and `-r` short aliases for `--new-window` and `--reuse-window`, matching the upstream VS Code CLI (`new-window` alias `n`, `reuse-window` alias `r`); `--help` lists them and passing both remains an error (#40).

## [0.3.26] - 2026-12-15

### Fixed

- Save Current Profile As now works: the web Workbench refused to copy extensions while a remote server exists (`Not Supported`), which made profile creation silently roll back. Extension copy now routes to the remote extension service, so the new profile is kept and receives the non-application-scoped extensions from the source profile; profile resources written through `vscode-userdata:` URIs are mapped onto the host state tree (#161).
- No empty console window: the host executable now builds as a Windows GUI-subsystem process, so double-clicking or running `launch.cmd` no longer opens a black console next to the window; redirected stdout/stderr from a parent console or CI still works (#153).

### Added

- `vscode://` links open in the running instance: the first instance registers itself as the HKCU `vscode` protocol handler (pinned to its data root), and a `vscode://file/<path>:<line>:<col>` activation hands the file and cursor position to the existing single-instance handoff; invalid URLs are rejected cleanly (#156).
- `http`/`https`/`mailto` links from `window.open` and `location.href` open in the OS default handler through a whitelist; `javascript:`/`data:`/`file:` are rejected (#155).

## [0.3.25] - 2026-12-13

### Fixed

- Faster small-file access over the native I/O channel: protocol requests now run on a reused worker pool and reuse cached root directory handles instead of spawning a thread and reopening every ancestor directory per request (#144, PERF-IO). Large transfers still run under the same concurrency limiter and per-request isolation.

### Added

- Optional cold-start timing for diagnostics: with `VSCODE_PERF_TIMING=1` the host prints per-stage startup marks (node ready, bridge ready, page load finish, window ready) with elapsed milliseconds to stderr (#142, PERF-COLD). Off by default; no behavior change when unset.

## [0.3.24] - 2026-12-13

### Fixed

- Shrink the release zip: the win32-x64 packager now excludes debug symbols (`*.pdb`), source maps (`*.map`), and prebuilds for other platforms (`win32-arm64`, `darwin-*`, `linux-*`, `android-*`, `ios-*`) from `native-vscode-<version>-win32-x64.zip`. The packed dist tree is unchanged; the zip drops 30218975 bytes uncompressed (907880128 -> 877661153) and 6918217 bytes compressed (303070705 -> 296152488 on the 0.3.23 tree). Two prompts and one ARM64 token binary that happen to carry the platform names also stay out; none load on win32-x64 (#141, PERF-SIZE).

## [0.3.23] - 2026-12-12

### Fixed

- Reuse an already-downloaded verified update on restart: when the pending update matches the latest manifest version and SHA-256, the download step is skipped and the cached artifact is re-offered (previously a re-check mentioned the same release again and cleared its downloaded state, forcing a re-download). Pending-file hashes are now re-verified on load, so a same-size tampered artifact is not trusted (#127).
- Fix a CHANGELOG error from 0.3.22: the 0.3.22 header was duplicated for the extensions entry and the in-app-update wired entry, and the 0.3.21 section title was overwritten in the process. The in-app-update entry is restored as the 0.3.21 section on this release.

## [0.3.22] - 2026-12-12

### Added

- Complete the extensions management surface: the host now serves installFromLocation (install an unpacked extension directory into a profile, registered with source: "resource"), installExtensionsFromProfile and copyExtensions (copy extension directories and index rows between the default and named profiles, excluding application-scoped entries from full copies), toggleApplicationScope (flip the application-scoped flag in the default profile and mirror it to the source profile), resetPinnedStateForAllUserExtensions, and canInstall platform checks. installFromGallery already routed through the local gallery VSIX-first install chain (#122) and is confirmed not a stub (#127).

## [0.3.21] - 2026-12-12

### Added

- Wire in-app updates: the host now performs the download step with size and SHA-256 verification into the state downloads directory, persists pending-update.json so a downloaded update is re-offered after restart, and adds a manual native-vscode.checkForUpdate recheck command with progress toasts. Startup check, status-bar hint and Download action flow through the native-io bridge (#120).

## [0.3.20] - 2026-12-11

### Added

- Serve a local extension gallery from the loopback workbench router: the injected product config now points `extensionsGallery.serviceUrl` at `http://{authority}/gallery`, and the host answers `POST /gallery/extensionquery`, `GET /gallery/vscode/{publisher}/{name}/latest`, and VSIX downloads under `/gallery/vsix/...` from a local catalog built from the pinned `runtime-manifest.json` entry and the `.prepare/*.vsix` files already on disk. The Extensions search box now returns results offline (#121 found it rendered but empty), and installing a catalog entry prefers the prepared local VSIX, falling back to the official Server CLI by id.

## [0.3.19] - 2026-12-11

### Fixed

- Serve `extensions.updateMetadata` by merging the update into the stored `extensions.json` row (matched by identifier id and version), persisting the profile index, returning the refreshed local entry, and emitting `onDidUpdateExtensionMetadata`. The workbench pins, pre-release toggles, application-scope toggles, and profile sync all go through this call, but the host rejected it as unsupported; the abstract toggle/reset service built on it failed transitively. Unknown ids now return `EntryNotFound` instead of silently writing nothing.

## [0.3.18] - 2026-12-11

### Fixed

- Serve recursive folder copies on `remoteFilesystem` `copy`/`cloneFile`: the client advertises `FileFolderCopy`, so the file service sends whole folders to `copy`, but the host rejected directory sources as unsupported. A directory source now walks the tree creating subfolders and copying files, honoring `overwrite` (existing tree without overwrite is an error); symlinks inside a copied tree are rejected instead of followed.

## [0.3.17] - 2026-12-11

### Fixed

- Serve the `open`/`read`/`write`/`close` handle family on `remoteFilesystem` (positioned and cursor-advancing reads, buffered writes with append and truncate semantics), and accept `unlock: true` on `writeFile` and handle opens by clearing the readonly bit. The disk provider client advertises `FileOpenReadWriteClose` and the file service writes empty or streamed files through a handle, but the host rejected every handle call as unsupported and refused `unlock`, so those writes failed.
- Serve `readFileStream` over the management listen channel (256 KiB Buffer chunks, then `end`; errors as `EntryNotFound`/`EntryIsADirectory`/`NoPermissions` events), `realpath` (canonical path), and `cloneFile` (file copy with overwrite) on `remoteFilesystem`, matching the capabilities the disk provider client declares.
- File-service atomic writes, appends, atomic renames, and copies over the remote filesystem channel now work instead of failing or silently corrupting data. The workbench client advertises the atomic-write, atomic-rename, copy, and append capabilities; the host rejected every non-`false` `atomic` option and ignored `append: true` (overwriting instead of appending). The host write path already commits through a staged file plus rename, so atomic options are now accepted, appends concatenate onto the existing bytes, and the previously unimplemented `renameFileAtomic` and `copy` channel methods are served.

## [0.3.16] - 2026-12-11

### Fixed

- Serve `readFileStream` over the management listen channel (256 KiB Buffer chunks, then `end`; errors as `EntryNotFound`/`EntryIsADirectory`/`NoPermissions` events), `realpath` (canonical path), and `cloneFile` (file copy with overwrite) on `remoteFilesystem`, matching the capabilities the disk provider client declares.

## [0.3.15] - 2026-12-11

### Fixed

- File-service atomic writes, appends, atomic renames, and copies over the remote filesystem channel now work instead of failing or silently corrupting data. The workbench client advertises the atomic-write, atomic-rename, copy, and append capabilities; the host rejected every non-`false` `atomic` option and ignored `append: true` (overwriting instead of appending). The host write path already commits through a staged file plus rename, so atomic options are now accepted, appends concatenate onto the existing bytes, and the previously unimplemented `renameFileAtomic` and `copy` channel methods are served.

## [0.3.14] - 2026-12-10

### Fixed

- Opening a remote log channel in the Output panel no longer repeats already-shown history. The file service `readFile` options `position` and `length` were ignored, so every incremental poll of a growing log file (Git, TypeScript, ...) returned the whole file from the start and the panel appended the old lines again. The host now seeks to `position` and caps the read at `length`, matching upstream slicing.

## [0.3.13] - 2026-12-10

### Fixed

- On a fresh profile the Output panel no longer misses the remote extension host log channels (Git, GitHub Authentication, TypeScript, ...). The logger service answered the workbench's startup `getRegisteredLoggers` before the extension host had written any log files and never pushed `onDidChangeLoggers` events, so channels created after startup stayed unregistered until the next restart. A background watcher now polls the profile `logs/exthost` tree and emits the change event for new log files.

## [0.3.12] - 2026-12-10

### Fixed

- The Output panel now lists the remote extension host logs (Remote Extension Host, Git, GitHub Authentication, TypeScript). The logger service always returned an empty `getRegisteredLoggers`, so the log files the extension host writes below the profile never became output channels to open.

## [0.3.11] - 2026-12-10

### Fixed

- The Extensions view now lists the built-in extensions shipped in the payload (Git, TypeScript language features, Emmet, ...). The local extension management service returned only profile extensions for an untyped `getInstalled` and an empty list for the system type, so the built-in extensions that the remote host activation already served never appeared in the Extensions view.
- Built-in extension names are now localized from each extension's `package.nls.json`, so the Extensions view shows real display names instead of raw `%displayName%` placeholders.

## [0.3.10] - 2026-12-10

### Fixed

- The source control view now lists the built-in Git provider instead of "No source control providers registered." The remote extension scan only ever returned profile extensions, so the built-in extensions in the payload (git and the language features) never reached the node extension host, and opening a Git folder showed an empty SCM panel.

## [0.3.9] - 2026-12-10

### Fixed

- A workspace switch in progress is no longer silently discarded when another folder is handed off or opened: the later request is refused (logged for the window, rejected for the CLI) instead of starting a second backend whose target then vanishes. A CLI refusal now exits at once instead of falling back to a second startup against the live profile, which used to hang without a window and overwrite the saved workspace.

## [0.3.8] - 2026-12-10

### Fixed

- Launching a second instance with a folder (`native-vscode <folder>`) now switches the running window to that folder instead of starting a doomed second backend that never got a window. Files named alongside the folder open in the switched window, and a switch held open by an unsaved window says so when it is abandoned.

### Changed

- The real-host acceptance suite runs end to end with one command (`test-native-workbench.cjs all`): missing environment is defaulted or discovered up front, and the modes run in a safe order instead of each needing its own manual setup. A new `window` mode covers `window.open`, which until now had only manual verification.

## [0.3.7] - 2026-12-09

### Fixed

- Opening a recent folder that no longer exists no longer navigates the window into a half-broken empty workspace. The host refuses the navigation, shows which folder is gone, and stays on the current workspace.

- Closing the window while it is maximized no longer forgets where the normal-sized window belongs. A maximize can report its moved origin before the maximized flag flips; positions that are not on any monitor are now ignored when the geometry is recorded, so reopening and unmaximizing returns to the previous rect instead of the screen centre.

- The real-host acceptance suite can be rerun. `dirty-close` no longer assumes the development binary name or trusts a fixture an aborted run left behind, and `openfolder` picks a sibling folder when the host already starts on the target, so a second run observes a real switch.

## [0.3.6] - 2026-12-09

### Fixed

- The Workbench no longer asks for the two `vsda` assets the open-source payload does not ship, so a cold start leaves no pair of 404s in the console. The signer already fell back to the native connection token when the loader failed, so signing behaves exactly as before.

- The bundled Copilot extension no longer warns three times on every start about a runtime plugin inventory it cannot read. The payload has no agent host, so the empty inventory it settled on anyway is now the first answer.

### Added

- The real-host acceptance suite covers the integrated terminal: the new `terminal` mode creates a terminal from the command palette, runs a command in it and asserts the marker file it writes. The terminal paints into a canvas, so the suite asserts the command's effect instead of reading the screen.

## [0.3.5] - 2026-12-09

### Fixed

- The Workbench proxy no longer gives up on the upstream after five seconds, so a cold start that makes the local VS Code server busy cannot break a large asset request. The 6 MB TypeScript worker script used to fail its first load with an `importScripts` error, which left the language service unavailable until the page was reloaded. The same cut-off dropped the 2 MB Markdown extension bundle on a cold start, which left the Markdown preview command missing.

### Changed

- The acceptance script no longer hangs when the host switches to another folder, and it now checks that the Markdown preview really renders in the webview.

## [0.3.4] - 2026-12-09

### Fixed

- Remote extension resources such as extension icons are served locally when the Workbench requests them under the open-source product segment (`oss-<commit>`), not only the release `stable-` segment. The old check sent those requests upstream, which answered 404.

## [0.3.3] - 2026-12-09

### Fixed

- The native bridge no longer drops a healthy extension host on a cold start: the WebSocket upgrade, the authentication handshake and the extension host pipe share one 30 s budget, so a first-run ESM compile or an antivirus scan cannot push the connection past the old 5 s limit. The extension host stdout and stderr are kept in `eh-logs/ext-host.log` instead of being discarded.

## [0.3.2] - 2026-12-09

### Added

- `File > Open Folder` works in the window: the folder is chosen in the Windows folder picker, the backend restarts in place on the new folder and the window reloads there. The choice is saved as the next startup workspace, and cancelling the picker leaves the current workspace untouched.
- The Workbench window remembers its geometry: size, position and maximized state are restored on the next launch, clamped to the visible desktop so a monitor change cannot strand the window off-screen.
- Launching without a workspace argument reopens the last workspace instead of falling back to the bundled `demo-workspace`.

### Changed

- Folder changes are taken over at the navigation layer: the web Workbench opens a folder by navigating the window to `?folder=...`, so the host intercepts that same-origin navigation, matches scheme and authority exactly, and runs the two-phase switch instead of letting the page navigate away.

### Fixed

- The folder picker routes through `pickResource`, which is the seam `Open Folder` actually calls; the previous `showOpenDialog` seam never saw it.
- A failed switch that falls back to another workspace no longer reopens the requested folder URL, which used to restart the backend in a loop.
- The bare rooted path form (`/d:/work`) the Workbench sends is accepted as an absolute workspace path on Windows.

### Documentation

- The README lists what this host deliberately does not do: no breakpoint debugging (the bundled official web Workbench ships without the debug contribution), no UNC workspaces (the official Node extension host refuses every UNC host path), and no cross-device settings sync (the OSS product has no sync or auth service route).

## [0.3.1] - 2026-12-08

### Changed

- Track VS Code 1.149.0 (commit `fd90a6deb021003d28f232fd2199a70348aa3d28`): the Web and Windows x64 Server payloads come from the new upstream, while the compiled test reference keeps its separate `26b5cb18` pin, and the native Workbench seams (workspace provider, glob parser, 64 MiB read limit) are re-anchored to the renamed upstream identifiers.
- Pinned Node runtime downloads try mirrors before the primary host and fall through to the next pinned source when one fails, still verifying the pinned SHA-256.

## [0.3.0] - 2026-12-06

### Added

- The portable package prepares its runtime on first launch: a tracked manifest pins the Prettier VSIX (URL, SHA-256, byte size), and the launcher downloads it, verifies it and installs it through the official Server CLI, so the extension index records `metadata.source` as `vsix`. Repeat launches skip the download, and every failure path leaves the existing runtime and extension index untouched.
- The runtime root can be overridden with `VSCODE_RUNTIME` while the writable state stays in `VSCODE_DATA`.
- The release notes document how to install, upgrade and roll back the package.

### Changed

- The package version moves to 0.3.0. `v0.2.0` stays as the OSS self-built package without first-run preparation.

### Fixed

- The VSIX hash is computed with .NET instead of `Get-FileHash`, so the first-run preparation also works on the older `powershell.exe` that ships with some CI runners.

## [0.2.0] - 2026-12-05

### Changed

- The portable package is built from the official MIT-licensed VS Code source instead of the restricted prebuilt server archive: the host and the web client come from one pinned commit, and the server payload is produced by the upstream `vscode-reh-win32-x64` gulp target in this repository's build.
- VSDA is gone from the shipped tree. The bridge helper only starts when an addon is present, and the Workbench signing seam falls back to the native connection token.

### Added

- `LICENSE`, `LICENSE.txt` and `ThirdPartyNotices.txt` ship in the portable package root, with a copy of `LICENSE.txt` beside both vendored payloads.
- Files dropped onto the window from another window open in the editor, including absolute paths outside the workspace through an explicit per-file grant.
- A workspace folder can be opened from the command line.
- CI gates the host on formatting, clippy, the release packager, the Jupyter ZeroMQ fallback, the injected native I/O script and the portable build.

### Fixed

- The packaged host ships every runtime script it loads, so a portable unzip runs without the build tree.
- The Workbench window opens at a readable size instead of the minimum.
- Notebook cells run through the extension's compatible ZeroMQ fallback.

## [0.1.0] - 2026-12-02

### Added

- One-command native build: `node native-vscode/scripts/build-native.cjs` stages a reproducible Windows build and writes a portable `native-vscode/dist/` tree with the host executable, the pinned VS Code 1.148.0 Web and Server payloads, the compiled test reference and a sample workspace. Pinned archives are verified by SHA-256 and a failed build never replaces a working `dist/`.
- Portable runtime layout: the host resolves its scripts, vendored payloads and bundled reference from its own directory, so the packaged build starts outside a source checkout.
- Native window around the official VS Code Web Workbench, with workspace file access served by the host over the native file channel.
- Streaming reads for files above 64 KiB through a read-only shared buffer, with a 64 MiB per-file ceiling.

### Fixed

- Bridge websocket authentication now requires a per-process connection token or a valid VSDA signature; echoing the server challenge is rejected.
- The Workbench signing fallback returns the native connection token when VSDA is unavailable, so extensions start in license-free builds.
- The built-in file-system extension's `package.nls.json` is served by the host instead of returning 404.
- Workbench bundle rewrite failures are logged with their cause instead of a generic 502.

### Security

- Bridge sockets are authenticated with a 128-bit random token that is regenerated per process, injected only into the native WebView target origin, and never sent in an HTTP response.

[Unreleased]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.23...HEAD
[0.3.23]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.22...v0.3.23
[0.3.22]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.21...v0.3.22
[0.3.21]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.20...v0.3.21
[0.3.20]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.19...v0.3.20
[0.3.19]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.18...v0.3.19
[0.3.18]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.17...v0.3.18
[0.3.16]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.15...v0.3.16
[0.3.17]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.16...v0.3.17
[0.3.15]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.14...v0.3.15
[0.3.14]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.13...v0.3.14
[0.3.13]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.12...v0.3.13
[0.3.12]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.11...v0.3.12
[0.3.11]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.10...v0.3.11
[0.3.10]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.9...v0.3.10
[0.3.9]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.8...v0.3.9
[0.3.8]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.6
[0.3.5]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.5
[0.3.4]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.4
[0.3.3]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.3
[0.3.2]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.2
[0.3.1]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.1
[0.3.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.0
[0.2.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.2.0
[0.1.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.1.0