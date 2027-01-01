# `vscode-webview2` v0.12.1 启动、内存与多窗口瓶颈及 Electron 对比基准

- **调研对象**：`ACGNnsj/vscode-webview2` @ `a2288ce`（v0.12.1，内嵌上游 VS Code `1.151.1` / `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d`，`vscode-test-web` 参考提交 `26b5cb1825f3168638e1d34e169cfcfdd7274b50`，Node.js `24.22.3`）
- **关联议题**：Wayfinder #299（路线图 #298）

## 摘要

`vscode-webview2` v0.12.1（`a2288ce`）虽已复用 `ICoreWebView2Environment` 并启用 `NODE_COMPILE_CACHE`，但仍存在 **每条 WebSocket 连接启动一次 `node.exe` 执行 VSDA 握手**、**每窗口新建 8 个 `nativeio` OS 线程**、**25 MB Workbench bundle 无压缩且 `no-cache` + 全量资产每次请求双 `canonicalize()`**、以及 **每窗口独立 `node.exe` 扩展宿主 + 无 `[profile.release]` 裁剪** 四大结构性瓶颈；对照官方 Electron VS Code 基准（`microsoft/vscode#353654`），应以 **时间到可交互（`P1..P6` / `code/didStartWorkbench`）** 和 **进程组 Private Footprint（`PrivateUsage`）** 而非 RSS 求和作为统一口径。

## Top 瓶颈（按优先级排序）

| 优先级 | 瓶颈 | 代码位置 | 影响维度 |
|---|---|---|---|
| **P0** | 每条 WS 连接（每窗口 Management + ExtensionHost 2 条）都通过 `Command::new(node.exe)` 拉起一次性 `vsda-stdio.cjs` 子进程做签名校验与退出 | `bridge.rs:88-92`, `bridge_ws.rs:77-89`, `vsda.rs:45-118`, `scripts/vsda-stdio.cjs:1-33` | 冷启动延迟、二次开窗延迟 |
| **P0** | `NativeIo::register` 在每个窗口创建时都新建 8 个常驻 OS 线程的 `nativeio` 协议池（N 窗口 = 8N 线程），且大文件读取 `read_message` 每请求 `thread::spawn` | `app/window.rs:539`, `native_io/webview.rs:12-26, 505` | 多窗口内存/线程开销、开窗延迟 |
| **P1** | 25 MB `workbench.web.main.internal.js` 无 HTTP gzip/brotli 压缩、采用 HTTP/1.1、`Cache-Control: no-cache`（每次 reload/开窗均校验）；首读需同步扫描两次子串并做全量 SHA-256 | `workbench_http.rs:99, 757-883` | 冷启动首屏、二次开窗、常驻内存（`static BUNDLE` 持有约 25 MB 未压缩副本） |
| **P1** | 普通静态资源每次请求在 `spawn_blocking` 中对 `web_root` 和 `target` 各做一次 `canonicalize()`，且返回 `Cache-Control: max-age=0`，数百资源在重载/新窗口均需回环往返 | `workbench_http.rs:885-963`, `static_assets.rs:21-37` | 冷启动、二次开窗 |
| **P2** | `GET /` 每次渲染均从磁盘读取 `views/workbench-esm.html` 与 `out/browser/esm/main.js`；冷启动主线程存在同步 `canonicalize`、注册表读写、`window_state::load` 与 `save_session` | `static_assets.rs:91-92`, `main.rs:101, 142-151`, `app/window.rs:378-383, 676` | 冷启动、二次开窗 |
| **P2** | 每窗口独立拉起一个 `node.exe` Extension Host 进程（且默认 `--require scripts/jupyter-zeromq.cjs`）；`terminal-host.cjs` 同样按需每窗口一个 `node.exe` | `eh_pipe.rs:54-83`, `terminal.rs:24-43` | 常驻内存、多窗口内存线性增长 |
| **P3** | `Cargo.toml` 未配置 `[profile.release]` 优化（无 `lto`、`codegen-units = 1`、`strip`），且 v0.12.1 启用 `+crt-static`；打包体积主力为 `vendor/vscode-server` + `node.exe` + `vendor/vscode-web`（v0.11.1 修复 ZIP 压缩后便携包约 240 MiB） | `src-host/Cargo.toml`, `.cargo/config.toml`, `scripts/build-native.cjs`, `scripts/package-release.cjs`, `CHANGELOG.md:32` | 安装包与解压磁盘占用 |

