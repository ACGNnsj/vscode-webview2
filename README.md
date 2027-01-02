# vscode-webview2

在 Windows 上用 WebView2 承载官方 VS Code Web Workbench 的原生桌面外壳。Rust 宿主(`native-vscode`)负责窗口、文件系统、终端与扩展宿主,WebView2 只负责渲染 Workbench。

## 特性

- 原生窗口与系统集成:无边框、可拖动、最大化/还原、四边缩放并记住窗口大小与位置;支持零闪屏首帧渲染、Windows 11 DWM 圆角/深色边框与跨屏 DPI 缩放适配、任务栏进度/角标与跳转列表（`ITaskbarList3` / Jump List）、协议激活的 Windows Toast 通知（`native-vscode://action/apply-update` 与 `focus-window`）、非活跃窗口低内存节流以及 WebView2 进程异常分级自愈。
- 原生文件通道:工作区读写直接走 Rust,支持 Windows 回收站删除(`useTrash`);超过 64 KiB 的读取使用只读 SharedBuffer,单文件上限 64 MiB。
- 官方扩展宿主与离线生态:运行官方 Node Extension Host,默认接入 Open VSX Registry 扩展市场,支持通过 `NATIVE_VSCODE_OPENVSX_URL` / `nativeVscode.openVsxUrl` 配置自定义 Open VSX 镜像源（Workbench 与服务端 CLI 同步生效）,支持通过 `NATIVE_VSCODE_OFFLINE_VSIX_DIR` / `nativeVscode.offlineVsixDir` 与 `.prepare/` 接入本地离线 `.vsix` 目录,并在安装 `.vsix` 前自动校验 `engines.vscode` 版本范围与 `targetPlatform` 兼容性。
- 集成终端:内置原生 Windows ConPTY 本地终端（支持 `Terminal: Create New Local Terminal`、`Terminal: Select Default Local Shell Profile`、`Terminal: Configure Local Shell Profiles` 自定义 `local-terminal-profiles.json` Profile 与环境变量覆盖、资源管理器右键 `Open in Local Terminal`、UTF-8/Truecolor 环境注入与 OSC 0/2 动态标题同步），远程窗口继续走官方 pty 宿主。
- 工作区监听:磁盘改动实时同步;`fileChange` 事件按窗口 session 隔离。
- 多窗口:单实例交接,最多 16 个窗口;`vscode://` 链接交给已运行实例,已有其他 `vscode://` 注册时不覆盖。
- WSL / SSH / Docker / Dev Containers 远程窗口:支持 `--remote wsl+<发行版>`、`--remote ssh-remote+<主机>`（兼容 `~/.ssh/config` `Include` 指令与通配符）、`--remote attached-container+<容器名|hex>`、`vscode://vscode-remote/` 协议链接(含 `.code-workspace` 与 `:line[:col]` 定位)、`WSL: Connect to WSL` / `WSL: Connect to WSL using Distro...` / `WSL: Reopen Folder in WSL`、`Remote-SSH: Connect to Host...` / `Remote-SSH: Add New SSH Host...` / `Remote-SSH: Open SSH Configuration File` / `Remote: Reconnect Remote Window`、统一 `Reopen Folder Locally`（支持 Dev Containers 与 WSL `/mnt/<drive>/...`）以及 `.devcontainer/devcontainer.json`（`Dev Containers: Reopen in Container` / `Dev Containers: Rebuild Container` / `Dev Containers: Add Dev Container Configuration Files...` / `Dev Containers: Open Container Configuration File` / `Dev Containers: Stop Container...` / `Dev Containers: Remove Container...` / `Reopen Folder Locally`,支持 `image`、`build.dockerfile` 与 `dockerComposeFile` + `service` / `runServices`、Dev Container `features`（OCI 公开/私有 Registry 与本地特性、`devcontainer-feature.json` 元数据合并、`installsAfter` 拓扑排序与 Compose 联动）,挂载工作区、支持 `${localEnv:VAR[:default]}` 展开、`waitFor` 阶段控制、隔离 `containerEnv`、注入 `remoteEnv`、合并 `customizations.vscode.settings`、传播 `remoteUser`、支持 `capAdd` / `securityOpt` / `privileged` / `init` / `overrideCommand` / `runArgs` 与 `shutdownAction` 窗口关闭回收、非破坏性同步宿主安全 Git 配置与已挂载 `SSH_AUTH_SOCK`、执行完整生命周期钩子(`initializeCommand` / `onCreateCommand` / `updateContentCommand` / `postCreateCommand` / `postStartCommand` / `postAttachCommand` 及并行对象格式)、按 `portsAttributes` / `otherPortsAttributes` 自动转发 `forwardPorts`、安装扩展并在状态栏与 `Dev Containers` 输出通道实时显示启动日志）;在远端或 Linux 容器内运行 Linux server(x64/arm64),页面仍共享本机 Origin(同一套主题、密钥与 WebView2 profile);SSH 与 Docker 窗口均支持端口自动检测、一键转发、按远端持久化恢复与一键停止全部(`Forward Port` / `Manage Forwarded Ports` / `Restore Saved Ports` / `Stop All Forwarded Ports` 与状态栏 `$(plug) N port(s)`),WSL2 窗口支持监听端口自动检测与一键浏览器打开,SSH 支持交互式认证(`SSH_ASKPASS` 主机密钥确认与密码/2FA 弹窗),命令面板内置 `Attach to Running Container`。
- 诊断、迁移与 CLI:宿主持久化轮转并脱敏 `host.log`,命令面板内置 `Open native-vscode Host Log` / `Open native-vscode Logs Folder` 快捷入口;CLI 支持 `-v`/`--version`、`--status`（含最近一次冷启动各阶段耗时与 WSL/Docker/SSH 实时探活）、`--doctor` / `--doctor --bundle <zip>`（一键输出系统与远程诊断或导出脱敏诊断包）、`--add`/`-a`、`--folder-uri` / `--file-uri`、`--open-url`、`--register-protocol` / `--unregister-protocol`（`native-vscode://` 协议）、`--disable-extensions`、`--disable-extension <id>`（可重复）、`--user-data-dir`、`--extensions-dir`、标准输入 `-`、`--list-extensions`、`--install-extension <id|vsix>`、`--uninstall-extension <id>`、`--export-profile <file>` / `--import-profile <file> [--install-extensions]`、`--migrate-vscode`（一键从官方 VS Code 迁移设置、快捷键、代码片段与扩展）与 `-h`/`--help`。
- 权限默认收紧:摄像头、麦克风、定位、MIDI、其他传感器默认拒绝,且只信任 Workbench 主 Origin。
- 窗口/工作区状态与更新:窗口与工作区状态原子保存;自动识别安装渠道（`WinGet` / `Inno Setup` / `Scoop` / 便携版）,包管理器渠道提示对应升级命令,Inno/便携版更新检查区分「已是最新」与失败,下载完成后自动挂载「退出时应用更新」并支持立即 Restart to Update 原地替换（失败回滚）并重启。

