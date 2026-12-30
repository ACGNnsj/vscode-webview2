# native-vscode — Windows MVP

[阶段一规格 #8](https://github.com/ACGNnsj/vscode-webview2/issues/8) · [探索地图 #1](https://github.com/ACGNnsj/vscode-webview2/issues/1)

Rust/wry 启动官方 Web Workbench，校验 Workbench 签名并按需拉起官方 Node Extension Host。工作区读写走 WebView2 原生文件通道；超过 64 KiB 的读取走只读 SharedBuffer，单文件上限 64 MiB。

## 启动

准备 Windows WebView2 Runtime、Node.js/npm、Git、Cargo、curl、Windows PowerShell 和 Windows 自带的 tar.exe（bsdtar，用于解压官方 Server 包）。Web 与 Windows（x64 / ARM64）Server 都使用 VS Code 1.151.1 / commit `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d`。

从仓库根目录一条命令构建并启动便携目录：

```powershell
node native-vscode/scripts/build-native.cjs
& native-vscode/dist/native-vscode.exe
& native-vscode/dist/native-vscode.exe D:\work\my-project
```

便携目录不带环境变量，宿主默认打开自带的 `demo-workspace`；把文件夹作为唯一参数传入即可打开自己的工作区（等价于设置 `VSCODE_WORKSPACE`）。窗口内的「文件 > 打开文件夹」同样走原生目录选择框（仅选目录）：确认后保存工作区并在该窗口重载到新工作区（后端由所有窗口共享，不再重启，其他窗口不受影响），取消则停留在原工作区；所选路径无效时拒绝切换并保持原窗口。每个窗口都有独立的原生文件服务（目录根、监听与读取会话互不干扰）。「文件 > 打开最近文件」的列表由 Workbench 自己维护，点击其中已不存在的目录同样被拦截：提示目录不可用，并停留在当前工作区，不会切到无法提供服务的空工作区。

首次运行用自带的启动器 `launch.cmd`：它只用 Windows 自带的 `powershell.exe` 按 `runtime-manifest.json` 下载并校验 Prettier VSIX、用官方 Server CLI 装进数据根，成功后才启动宿主：

```powershell
& native-vscode/dist/launch.cmd D:\work\my-project
```

脚本浅抓取固定 VS Code 与 vscode-test-web 提交，校验同提交官方 Server 的 SHA-256，执行 `pnpm@12.26.0 ... gulp vscode-web-min` 和 release Cargo 构建。输出为 `native-vscode/dist/` 下的独立宿主 EXE、运行脚本、Web/Server、编译后的 test-web 和示例工作区；Node 只保留在 `vendor/vscode-server/node.exe`。中间源码和缓存位于 `.scratch/native-build/`，最终产物不纳入 Git。失败不会用半成品替换已有 `dist/`。

源码开发仍可使用已有目录和环境覆盖：

- `VSCODE_VENDOR/vscode-web`：必须是经 `build-native.cjs` 打补丁后构建的 Web 产物（如 `native-vscode/dist/vendor/vscode-web`）。原生文件对话框、profile 与签名回退现在是编译期补丁，未打补丁的上游构建在加载时会被拒绝。
- `VSCODE_VENDOR/vscode-server`：官方 Server 解包目录（含 `node.exe` 和原生 VSDA）。
- `VSCODE_REFERENCE`：已构建的 `reference/vscode-test-web`（含 `views/`、`out/browser/esm/main.js` 和项目依赖）。

```powershell
# vendor 必须与 runtime-manifest.json 的上游版本/commit 一致（构建产物在 native-vscode/dist/vendor）。
$env:VSCODE_VENDOR = (Resolve-Path native-vscode/vendor).Path
$env:VSCODE_REFERENCE = (Resolve-Path reference/vscode-test-web).Path
$env:VSCODE_WORKSPACE = (Resolve-Path native-vscode/demo-workspace).Path
cargo run --locked --manifest-path native-vscode/src-host/Cargo.toml
```

工作区以真实磁盘路径对应的 `vscode-remote` URI 传给官方 Node 扩展宿主。构建期补丁（`patches/vscode/0007-native-workspace-provider.patch`）把 Workbench 的文件提供器接到原生桥接服务上，让编辑器通过原生文件通道读写工作区，工作区外的路径仍回退到原提供器。这些补丁依赖固定版本的上游源码，升级时必须重新生成并验证。当前支持本地盘符工作区，启动时明确拒绝 UNC 路径：官方 Node 宿主拒绝访问任何 UNC 主机路径（ERR_UNC_HOST_NOT_ALLOWED），上游 Server 无法在 UNC 上挂载工作区。工作区内的磁盘改动由原生监听器实时通知到编辑器。

## 窗口操作

宿主使用无边框窗口，初始按主显示器逻辑尺寸的 80%（宽）与 85%（高）居中打开（最小 960x640，最大 1920x1200）；默认在顶部显示常规菜单栏，在 Workbench 原有标题栏右侧提供最小化、最大化/还原和关闭按钮。标题栏空白处可拖动，双击切换最大化；四边与四角提供 5px 缩放区域，最大化时隐藏。关闭按钮与系统关闭均先交给 WebView2 执行 Workbench 卸载检查，允许取消关闭。窗口的大小、位置与最大化状态保存在数据目录，下次启动恢复；保存的位置不在任何已连接显示器上时回退为居中打开。无参数启动时还会恢复上次打开的工作区（命令行文件夹 > VSCODE_WORKSPACE > 上次工作区 > 内置 demo），路径已失效则回退到下一项。

## PATH 与任务栏

- `--register-path` / `--unregister-path` 把 `<安装目录>\bin` 加进/移出用户 PATH（只改 `HKCU\Environment`，保留原值的 `REG_SZ`/`REG_EXPAND_SZ` 类型并向新终端广播环境变更）；安装包里有独立勾选项。`bin/native-vscode.cmd` 只是转发到同级的 `native-vscode.exe`，不会把安装目录整个暴露到 PATH。
- `--register-shell` 在 `.code-workspace` 还没有默认关联（HKCU 与 HKLM 都为空）时才把默认值设为本应用，卸载只清自己写的那一份；右键菜单与 ProgID 都带程序图标。
- 任务栏 Jump List 与命令面板共享最近工作区列表（本地文件夹、`.code-workspace`、WSL/SSH/Dev Container 远程目录）和 New Window 任务；命令面板内置 `File: Open Recent Native Workspace...`、`File: Open Recent Native Workspace in New Window...` 与 `File: Clear Recent Native Workspaces...`（支持仅清理失效本地路径、删除单条或全部清空并同步刷新 Jump List）；进程使用固定 `AppUserModelID`（`NativeVSCode.Desktop`），与安装包快捷方式一致，手动从列表移除的条目刷新后不会回来。
- CLI 支持 `-v` / `--version`（输出宿主版本、架构与内置上游 VS Code 版本/commit）、`--status`（输出安装方式、数据根与 `host.log` 状态、已安装扩展数）、扩展管理（`--list-extensions [--show-versions]`、`--install-extension <id[@version]|.vsix> [--pre-release]`、`--uninstall-extension <id>`）以及 `vscode://vscode-remote/wsl+<发行版>/...`、`vscode://vscode-remote/ssh-remote+<主机>/...` 协议链接。

## WSL 远程窗口

`native-vscode.exe --remote wsl+<发行版> /home/me/project` 把工作区放进 WSL 发行版：宿主在该发行版里安装并启动一份 Linux `vscode-server`，再起一个仅回环的代理端口转发 WebSocket 与 `/vscode-remote-resource`。Workbench 页面仍由本机端口提供（同一 Origin：主题、密钥与 WebView2 profile 不变），左下角显示 `WSL: <发行版>`；本地 native-io 的 roots 为空，文件、终端与扩展宿主都由 WSL 内的 server 提供。

- 需要同 commit 的 Linux server：`$HOME/.native-vscode-server/bin/<commit>/bin/code-server`；缺失时优先用 `VSCODE_WSL_SERVER_TAR` 指向的 `vscode-reh-linux-x64.tar.gz`，未设置则从本版本 Release 的 `wslServer` 载荷下载、按 SHA-256 校验后经 stdin 流式解压安装（WSL 内不需要联网）。
- 连接 token 由宿主随机生成，经 stdin 写入 `$HOME/.native-vscode-server/tokens/`（权限 0600），不出现在 `ps` 命令行里。
- 同一发行版的多个窗口复用同一份 server 与代理端口；宿主退出时一并关闭。
- 命令面板的 `Open Folder in WSL` 先列出已安装的发行版，再输入 Linux 绝对路径，以新窗口打开。
- WSL 窗口里不挂 Windows 原生文件选择器，对话框回退到 Workbench 自带的远端选择器。
- 支持与 `--goto`、`--diff`、`.code-workspace` 及 `--wait`（`-w`）组合使用（例如在远端窗口中用作 `git commit` 编辑器）；位置文件参数请改用 `--goto` 或 `--diff`。

## 本地 ConPTY 终端、SSH 与 Dev Containers

- **本地 Windows ConPTY 终端**：宿主通过回环 WebSocket (`/terminal/ws`) 承载原生 ConPTY 会话，自动注入 `TERM=xterm-256color`、`COLORTERM=truecolor`、`PYTHONUTF8=1` 并同步 OSC 0 / OSC 2 动态标题。命令面板提供 `Terminal: New Local Terminal`、`Terminal: New Local Terminal With Profile...`、`Terminal: Select Default Local Shell Profile...`、`Terminal: Configure Local Shell Profiles`（编辑数据根下的 `local-terminal-profiles.json`，支持自定义 `id`/`label`/`executable`/`args`/`env`），资源管理器右键菜单提供 `Open in Local Terminal`。
- **Remote-SSH**：支持 `~/.ssh/config`（含 `Include` 与通配符）、`Remote-SSH: Connect to Host...`、`Remote-SSH: Add New SSH Host...`、`Remote-SSH: Remove SSH Host...`、`Remote-SSH: Copy SSH Public Key`、`Remote-SSH: Open SSH Configuration File` 与 `Remote-SSH: Reconnect`，并支持 `SSH_ASKPASS` 交互式主机密钥与密码/2FA 认证。
- **Dev Containers**：支持 `image`、`build.dockerfile`、`dockerComposeFile` + `service`/`runServices`、`features`（OCI 公开/私有 Registry 与本地特性，自动读取 `$DOCKER_CONFIG/config.json` / `~/.docker/config.json` 的 `auths`/`credHelpers`/`credsStore`）、`devcontainer-feature.json` 元数据合并、`installsAfter` 拓扑排序与 Compose 联动；命令面板内置 `Reopen in Container`、`Rebuild Container`、`Add Dev Container Configuration Files...`、`Open Container Configuration File`、`Start & Attach Stopped Container...`、`Stop Container...`、`Remove Container...`、`View Container Logs...` 与 `Show Container Log`。

## 数据目录

宿主把可写状态集中在一个数据根里，runtime（vendor 与脚本）保持只读：

- `VSCODE_DATA`：显式指定数据根；未设置时默认用程序目录（EXE 同级）下的 `.srv-data`（便携目录即 `native-vscode/dist/.srv-data`）。数据根跟着程序走，不跟着 runtime 走。
- `<数据根>/rust-host`：官方 Server 的数据目录（`User`、`workspaceStorage`、`globalStorage`、`profiles`、`extensions`、`cache`、`localHistory`、`tmp`、`logs/exthost`）、扩展宿主日志与终端日志。
- `<数据根>/logs/host.log`：宿主自身的持久化诊断日志（单文件上限 1 MiB、最多保留 2 份并自动脱敏），可在工作台命令面板通过 `Open native-vscode Host Log` 直接打开，或用 `Open native-vscode Logs Folder` 在资源管理器中定位日志目录。
- `<数据根>/eh-logs`：扩展宿主通道的日志。
- `<数据根>/webview2`：WebView2 用户数据目录（浏览器 profile 与 localStorage），不再落在 EXE 旁。

数据根必须对宿主可写；无法创建时宿主会直接报出目标路径与系统错误，不再让 WebView2 报出无上下文的失败。

### 权限请求

WebView2 遇到本地字体、摄像头、麦克风等 API 时会自己弹原生权限框，页面则一直挂起等待答复；对话框和用户的操作没有上下文关联。宿主现在替页面作答：摄像头、麦克风、地理位置、MIDI 独占消息与其他传感器**默认拒绝**，其余默认放行，不再弹框。

需要调整时用 `VSCODE_WEBVIEW2_PERMISSIONS` 指定，逗号分隔：`deny:camera,microphone` 拒绝列出的项，`allow:local-fonts` 只放行列出的项，不写前缀等同于 `deny:`；空值等同于默认策略。可用名称：`autoplay`、`camera`、`clipboard-read`、`file-read-write`、`geolocation`、`local-fonts`、`microphone`、`midi-system-exclusive-messages`、`multiple-automatic-downloads`、`notifications`、`other-sensors`、`unknown`、`window-management`。写错的名字会在启动时打印提示，并拒绝全部权限（fail closed）。

设置 `VSCODE_DATA` 后，运行时目录与用户数据彻底分离，换 runtime 或升级程序都不丢用户数据：

```powershell
$env:VSCODE_DATA = "$env:LOCALAPPDATA\vscode-webview2"
& native-vscode/dist/native-vscode.exe D:\work\my-project
```

`node native-vscode/scripts/test-data-root.cjs` 会启动一次宿主并断言三个子目录都写进数据根、安装目录旁不再出现 `.srv-data` 或 `native-vscode.exe.WebView2`。

## 首次运行装配

`runtime-manifest.json` 钉住随包 runtime 的上游提交与 Prettier VSIX（URL、SHA-256、字节数）。`scripts/prepare-runtime.ps1` 只用 Windows 自带的 `powershell.exe`：

- 校验 runtime 完整，且 `vendor/vscode-server/product.json` 的 commit/version 与 manifest 一致，不一致直接失败。
- 独占锁 `<数据根>/rust-host/.prepare.lock`：并发启动只有一个能跑，另一个以 `another prepare is already running` 退出。
- 按 manifest 下载 VSIX 到临时文件，校验字节数与 SHA-256；不符就删掉临时文件并失败，既有 runtime 与扩展索引不受影响。
- 调用官方 Server CLI 的 `--install-extension` 装进 `<数据根>/rust-host/extensions`，再复核 `extensions.json` 里的 `metadata.source` 为 `vsix`。
- 写 `<数据根>/rust-host/runtime-prepared.json` 记录装配结果；已经装好时跳过下载，重复启动不再联网。

失败一律 fail closed：网络不通、哈希不符、下载中断、CLI 报错都不会写坏既有 runtime。

`node native-vscode/scripts/test-prepare-runtime.cjs --vendor native-vscode/dist` 用本地 HTTP 服务与合成 VSIX 覆盖成功、重复启动、错误哈希、中断下载、无网络、并发以及既有索引不被破坏等路径。

## 插件管理

扩展页与官方 Server CLI 默认接入 [Open VSX Registry](https://open-vsx.org)（`https://open-vsx.org/vscode/gallery`，无需账号；Windows 宿主与 WSL/SSH Linux 服务端产物在构建时写入 `product.json`，页面注入也会在缺少配置时自动回落到 Open VSX 并信任 `https://open-vsx.org`）。设置 `VSCODE_GALLERY_LOCAL=1` 可切回本机回环 `/gallery` 离线目录（条目来自 `runtime-manifest.json` 与数据根 `rust-host/.prepare` 里已备好的 VSIX）。从扩展页安装时优先用已备好的本地 VSIX 落盘，本地没有时回落到官方 Server CLI 从 Open VSX 按 id 安装；Rust 把扩展写入数据根下的 `rust-host/extensions` 目录（默认 `.srv-data/rust-host/extensions`），工作区扩展在官方 Node Extension Host 中运行。首次安装保留 Workbench 的发布者确认。宿主同时实现了从目录安装（installFromLocation）、跨 Profile 复制扩展（installExtensionsFromProfile、copyExtensions）、应用级作用域开关（toggleApplicationScope）、批量重置固定状态（resetPinnedStateForAllUserExtensions）与平台兼容判定（canInstall）。空扩展目录可以启动。

`Extensions: Install from VSIX...` 直接在窗口里选中本地 .vsix 即可安装：Rust 只读取压缩包里的 `extension/package.json` 供 Workbench 预览，落盘交给官方 Server CLI，因此安装结果、索引与商店安装完全一致。安装后需重载窗口才会激活新扩展。

不启动宿主时也可以直接调用同一个 CLI：

```powershell
$vsix = (Resolve-Path ./prettier.vsix).Path
$vendor = $env:VSCODE_VENDOR
$root = if ($env:VSCODE_DATA) { $env:VSCODE_DATA } else { Join-Path (Split-Path $vendor) .srv-data }
$state = Join-Path $root rust-host
& "$vendor/vscode-server/node.exe" "$vendor/vscode-server/out/server-main.js" --install-extension $vsix --server-data-dir "$state/extension-server" --extensions-dir "$state/extensions"
if ($LASTEXITCODE) { throw "VSIX install failed: $LASTEXITCODE" }
```

在编辑器打开 `test.js`，用 `Shift+Alt+F` 选择 Prettier 格式化、`Ctrl+S` 保存。保存以原子替换保护原内容；MVP 未承诺保留 NTFS ADS、硬链接或原文件的显式 ACL，请只用于普通工作区文件。默认 Profile 使用 `state/extensions`，命名 Profile 使用 `state/profiles/<id>/extensions` 的独立扩展索引和载荷；MVP 不提供大文件秒开；窗口之间可以互相拖入文件，工作区内的文件按相对路径在目标窗口打开，工作区外的文件按需授权后打开（精确匹配该文件，可读写，但不能重命名或新建目录）；`File: Open File...` 与扩展的 `showOpenDialog` 使用 Windows 原生文件对话框，选中的工作区外文件按需授权后可在编辑器中打开与保存（不允许对其重命名或新建目录）；工作区里已有的文件可从资源管理器拖入，编辑器标签仍走 Workbench 原生拖拽。

真实磁盘工作区已验证十项扩展安装并在官方 Node 宿主成功激活：Prettier 12.3.0、ESLint 3.0.34、EditorConfig 0.18.2、GitLens 19.6.0、Python 2026.10.0、Pylance 2026.4.1、C/C++ 1.35.6、rust-analyzer 0.3.3121、Java 1.58.0、Jupyter 2025.9.1。证据同时要求当前 Node 日志中的自然激活事件、官方“正在运行的扩展”页的成功耗时与官方索引版本一致；不使用 API 强制激活。此前已验证 Prettier 12.4.0 安装/卸载和 12.3.0 历史版本切换。扩展激活不代表 ESLint 项目依赖、编译器、调试器或 Notebook 内核全部就绪。Notebook 内核已能列出、启动并执行单元（服务端产品清单里的扩展提议 API 许可名单会随网页客户端一起下发）；扩展宿主会对受影响的 Jupyter `zeromq@6.0.0-beta.16` 自动选择扩展自带的兼容回退，避免随包 Node 下原生模块报 `Bad file descriptor` 后反复重启。

## 发行打包

`node native-vscode/scripts/package-release.cjs [--arch x64|arm64]` 把 `native-vscode/dist/` 打成 `native-vscode/release/native-vscode-<版本>-win32-<arch>.zip`，并写出 `release-manifest-win32-<arch>.json`（`x64` 或 `--merge` 同时写出 `release-manifest.json`）（记录上游固定提交、宿主 Git 提交、产物大小与 SHA-256）。产物只在本机生成，对外分发前必须先解决 #24 的许可路径确认。

```powershell
Get-FileHash native-vscode/release/native-vscode-0.3.27-win32-x64.zip -Algorithm SHA256
# 解压到空目录后，宿主与 vendor、scripts 同级，直接运行
& .\native-vscode.exe D:\work\my-project
```

## 手动升级

启动时宿主在后台跑 `scripts/update.cjs check`：GitHub Releases API 只用来定位最新 release，版本、大小与 SHA-256 一律取自该 release 的 `release-manifest.json`。有新版时工作台弹通知并给出状态栏入口；离线、超时或 manifest 非法时静默跳过，不影响启动。

下载完成后，若程序目录可写且不是开发模式，通知里提供 **Restart to Update**：宿主先把新包解压到程序目录下的 `.update-tmp`，再关闭所有窗口（未保存文件的取消会中止更新），最后由一份临时 updater 副本（不占用安装目录里的任何文件）等待宿主退出，做同卷两阶段替换（任一步失败自动回滚），并重启新版本。`.srv-data` 与用户文件不在替换范围内。`--apply-update <plan.json>` 是 updater 的隐藏入口，不要手动调用。开发模式（`VSCODE_VENDOR`/`VSCODE_RUNTIME` 覆盖）或目录不可写时仍只显示手动升级提示。

要自己下载并校验时，用同一个脚本走 fail-closed 路径：

```powershell
& native-vscode/dist/vendor/vscode-server/node.exe native-vscode/dist/scripts/update.cjs download --out native-vscode-0.4.0-win32-x64.zip
```

脚本先写 `.part`，再比对字节数与 SHA-256；任一不符就删掉 `.part` 并以非零码退出，不留下成品。产物只写进当前目录，`--out` 只能是目录内的文件名；脚本也只访问 GitHub 发布 API 与其指向的资产地址。

## 安装 / 升级 / 回滚

发布产物是自包含目录树：解压后宿主与 `vendor`、`scripts` 同级即可运行，不能只拷 `native-vscode.exe`。运行前需要 Windows WebView2 Runtime（见「启动」）。

Release 同时附带可选的按用户安装包 `native-vscode-<版本>-win32-<arch>-setup.exe`（`x64` / `arm64`，Inno Setup）：装到 `%LOCALAPPDATA%\Programs\native-vscode`，不需要管理员；可选桌面图标与资源管理器右键菜单，卸载时清理 HKCU 注册。缺少 WebView2 Runtime 时安装向导会提示并打开微软下载页。安装包只在 CI 构建 Release 时生成，本地复现：`iscc /DAppVersion=<版本> /DAppArch=<x64|arm64> /DSourceDir=<dist 绝对路径> native-vscode/installer/native-vscode.iss`。

安装：

1. 校验 ZIP：`Get-FileHash .\native-vscode-<版本>-win32-x64.zip -Algorithm SHA256`，与同目录 `release-manifest.json` 的 `artifact.sha256` 逐字一致。
2. 解压到空目录，保持目录层级不变。
3. 建议把可写数据放到程序目录之外：设置 `VSCODE_DATA`；不设置时数据根是程序目录下的 `.srv-data`（见「数据目录」）。
4. 首次启动用 `launch.cmd` 并传入工作区：`& .\launch.cmd D:\work\my-project`。它先按 `runtime-manifest.json` 装配 runtime（需要一次联网：下载并校验 Prettier VSIX，用官方 Server CLI 安装），成功后才启动宿主；装配完成后可直接运行 `native-vscode.exe`。

升级：

1. 把新 ZIP 解压到**新目录**，不要覆盖正在使用的目录，旧目录保留以便回滚。
2. 继续用同一个 `VSCODE_DATA` 数据根：扩展、设置、profile 与历史都留在数据根里，新版本首次启动会重新装配 runtime。
3. 新版本确认可用后再删除旧目录。

回滚：

1. 关掉宿主。
2. 重新运行旧目录里的 `launch.cmd`（或 `native-vscode.exe`），数据根保持不变。
3. 若旧版本读不了新版本写下的状态，给旧版本单独指定一个 `VSCODE_DATA` 目录再启动；数据根里的内容就是备份，先复制走再改。

## 多窗口拖拽探针

#29 阶段一先用取证脚本判定「WebView2 窗口间拖拽 + 自定义 IDataObject 载荷」是否可行，再决定是否实现窗口间文件拖拽。脚本只作取证脚手架，不进入产品路径：

- `scripts/window-drag-probe.ps1`：枚举同标题原生窗口、把两个窗口并排放置、打开第二个窗口，并用 `SetCursorPos` 与 `mouse_event` 合成系统级拖拽。
- `scripts/ole-probe-cdp.cjs`：经 WebView2 调试端口绑定 `mousedown`/`mousemove`/`dragstart`/`drop` 记录，并可读回 `window.open` 打开的第二窗口、窗口矩形与拖拽信息。
- `scripts/ole-probe.ps1`：手写 COM 探针，验证 `OleInitialize`、`IDataObject` 与 `IDropTarget` 注册。

已证实的宿主事实：页面 `window.open` 触发 WebView2 的 new-window 请求，由 `src-host/src/main.rs` 新建第二个原生窗口（与首个窗口共用同一个 WebView2 environment）；资源管理器树项是 HTML5 拖拽源（`draggable="true"`）。

实测结论：WebView2 窗口间拖拽可行。系统级拖拽把窗口 A 的资源管理器树项拖到窗口 B 时，窗口 B 的页面收到 `dragover` 与 `drop`，载荷类型为 `text/plain`、`text/uri-list`、`application/vnd.code.uri-list`，其中 `text/uri-list` 带被拖资源的 `vscode-remote://` URI，渲染端可直接取用。探针要点：拖放前宿主窗口必须置顶（否则合成输入落到别的进程上），目标页必须接受 `dragover`（`preventDefault`）才会派发 `drop`。剪贴板与 `RegisterDragDrop` 在受限会话里仍不可用（ERROR_ACCESS_DENIED、0x800401D0、0x80040181），自定义 `IDataObject` 中继那条路未验证。

阶段二实现走的是渲染端 URI 列表，不需要宿主自定义 `IDataObject`：页面在 `drop` 时读取 `application/vnd.code.uri-list` 与 `text/uri-list`，把 `vscode-remote://` URI 交给宿主校验（只接受与本机 authority 相同、路径为绝对路径且不含 `..` 的 URI），宿主把工作区内文件折算成相对路径、把工作区外文件登记为精确授权后回传；扩展侧用每窗口独立的频道（频道名带扩展宿主帧的 URL）把 drop 消息送到本窗口的扩展宿主，因此只有目标窗口会打开被拖的文件，同源多窗口不会互相串扰。非法载荷（例如 `file://` URI）会给出可读提示。

## 已知限制

- UNC 工作区不可用。官方 Node 扩展宿主拒绝任何 UNC 主机路径（`ERR_UNC_HOST_NOT_ALLOWED`，`wsl$`、`localhost`、`127.0.0.1` 与逐字 `\\?\UNC\` 形式都被拒），宿主在启动时直接拒绝 UNC 路径；网络共享请先映射成盘符。
- 设置同步不纳入 v0.1.0。OSS 产物没有同步服务与鉴权服务路由，设置只存本机数据根的 `profiles/<id>/`。

## 验收

发版前的固定清单(自动 + 手工)见 [docs/acceptance-checklist.md](../docs/acceptance-checklist.md)。下面各脚本的详细参数:

- 构建与回滚：`node native-vscode/scripts/test-build-native.cjs` 检查 SHA-256、必需布局（含 `runtime-manifest.json` 与上游提交一致）、Server 重新解包和替换失败回滚。
- 首次运行装配：`node native-vscode/scripts/test-prepare-runtime.cjs --vendor native-vscode/dist` 检查 VSIX 下载、SHA-256 校验、官方 CLI 安装、索引复核，以及错误哈希、中断、无网络、并发时 fail closed 且不污染既有 runtime。
- runtime 搬迁：`node native-vscode/scripts/test-runtime-relocation.cjs` 把 `vendor/` 与 `scripts/` 接到别处后启动宿主，断言用户数据仍落在程序目录下的 `.srv-data`，既有设置与扩展标记不丢。
- Rust：配置上述 vendor/reference 后运行 `cargo test --locked --manifest-path native-vscode/src-host/Cargo.toml -- --include-ignored`。
- JS 协议：用随 Server 附带的 `node.exe` 运行 `scripts/test-native-io.cjs`。
- 插件真机：设置 `VSCODE_EXTENSION_INDEX` 为专用目录的 `extensions/extensions.json`，运行 `scripts/test-native-extensions.cjs smoke` 检查常用插件的商店查询（自建产物默认已接入 Open VSX Registry；纯离线环境可设 `VSCODE_GALLERY_LOCAL=1` 并改用下面的 VSIX/本地安装验收）；`install`、`uninstall` 加扩展 ID，`version` 另加版本号，验证官方索引与 UI 一致。激活验收另设 `VSCODE_WORKSPACE` 和 `VSCODE_NODE_EH_LOG`（专用目录下的 `logs/exthost/remoteexthost.log`），打开本地 Python、C++、Rust、Java 和 Notebook fixture 后运行 `scripts/test-native-activation.cjs`，逐项核对十个扩展的当前 Node 激活成功；加扩展 ID 可验子集。所有 UI 脚本共享一个窗口，必须串行运行。
- VSIX 界面安装：以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主，设置 `VSCODE_CDP`、`VSCODE_EXTENSION_INDEX`（该宿主的 `extensions/extensions.json`）和 `VSCODE_VSIX_MARKER`（样本扩展激活时写出的文件），运行 `scripts/test-native-vsix.cjs <样本.vsix>`。脚本走真实命令面板与文件选择器，依次核对安装通知、索引里的 `source: vsix` 条目、重载后的激活标记和贡献的命令。
- 窗口控件：启动带调试端口的原生宿主后运行 `scripts/test-window-chrome.cjs`，检查顶部文件菜单展开、按钮布局、最大化/还原、重载状态和八处缩放命中区；设置 `VSCODE_HOST_PID` 后加 `close`，检查未保存编辑下按钮/系统关闭可取消，并在还原测试编辑后真正关闭宿主。脚本只用于一次性测试窗口。
- 真机：以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主到一次性工作区后，一条命令跑完全套：设置 `VSCODE_WORKSPACE`（一次性工作区）与 `VSCODE_CDP=http://127.0.0.1:9227`，运行 `scripts/test-native-workbench.cjs all`。`all` 自动按安全顺序依次执行下列模式，自动补齐 `VSCODE_REFERENCE`（默认仓库 `reference/vscode`）、`VSCODE_OPEN_FOLDER`（工作区同级 `<名>-second`）和 `VSCODE_HOST_PID`（带主窗口的 native-vscode 进程），任一模式失败即停并指出模式名。也可以继续手工逐个运行：先用 `prepare` 创建一次性工作区，以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主，再依次运行 `smoke`、`format`、`drop`、`tabs`、`large`、`workspace`（`workspace` 模式要求宿主只带文件夹参数启动，核对工作区 URI 并打开其中的文件）、`reload`、`watch`、`openfile`、`preview`（`preview` 模式打开 Markdown fixture，断言预览 webview 真的渲染出格式化后的文本）、`task`（`task` 模式通过命令面板运行工作区里的 shell 任务，断言它真的写出了标记文件）、`terminal`（`terminal` 模式新建一个集成终端并在其中运行命令，断言它真的写出了标记文件；xterm 用 canvas 绘制，DOM 里没有终端文字，所以只能断言副作用）、`notebook`（需要另设 `VSCODE_NOTEBOOK_PYTHON` 指向带 `ipykernel` 的解释器，且宿主已安装 Python/Jupyter 扩展；模式打开 `notebook.ipynb`，选择内核、执行单元，断言输出真的渲染在 notebookRenderer webview 中，保存后重开并再次断言；未设 `VSCODE_NOTEBOOK_PYTHON` 时报告跳过）。测试会修改 fixture；`dirty-close` 模式另需 `VSCODE_HOST_PID`（发布包与开发构建的进程名都接受），验证 WebView2 卸载可以取消。每个模式都可重复运行：`dirty-close` 运行前把 fixture 写回原始内容，`openfolder` 在当前工作区已经是目标目录时改用同级的 `<目标>-alt`。`window` 模式用 `window.open` 开一个新窗口，断言它出现、关闭后消失（此前多窗口只有手工验证）。`debug` 模式打开 `prepare` 写好的 `test.js`，用 F9 在 `hello` 函数体（第 2 行）设断点，F5 选择 Node.js 启动随包的 js-debug，断言暂停时 Call Stack 顶层帧 `global.hello` 位于 `test.js` 第 2 行、调用者位于第 4 行，Local 作用域显示 `name = 'world'` 与 `this = global`；F10 单步到第 3 行，随后停止调试并清除断点（`test.js` 已被 Prettier 格式化时同样适用）。
  未预装格式化扩展时 `format` 会输出 `{"mode":"format","skipped":"no formatter extension installed"}` 而不是失败；装了 Prettier 的产物才真正校验格式化落盘。
  Notebook 输出渲染在独立进程的 `notebookRenderer` webview 里，主页面 DOM 只有空容器；`notebook` 模式用 `scripts/read-notebook-iframes.cjs` 通过各 iframe 的调试目标读取真实文本。受限环境（例如沙箱里启动宿主）还要把 `IPYTHONDIR`、`JUPYTER_RUNTIME_DIR`、`JUPYTER_DATA_DIR` 指向测试目录，否则内核无法创建 profile 目录。

调试端口只用于验收，正常启动不要设置。测试目录必须可写；受限环境可将 `TEMP` 和 `TMP` 指向自己的测试目录。
