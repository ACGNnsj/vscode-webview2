# VS Code source patches

Applied in the order listed by `PATCHES` in `scripts/build-native.cjs`
(`applyPatches`) to the pinned checkout right after `fetchSource` resets it,
before the web and server bundles are compiled; the build fails if the
directory and that list differ. Each patch is a plain `git diff` from the
checkout.

Regenerate one: make the change in `.scratch/native-build/src-build`, then from
the repository root run
`git -C .scratch/native-build/src-build diff -- <files> > native-vscode/patches/vscode/<name>.patch`
and restore the checkout. `git apply --check <patch>` must pass there before
committing.

These patches replace the runtime string rewrites of the minified Workbench
bundle, which broke whenever the minifier reshaped the bundle. The web
workspace-provider seam is still rewritten at serve time in
`src-host/src/workbench_html.rs`: it injects a bridge service, not a small
source edit.
