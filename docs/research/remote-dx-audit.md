# 远程开发链路盘点与零配置体验痛点调研（#303）

- **目标仓库与版本**：`ACGNnsj/vscode-webview2` @ `a2288ce`（`v0.12.1`，`2026-12-30`）
- **所属路线图**：#298（Wayfinder 调研票 #303）
- **调研范围**：`native-vscode/src-host/src/` 下远程开发与终端相关模块，以及官方 Electron VS Code Remote（WSL / SSH / Dev Containers）在 Windows 上的高频痛点对照。
- **验证方式**：基于本地仓库源码只读审计（未修改 `/tmp/vscode-webview2`）与官方/社区一手资料检索。

---

## 1. 总体架构与共享底座盘点

`native-vscode` 的核心设计优势在于：**Workbench 页面始终停留在宿主 origin（`http://localhost:<host_port>`），远程后端只替换 `remoteAuthority` 与 folder/workspace URI，所有 WSL / SSH / Docker 流量都经由宿主的回环代理（`remote_proxy.rs`）转发。** 因此主题、密钥、原生窗口边框、WebView2 权限策略（`permissions.rs`）与本地配置文件在所有远程模式下保持一致，不需要重装或隔离整套前端。

| 模块 | 行数 | 职责 | 关键现状与观察 |
| --- | ---: | --- | --- |
| `remote_server.rs` | 233 | 共享 Linux `code-server` 载荷下载与 commit 锁定缓存 | 支持 `linux-x64` / `linux-arm64` 双架构与独立下载互斥锁（`download_x64` / `download_arm64`）；原子写入 sidecar JSON 并自动清理旧 commit；支持环境变量离线覆盖（`VSCODE_LINUX_SERVER_TAR_X64`、`VSCODE_LINUX_SERVER_TAR_ARM64` 及仅限 x64 的旧变量 `VSCODE_LINUX_SERVER_TAR` / `VSCODE_WSL_SERVER_TAR`）。 |
| `remote_proxy.rs` | 539 | 共享回环 HTTP/1.1 + WebSocket 升级代理 | 提供固定上游 `start()`（WSL 使用）和动态上游 `start_dynamic()`（SSH / Docker 使用）；动态模式下上游端口置 `0` 时返回 `503` 防止浏览器重试打爆退避；内置 `drain_stderr`、`log_tail`、`hide_window_tokio`、`run_probe_stdout`。 |
| `wsl.rs` | 962 | WSL2 远程后端 | 通过 `wsl.exe -d <distro> -e` 免联网注入载荷并启动 `code-server`；**缺少自动重连/supervisor**。 |
| `ssh.rs` | 3,106 | Windows OpenSSH 远程后端 | 支持 `~/.ssh/config`（含 `Include`）、`SSH_ASKPASS` 交互认证、两级断线自愈与用户端口转发；**硬编码 `System32\OpenSSH\ssh.exe`**、**无多路复用**、**重连仅限 `BatchMode=yes`**。 |
| `docker.rs` | 1,807 | Attach Docker 容器后端 | 通过 `docker exec` 注入载荷与启动 `code-server`；**每个 TCP 连接起一个 `docker exec node` 子进程桥接**，无多路复用、无断线重连 supervisor。 |
| `devcontainer.rs` | 5,583 | Dev Containers 完整编排 | 支持 `image`/`Dockerfile`/`dockerComposeFile`、`features`（OCI 含私有凭据 helper + 本地）、全阶段 lifecycle hooks、`waitFor`、`shutdownAction`、`portsAttributes`、安全 `~/.gitconfig` 同步；对 Compose bind mount 与 `runArgs` 有严格安全限制。 |
| `conpty.rs` | 1,164 | 本地原生 Windows ConPTY 终端 | 仅服务本地窗口（`/terminal/ws`），上限 16 个会话，绑定 kill-on-close JobObject，支持 `pwsh`/`powershell`/`cmd`/`git-bash` 与自定义 `local-terminal-profiles.json`。远程终端走远端 `code-server` ptyHost。 |
| `terminal.rs` | 96 | 本地 Node `terminal-host.cjs` 桥接 | 供 Workbench 本地终端转发使用，受限于 `MAX_REPLY = 16 MiB`。 |
| `vsda.rs` | 119 | 官方 VSDA 签名/校验辅助进程封装 | 严格 16 KiB 帧上限与超时保护，`kill_on_drop(true)`。 |
| `relay.rs` | 59 | 扩展宿主二进制帧 WS ↔ 命名管道中继 | 极简双向拷贝，依赖 `eh_frame::HEADER_LEN` / `MAX_PAYLOAD`。 |
| `permissions.rs` | 281 | WebView2 权限策略 | 仅信任 Workbench 同源 `origin`，子域名 webview 一律拒绝敏感权限，支持 `VSCODE_WEBVIEW2_PERMISSIONS` 覆盖。 |
| `workspace.rs` | 415 | 本地 `.code-workspace` 解析 | 支持 JSONC；明确跳过 UNC 路径与非 `file://` URI。 |
| `app/cli_setup.rs` | 1,281 | CLI/URL/协议与 `--status` 诊断 | 统一分发 `wsl`/`ssh`/`container` URL；`--status` 仅检查 `wsl.exe`/`ssh.exe`/`docker.exe` 是否在 `PATH` 中，不探测版本或守护进程状态。 |

