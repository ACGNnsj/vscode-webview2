# 发版验收清单

每次打 Release tag(触发 `.github/workflows/release.yml`)之前,按顺序跑完本清单。所有 UI 脚本共享同一个宿主窗口,必须串行;每个脚本的参数与环境变量见 `native-vscode/README.md` 的「验收」一节。

## 0. 无 UI 的自动检查

- [ ] `cargo fmt --manifest-path native-vscode/src-host/Cargo.toml -- --check`
- [ ] `cargo clippy --locked --release --target x86_64-pc-windows-msvc --manifest-path native-vscode/src-host/Cargo.toml --all-targets -- -D warnings`
- [ ] `cargo test --locked --release --target x86_64-pc-windows-msvc --manifest-path native-vscode/src-host/Cargo.toml`
- [ ] `node native-vscode/scripts/test-build-native.cjs`
- [ ] `node native-vscode/scripts/test-package-release.cjs`
- [ ] `node native-vscode/scripts/test-native-io.cjs`
- [ ] `node native-vscode/scripts/test-update.cjs`
- [ ] `node native-vscode/scripts/test-jupyter-zeromq.cjs`
- [ ] `node native-vscode/scripts/test-terminal-host.cjs`
- [ ] master 上的 integration lane(对固定上游 bundle 的完整构建)最近一次通过

## 1. 构建与首启

- [ ] `node native-vscode/scripts/build-native.cjs` 成功替换 `native-vscode/dist`
- [ ] `node native-vscode/scripts/test-prepare-runtime.cjs --vendor native-vscode/dist` 通过
- [ ] `node native-vscode/scripts/test-runtime-relocation.cjs` 通过
- [ ] 解压/拷贝到干净目录,双击 `native-vscode.exe` 能启动,可写状态落在 EXE 同级 `.srv-data`
- [ ] `launch.cmd` 首次运行联网安装 Prettier VSIX 成功;断网时控制台保留错误信息而不是一闪而过
- [ ] 手工:在未装 WebView2 Runtime 的干净 Windows 10 上启动,出现带下载链接的弹窗而不是无响应

## 2. 窗口与编辑器

- [ ] 以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主,运行 `node native-vscode/scripts/test-window-chrome.cjs`:文件菜单、按钮布局、最大化/还原、重载状态、八处缩放命中区
- [ ] 设置 `VSCODE_HOST_PID` 后运行 `test-window-chrome.cjs close`:未保存编辑下按钮/系统关闭可取消,还原后可真正关闭
- [ ] 手工:拖动标题栏、双击最大化、四边缩放、多显示器不同 DPI 下重开窗口后位置/大小正确
- [ ] 手工:标题栏用真实鼠标拖动/双击最大化/拖到屏幕边缘贴边分屏(WebView2 非客户区 caption);窗口按钮与菜单仍可点击

## 3. 工作区与文件通道

先 `node native-vscode/scripts/test-native-workbench.cjs prepare` 创建一次性工作区,再以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主到该工作区:

- [ ] `smoke`、`tabs`、`drop`、`openfile`
- [ ] `workspace`(宿主只带文件夹参数启动,核对工作区 URI 并打开其中的文件)、`openfolder`(通过原生选择框切换文件夹)
- [ ] 多根:用 `.code-workspace` 启动,手工确认每个根都出现在 Explorer,且各根内的文件能打开、修改并保存
- [ ] 外部修改同步:`watch`(在窗口外改磁盘文件,编辑器跟随)
- [ ] 大文件:`large`(50 MB 经 SharedBuffer 读入,字节数与磁盘一致)
- [ ] `format`(装 Prettier 时)、`task`、`terminal`、`preview`、`reload`、`window`、`debug`(F9 断点、F5 Node.js 命中并显示变量与调用栈)
- [ ] `notebook`(可选:需 `VSCODE_NOTEBOOK_PYTHON` 与已装 Python/Jupyter 扩展)

## 4. 扩展

- [ ] `VSCODE_EXTENSION_INDEX=<数据根>/extensions/extensions.json node native-vscode/scripts/test-native-extensions.cjs smoke`(联网环境走默认 Open VSX Registry;离线环境可改用下面的 install/uninstall/vsix)
- [ ] `test-native-extensions.cjs install <id>` / `uninstall <id>` / `version <id> <version>` 与 UI 一致
- [ ] `test-native-activation.cjs`:Python、C++、Rust、Java、Notebook fixture 的十个扩展全部激活成功
- [ ] `test-native-vsix.cjs <样本.vsix>`:真实命令面板与文件选择器安装、索引条目、重载后激活标记
- [ ] CLI：`native-vscode --list-extensions --show-versions`、`--install-extension <id|vsix>`、`--uninstall-extension <id>` 与工作台内扩展索引一致
- [ ] 手工:中文语言包、GitLens、Python、TypeScript、Prettier 逐个安装 → 重启后保留 → 升级 → 卸载

