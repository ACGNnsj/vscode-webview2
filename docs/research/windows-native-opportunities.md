# Windows 原生集成能力盘点与超越 Electron 的 Win32/WebView2 机会点

- **调研对象**: `ACGNnsj/vscode-webview2` v0.12.1（只读快照：`/tmp/vscode-webview2`，HEAD `a2288ce`）
- **关联票据**: Wayfinder #301（路线图 #298）
- **范围约束**: 仅分析 Windows 原生集成、Win32/WebView2 宿主与 7 个 VS Code 补丁。

---

## 一、现有 Windows 原生集成模块盘点

| 模块 / 文件 | 关键能力（源码实证） | 当前完成度 | 明确缺口 / 风险 |
| --- | --- | --- | --- |
| `native-vscode/src-host/src/jump_list.rs` | `APP_USER_MODEL_ID = "NativeVSCode.Desktop"`；独立 STA 线程通过 `ICustomDestinationList` 同步最多 10 条 `Recent` 工作区（支持 Local / WSL / SSH / Container），保留用户手动移除过滤；`AddUserTasks` 仅含 1 项 `"New Window"` | 中高 | 无常用任务动作（如新建 WSL/SSH/Dev Container 窗口、命令面板或清空/固定动作）；未按工作区类型提供差异化图标 |
| `native-vscode/src-host/src/taskbar.rs` | 通过 `ITaskbarList3` 设置窗口进度：`None` / `Indeterminate` / `Normal(u64, u64)` / `Error(u64, u64)` | 中 | 实际在 `app/window.rs`（L103-110）中仅在 `update_busy` 或 `devcontainer_busy` 时置为 `Indeterminate`，**未利用** `Normal`/`Error` 精确进度；**未实现** `SetOverlayIcon`（角标）、`ThumbBarAddButtons`（缩略图工具栏）、`FlashWindowEx` |
| `native-vscode/src-host/src/shell_integration.rs` | 仅在显式 `--register-shell` / `--unregister-shell` / `--register-path` / `--register-protocol` 时写 `HKCU`：旧版经典右键菜单（`*`、`Directory`、`Directory\Background`）；`native-vscode://` 自定义协议；24 种扩展名仅挂 `OpenWithProgids` 不抢默认；`.code-workspace` 仅在无人认领时设为默认；`PATH` 保留 `REG_EXPAND_SZ` 并广播 `WM_SETTINGCHANGE` | 高（经典路径） | 仅写入传统 `Software\Classes\*\shell` 注册表，**Windows 11 顶层现代右键菜单**不可见（落入「显示更多选项」），无 Sparse Package + `IExplorerCommand` COM DLL 实现；无 Win11 系统通知注册 |
| `native-vscode/src-host/src/native_io/dialogs.rs` | 原生 `IFileOpenDialog`（文件/文件夹、多选、过滤器、默认目录、`ParentWindow` 绑定）与 `IFileSaveDialog`；`ShellExecuteW` 白名单打开外部 `http/https/mailto`、Explorer 定位/打开目录、打开 `host.log` 与 `~/.ssh/config`（`SE_ERR_NOASSOC` 回退 Notepad）；拖拽支持 `AdditionalObjects`（`ICoreWebView2File`）与跨窗口 `vscode-remote://` URI | 高 | 仅限文件/目录与基础 Shell 打开，无原生 Toast 通知或 Windows Share/QuickLook 类集成 |
| `native-vscode/src-host/src/native_io/registration.rs` | 通过 `ICoreWebView2Environment12::CreateSharedBuffer` + `ICoreWebView2_17::PostSharedBufferToScript` 零拷贝传输大文件分块；维护窗口级 `Registration` 生命周期与 watcher 清理 | 高 | 无进程异常退出或无响应回调的绑定/恢复逻辑 |
| `native-vscode/src-host/src/native_io/webview.rs` | 注册 `nativeio://` 自定义异步协议（8 线程固定池）；`add_WebMessageReceived` IPC 分发；`disable_browser_accelerators`（`ICoreWebView2Settings3`）；`enable_non_client_region`（`ICoreWebView2Settings9::SetIsNonClientRegionSupportEnabled(true)`）；`watch_navigation_completed` 仅用于处理关闭时的 `beforeunload` 取消 | 中高 | **未订阅** `ICoreWebView2::add_ProcessFailed` 与 `ICoreWebView2Environment::add_BrowserProcessExited` |
| `native-vscode/src-host/src/window_state.rs` | 物理像素保存/读取 `window-state.json`（原子写）；多显示器 `on_screen` 检查（防最大化 `(-13,-13)` 污染）；`sanitize` 按所属显示器夹紧/居中；`cascade` 完整对角线环绕与晶格回退避免新窗口重叠 | 高 | `WindowState` 仅存几何与 `maximized`，未缓存主题/背景色（用于冷启动防白屏） |
| `native-vscode/src-host/src/process_tree.rs` | 创建 `JobObject`（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`），以 `CREATE_SUSPENDED | CREATE_NO_WINDOW` 启动子进程，绑定 Job 后再 `ResumeThread` 避免逃逸 | 高 | 仅负责进程树防孤儿清理；无子进程崩溃后自动拉起/退避策略 |
| `native-vscode/src-host/src/desktop.rs` | `BRIDGE_PORT = 51789` 固定端口保 `localStorage` origin；内置 `P1..P6` 冷启动打点并落盘 `last-startup-perf.json` | 高 | 端口被占时回退随机端口导致 `localStorage` 丢失（源码注释已标注） |
| `native-vscode/src-host/src/app/window.rs` | `with_decorations(false)` 无边框窗口；`scripts/window-chrome.js` 注入 `app-region: drag/no-drag`、窗口控制按钮与 5px resize 边缘；共享第一个窗口的 WebView2 `Environment`；`cascade_new_window` 动态按 `monitor_scale_at` 计算步进 | 中 | 1) 创建窗口时未设 `with_visible(false)` 等首帧就绪再显示，也未调用 `DefaultBackgroundColor` / `WEBVIEW2_DEFAULT_BACKGROUND_COLOR` 防冷启动白屏；<br>2) 未调用 `DwmSetWindowAttribute`（`DWMWA_USE_IMMERSIVE_DARK_MODE`、`DWMWA_WINDOW_CORNER_PREFERENCE`、`DWMWA_SYSTEMBACKDROP_TYPE`）；<br>3) `main.rs` 仅处理 `CloseRequested`/`Resized`/`Moved`/`Focused`/`MouseInput`/`KeyboardInput`，**未处理 `WindowEvent::ScaleFactorChanged`** |
| `native-vscode/src-host/src/app/cli_setup.rs` | 完整 CLI 注册参数分发（`--register-shell`/`--unregister-shell`/`--register-path`/`--unregister-path`/`--register-protocol`/`--unregister-protocol`）；启动时静默注册 `vscode://`（检测到其他安装如官方 VS Code 时礼让不覆盖）；`MessageBoxW` 报告 GUI 启动错误 | 高 | 无 Toast COM activator 或稀疏包注册钩子 |
| `native-vscode/installer/native-vscode.iss` | Inno Setup 每用户安装（`PrivilegesRequired=lowest`），写入带 `AppUserModelID: "NativeVSCode.Desktop"` 的开始菜单/桌面快捷方式；检测 WebView2 Runtime；按 `.shell-registered` / `.path-registered` / `.protocol-registered` 标记精确卸载自有注册项 | 高 | 快捷方式已有 AUMID（为未来 Toast 与任务栏分组铺好基础），但未注册 `ToastActivatorCLSID` 或 Win11 Sparse Package |