### 跨模块一致性缺口：远端安装目录不统一

三套 Linux 后端各自维护了不同的远端安装路径与运行文件命名，导致同一台主机/容器或共享目录无法复用，也增加了排错与清理成本：

- `wsl.rs:540`：`$HOME/.native-vscode-server/bin/{commit}/bin/code-server`（无架构后缀），token 固定为 `$HOME/.native-vscode-server/tokens/token-{host_pid}`。
- `ssh.rs:1628`：`$HOME/.native-vscode-server/bin/{commit}-{arch}/bin/code-server`，pid/token/log 按随机 `token_name` 分目录存放。
- `docker.rs:1211`：`$HOME/.vscode-server-native/{commit}-{arch}/bin/code-server`（根目录名完全不同），pid/token/log 以隐藏点文件存放。

---

## 2. 分链路现状审计（v0.12.1）

### 2.1 WSL（`wsl.rs`）

- **发现与引导**：
  - `list_distros()`（`wsl.rs:296`）执行 `wsl.exe --list --quiet` 并兼容 UTF-16LE / UTF-8 输出解码（`decode_wsl_output`）。
  - **缺口**：不读取发行版的默认标记、WSL 版本（WSL 1 vs WSL 2）或运行状态（Running/Stopped），也未探测目标发行版是否为 musl/Alpine（glibc 缺失会导致 `code-server` 失败）。
  - 载荷通过 `wsl.exe -d <distro> -e sh -c` 从 stdin 流式解压（`install_server`，`wsl.rs:551`），**发行版内部无需外网**，显著优于官方 VS Code 偶尔在 WSL 内下载失败的问题。
  - 启动超时 `START_TIMEOUT = 30s`（`wsl.rs:25`）。
- **连接韧性**：
  - 使用固定端口的 `remote_proxy::start()`（`wsl.rs:407`），**没有 `supervisor_task`、心跳或自动重连**。
  - `session_alive()`（`wsl.rs:515`）仅在下次 `ensure_session()` 或 `distro_for_authority()` 被调用时被动检查 `proxy_task` 与 `child.try_wait()`。若休眠唤醒后 WSL VM 重启或 `wsl.exe` 意外退出，当前窗口不会主动恢复。
- **端口转发与文件系统**：
  - `detect_listening_ports()`（`wsl.rs:482`）复用 `ssh::parse_proc_net_tcp_listening()` 探测 `/proc/net/tcp{,6}` 中 `>= 1024` 的监听端口，依赖 WSL2 自带的 localhost 转发；无主动端口转发管理接口。
  - 已提供双向路径转换 `windows_path_to_wsl()` / `wsl_mnt_path_to_windows()`（`wsl.rs:204-277`），但对打开 `/mnt/<drive>/...` 路径时的 **9P 跨文件系统性能劣化**尚无主动提示或一键迁入 WSL 原生文件系统引导。
- **错误诊断**：
  - `list_distros()` 失败仅返回 `"wsl.exe --list failed (is WSL installed?)"`（`wsl.rs:304`），未附带 stderr，也不区分未启用 WSL 功能、LxssManager 服务异常或发行版未初始化。

### 2.2 SSH（`ssh.rs`）

