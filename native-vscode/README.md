# native-vscode — Windows MVP

[阶段一规格 #8](https://github.com/ACGNnsj/vscode-webview2/issues/8) · [探索地图 #1](https://github.com/ACGNnsj/vscode-webview2/issues/1)

Rust/wry 启动官方 Web Workbench，校验 Workbench 签名并按需拉起官方 Node Extension Host。工作区读写走 WebView2 原生文件通道；超过 64 KiB 的读取走只读 SharedBuffer，单文件上限 64 MiB。

## 启动

准备 Windows WebView2 Runtime、Rust 工具链和以下目录。Web 与 Windows x64 Server 都使用 VS Code commit `69047191fc427f2f92828279aae1d90d8eeda7ab`。

- `VSCODE_VENDOR/vscode-web`：官方 Web 构建（含 VSDA WASM）。
- `VSCODE_VENDOR/vscode-server`：官方 Server 解包目录（含 `node.exe` 和原生 VSDA）。
- `VSCODE_VENDOR/extensions/prettier-vscode/extension`：下文安装的 Prettier。
- `VSCODE_REFERENCE`：已构建的 `reference/vscode-test-web`（含 `out/server/main.js` 和项目依赖）。

PowerShell，从仓库根目录执行：

```powershell
$env:VSCODE_VENDOR = (Resolve-Path native-vscode/vendor).Path
$env:VSCODE_REFERENCE = (Resolve-Path reference/vscode-test-web).Path
$env:VSCODE_WORKSPACE = (Resolve-Path native-vscode/demo-workspace).Path
cargo run --locked --manifest-path native-vscode/src-host/Cargo.toml
```

## 安装本地 Prettier VSIX

使用官方 Server CLI 安装到专用目录，不修改 VS Code 的用户扩展。安装后将安装目录迁入 MVP 固定槽位；已有安装不覆盖。

```powershell
$vsix = (Resolve-Path ./prettier.vsix).Path
$vendor = $env:VSCODE_VENDOR
$slot = Join-Path $vendor extensions/prettier-vscode/extension
if (Test-Path $slot) { throw "Prettier slot already exists: $slot" }
$stage = Join-Path $vendor (".prettier-stage-" + [guid]::NewGuid())
& "$vendor/vscode-server/node.exe" "$vendor/vscode-server/out/server-main.js" --install-extension $vsix --server-data-dir "$stage/server" --extensions-dir "$stage/extensions" --do-not-include-pack-dependencies
if ($LASTEXITCODE) { throw "VSIX install failed: $LASTEXITCODE" }
$installed = @(Get-ChildItem "$stage/extensions" -Directory -Filter "esbenp.prettier-vscode-*")
if ($installed.Count -ne 1) { throw "Expected one installed Prettier extension" }
New-Item -ItemType Directory -Force (Split-Path $slot) | Out-Null
Move-Item -LiteralPath $installed[0].FullName -Destination $slot
```

在编辑器打开 `test.js`，用 `Shift+Alt+F` 选择 Prettier 格式化、`Ctrl+S` 保存。保存以原子替换保护原内容；MVP 未承诺保留 NTFS ADS、硬链接或原文件的显式 ACL，请只用于普通工作区文件。MVP 不提供市场、通用扩展管理、工作区外文件打开、多窗口拖拽或大文件秒开；工作区里已有的文件可从资源管理器拖入，编辑器标签仍走 Workbench 原生拖拽。

## 验收

- Rust：配置上述 vendor/reference 后运行 `cargo test --locked --manifest-path native-vscode/src-host/Cargo.toml -- --include-ignored`。
- JS 协议和静态服务：用随 Server 附带的 `node.exe` 运行 `scripts/test-native-io.cjs` 与 `scripts/test-serve-web.cjs`（后者参数为 vendor、reference）。
- 真机：用 `scripts/test-native-workbench.cjs prepare` 创建一次性工作区，以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主，再分别运行 `format`、`drop`、`tabs`、`large`。测试会修改 fixture；`dirty-close` 模式另需 `VSCODE_HOST_PID`，验证 WebView2 卸载可以取消。

调试端口只用于验收，正常启动不要设置。测试目录必须可写；受限环境可将 `TEMP` 和 `TMP` 指向自己的测试目录。