### `native-vscode/patches/vscode/` 7 个补丁盘点

1. `0001-native-large-file-limit.patch`：`resourceEditorInput.ts` — 放宽本地大文件读取限制（配合 `nativeio://` 与 SharedBuffer）。
2. `0002-native-file-dialogs.patch`：`abstractFileDialogService.ts`、`fileDialogService.ts` — 接入 `__nativeOpenFolder` / `__nativeOpenFiles` / `__nativeSaveFile` 宿主钩子。
3. `0003-native-profiles.patch`：`extensionManagementService.ts`、`remoteUserDataProfiles.ts` — 远程扩展复制与 Profile 兼容。
4. `0004-native-sign.patch`：`abstractSignService.ts` — 使用宿主注入的 `__nativeConnectionToken`。
5. `0005-copilot-plugin-probe.patch`：`agentPluginServiceImpl.ts` — 当 `listPluginInstallations` 不可用时返回 `[]` 而非抛错。
6. `0006-native-vsda.patch`：`signService.ts` — 移除 AMD vsda 模块加载，接入原生签名验证。
7. `0007-native-workspace-provider.patch`：`remoteFileSystemProviderClient.ts` — 工作区文件系统提供者适配。

> 结论：7 个补丁全部聚焦于「核心能力打通与精简」，**没有任何一个补丁侵入 Windows UI、通知、窗口外观或崩溃恢复**。这意味着下列机会点几乎都能在 **Rust 宿主层 + 极小或零补丁** 内完成。