## 5. Shell 集成与协议

- [ ] 非管理员 HKCU 下 `native-vscode.exe --register-shell`,资源管理器右键菜单出现;`--unregister-shell` 后注册表项与 `vscode` 协议完全清理
- [ ] `vscode://file/<path>:<line>:<col>` 在已运行实例中打开到指定位置
- [ ] `cargo test shell_integration`(随第 0 节)
- [ ] `native-vscode.exe --register-path` 后新开终端能运行 `native-vscode --help`；`--unregister-path` 后 PATH 恢复且不留空项
- [ ] 无人认领 `.code-workspace` 时双击用本应用打开；已装官方 VS Code 关联时不被抢占
- [ ] `native-vscode --version` 与 `native-vscode --status` 正确输出宿主版本、上游 commit、安装方式、数据根与 `host.log` 状态；命令面板 `Open native-vscode Host Log` / `Open native-vscode Logs Folder` 可正常打开
- [ ] `vscode://vscode-remote/wsl+<发行版>/...` 与 `vscode://vscode-remote/ssh-remote+<主机>/...` 协议链接可打开对应远程工作区或定位文件
- [ ] 固定到任务栏后 Jump List 显示最近本地/WSL/SSH/Dev Container 工作区与 New Window；手动移除的条目刷新后不回来；命令面板 `File: Open Recent Native Workspace...`、`File: Open Recent Native Workspace in New Window...` 与 `File: Clear Recent Native Workspaces...` 可正常打开、清理失效条目并同步 Jump List

## 6. WSL 远程窗口

设 `VSCODE_WSL_SERVER_TAR` 指向同 commit 的 `vscode-reh-linux-x64.tar.gz`：

- [ ] `native-vscode.exe --remote wsl+<发行版> /home/<user>/repo`：左下角显示 `WSL: <发行版>`，Explorer 列出 Linux 目录并可打开、修改、保存文件
- [ ] 集成终端运行在 WSL 里（`ps -ef` 能看到 WSL 内的 ptyHost 与 bash/zsh），扩展宿主进程也在 WSL 内
- [ ] 关闭窗口后 WSL 内的 `vscode-server` 随宿主退出；再次启动复用已安装的 server
- [ ] `native-vscode.exe --remote wsl+<发行版>`（不带路径）、`--wait`、`--goto` 与 `--remote` 组合都被明确拒绝
- [ ] 命令面板 `Open Folder in WSL`：选中发行版并输入 Linux 绝对路径后以新窗口打开；WSL 窗口里的 Open Folder 走 Workbench 自带选择器而不是 Windows 弹窗
- [ ] 不设 `VSCODE_WSL_SERVER_TAR`（先关掉该发行版的 WSL 会话并删掉 `~/.native-vscode-server/bin/<commit>`，保证干净状态）：首次连接从 Release 下载 `wslServer` 载荷并校验，随后正常装进 WSL；载荷缺失或哈希不符时窗口给出明确错误；每个失败用例前都重置该状态

## 6.5 本地 ConPTY 终端、SSH 与 Dev Containers

- [ ] 本地窗口：`Terminal: New Local Terminal` 启动默认 Shell（中文 UTF-8 与 truecolor 正常），`Terminal: Select Default Local Shell Profile...` 重启后保留选择
- [ ] `Terminal: Configure Local Shell Profiles` 创建/打开 `local-terminal-profiles.json`，新增自定义 Profile（含 `args`/`env`）后可在 Profile 列表启动；资源管理器右键 `Open in Local Terminal` 在目标目录打开终端；OSC 标题切换正常同步
- [ ] SSH：`Remote-SSH: Add New SSH Host...` 写入 `~/.ssh/config`、`Remove SSH Host...` 安全移除、`Copy SSH Public Key` 复制 `~/.ssh/id_*.pub`、`Reconnect` 触发隧道重连
- [ ] Dev Containers：含 `features`（OCI/本地）与 `dockerComposeFile` 的工作区可正常 `Reopen in Container` / `Rebuild Container`；`Start & Attach Stopped Container...`、`Stop Container...`、`Remove Container...`、`View Container Logs...` 均可正常执行

## 7. 发布产物