- **发现、配置与认证**：
  - `list_config_hosts()`（`ssh.rs:188`）解析 `%USERPROFILE%\.ssh\config`，支持 `Include`（递归上限 8、`*`/`?` glob、带 `#` 的引号路径、循环检测）。
  - `parse_add_host_command()`（`ssh.rs:232`）支持 `-p`、`-i`、`-J`（`ProxyJump`）、`-l`，写入前校验 reparse point 与 512 KiB 上限；但 `remove_config_host()`（`ssh.rs:535`）仅修改主 `config`，无法移除 `Include` 文件中的条目。
  - `read_default_ssh_public_key()`（`ssh.rs:584`）按顺序读取 `id_ed25519.pub`、`id_ecdsa.pub`、`id_rsa.pub`。
  - **缺口 1**：`ssh_exe()`（`ssh.rs:876`）硬编码 `%SystemRoot%\System32\OpenSSH\ssh.exe`，无法回退到 `PATH` 中的 Git OpenSSH 或 Scoop/自装新版 OpenSSH（在老版 Windows 10 或企业禁用系统 OpenSSH 场景会直接失败）。
  - **缺口 2**：`ssh_interactive_command()`（`ssh.rs:982`）将 `SSH_ASKPASS` 指向 `native-vscode.exe` 自身（`NATIVE_VSCODE_SSH_ASKPASS_MODE=1`）；主机指纹确认用原生 Win32 `MessageBoxW`，但密码/私钥口令/2FA 弹窗通过启动 **PowerShell WinForms** 实现（`prompt_secret_input`，`ssh.rs:1070-1135`），冷启动延迟明显（通常数百毫秒至 1 秒以上），且视觉割裂、缺少内联错误上下文（例如第几次密码重试）。
  - **平台限制**：`parse_probe()`（`ssh.rs:1633`）仅支持 `Linux x86_64` 与 `Linux aarch64`/`arm64`。
- **引导与连接韧性（三者中最强，但有关键盲区）**：
  - 载荷同样通过 `ssh` stdin 流式推送（`INSTALL_TIMEOUT = 120s`），**目标服务器无需公网**。
  - `RemoteServerStarter`（`ssh.rs:1868`）通过 `nohup` 分离远端 `code-server` 并配合 120s watchdog 与 stdin `ok` 确认握手，确保隧道建立失败时即使在无复用的 2FA 主机上也能清理残留进程。
  - 隧道启用 `ServerAliveInterval=10`、`ServerAliveCountMax=2`（`TUNNEL_SSH_ARGS`，`ssh.rs:61-66`），可在约 20 秒内探测断连。
  - `spawn_tunnel_supervisor()`（`ssh.rs:2416`）实现两级恢复（指数退避 `1/2/4/8/15s`，最多 `12` 次）：Level 1 重建 `ssh -N -L` 并用 `GET /version` 探活（`tunnel_reports_http`）；Level 2 在确认远端进程死亡后复用同一 token 重启 `code-server`。
  - **关键盲区**：`try_reconnect_tunnel()`（`ssh.rs:2398`）调用 `start_tunnel(..., false)`（强制 `BatchMode=yes`）。因此**使用密码、2FA 或未加载进 `ssh-agent` 的带口令私钥的主机，在休眠唤醒或网络抖动后无法自动重连**。
  - **无连接多路复用**：每次 `probe`、启动 server、主隧道、用户端口转发（`start_user_forward`）和 `detect_listening_ports()` 都会拉起独立的 `ssh.exe` 进程并重新握手；且用户请求的端口转发（`UserForward`）**不受 supervisor 保护**，断连后不会自动恢复。
- **端口转发**：
  - 支持 `forward_port` / `list_forwards` / `stop_forward` / `detect_listening_ports`，端口占用时可自动回退到随机本地端口。

### 2.3 Docker 容器直连（`docker.rs`）

- **发现与生命周期**：
  - 支持 `list_running_containers` / `list_all_containers` / `start_container` / `stop_container` / `remove_container` / `container_logs`（按 RFC3339 时间戳合并 stdout/stderr，上限 2 MiB）。
  - `ensure_session()`（`docker.rs:1038`）会自动启动已停止的容器（`ensure_container_running`）。
  - 依赖 bare `"docker"` 命令（`Command::new("docker")`），缺少 `docker context` 诊断与 Docker Desktop / WSL 原生 Docker Engine 冲突检测。