## 1. 冷启动关键路径分析（进程启动 → WebView2 首屏可交互）

当前冷启动已内置 `P1..P6` 埋点（`desktop.rs:63-108`），在 `P6 window-ready` 时原子写入 `<data_root>/rust-host/last-startup-perf.json`，可通过 `native-vscode --status` 查看（v0.12.0 引入，`CHANGELOG.md:21`）。

实际串行启动链路如下：

1. **P1 → P2（主线程同步准备）**：`main.rs:35-153`
   - 依次执行 `perf_init()`、`set_app_id()`、`apply_update_request()`、CLI 参数解析、`vendor.canonicalize()`（`main.rs:101`）、`handoff_to_running()`（`main.rs:116`）、日志与 panic hook 初始化、`update::cleanup_updater()`（`main.rs:142`）、`register_vscode_protocol()` 同步注册表读写（`main.rs:143`）、`reference.canonicalize()`（`main.rs:151`）。
2. **P2 → P3（后台线程启动 `Desktop::start`，主线程阻塞等待最多 12s）**：`desktop.rs:164-290`
   - 后台线程先同步读取 `vscode-server/product.json`（`desktop.rs:177`），再创建 Tokio 多线程运行时，绑定固定回环端口 `51789`（失败则回退随机端口，`desktop.rs:61, 193-199`），初始化 `NativeIo`、生成扩展脚本并创建 `LinuxServerCache` / `WslManager` / `SshManager` / `DockerManager` 后打点 `P3 bridge-ready`。
   - **阻塞点**：`bridge::run`（`bridge.rs:41-52`）随后才加载 `Data::load_with_shutdown`、`Gallery::load` 与第二次读取解析 `product.json`（虽在 `P3` 之后异步运行，但会与首屏 HTTP 请求竞争）。
3. **P3 → P4（窗口与 WebView2 构建）**：`main.rs:267-515`, `app/window.rs:296-554`
   - 创建 `winit` `EventLoop`，在 `resumed()` 中调用 `open_new_with_geometry()`。
   - UI 线程同步调用 `window_state::load()`（`app/window.rs:321`）、`std::fs::create_dir_all(&profile)`（`app/window.rs:379`）、`wry::WebContext::new(Some(profile))`（`app/window.rs:383`）。
   - `P4 build-start` → `service.register(builder).build(&window)`（`app/window.rs:539`，此处启动 WebView2 Browser/Renderer/GPU 进程并新建 8 个 `nativeio` 线程）→ `P4 build-done`。
   - 随后同步安装权限处理器、禁用浏览器快捷键、开启 non-client region、挂载 `WebMessageReceived` 并调用 `self.restart_watches()`（`native_io/webview.rs:129`）和 `self.save_session()`（`app/window.rs:676`）。