---

## 二、逐项差距评估（对比目标清单）

1. **任务栏与窗口体验**
   - **Jump List**：已实现且质量较高（Local/WSL/SSH/Container 均覆盖 + 移除过滤），仅缺更多常用 Tasks（如新建远程窗口、打开最近配置/日志）。
   - **任务栏进度/角标/缩略图工具栏**：`taskbar.rs` 已封装 `Normal`/`Error` 状态但未接线；**缺** `SetOverlayIcon` 角标与 `ThumbBarAddButtons` 工具栏。
   - **窗口冷启动防白屏**：**缺**。`app/window.rs` 直接创建可见窗口且未设置 `ICoreWebView2ControllerOptions::DefaultBackgroundColor`（或 `WEBVIEW2_DEFAULT_BACKGROUND_COLOR`）。
   - **Win11 暗色标题栏/Mica/圆角与高 DPI 切换零抖动**：**缺**。`src-host/src/` 全库无 `DwmSetWindowAttribute`、`DWMWA_USE_IMMERSIVE_DARK_MODE`、`DWMWA_WINDOW_CORNER_PREFERENCE`、`DWMWA_SYSTEMBACKDROP_TYPE`、`ScaleFactorChanged` 调用。
2. **Explorer 与系统集成**
   - **Win11 现代右键菜单**：**缺**。当前为经典注册表 `Software\Classes\*\shell`。在 Win11 顶层出现必须使用 `IExplorerCommand` 原生 COM DLL + **Sparse Package（稀疏包身份）**，详见 [Microsoft Learn: Add a File Explorer context menu command](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/integrate-packaged-app-with-file-explorer)。
   - **协议/文件关联**：**已就绪**（`native-vscode://`、`vscode://` 礼让机制、24 扩展名 `OpenWithProgids`、`.code-workspace` 非侵入默认）。
   - **原生 Toast 通知（含交互动作）**：**缺**。目前无 `Windows.UI.Notifications.ToastNotification` 或 Windows App SDK 通知代码。注意非打包 Win32 应用使用交互 Toast 需绑定 AUMID + COM Activator/快捷方式（或 AppNotificationManager 动态注册的更新路径哈希问题），详见 [microsoft/WindowsAppSDK#137](https://github.com/microsoft/WindowsAppSDK/issues/137)。
3. **稳定性与自愈**
   - **WebView2 渲染/浏览器进程异常退出与无响应恢复**：**缺**。未订阅 `CoreWebView2.ProcessFailed` 和 `CoreWebView2Environment.BrowserProcessExited`（参见 [Microsoft Learn: Handling process-related events in WebView2](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-related-events)）。
   - **Extension Host 异常退出无感恢复**：**缺**。`eh_pipe.rs` L87 仅在 pipe 连接前退出时报错返回，无自动重启或指数退避。

---

## 三、4–6 个超越官方 Electron VS Code 的高价值机会点

| # | 机会点 | 核心机制（Rust 宿主 + 最小侵入） | 相对 Electron VS Code 的优势 | 复杂度 | 主要坑点与约束 |
| --- | --- | --- | --- | --- | --- |
| 1 | **首帧零白屏 + 主题持久化** | `with_visible(false)` 创建窗口 → 读取上次缓存的主题底色设 `ICoreWebView2ControllerOptions3::DefaultBackgroundColor`（[Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/api/microsoft.web.webview2.core.corewebview2controlleroptions.defaultbackgroundcolor?view=webview2-dotnet-1.0.3719.77)）→ `PageReady` 后再 `Show` | Electron 在 Windows 恢复/冷启动暗色窗口时长期存在闪白问题（[electron/electron#44689](https://github.com/electron/electron/issues/44689)），Rust + WebView2 早期 API 可根治 | 低 | `DefaultBackgroundColor` 仅支持完全不透明（alpha=255）或完全透明（alpha=0）；需处理极端情况下 `PageReady` 超时兜底显示 |
| 2 | **Win11 原生 DWM 圆角 + 暗色边框 + 可选 Mica** | 调用 `DwmSetWindowAttribute` 设置 `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`（[Microsoft Learn](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/ui/apply-rounded-corners)）、`DWMWA_USE_IMMERSIVE_DARK_MODE`（[Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute)），并在支持时探索 `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW` | Electron 无边框/自定义标题栏在 Win11 上存在失焦冒出系统标题栏、Mica 闪烁/失效等历史 Bug（[electron/electron#47946](https://github.com/electron/electron/issues/47946)） | 低–中 | Mica 需配合 WebView2 透明背景与工作区 CSS 透出；部分 Edge/Chromium 版本存在下拉菜单透明回退 Bug，建议先上**圆角+暗色边框**，Mica 作为实验开关 |
| 3 | **WebView2 `ProcessFailed` / `BrowserProcessExited` 崩溃无感自愈** | 订阅 `CoreWebView2.ProcessFailed` 与 `BrowserProcessExited`（[Microsoft Learn](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/process-related-events)）：`RenderProcessExited` 自动 `Reload()`；`RenderProcessUnresponsive` 累计阈值弹窗/重载；`GpuProcessExited`/`UtilityProcessExited` 仅打日志不打断；`BrowserProcessExited` 自动重建 WebView 并恢复 `session_state` | 官方 VS Code 渲染进程崩溃常直接弹出「窗口意外终止」对话框要求手动重启；Rust 宿主与渲染分离，可保留 `backend` 与 `JobObject` 进程树直接原地自愈 | 中 | 需防止崩溃循环（设置滑动窗口最大自动恢复次数，超限降级提示）；`BrowserProcessExited` 与 `ProcessFailed` 触发顺序不保证，需幂等协调 |
| 4 | **原生任务栏全量状态联动（进度 + 角标 + 缩略图按钮）** | 复用现有 `taskbar.rs`，将 `Normal`/`Error` 接到 Dev Container 构建步骤、更新下载进度与扩展报错；补齐 `ITaskbarList3::SetOverlayIcon`（[Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-itaskbarlist3)）显示构建/错误角标，并扩展 `jump_list.rs` 增加常用远程/新建任务 | 零额外补丁或极小消息扩展即可把原生 Windows 任务栏信息密度拉满，且常驻 COM 调用在 Rust 中开销极低 | 低 | 高 DPI 下角标图标需准备多尺寸 `HICON`；`ThumbBarAddButtons` 交互收益低于进度条+角标，可延后 |
| 5 | **Win11 原生现代右键菜单（Sparse Package + `IExplorerCommand`）** | 新增轻量原生 COM DLL 实现 `IExplorerCommand` + Sparse Package 清单（`uap10:AllowExternalContent`、`windows.fileExplorerContextMenus`），作为安装器可选增强（[Microsoft Learn](https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/integrate-packaged-app-with-file-explorer)） | 相比传统注册表菜单，可直达 Win11 一级上下文菜单，并支持子菜单分组（如「用 Native VS Code 打开」/「在 WSL 中打开」） | 高 | **非打包/便携版强约束**：Sparse Package 要求包身份注册、DLL 架构匹配（x64/arm64），且菜单构建路径（`GetTitle`/`GetState`）在 Explorer UI 线程执行必须极快；便携版仍需保留现有 `HKCU` 降级路径 |
| 6 | **非侵入原生 Toast 通知（构建/更新/长任务完成）** | 复用已有 `AppUserModelID = "NativeVSCode.Desktop"` 与开始菜单快捷方式，先支持纯通知/协议激活型 Toast（`native-vscode://` 拉回对应窗口），用于更新下载完成、Dev Container 构建完毕/失败等后台长任务 | Electron/Web Notification 在后台/最小化时样式与聚合弱；原生 Toast 可直入 Win11 通知中心与勿扰模式 | 中 | **非打包 AUMID 坑点**：若需带按钮的交互激活且支持未运行拉起，需额外注册 COM Activator CLSID 并维护安装路径一致性；建议先用 `launch="native-vscode://..."` 协议激活避开 COM 服务器复杂度 |

---

## 四、推荐优先讨论清单（按性价比排序）

1. **P0（低成本高感知）**：机会点 #1 **首帧零白屏（`DefaultBackgroundColor` + `with_visible(false)`）** 与机会点 #2 中的 **Win11 `DWMWA_WINDOW_CORNER_PREFERENCE` + `DWMWA_USE_IMMERSIVE_DARK_MODE`**。
2. **P0（稳定性护城河）**：机会点 #3 **WebView2 `ProcessFailed` / `BrowserProcessExited` 崩溃无感自愈**。
3. **P1（复用现有代码）**：机会点 #4 **打通 `taskbar.rs` 的 `Normal`/`Error` 进度与 `SetOverlayIcon` 角标**，以及扩展 `jump_list.rs` 任务项。
4. **P2（需权衡打包/维护成本）**：机会点 #6 **协议激活型原生 Toast**（避开 COM Activator 泥潭）与机会点 #5 **Win11 Sparse Package 现代右键菜单**（仅作安装器可选组件，便携版保留 `HKCU`）。

---

## 五、UNVERIFIED / GAPS

- `native-vscode/src-host/src/native_io/webview.rs` 及 `app/window.rs` 在当前环境未执行 Windows 实机编译与高 DPI 拖动复现测试；`ScaleFactorChanged` 零抖动表现需在 Windows 11 双屏混合 DPI（如 100% + 150%/200%）实机验证。
- `DWMWA_SYSTEMBACKDROP_TYPE`（Mica）在当前 `wry 0.57` + `webview2-com 0.39.1` 组合下与 `enable_non_client_region` 的透明合成兼容性未实机验证。
- Microsoft Learn 上关于「非打包 Win32 应用使用 Toast 通知（`ToastActivatorCLSID` 与快捷方式绑定）」的独立权威文档页面在本次检索中未返回直接深链，已改用 `microsoft/WindowsAppSDK#137` 与实测限制说明。
- 目标写入路径 `/working_dir/c_1bea8112f05a7c0c/artifacts/research/windows-native-opportunities.md` 位于其他会话目录，受沙箱写边界约束，本文件已写入当前会话目录 `/working_dir/c_27d2f24aeb906fa6/windows-native-opportunities.md`。