- [ ] `node native-vscode/scripts/package-release.cjs` 成功
- [ ] zip 内含 `LICENSE`、`LICENSE.txt`、`ThirdPartyNotices.txt`(测试已断言)
- [ ] `release-manifest.json` 的 `gitCommit` 等于 tag 指向的提交,`upstream` 与 `runtime-manifest.json` 一致
- [ ] Release notes 含 SHA-256、上游 pin 与 `docs/vscode-payload-license.md` 的许可说明
- [ ] 把 zip 解压到干净目录,双击 `native-vscode.exe` 再启动一次
- [ ] 自更新(需要一个更旧的安装):等新版提示下载完成后点 **Restart to Update** → 所有窗口关闭、安装目录被替换、自动重启到新版本;在未保存文件的关闭对话框里点取消 → 更新中止且目录不变;`.srv-data` 里的设置与扩展保留

## 8. 性能与资源效率四维基准（对照官方 Electron VS Code）

在同台 Windows 机器、同一工作区与相同扩展集下运行一键对比基准套件：

```powershell
node native-vscode/scripts/benchmark-electron.cjs `
  --native-exe <path-to-native-vscode.exe> `
  --electron-exe <path-to-Code.exe> `
  --workspace <path-to-workspace> `
  --native-installer <path-to-setup-or-zip> `
  --electron-installer <path-to-VSCodeUserSetup.exe> `
  --runs 5
```

- [ ] **冷/热启动可交互时间**（`code/didStartWorkbench`，5 次中位数）≤ 官方 Electron VS Code 的 80%
- [ ] **二次开窗延迟**（`-n <workspace>` → `code/didStartWorkbench`）≤ 官方 Electron VS Code 的 75%
- [ ] **稳态常驻内存**（启动静置 40s，整棵进程树 `PrivateUsage` 合计，禁止 raw RSS 求和）≤ 官方 Electron VS Code 的 70%；多窗口内存增量 Δ ≤ 75%
- [ ] **安装包与解压磁盘占用**（Setup / ZIP 与解压目录）≤ 官方 Electron VS Code 的 60%（不含系统共享 WebView2 Runtime）
- [ ] CI `gate`（`x64` & `arm64`）全绿，静态 CRT 与 PE 导入表检查（零 `VCRUNTIME140*`）持续通过

## 9. Windows 原生集成体验（对照官方 Electron VS Code）

在同台 Windows 11 机器（推荐双屏混合 DPI，如主屏 150%、副屏 100%）与深色主题下，与官方 Electron VS Code 逐项录屏/实测对照：

- [ ] **深色冷启动 0 帧白屏录屏**：使用 60fps 屏幕录制（OBS / Xbox Game Bar）分别冷启动 `native-vscode.exe` 与官方 `Code.exe` 各 3 次；逐帧检查窗口首现至 `code/didStartWorkbench` 全程，确认 `native-vscode` 首帧即与主题背景色一致、无纯白/高对比闪帧（0 帧白屏），主观首帧观感不逊于官方 Electron VS Code
- [ ] **Win11 圆角/暗色边框与混合 DPI 拖拽**：在 Win11 深色模式下核对未最大化窗口具备原生圆角与暗色标题栏/边框（`DWM` 属性生效），最大化后圆角正确收起；将窗口在 100% 与 150% DPI 显示器间来回拖拽及 `Win+Left`/`Win+Right` 贴边分屏，确认标题栏按钮、菜单命中区与正文缩放无模糊、裁剪或跳变，体验与官方 `Code.exe` 一致或更跟手
- [ ] **进程退出自愈与熔断**：在编辑器已打开状态下通过任务管理器强制结束 WebView2 子进程（或 `msedgewebview2.exe` 渲染进程），验证宿主能自动检测退出并触发恢复/重建而无需手工重启整个应用；连续触发异常退出至熔断阈值后停止无限重启循环，记录清晰诊断到 `host.log` 并给出可操作提示，对比官方 `Code.exe` 崩溃恢复不出现白屏卡死
- [ ] **任务栏进度/角标/Jump List 与 Toast 协议唤起**：触发 Dev Container 构建或更新下载时确认任务栏图标同步显示进度态（结束后清除）；固定到任务栏后右键 Jump List 可见最近本地/WSL/SSH/Dev Container 工作区与 `New Window`；在更新下载就绪后弹出原生 Toast 通知，点击通知或 `Restart to Update` 按钮经 `native-vscode://action/apply-update` 协议成功唤起/聚焦已运行宿主窗口（AUMID 均为 `NativeVSCode.Desktop`，不分裂出双任务栏图标）

## 10. 远程开发体验（对照官方 Electron VS Code）

在同台 Windows 11 机器、同一套 WSL 发行版、Docker 引擎与 SSH 测试主机上，分别使用 `native-vscode.exe` 与官方 `Code.exe` 逐项复现对照：