4. **P5（HTML + 25 MB Bundle + 静态资源 + WS 握手 + 扩展宿主）**：
   - `GET /` 在 `spawn_blocking` 中调用 `static_assets::workbench_page()`（`workbench_http.rs:245`），**每次请求**重新读取 `views/workbench-esm.html` 与 `out/browser/esm/main.js`（`static_assets.rs:91-92`）。
   - `GET /static/build/out/vs/workbench/workbench.web.main.internal.js`（注释标注 25 MB，`workbench_http.rs:785`）：首次访问在 `spawn_blocking` 整文件读入内存，**线性扫描两遍**检查 `__nativeConnectionToken` 与 `__nativeWorkspaceProvider`（`workbench_http.rs:840-845`），再计算整文件 SHA-256 生成 ETag（`workbench_http.rs:815`），以无压缩 HTTP/1.1 + `Cache-Control: no-cache` 返回。
   - 其他数百个 `/static/build/*` 资产在 `serve_built_asset` → `serve_plain_asset` 中每次请求调用两次 `canonicalize()`（`static_assets.rs:34-35`），返回 `Cache-Control: max-age=0`（`workbench_http.rs:931-934`）。
   - **WS 握手开销（高优先级）**：前端建立 Management 和 ExtensionHost 两条 WebSocket 时，`bridge.rs:88-92` 在 `vsda` 目录存在时为**每条连接**构造一个 `Command::new(vendor.join("vscode-server/node.exe"))`，`bridge_ws.rs:77-89` 与 `vsda.rs:45-118` 实际拉起子进程执行 `scripts/vsda-stdio.cjs`，完成一次签名与校验后退出。冷启动期同时并发拉起 2 个短期 `node.exe` 进程，加上杀软扫描，开销显著。
   - **扩展宿主延迟**：ExtensionHost WS 认证通过后，`bridge_ws.rs:188-189` 调用 `eh_pipe::ExtensionHost::start()`，拉起常驻 `node.exe --require scripts/jupyter-zeromq.cjs bootstrap-fork.js --type=extensionHost`。已启用 `NODE_COMPILE_CACHE`（`eh_pipe.rs:51-55`）降低热启动编译耗时。

> **注**：当前 `perf_mark` 仅覆盖至 WebView2 页面加载事件（`P5 page-finish`）与宿主 `P6 window-ready`，尚未与 VS Code 内部的 `code/didStartWorkbench` / `code/didLoadExtensions` 打通，导致无法直接对比官方「可交互时间」。

## 2. 常驻内存构成

进程模型由三部分组成（可对照 [WebView2 Process Model](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-model) 与 [UDF 管理文档](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/user-data-folder)）：

1. **Rust 宿主进程（`native-vscode.exe`）**
   - 长期持有 `static BUNDLE`（`workbench_http.rs:32`）：约 25 MB 的 `workbench.web.main.internal.js` 未压缩 `Bytes` 副本。
   - Tokio 多线程运行时 + 共享 `secret_queue` / `roots_queue` 各 1 线程（`app/workers.rs:510-613`）。
   - **线程膨胀点**：`NativeIo::register` 为每个窗口新建 8 个 OS 线程处理 `nativeio` 自定义协议（`native_io/webview.rs:12-26`），16 窗口上限（`bridge.rs:12`）下最多 128 个常驻协议线程；大文件读取 `read_message` 仍逐次 `thread::spawn`（`native_io/webview.rs:505`）。
2. **WebView2 Runtime 进程组（共享 Browser/GPU/Network + 按站点隔离的 Renderer）**
   - 所有窗口共用同一 UDF `<data_root>/webview2`（`app/window.rs:378`）并复用第一个窗口的 `ICoreWebView2Environment`（`app/window.rs:511-512`），符合 [WebView2 官方性能优化建议](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance) 中关于共享 Environment 的要求。
   - 因采用 Evergreen Runtime（与系统 Edge 版本一致时可共享磁盘/内存二进制），进程基线与 Electron 独立携带的 Chromium 相近，但 WebView2 的 `MemoryUsageTargetLevel = Low` 和 `TrySuspendAsync()` 当前未在非活动窗口上接入（代码搜索无相关调用）。
3. **Node.js 子进程（按窗口独立）**
   - **Extension Host**：每窗口 1 个 `vscode-server/node.exe`（`eh_pipe.rs:54`），预加载 `scripts/jupyter-zeromq.cjs`；内存随已安装扩展增长。
   - **Terminal Host**：`terminal.rs:17-43` 按 Management WS 连接延迟创建，仅在首次收到终端请求时才拉起 `node.exe terminal-host.cjs`（已启用 `NODE_COMPILE_CACHE`），设计合理。
   - **VSDA 校验子进程**：仅在 WS 握手期短暂存活（`vsda.rs:45-118`），不构成长期常驻内存，但增加峰值抖动与冷启动 CPU/I/O 争抢。

