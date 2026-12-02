# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

[Unreleased]: https://github.com/ACGNnsj/vscode-webview2/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ACGNnsj/vscode-webview2/releases/tag/v0.1.0