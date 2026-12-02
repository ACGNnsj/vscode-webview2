# 原生构建自动化设计

日期：2026-11-30

## 目标

用一个仓库脚本从固定输入构建 Windows x64 便携目录，消除手工准备 `VSCODE_VENDOR` 和 `VSCODE_REFERENCE` 的步骤。输出可直接启动的 `native-vscode.exe`，以及同目录下的 `scripts/`、`vendor/`、`reference/vscode-test-web/` 和 `demo-workspace/`。Node 运行时保留在 `vendor/vscode-server/node.exe`，不重复复制。

## 方案与边界

- 从 `microsoft/vscode` 的固定提交 `661626d0e72f97806550790a98fb87116c9db825` 下载源码，使用其声明的 `pnpm@12.16.0` 执行 `pnpm install --frozen-lockfile` 和 `pnpm run gulp vscode-web-min`。
- Windows Server 使用同提交官方成品，沿用已验证的 SHA-256；不新增 Windows Server 全源码原生构建链。
- 从 `microsoft/vscode-test-web` 的固定提交 `26b5cb1825f3168638e1d34e169cfcfdd7274b50` 构建 `@vscode/test-web` 0.0.81。
- 使用 `cargo build --locked --release` 构建现有宿主，不新增 Rust/Node 第三方依赖。
- “单文件”指独立宿主可执行文件，不把 Web/Server 资源嵌入 EXE，也不做运行时解压器。
- “裁剪”指不带源码、依赖构建缓存和测试输出；首版不盲删官方包内部 `node_modules`，因为 VSDA、Extension Host 和 VSIX 管理仍需要它们。
- 不推送、不发布 Release、不改变既有 Microsoft 载荷公开范围。

## 构建流程

1. 校验 Windows x64、Node/npm、Cargo 和归档工具。包管理器通过 `npx pnpm@12.16.0` 固定调用，不要求全局 pnpm。
2. 用 `git fetch --depth 1 origin <固定提交>` 获取两份源码并核对 `HEAD`；下载并校验 VS Code Server 归档，归档缓存在 `.scratch/native-build/downloads/`。
3. 在 `.scratch/native-build/` 按提交复用源码和构建缓存。只有提交/哈希一致的输入才进入构建，失败不进入最终目录。
4. 先写入 `native-vscode/dist.next/`，按运行时需要复制宿主、脚本、Web、Server、编译后的 test-web 和工作区示例。
5. 校验固定版本、关键文件和可执行文件后替换 `native-vscode/dist/`；构建失败保留原 `dist/`。

## 便携路径

当前 `main.rs` 和 `desktop.rs` 使用 `CARGO_MANIFEST_DIR`，会让 RELEASE EXE 继续引用源码 worktree。增加一个共享的运行根目录解析：若 EXE 旁存在 `scripts/serve-web.cjs` 与 `vendor/`，使用该目录；否则保留开发时源码布局。`VSCODE_VENDOR`、`VSCODE_REFERENCE`、`VSCODE_WORKSPACE` 覆盖仍然有效。

## 测试与验收

- 先写脚本单测：错误哈希拒绝、缺失运行文件拒绝、合法最小布局接受；再实现脚本。
- 先写 Rust 路径单测：便携目录优先、源码目录回退、显式环境覆盖不变；再改生产路径。
- 真实执行完整构建，确认 `vscode-web` 来自源码 gulp 输出且版本/commit 正确。
- 在最终 `dist/` 上运行静态服务、VSDA、终端 helper、完整 Rust 测试，以及原生 Workbench format 和 65 MiB 两轮 shared-buffer/idle 验收。
- 将最终目录移动到一个不含源码的路径后复验启动，证明没有 worktree 依赖。
- 独立 whole-diff 评审无 Critical/Required 后本地 Conventional Commit；不 push。

## 停止条件

固定提交或哈希不符、上游构建工具链不可用、便携目录仍引用源码路径、真实 UI/协议验收失败或评审存在未解决 Critical/Required 时，不提交完成结论。