## 3. 多窗口复用与二次开窗延迟

- **单实例 Handoff**：第二个 `native-vscode.exe` 进程通过 `handoff_to_running`（`main.rs:116`）向控制端口发送 IPC 并立即退出，由主进程 `on_cli_handoff`（`app/handoff.rs:91-198`）接管，避免重复起后端。
- **窗口复用限制**：`reuse_window` / `reusable_for`（`app/handoff.rs:326-405`）规定仅当目标远程类型（Local / WSL distro / SSH host / Container）与原窗口一致时才允许复用（因为初始化脚本固化了 `__nativeConnectionToken`）。
- **WebView2 Environment 复用**：`app/window.rs:511-521` 已正确复用首窗 `page.webview.environment()`，但每次仍执行 `std::fs::create_dir_all(&profile)` 和 `wry::WebContext::new(Some(profile))`（`app/window.rs:378-383`）。
- **二次开窗剩余主要开销**：
  1. 2 条新 WebSocket 各自拉起 1 次 `node.exe vsda-stdio.cjs`（共 2 次进程创建）。
  2. 新建 8 个 `nativeio` OS 线程（`native_io/webview.rs:14`）。
  3. 新的 `node.exe` Extension Host 冷启动（虽有 `NODE_COMPILE_CACHE`）。
  4. `Cache-Control: no-cache` / `max-age=0` 触发的 25 MB bundle 及数百静态资产的 HTTP/1.1 条件校验（每次静态资源仍双 `canonicalize()`）。
  5. `open_new_with_geometry` 结束前同步写 `session-state.json`（`app/window.rs:676`）。

## 4. 安装包与解压磁盘占用构成

- **已知发布数据**：根据 `CHANGELOG.md:32`（v0.11.1，#291），修复 `package-release.cjs` 中 `bsdtar -a` 误输出未压缩 tar 归档的缺陷后，便携版 `.zip` 体积从 **~738 MiB 降至 ~240 MiB**（缩减 ~65%）。
- **排除规则**：`package-release.cjs:17-38` 与 `installer/native-vscode.iss:97` 已同步排除 `.srv-data`、`*.pdb`、`*.map`、异构架构原生模块（`*win32-ia32*`、`*darwin-*`、`*linux-*` 等），同时保留 TypeScript `lib.*.d.ts`。
- **主要构成（来自 `build-native.cjs:90-137`）**：
  1. `vendor/vscode-server/`：含完整 `node.exe`（Node.js `24.22.3`）、服务端 JS 与 10 个原生 `.node` 模块（`@parcel/watcher`、`@vscode/sqlite3`、`@vscode/spdlog`、`kerberos`、`node-pty` 等）。
  2. `vendor/vscode-web/`：Web Workbench 静态资源（含 ~25 MB `workbench.web.main.internal.js`）。
  3. `native-vscode.exe`：Rust 宿主二进制；`.cargo/config.toml` 已于 v0.12.1 开启 `-C target-feature=+crt-static` 静态链接 CRT，但 `src-host/Cargo.toml` 尚未配置 `[profile.release]`（如 `lto = "thin"` / `strip = "symbols"`）。
  4. **对比优势**：与 Electron VS Code 不同，`native-vscode` 不打包 Chromium/Electron 运行时（依赖系统 Evergreen WebView2 Runtime）。
- **Inno Setup 压缩**：`installer/native-vscode.iss:42-43` 使用 `Compression=lzma2` + `SolidCompression=yes`，理论安装包体积通常小于 Deflate ZIP。

## 5. 对照官方 Electron VS Code 的可复现基准测量口径