- [ ] **`--status` 与结构化错误定位**：运行 `native-vscode.exe --status`（并对照 `code --status`），确认输出宿主版本、上游 commit、安装方式、数据根与 `host.log` 状态；在故意构造无效远端参数、断网或不可达主机时，验证错误提示包含结构化原因、故障阶段与可操作的下一步建议（而非裸退出码或静默白屏），并可在 `host.log` 中定位对应条目
- [ ] **WSL 自动重连与 `/mnt/c` 提示**：在 WSL 远程窗口已打开时执行 `wsl --terminate <发行版>`（或触发 WSL 后端异常退出），验证宿主检测到断线后自动重连并恢复 Explorer、终端与扩展宿主，无需手工关窗重启；分别打开 `/home/<user>/repo` 与 `/mnt/c/...` 工作区，确认 `/mnt/c` 场景出现清晰、非阻塞的性能提示（建议迁移至 Linux 原生文件系统），且不阻断正常打开与编辑
- [ ] **Docker 多路复用并发与重启自愈**：打开 Dev Container 工作区并在容器内并发触发多路操作（文件浏览、终端输出、日志流与端口访问），验证 Docker 通道多路复用无互锁、无超时堆积且延迟不劣于官方 `Code.exe`；在窗口打开期间重启目标容器（`docker restart <容器名>`），确认宿主能够自动恢复连接并重新挂载工作区，无须重新执行 `Rebuild Container`；直接以 Windows 本地盘路径（如 `C:\...` / `D:\...`）作为 bind mount 打开时，进度日志非阻塞输出 NTFS 性能护栏提示
- [ ] **SSH 原生 Win32 口令弹窗、`PATH` 回退与端口转发恢复**：连接未配置免密的 SSH 主机，确认弹出原生 Win32 口令/密钥短语输入弹窗（不依赖隐式终端或悬挂等待），取消后立即给出可理解提示；在远端非登录 Shell 缺少常规工具目录时验证 `PATH` 回退仍能定位并启动 `code-server`；建立本地端口转发后模拟短暂网络中断再恢复，验证转发隧道自动重建且浏览器/客户端可继续访问目标端口，整体体验与官方 `Code.exe` 持平或更稳健

## 11. Open VSX 与零摩擦运维（对照官方 Electron VS Code）

在已安装官方 Electron VS Code（保留现有配置与扩展）的 Windows 11 机器上，逐项实测对照：

- [ ] **一键官方 VS Code 迁移实测（`--migrate-vscode` 与 `--migrate-vscode --dry-run`）**：先运行 `native-vscode.exe --migrate-vscode --dry-run`，确认仅输出待迁移的设置、快捷键、代码片段与扩展清单而不写入目标数据根；再执行 `native-vscode.exe --migrate-vscode`，验证默认 Profile 的 `settings.json`、`keybindings.json`、`snippets/` 与扩展索引正确导入且对比迁移前官方 `%APPDATA%\Code\User` 与 `%USERPROFILE%\.vscode\extensions` 目录哈希/修改时间确认原版目录零改动
- [ ] **自定义 Open VSX 镜像源、本地离线 VSIX 目录与不兼容 `.vsix` 安装前拦截校验**：通过 `NATIVE_VSCODE_OPENVSX_URL`（或 `nativeVscode.openVsxUrl`）配置自定义 Open VSX 镜像源，确认工作台扩展市场请求与可信源均切换至镜像地址；配置 `NATIVE_VSCODE_OFFLINE_VSIX_DIR`（或 `nativeVscode.offlineVsixDir`）指向本地离线 `.vsix` 目录，验证离线搜索与 `--install-extension <id>` 可命中本地包；对 `engines.vscode` 过高或目标平台不匹配的 `.vsix` 运行 `--install-extension <bad.vsix>`，确认安装前被拦截并输出明确的不兼容原因，而非静默装入损坏扩展
- [ ] **`--doctor` / `--doctor --bundle` 零敏感信息泄露与「退出时应用更新」及安装渠道感知**：运行 `native-vscode.exe --doctor` 确认输出宿主版本、上游 VS Code commit/版本、目标架构（`win32-x64` / `win32-arm64`）、WebView2 Runtime 版本、安装渠道（`WinGet` / `Scoop` / `InnoSetup` / `Portable` 及包管理器升级命令提示）、Open VSX 源与离线目录、最近启动耗时、远程工具健康度与 `host.log` 尾部摘要；运行 `native-vscode.exe --doctor --bundle <out.zip>` 生成标准 `.zip` 诊断包并逐项解压检查 `doctor-report.txt`、`doctor-report.json`、`host.log`（及 `host.log.1`）与 `last-startup-perf.json`，确认 token/password/`Authorization` 请求头、URL Basic Auth 与本机用户目录路径已全部脱敏零泄露；在存在待应用更新时选择「退出时应用更新」，确认关闭最后窗口后后台静默完成替换且在 WinGet / Scoop 托管安装下禁用就地自更新并给出对应升级提示
