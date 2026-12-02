# 原生构建自动化实施计划

日期：2026-11-30。工作区：当前 `official-vscode-1-148` worktree。

## 1. 固定输入与失败测试

- 浅抓取两个固定源码提交并核对 `HEAD`；Server 沿用 `4d7d047c651ffd23aa189bda4e2a9ef31897665580a7170dc037f30af2282dc8`。
- 新建 `native-vscode/scripts/test-build-native.cjs`，用临时小文件覆盖哈希、最终布局、Server 必需文件和替换失败回滚，不下载大文件。
- 在 `desktop.rs` 增加便携根目录解析的失败单测。运行测试并记录预期 RED。

## 2. 最小实现

- 新建 `native-vscode/scripts/build-native.cjs`，仅用 Node 标准库和系统归档/构建工具实现下载、校验、构建、组装。
- 修改 `main.rs` 与 `desktop.rs` 共用运行根目录解析，保留环境变量覆盖。
- Cargo 显式固定 x64 target 与仓库内 target-dir，并清理宿主包后构建，避免环境覆盖和旧 EXE。
- Server 每次从已校验 ZIP 解包到临时目录，验证必需文件后原子替换；`dist` 替换失败时恢复上一版。
- 更新 `.gitignore` 忽略 `native-vscode/dist*` 的临时/最终构建产物；更新 `native-vscode/README.md` 给出一条构建命令和输出布局。
- 重跑新增测试和相关现有 Rust 测试至 GREEN。

## 3. 真实构建与便携验收

- 运行 `node native-vscode/scripts/build-native.cjs`，保存完整日志；失败时区分下载、上游 gulp、Rust 和组装问题，不降低校验。
- 检查 `dist/` 的版本、commit、文件布局和构建来源。
- 在 `dist/` 运行现有 JS/Rust 协议测试，再运行原生 UI format、65 MiB 两轮传输及 idle fresh-I/O。
- 把 `dist/` 复制到独立临时目录，在不再设置 `VSCODE_VENDOR`/`VSCODE_REFERENCE` 的情况下启动并做 format 验收。

## 4. 收口

- 运行 `git diff HEAD --check`、完整相关测试和便携复验，保存日志。
- 派发独立只读 whole-diff 评审，修复 Critical/Required。
- 只 stage 本任务源码、测试、文档和 ignore 变更，本地 `build(native): automate portable workspace build` 提交；不 push、不 Release。