参考官方来源：
- [microsoft/vscode#353654（2026-12，VS Code 1.150.0 官方回复）](https://github.com/microsoft/vscode/issues/353654)：明确指出外部 `ps` 轮询「进程树 CPU < 10%」不能代表可交互时间，且 **直接求和 Electron 各进程 RSS 会重复计算共享 Chromium 页面**；正确口径为 Perfetto / `memory-infra` 的 **Private Footprint**（Windows 下对应 `PrivateUsage`）。
- [VS Code Wiki: Performance Issues](https://github.com/microsoft/vscode/wiki/performance-issues) & [[DEV] Perf Tools](https://github.com/microsoft/vscode/wiki/%5BDEV%5D-Perf-Tools-for-VS-Code-Development)：使用 `--prof-startup` 与 `Developer: Startup Performance` 的 `code/` 标记。
- [WebView2 Performance Best Practices (2026-01)](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance)：推荐结合 ETW（`WebView2.wprp` + WPR/WPA）、Edge DevTools Memory/Performance 与 Browser Task Manager。

### 建议在 Windows 同机执行的 4 维基准矩阵

环境固定要求：同台 Windows 机器、同一工作区（空窗口 + 中型/大型仓库）、关闭/排除第三方扩展或两边安装完全相同扩展集、每项 **冷启动与热启动（连续 5 次取中位数 + P90/范围）**。

| 维度 | 统一指标 | `native-vscode` 采集方式 | Electron VS Code 采集方式 |
|---|---|---|---|
| **冷/热启动** | 1) 进程启动 → 首帧窗口可见<br>2) 进程启动 → `code/didStartWorkbench`（可交互）<br>3) 进程启动 → `code/didLoadExtensions` | 启用 `VSCODE_PERF_TIMING=1` 采 `P1..P6` + `last-startup-perf.json`；在 Workbench 内读取 `Developer: Startup Performance` 导出 `code/*` marks（与 Electron 同源） | `code --prof-startup` + `Developer: Startup Performance` 导出 `code/*` marks（或 `--trace` + Perfetto） |
| **常驻内存** | 启动后静置 40s（空载 & 大型工作区），统计进程组 **Private Bytes / `PrivateUsage` 合计与分角色明细**（禁止用 raw RSS 求和） | 按进程树分组采集：`native-vscode.exe` + WebView2 (`msedgewebview2.exe` browser/renderer/gpu/network) + `node.exe`（Extension Host / Terminal Host） | `--trace --trace-memory-infra` 或同款 Windows `PrivateUsage` 统计脚本（Main / Renderer / GPU / Extension Host / Shared / File Watcher / Network） |
| **二次开窗** | 已有 1 窗口稳态运行下，执行 `native-vscode -n <folder>` / `code -n <folder>` 到新窗口 `code/didStartWorkbench` 完成耗时 + 内存增量 Δ | 记录 CLI 发起到新窗口 `PageReady` 与 `didStartWorkbench` 时间戳，以及开窗前后整棵进程树 `PrivateUsage` 增量 | 同法记录开窗耗时与 `PrivateUsage` 增量 |
| **包体与磁盘占用** | 1) 压缩安装包大小（Setup.exe / ZIP）<br>2) 解压安装目录总字节数 & 主要子目录拆分<br>3) 首次运行后 `.srv-data` / UDF 增量 | 统计 `release/*.zip`、`release/*-setup.exe` 及解压目录（拆出 `native-vscode.exe`、`vendor/vscode-server`、`vendor/vscode-web`） | 统计 `VSCodeUserSetup-x64-*.exe` 及安装目录总大小（Windows 下作为基线实测记录） |

## UNVERIFIED / GAPS
- 当前调研环境为 Linux 沙盒且无 Windows `dist/` 产物与运行态 WebView2，**未实测** `v0.12.1` 的具体 `P1..P6` 毫秒数、Windows `PrivateUsage` 内存值、`native-vscode.exe` 与 `setup.exe` 精确字节数（仅引用了 `CHANGELOG.md:32` 记载的 v0.11.1 便携 ZIP 约 240 MiB）。
- 官方 Electron VS Code 在 Windows 同机下的 `VSCodeUserSetup` 精确大小、`didStartWorkbench` 耗时与 `PrivateUsage` 尚未实测；需在 Windows 基准机上按第 5 节矩阵同机跑出配对数据。