## 架构

```
WebView2 (官方 Web Workbench)
        │  HTTP / WebSocket
        ▼
Rust 宿主 (src-host) ── bridge ── 官方 Node Extension Host
        │
        └── 原生文件 / 终端 / 窗口
```

Rust 宿主直接提供静态 Workbench 与扩展宿主,页面与扩展之间只走本地回环。固定的 Workbench 源码在构建期打补丁(`native-vscode/patches/vscode`),运行时不再改写压缩后的 bundle;未打补丁的 vendor 在加载时被拒绝。

## 上游版本

VS Code 1.151.1(commit `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d`),Node 24.22.3。版本固定在 `native-vscode/runtime-manifest.json` 与 `native-vscode/scripts/build-native.cjs`。

## 环境要求

- 使用:Windows 10/11（x64 与 ARM64）。WebView2 Runtime 随 Windows 11 与较新的 Windows 10 提供,缺失时安装 Microsoft Edge WebView2 Runtime 即可。
- 从源码构建另需:Node.js/npm、Git、Cargo、curl、Windows PowerShell,以及 Windows 自带的 `tar.exe`。

## 快速开始

- **安装包（推荐）**：从 [Releases](../../releases) 下载对应架构的安装包（`native-vscode-<版本>-win32-x64-setup.exe` 或 `native-vscode-<版本>-win32-arm64-setup.exe`）运行（仅当前用户安装，无需管理员权限，默认可勾选资源管理器右键菜单、`PATH` 与 `native-vscode://` 协议处理器）。
- **Scoop**：
  ```powershell
  scoop bucket add native-vscode https://github.com/ACGNnsj/vscode-webview2
  scoop install native-vscode/native-vscode
  ```
  数据目录 `.srv-data` 自动持久化，`scoop update native-vscode` 升级时不会丢失设置与扩展。