- **核心性能与稳定性瓶颈（TCP 桥接）**：
  - `spawn_container_tcp_bridge()` / `relay_connection()`（`docker.rs:1464-1595`）对**每一个进入本地代理端口的 TCP 连接**，都会重新拉起一个 `docker exec -i <container> <node_path> -e <bridge_script>` 子进程。
  - 该实现有三个显著副作用：
    1. **高开销/高延迟**：高频 HTTP 请求、资源加载与多路端口转发都会触发大量进程创建与 `docker exec` 握手。
    2. **单连接失败连坐整个会话**：任意一次 `relay_connection` 异常退出，都会执行 `alive.store(false, Ordering::Relaxed)`（`docker.rs:1502`），直接判定整个容器会话已死。
    3. **静默丢弃错误**：relay 子进程设置 `stderr(Stdio::null())`（`docker.rs:1533`），排查容器内连接中断时缺乏日志。
- **连接韧性**：
  - `ensure_session()`（`docker.rs:1086-1091`）向 `remote_proxy::start_dynamic()` 传入 `unreachable = None`，且**没有 supervisor 重连循环**。容器重启或 Docker Desktop 休眠恢复后无法自愈。

### 2.4 Dev Containers（`devcontainer.rs`）

- **已具备的能力（超出“基础原型”水准）**：
  - 完整解析 `.devcontainer/devcontainer.json` 与 `.devcontainer.json`（JSONC），支持 `image`、`build.dockerfile`、`dockerComposeFile` + `runServices`。
  - 支持 OCI 与本地相对路径 `features`（含私有镜像源凭据 helper、`installsAfter` 拓扑排序与 Compose override YAML 生成）。
  - 支持完整生命周期钩子（`initializeCommand`、`onCreateCommand`、`updateContentCommand`、`postCreateCommand`、`postStartCommand`、`postAttachCommand`）、`waitFor` 异步后台执行、`shutdownAction` 多窗口引用计数清理、`portsAttributes` / `otherPortsAttributes`、`${localEnv:...}` 展开、非破坏性 `~/.gitconfig` 同步与 `SSH_AUTH_SOCK` 透传。
  - 通过 `reopen_in_container_with_callbacks` 实时流式输出阶段进度与容器日志到 OutputChannel。
- **与现实仓库的摩擦点**：
  - `validate_compose_config_json()`（`devcontainer.rs:2690-2728`）严禁 Compose 出现任何指向工作区目录（`canonical_ws`）之外的 bind mount（且拒绝 `~` 与 `$`），这会拦截真实项目中常见的 `~/.ssh`、`~/.cargo`、`~/.m2`、共享父目录等挂载。
  - `is_blocked_run_arg()`（`devcontainer.rs:518-536`）拦截 `--name`、`--label`、`-l`、`--env-file`、`--mount`、`-v`、`--volume`、`-w`、`--workdir`、`--rm`、`-d`、`--detach`、`--entrypoint`。
  - **不支持 WSL 承载的 Dev Container**（只调用宿主 `docker` CLI 与 Windows 路径 bind mount），也没有针对 Windows NTFS 挂载性能差的主动检测与引导。
  - **不支持 SSH 远端 Dev Container**。

### 2.5 错误诊断与用户可见反馈

- 在 `workbench_http.rs:595-680` 中，WSL / SSH / Docker 三条路径的 `ensure_session` 错误均以裸 `String` 包装进 `WslPageError::Server(String)` 返回。
- 缺少**结构化错误分类**（如：未安装 CLI / 守护进程未启动 / 认证失败 / 主机指纹变更 / 远端架构不支持 / 远端缺少 glibc / Compose 挂载策略拒绝 / 超时）与可执行的一键修复动作。
- `native-vscode --status`（`app/cli_setup.rs:1005-1009`）目前仅输出 `wsl.exe`/`ssh.exe`/`docker.exe` 是否在 `PATH` 中，不展示版本号、默认发行版、Docker daemon 连通性或 `ssh-agent` 状态。

---

## 3. 对照官方 VS Code Remote（Windows）高频痛点

