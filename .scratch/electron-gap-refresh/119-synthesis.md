# 汇总对照表与剩余缺口优先级（#119）

基线：宿主 0.3.19（master d8bfe8c）vs 上游 Electron 桌面版。本图复查发现本地 reference/vscode 实测 1.148.0（package.json:3），非票面 1.149.0，故 1.148→1.149 差集无法本地实证，以下结论以 1.148.0 树为准；1.149 新增面列入未决。下表判定口径：已补齐 / 仍缺失 / 明确不做（继承旧图 #40 裁定）/ 存根伪装。

## 对照表（按域）

### R1 CLI 与单实例（#113）
- 已补齐：--goto/-g、--new-window、--reuse-window、rendezvous 单实例交接真实落地含测试（launch.rs:13,52-72,234-364；desktop.rs:137-138 第二实例仅交接不可用回落空 localStorage）。
- 仍缺失：--status/--wait/--profile/--diff/--merge/--list-extensions（用户 CLI 面）；-n/-r 别名缺失；--install-extension/--uninstall-extension 内部通道已委托 server-main.js 但宿主 CLI 未暴露，--force 未拼（extension_cli.rs:41-101）。
- 明确不做：继承 #40 最小子集，上述缺失多为有意收窄。

### R2 更新与分发（#114）
- 已补齐：启动单次 check + toast/状态栏手动提示真闭环；manifest 为权威源（GitHub API 仅定位）；脚本 download fail-closed 双验（update.cjs:101-145）。
- 仍缺失：应用内下载接线（download 已写宿主零调用，页面 Download 走 openExternal 而非应用内下载）；pending 持久化（重启丢提示，须重查）；手动复查入口；重试/metered 判断。
- 明确不做：周期检查、自动更新、apply/quitAndInstall、Inno、回滚、update.mode 配置面（#40）。

### R3 市场与账号（#115）
- 已补齐：extensions 核心通道，含 0.3.19 updateMetadata（service_data.rs:539-591，PR110）；installFromGallery 走官方 Server CLI 转发链（service_data.rs:592-595,678-687；extension_cli.rs:40-70,91-101）。
- 仍缺失/待复验：README:90「无市场」口径与宿主无条件注入 vendor 官方 gallery（workbench_html.rs:208）矛盾，搜索框有无另受 IPC manifest 二道门恒 null（service_data.rs:261-263）控制，须实机复验；本地 gallery endpoint 搜索侧可成立，端到端缺失（安装链为 Server CLI 自带、IPC manifest 被置 null）；getExtensionsControlManifest 恒空存根（service_data.rs:524-528）。
- 明确不做：账号/设置同步本地等价物（路由表无 authentication/account 通道，#40）。

### R4 系统集成（#116）
- 已补齐：原生 openFolder/saveDialog（native_io.rs:889-1028，workbench_html.rs:58-127）；reveal 窄实现（native_io.rs:1030-1069）；文本剪贴板 WebView2 层（permissions.rs:34）；单窗窗口几何记忆（window_state.rs；上游全量 windowsStateHandler 仍不全）；拖入（native_io.rs:1095-1176）。
- 仍缺失：openExternal 宿主桥；selection/find/Buffer 剪贴板面（native.ts:512-517）；vscode:// OS 协议处理器（上游 app.ts:903-912 --open-url，宿主仅内部 nativeio 协议）；拖出；IME 宿主层（无 Imm/WM_IME，按 #40 纸面不实机）。
- 明确不做：全局快捷键/原生通知/任务栏进度（#40，无新增可达面）。

### R5 持久化与崩溃恢复（#117）
- 已补齐：统一数据根 + VSCODE_DATA（data_root.rs:7-18）；globalStorage/workspaceStorage/localHistory 目录转发（service_data.rs:148-177）；单窗几何 + 离屏修复；最近单工作区。
- 仍缺失（整面）：IBackupMainService/backupHome/hot-exit 三档/.vsctmp 工作副本备份/崩溃脏内容恢复/per-window 状态；崩溃后未保存内容无宿主级恢复保证（src-host grep BAK 零命中）。
- 存根伪装：userDataProfiles 四 no-op（service_data.rs:429-432）。

### R6 通道拒绝面（#118）
- 真缺口：extensions 5 项（installFromLocation/installExtensionsFromProfile/toggleApplicationScope/copyExtensions/resetPinnedState+canInstall）；installFromGallery 系四方法恒 cancelled 存根伪装（与 #40 本地 gallery 裁定存在未落地面）。
- 存根伪装：management 兜底多条任意通道空成功掩盖真缺口；userDataProfiles 四 no-op 靠 web localStorage 旁路。
- 版本脆性：workbench_html.rs 11 函数全钉 fd90a6de 字面量硬校验，上游漂移即启动硬失败（非功能缺口）。
- 死面：zip（上游 web 本身抛错）、download（gallery 启用时可达，见 R3）、registerParticipant（非 IPC）。

## 剩余缺口优先级（可达性 × 修复成本）

1. **P0 应用内更新接线**（R2）：update.cjs download 已写未接线 + pending 持久化 + 手动复查入口；用户可达性高、成本低（接宿主调用已有脚本）。
2. **P0 市场搜索框实机复验**（R3）：先实机确认搜索框有无，再定是否开本地 gallery endpoint；口径矛盾（README:90 vs workbench_html.rs:208 注入）须先核清。
3. **P1 extensions 剩余 5 项 + installFromGallery 恒 cancelled 修正**（R6/R3）：钉住/作用域/复制等用户可达面直接失败；修复路径已由 updateMetadata 先例打通。
4. **P1 openExternal 宿主桥 + vscode:// 协议**（R4）：链接打开与深链唤起为高频可达面；协议处理器成本中。
5. **P2 hot-exit/backup 面**（R5）：整面缺失但成本高（新通道 + 落盘格式），先按 #40 研究官方 backup API 可用性再立票。
6. **P2 CLI 扩展面**（R1）：--status/--wait 等按 #40 最小子集大概率维持不做，仅 -n/-r 别名与 --force 拼装为低成本补项。
7. **P3 版本脆性**（R6）：seam 字面量硬校验在下次上游升级时集中处理，不单独立票。

## 明确不做清单（继承 #40，本图确认无新增可达）

- 自动更新/静默升级/安装包（Inno/MSIX）、周期复查、回滚。
- 账号登录与设置同步、直连官方市场。
- 全局快捷键、原生通知、任务栏进度、Linux/macOS、多窗全量状态。
- CLI --wait/--profile/--diff/--merge（维持最小子集，不重开拷问）。

## 未决

- 1.148→1.149 上游新增桌面能力面：本地 reference 为 1.148.0 无 1.149 树，差集无法实证，待上游树更新后复查。
- 市场搜索框实机有无（R3 二道门），立 P0 复验前置票。
