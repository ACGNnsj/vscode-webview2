# Profile Extension Isolation Design

**Date:** 2026-11-23  
**Status:** Approved by the user on 2026-11-23; implemented and verified locally; not pushed

## Problem

Profiles currently have independent settings and keybindings, but every profile resolves the same extension index and payload directory. Installing or uninstalling an extension in one profile therefore changes every other profile.

## Approaches

### A. Independent extension directories (recommended)

Keep the default profile at `state/extensions/`. Store each named profile at `state/profiles/<id>/extensions/`, including its own `extensions.json` and installed package directories. Point the official extension CLI at the selected directory.

This uses the CLI's existing install, uninstall, index, locking, and failure behavior. Deleting a profile already removes its directory, so extension cleanup needs no extra lifecycle code. The tradeoff is duplicate payloads when multiple profiles install the same extension.

### B. Shared payloads with independent indexes

Keep one package pool and separate indexes. This saves disk space but requires cross-profile ownership or reference counting before package deletion, plus reconciliation after interrupted CLI operations. That complexity is not justified for the current desktop host.

## Design

- Change a named profile's `extensionsResource` from `profiles/<id>/extensions.json` to `profiles/<id>/extensions/extensions.json`. Keep the default profile's existing URI and data unchanged.
- Replace the boolean extension-index check with one resolver that validates the incoming `profileLocation` and returns the selected extension directory. An omitted location selects the default profile, preserving older callers.
- Use that resolver for `extensions.getInstalled`, the installed-extension part of `remoteExtensionsScanner.scanExtensions` (argument 1), gallery install/uninstall, VSIX install, and their events.
- Pass the selected directory to the official CLI through its existing `--extensions-dir` argument. Read before/after state from the same directory and report the same profile URI in results and events.
- Preserve validation of scheme, authority, canonical path, and profile ID. Do not accept arbitrary filesystem locations as profile indexes.
- Do not add package sharing, reference counting, cross-profile copying, or migration of the default profile. New named profiles start with no user-installed extensions; VS Code's existing copy-from-profile flow may populate them explicitly.

## Verification

1. Unit/integration coverage proves two profiles can hold different indexes and that install, list, scan, and uninstall select the requested profile without changing the other profile.
2. Existing default-profile extension tests remain valid, including invalid authority/path rejection and real CLI coverage.
3. Real WebView2 verification installs an extension in a named profile, confirms Default is unchanged, restarts the host and confirms persistence, switches profiles, uninstalls without affecting the other profile, and deletes the named profile to confirm directory cleanup.
4. Run the complete host test suite and inspect the final diff. Commit locally without pushing.

## Explicit Non-Goals

- Shared package deduplication or reference counting.
- Workspace association or profile rename/transient-profile cleanup changes.
- New dependency, UI, or extension-management protocol.
