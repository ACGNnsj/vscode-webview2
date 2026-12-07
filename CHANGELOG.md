# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

[Unreleased]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.3.1...HEAD
[0.3.1]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.1
[0.3.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.3.0
[0.2.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.2.0
[0.1.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.1.0