结合官方文档与社区反馈（[Developing in WSL](https://code.visualstudio.com/docs/remote/wsl)、[Remote Development Tips and Tricks](https://code.visualstudio.com/docs/remote/troubleshooting)、[Microsoft Dev Community: Dev Containers on Windows](https://techcommunity.microsoft.com/blog/azuredevcommunityblog/dev-containers-for-net-in-vs-code-a-beginner%E2%80%91friendly-guide-that-actually-works/4507785)），Windows 用户的高频痛点如下：

| 官方痛点 | 影响场景 | `native-vscode` 当前优势 | `native-vscode` 当前短板 |
| --- | --- | --- | --- |
| **远端服务器反复下载 / 代理不一致 / 无外网失败** | WSL / SSH / Docker | 宿主一次下载 commit 锁定载荷，通过 stdin 流式注入远端，**远端无需联网**。 | 三套后端远端目录命名不一致；缺 `wsl` 缺失 glibc/Alpine 友好诊断。 |
| **跨文件系统 I/O 与 file watcher 性能差** | WSL (`/mnt/c`), Dev Containers (Windows NTFS bind mount) | 宿主已实现双向路径转换 `windows_path_to_wsl` / `wsl_mnt_path_to_windows`。 | 缺少 `/mnt/*` 与 NTFS bind mount 的主动性能告警及一键迁入 WSL 原生路径引导；Dev Containers 暂不支持直接跑在 WSL 中。 |
| **休眠唤醒 / 网络切换后断连且卡死** | SSH / WSL / Docker | SSH 已有 `ServerAlive` + 两级自动重连 supervisor + `503` 防雪崩代理。 | **WSL 和 Docker 无自动重连**；SSH 重连强制 `BatchMode=yes`（密码/2FA/口令私钥无法自愈）；用户端口转发断连不重连。 |
| **SSH `ProxyJump` / `Include` / 多连接认证弹窗轰炸** | SSH | 已解析 `Include`（含 glob），支持 `ProxyJump` 配置写入，内置 `SSH_ASKPASS`。 | 未做连接复用（无 ControlMaster 替代或单连接多路复用），密码/2FA 主机反复弹 PowerShell WinForms；`ssh_exe()` 硬编码系统路径。 |
| **Docker Desktop vs WSL Engine 冲突与报错晦涩** | Dev Containers / Docker | 已支持停止容器自动拉起、实时流式日志和 Compose override features。 | 每 TCP 连接拉起一个 `docker exec node` 子进程；未检测 Docker context / daemon 异常；错误为无结构字符串。 |
| **安全边界导致真实 Compose 项目跑不起来** | Dev Containers | 默认安全模型清晰，防挂载逃逸与凭据泄露。 | 对工作区外只读/缓存挂载一刀切拒绝，缺少明确诊断与按需授权提示。 |

---

## 4. 差异化突破点清单（按 ROI 排序）

### 首批清晰机会（高 ROI、边界明确、可独立交付）

| 优先级 | 突破点 | 价值与目标 | 涉及代码路径 |
| :---: | --- | --- | --- |
| **P0** | **统一远程错误诊断模型 + `--status` 深度健康探测** | 将裸字符串错误升级为结构化诊断（原因分类 + 原始 stderr 尾部 + 一键修复动作），并在 `--status` 中补充 WSL 发行版/版本、OpenSSH 路径与版本、Docker context 与 daemon 连通性。让“连不上”从猜日志变成秒定位。 | `workbench_http.rs:595-680`、`app/cli_setup.rs:969-1029`、`wsl.rs:296-313`、`docker.rs:380-460` |
| **P1** | **Docker TCP 桥接去每连接 `docker exec` + 容器断线自愈** | 移除 `relay_connection` 单次失败连坐整个会话的 `alive=false` 问题、保留 stderr 尾部；中短期引入轻量化多路复用桥接（如单长连接 `docker exec` 复用多路流）并接入 `remote_proxy::start_dynamic` supervisor，显著降低容器内请求延迟与进程开销。 | `docker.rs:1086-1126`、`docker.rs:1464-1595`、`remote_proxy.rs:51-100` |
| **P1** | **WSL 接入 `remote_proxy::start_dynamic` 与自动重连 supervisor** | 将 WSL 从固定端口 `start()` 迁移到带探活与退避重连的 `start_dynamic()`，解决休眠唤醒/WSL 重启后窗口僵死问题；同时补充 WSL 版本/运行状态探测。 | `wsl.rs:406-449`、`wsl.rs:502-524`、`remote_proxy.rs:51-100` |
| **P2** | **SSH 体验打磨：`ssh.exe` 回退发现 + 原生 Win32 口令弹窗 + 交互式重连策略** | `ssh_exe()` 增加 `PATH`（Git OpenSSH / Scoop）回退；用原生 Win32 密码框替换 PowerShell WinForms（消除 500ms-1.5s 弹窗冷启动）；允许用户对非 `BatchMode` 主机按需触发带 `SSH_ASKPASS` 的重连；用户端口转发接入 supervisor 恢复。 | `ssh.rs:876-886`、`ssh.rs:1069-1135`、`ssh.rs:1283-1347`、`ssh.rs:2398-2564` |
| **P2** | **统一三套后端远端 `code-server` 安装目录与清理约定** | 统一 `wsl.rs`、`ssh.rs`、`docker.rs` 为 `$HOME/.native-vscode-server/bin/{commit}-{arch}` 与统一的 `tokens/logs/pids` 布局，避免同一环境重复安装、方便排错与回收。 | `wsl.rs:540,609`、`ssh.rs:1628,2033-2035`、`docker.rs:1211,1340-1341` |
| **P3** | **跨文件系统性能护栏（`/mnt/<drive>` 与 NTFS bind mount 提醒）** | 打开 `/mnt/*` 或在 Windows 宿主路径启动 Linux Dev Container 时，给出轻量非阻塞提示（及“在 WSL 中打开 / 迁移指引”），直接规避 Windows 上最常见的慢速陷阱。 | `wsl.rs:204-277`、`devcontainer.rs:3442-3495` |

### 适合继续留在迷雾区的事项（高复杂度 / 需前置决策）

- **SSH 单连接多路复用（Windows 替代 ControlMaster）**：Windows OpenSSH 长期对 Unix domain socket ControlMaster 支持受限，若在 Rust 宿主层自研或引入 `russh` 替换 `ssh.exe` 会大幅改变安全审计面与 `~/.ssh/config` 兼容性，需独立架构评审。
- **复杂多容器 Dev Container 生态扩展**：包括工作区外 bind mount / `runArgs` 的细粒度安全授权 UI、SSH 远端 Dev Container（远程 Docker daemon）、WSL 内嵌 Dev Container 自动路由。
- **Dev Tunnels / 无公网穿透隧道**：涉及外部中继服务、账号鉴权与安全合规边界，不属于本地原生宿主近期低成本突破口。
- **非 Linux SSH 目标（Windows / macOS 远端 `code-server`）**：受限于 `LinuxServerCache` 载荷分发与平台脚本差异。

---

## 5. 一手参考与证据出处

- 本地仓库源码（`ACGNnsj/vscode-webview2` @ `a2288ce`）：
  - `native-vscode/src-host/src/remote_server.rs`
  - `native-vscode/src-host/src/remote_proxy.rs`
  - `native-vscode/src-host/src/wsl.rs`
  - `native-vscode/src-host/src/ssh.rs`
  - `native-vscode/src-host/src/docker.rs`
  - `native-vscode/src-host/src/devcontainer.rs`
  - `native-vscode/src-host/src/conpty.rs`
  - `native-vscode/src-host/src/terminal.rs`
  - `native-vscode/src-host/src/vsda.rs`
  - `native-vscode/src-host/src/relay.rs`
  - `native-vscode/src-host/src/permissions.rs`
  - `native-vscode/src-host/src/workspace.rs`
  - `native-vscode/src-host/src/app/cli_setup.rs`
  - `native-vscode/src-host/src/workbench_http.rs`
  - `CHANGELOG.md`（`v0.7.0`–`v0.12.1`）
  - `docs/acceptance-checklist.md`（注：第 73 行关于 `--wait` 与 connect-only `--remote` 被拒绝的描述滞后于 `v0.11.0` 变更日志）
- 官方与社区资料：
  - [Developing in WSL — Visual Studio Code](https://code.visualstudio.com/docs/remote/wsl)
  - [Remote Development Tips and Tricks — Visual Studio Code](https://code.visualstudio.com/docs/remote/troubleshooting)
  - [Dev Containers for .NET in VS Code (Windows / WSL / Docker Desktop) — Microsoft Tech Community](https://techcommunity.microsoft.com/blog/azuredevcommunityblog/dev-containers-for-net-in-vs-code-a-beginner%E2%80%91friendly-guide-that-actually-works/4507785)
  - [microsoft/vscode-remote-release#1722 (ProxyJump)](https://github.com/microsoft/vscode-remote-release/issues/1722?timeline_page=1)

---

UNVERIFIED / GAPS: 未在真实 Windows 宿主（WSL2 / Windows OpenSSH / Docker Desktop）上运行端到端延迟与休眠唤醒实测；PowerShell WinForms 弹窗耗时为基于 Windows 经验的定性判断，未采集实机基准；`native-vscode/src-host/src/workbench_http.rs` 以外的 JS 前端 UI 层（如状态栏与重连按钮文案）未做逐行审计。