- **便携版**：从 [Releases](../../releases) 下载 `native-vscode-<版本>-win32-x64.zip`（或 `win32-arm64.zip`），解压到任意目录，双击 `native-vscode.exe`（也可以把项目文件夹拖给它，或作为参数传入）。

`launch.cmd`(解压目录根下)会在首次运行时通过官方 Server CLI 安装并校验固定版本的 Prettier 扩展(需要联网),然后启动宿主:

```powershell
& .\launch.cmd D:\work\my-project
```

## 从源码构建

```powershell
node native-vscode/scripts/build-native.cjs
& native-vscode/dist/native-vscode.exe D:\work\my-project
```

源码开发与环境变量覆盖(`VSCODE_VENDOR`、`VSCODE_REFERENCE`、`VSCODE_WORKSPACE`)见 [native-vscode/README.md](native-vscode/README.md)。

## 数据目录

可写状态集中在数据根(默认 EXE 同级的 `.srv-data`),可用 `VSCODE_DATA` 指定,runtime 保持只读;目录布局见 native README。

## 测试

```powershell
cargo test --locked --manifest-path native-vscode/src-host/Cargo.toml
cargo clippy --locked --manifest-path native-vscode/src-host/Cargo.toml --all-targets -- -D warnings
```

JS 协议测试与真机 UI 验收(需要调试端口与一次性工作区)见 [native-vscode/README.md](native-vscode/README.md) 的「验收」一节。

## 文档

- [native-vscode/README.md](native-vscode/README.md):构建、运行、数据目录、权限、验收
- [docs/acceptance-checklist.md](docs/acceptance-checklist.md):发版前固定验收清单
- [docs/](docs/):设计文档与计划
- [CHANGELOG.md](CHANGELOG.md):版本变更
- [AGENTS.md](AGENTS.md):agent 约定

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

- **Scope**: When signing is enabled for a release, official GitHub Release binaries built from this repository's source code (`native-vscode.exe` and the Windows installer `native-vscode-*-win32-x64-setup.exe`) are signed on GitHub-hosted runners; a release published without a configured signing certificate ships unsigned. Bundled upstream open-source runtime files inside the package are not re-signed. Signing uses a certificate from SignPath Foundation once the free open-source application is approved; the workflow currently signs with a configured certificate secret.
- **Team roles**: Repository owner (`ACGNnsj`) acts as Committer, Reviewer, and Approver.
- **Privacy**: `native-vscode` does not collect or transmit telemetry or usage analytics. Outbound network requests occur only for explicit user-initiated or documented features (checking/downloading releases from GitHub, installing extensions from the configured marketplace, or connecting to user-configured SSH/WSL remotes).

## 许可证

本仓库代码为 MIT(见 [LICENSE](LICENSE))。内嵌的 VS Code Web/Server 产物为 MIT,但官方预编译 Server 的再分发条款另有限制,见 [docs/vscode-payload-license.md](docs/vscode-payload-license.md)。
