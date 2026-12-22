# VS Code source patches

Applied in the order listed by `PATCHES` in `scripts/build-native.cjs`
(`applyPatches`) to the pinned checkout right after `fetchSource` resets it,
before the web and server bundles are compiled. Add every new patch to that
list. Each patch is a plain `git diff` from the checkout.

Regenerate one: make the change in `.scratch/native-build/src-build`, then from
the repository root run
`git -C .scratch/native-build/src-build diff -- <files> > native-vscode/patches/vscode/<name>.patch`
and restore the checkout. `git apply --check <patch>` must pass there before
committing.

These patches replace the runtime string rewrites of the minified Workbench
bundle, which broke whenever the minifier reshaped the bundle. The host now
serves the bundle unchanged and rejects a vendor bundle without the patch
markers (`src-host/src/workbench_http.rs`).
