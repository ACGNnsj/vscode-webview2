# native-vscode — Windows MVP

[阶段一规格 #8](https://github.com/ACGNnsj/vscode-webview2/issues/8) · [探索地图 #1](https://github.com/ACGNnsj/vscode-webview2/issues/1)

Rust/wry 启动官方 Web Workbench，校验 Workbench 签名并按需拉起官方 Node Extension Host。工作区读写走 WebView2 原生文件通道；超过 64 KiB 的读取走只读 SharedBuffer，单文件上限 64 MiB。

## 启动

准备 Windows WebView2 Runtime、Rust 工具链和以下目录。Web 与 Windows x64 Server 都使用 VS Code commit `69047191fc427f2f92828279aae1d90d8eeda7ab`。

- `VSCODE_VENDOR/vscode-web`：官方 Web 构建（含 VSDA WASM）。
- `VSCODE_VENDOR/vscode-server`：官方 Server 解包目录（含 `node.exe` 和原生 VSDA）。
- `VSCODE_REFERENCE`：已构建的 `reference/vscode-test-web`（含 `out/server/main.js` 和项目依赖）。

PowerShell，从仓库根目录执行：

```powershell
$env:VSCODE_VENDOR = (Resolve-Path native-vscode/vendor).Path
$env:VSCODE_REFERENCE = (Resolve-Path reference/vscode-test-web).Path
$env:VSCODE_WORKSPACE = (Resolve-Path native-vscode/demo-workspace).Path
cargo run --locked --manifest-path native-vscode/src-host/Cargo.toml
```

## 插件管理

扩展页直接使用官方构建中的 Marketplace 配置。可搜索、安装、选择历史版本和卸载；Rust 通过官方 Server CLI 写入 vendor 同级的专用 `.srv-data/rust-host/extensions` 目录，工作区扩展在官方 Node Extension Host 中运行。首次安装保留 Workbench 的发布者确认。空扩展目录可以启动，旧固定 Prettier 槽位不再参与扫描。

离线 VSIX 也使用同一个官方安装索引；在宿主关闭后执行：

```powershell
$vsix = (Resolve-Path ./prettier.vsix).Path
$vendor = $env:VSCODE_VENDOR
$state = Join-Path (Split-Path $vendor) .srv-data/rust-host
& "$vendor/vscode-server/node.exe" "$vendor/vscode-server/out/server-main.js" --install-extension $vsix --server-data-dir "$state/extension-server" --extensions-dir "$state/extensions"
if ($LASTEXITCODE) { throw "VSIX install failed: $LASTEXITCODE" }
```

在编辑器打开 `test.js`，用 `Shift+Alt+F` 选择 Prettier 格式化、`Ctrl+S` 保存。保存以原子替换保护原内容；MVP 未承诺保留 NTFS ADS、硬链接或原文件的显式 ACL，请只用于普通工作区文件。MVP 仅支持默认扩展配置文件，不提供工作区外文件打开、多窗口拖拽或大文件秒开；工作区里已有的文件可从资源管理器拖入，编辑器标签仍走 Workbench 原生拖拽。

本轮真机验证了 Prettier 12.4.0 安装/卸载、12.3.0 历史版本切换及格式化保存，ESLint 3.0.34 安装共存。ESLint 的 manifest 明确不支持虚拟工作区，因此安装成功不代表它能在当前工作区启用；十个常用插件的冒烟覆盖商店查询，未覆盖各自的语言服务器或调试器。

## 验收

- Rust：配置上述 vendor/reference 后运行 `cargo test --locked --manifest-path native-vscode/src-host/Cargo.toml -- --include-ignored`。
- JS 协议和静态服务：用随 Server 附带的 `node.exe` 运行 `scripts/test-native-io.cjs` 与 `scripts/test-serve-web.cjs`（后者参数为 vendor、reference）。
- 插件真机：设置 `VSCODE_EXTENSION_INDEX` 为专用目录的 `extensions/extensions.json`，运行 `scripts/test-native-extensions.cjs smoke` 检查十个常用插件的商店查询；`install`、`uninstall` 加扩展 ID，`version` 另加版本号，验证官方索引与 UI 一致。搜索可用不代表语言服务器、调试器等外部工具已安装或在虚拟工作区兼容。
- 真机：用 `scripts/test-native-workbench.cjs prepare` 创建一次性工作区，以 `VSCODE_WEBVIEW2_DEBUG_PORT=9227` 启动宿主，再分别运行 `format`、`drop`、`tabs`、`large`。测试会修改 fixture；`dirty-close` 模式另需 `VSCODE_HOST_PID`，验证 WebView2 卸载可以取消。

调试端口只用于验收，正常启动不要设置。测试目录必须可写；受限环境可将 `TEMP` 和 `TMP` 指向自己的测试目录。
