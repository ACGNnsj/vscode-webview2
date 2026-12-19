# Microsoft payload 许可取证与结论（vscode-webview2）

取证日期：2026-12-04；复核：2026-12-20（VS Code 1.151.1）。关联票：#24（已于 2026-12-06 关闭：OSS-only 路线获批；关闭不等于公开发布授权）。
本文是工程取证记录，不是法律意见。结论：**走 OSS-only 路线**——server 与 Node 全部由固定 commit 的开源源码自行构建，VSDA 彻底移除，桥接握手退化为 native connection token；自建产物已替换官方预编译包并复测通过，公开发布仍需用户明确批准（见 §7）。

## 1. Payload 盘点

| payload | 现状来源 | 许可 | 能否随包再分发 |
|---|---|---|---|
| Web 前端产物（`vendor/vscode-web`） | 我们自建：microsoft/vscode 源码 commit `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d` | MIT | 可 |
| `vendor/vscode-server`（server + node.exe） | 自建：源码 commit `5333c1dd678257d8b3d71cbd683e0923ad2d3d0d` 的 `gulp vscode-reh-win32-x64` 产物 + Node.js 24.22.3（见下表 Node 行） | MIT（源码）+ Node 官方许可 | 可（旧方案的官方预编译 zip 已弃用，见 §2） |
| `vsda` 1.4.4（server 内原生 addon + web wasm） | 只存在于官方 server 包；`github.com/microsoft/vsda` 对公开 API 返回 404 | 包内无 LICENSE、`package.json` 无 `license` 字段 | 否；公开来源不可得、不可自建；OSS 路线已彻底移除（§3） |
| `vscode-test-web`（静态服务与 fs provider 参考实现） | 我们自建，参考 commit `26b5cb1825f3168638e1d34e169cfcfdd7274b50` | MIT | 可 |
| ripgrep / node-pty / native-watchdog 等 server 依赖 | 上游 `remote/package.json` 公开依赖 | 上游依赖各自许可 | 可（随 ThirdPartyNotices） |
| Node.js 24.22.3 win-x64 | 官方发行版 `https://nodejs.org/dist/v24.22.3/node-v24.22.3-win-x64.zip`，sha256 `e612af99f626ab415ea225af6bce5c971feb448cb5cae250bb1c3fa50c5f7d9f` | Node 官方许可 | 可 |

我们自建部分的许可原文：`.scratch/native-build/src-build/LICENSE.txt:1-3`（`MIT License, Copyright (c) 2015 - present Microsoft Corporation`）、`.scratch/native-build/vscode-test-web-26b5cb18/LICENSE:1-3`（同为 MIT）。

## 2. 官方 server 许可的禁止条款（原文）

`native-vscode/vendor/vscode-server/LICENSE`（`vendor/` 不入 Git，见 `.gitignore:27`）：

- `:1-2` 标题 `MICROSOFT PRE-RELEASE SOFTWARE LICENSE TERMS / MICROSOFT VISUAL STUDIO CODE REMOTE DEVELOPMENT EXTENSIONS`。
- `:9` `You may use a copy of the software with each validly licensed copy of Microsoft Visual Studio Code`，使用场景限定为自有 Development Devices 上开发测试。
- `:26-32` SCOPE OF LICENSE 禁止清单，其中：
- `:31` `host, share, publish, rent or lease the software`
- `:32` `provide the software as a stand-alone or integrated offering or combine it with any of your applications for others to use`

`native-vscode/vendor/vscode-web/LICENSE` 与 server 版逐行一致。两条禁止项直接命中「把官方预编译 server 随可运行包公开发布」这一用法。

## 3. VSDA 取证结论

- 官方包内 `native-vscode/vendor/vscode-server/node_modules/vsda/package.json:2-3`（name vsda / version 1.4.4），`:14` homepage 指向 `github.com/Microsoft/vscode`，`:23-33` 脚本说明由 node-gyp / wasm-pack 自建——但仓库本身对公开 API 返回 404，包内也无任何 LICENSE 文件。
- npm 上的 `vsda@1.0.0`（ISC）是同名不同包，不能作为依据。
- 上游公开依赖里没有 vsda：`.scratch/native-build/src-build/remote/package.json` 与 `remote/pnpm-lock.yaml` 均无 vsda；上游只在 `build/gulpfile.vscode.ts:294` 写 `'node_modules/vsda/**', // retain copy of \`vsda\` in node_modules for internal use`，即微软内部构建注入。
- 上游 OSS 里 vsda 是可选 cargo feature：`cli/Cargo.toml:94` `vsda = []`，`cli/src/tunnels/challenge.rs:6-25` 提供 `#[cfg(not(feature = "vsda"))]` 的无 vsda 回退实现。→ **server 侧不依赖 vsda 也能构建**。
- 我们的 Web 端在缺 vsda 时已有回退：`native-vscode/src-host/src/workbench_html.rs:30` 把签名缝隙改写为 `async sign(o){try{return await this.signValue(o)}catch{}return globalThis.__nativeConnectionToken??o}`，`:20` 注释 `// ponytail: pinned 5333c1dd OSS signing fallback; reverify when updating VS Code.`；token 由 `native-vscode/src-host/src/main.rs:156` 注入页面。测试见 `native-vscode/src-host/tests/workbench_html.rs:134-140`。
- 唯一硬依赖在我们自己的 Rust 侧，已于 2026-12-04 拆除：`native-vscode/src-host/src/bridge_ws.rs:62-83` 的 `authenticate` 现在接受 `helper: Option<Command>`；`None` 时 sign 回复直接携带 native connection token，凭证校验为 `signature == connection_token || match session { Some(session) => session.verify(signature).await?, None => false }`，其余一律 PermissionDenied。`native-vscode/src-host/src/bridge.rs:70-74` 依据 `vendor/vscode-server/node_modules/vsda` 目录是否存在决定是否启动助手。回归测试 `native-vscode/src-host/tests/bridge_ws.rs::token_handshake_without_vsda`（非 ignored）覆盖正确 token 通过 / 错误签名与纯 challenge echo 被拒 / 非法 role 被拒；`cargo test --test bridge_ws` 2 passed、`cargo check --all-targets` 通过。官方 addon 用例（`tests/bridge_ws.rs::official_handshake_*`、`tests/vsda.rs::official_adapter_*`）在缺少 `vendor/vscode-server/node_modules/vsda` 时自动跳过（OSS 产物不含该目录）。

## 4. 上游确有可自建的 server 目标

- `.scratch/native-build/src-build/build/gulpfile.reh.ts:529-571`：`['reh','reh-web']` 分别产出 `vscode-reh-win32-x64` 与 `vscode-reh-web-win32-x64`；`:545` 复用 `node-${platform}-${arch}` 任务取 Node 运行时；`:551-553` win32 追加依赖修补。
- `.scratch/native-build/src-build/build/lib/esbuild.ts:19`：server target 的入口正是 `server-main`、`server-cli`、`bootstrap-fork`——即我们运行时需要的 `out/server-main.js`（装扩展 CLI）与 `out/bootstrap-fork.js`（extension host）。
- `.scratch/native-build/src-build/build/gulpfile.reh.ts:323-326` 生成 REH 侧 `product.json`，`:325` 注入 `json.commit = commit`（取自 `:42` 的 `getVersion(REPO_ROOT)`）；`:346`/`:384` 并入的是 `remote/LICENSE`（`allowEmpty: true`，server 第三方许可目录），**不是**源码根的 MIT `LICENSE.txt`。MIT `LICENSE.txt` 与 `ThirdPartyNotices.txt` 由 `native-vscode/scripts/build-native.cjs:242-243` 从源码根复制到产物根、`vendor/vscode-web` 与 `vendor/vscode-server`，项目自身 `LICENSE` 由 `:245` 复制为产物根 `LICENSE`。
- `.scratch/native-build/src-build/remote/package.json:5-12` 声明 Node `24.22.3`、`buildFromSource: true`、disturl `https://nodejs.org/dist`。
- 源码侧：`src/bootstrap-fork.ts`、`src/vs/server/node/server.main.ts` 等 21 个 `src/vs/server/node/*.ts` 全在公开仓库。

## 5. 我们的耦合点与替换方案

| 位置 | 现状 | OSS 路线改动 |
|---|---|---|
| `native-vscode/scripts/build-native.cjs:199-220` | （旧版）下载官方 server zip | 已改为从固定 commit 源码自建：`:199-200` checkout vscode 与 vscode-test-web，`:207` 校验 node.exe 摘要，`:213-214` 五个安装根统一 `--node-linker=hoisted --package-import-method=copy`，`:218` `gulp vscode-web-min`，`:220` `gulp vscode-reh-win32-x64`（`VSCODE_OSS_BUILD=1`） |
| `native-vscode/scripts/build-native.cjs` | （旧版）要求并拷贝 vsda web 资产 | 已删除：OSS web 产物不含 vsda，web 端回退到 native connection token（`workbench_html.rs` 补丁） |
| `native-vscode/scripts/serve-web.cjs:56-61` | 断言 vsda web 资产存在 | 已改为只断言 `package.json` 与 workbench bundle；静态版本取自 `vendor/vscode-server/product.json` 的 `commit` |
| `native-vscode/src-host/src/bridge.rs:70-74`、`bridge_ws.rs:62-110` | 原为 VSDA 助手硬依赖 | 已落地：助手改为可选（`vendor/vscode-server/node_modules/vsda` 不存在即不启动），缺失时只接受 native connection token |
| `native-vscode/src-host/src/extension_cli.rs:91-101`、`eh_pipe.rs:21,38`、`terminal.rs:31-32`、`service_data.rs:80-82`、`bridge.rs:42` | 用 server 的 node.exe / out/*.js / product.json | 路径与文件名保持不变，改由自建 server 目录提供 |

## 6. 风险与未验证项

- 自建 `vscode-reh-win32-x64` 已跑通桌面复测：`dist` 的 `vendor/vscode-server` 全部来自本次自建产物，宿主能起 workbench、读工作区、打开与保存文件、接收系统拖放、跟随外部改动并重载，页面无错误。扩展宿主（`bootstrap-fork.js --type=extensionHost`）随内置扩展一起启动（JSON 语言服务实际运行）。`--install-extension` 仍只覆盖本地 VSIX 路径：OSS 构建无扩展市场，市场安装无法在离线产物上验证。
- hoisted/isolated 门槛已实测通过：`build/lib/dependencies.ts:100-106` 在 hoisted 布局下要求 `modules.hoistedLocations` 存在且 `layoutLockfile.importers` 数量与 lockfile 一致，否则报 `pnpm installed ... with the hoisted linker ... Install it with the isolated linker.`。我们以 `--node-linker=hoisted --package-import-method=copy` 安装五个根（`extensions`、`extensions/copilot`、仓库根、`build`、`remote`，见 `build-native.cjs:213-214`），`gulp vscode-reh-win32-x64` 已跑通并产出 `node.exe`、`product.json`、`out/server-main.js`、`out/bootstrap-fork.js`、`out/nls.messages.json`（实测位于 `.scratch/native-build/vscode-reh-win32-x64/`）。
- 许可文件已在新 `dist` 上实测落盘并通过 `assertLayout`：根 `LICENSE`（1066 B）、`LICENSE.txt`（1109 B）、`ThirdPartyNotices.txt`（183203 B），`vendor/vscode-web` 与 `vendor/vscode-server` 各自带 `LICENSE.txt`；同一 `dist` 的桌面复测全部通过。
- 上游 OSS Web 产物里仍存在 `vsda` 引用（`out/vs/workbench/workbench.web.main.internal.js`、`out/vs/sessions/sessions.web.main.internal.js`）；workbench 缝隙已由 `workbench_html.rs` 补丁覆盖。桌面复测中页面无错误、`/static/build/node_modules/vsda/*` 全部 404，sessions 缝隙未触发（本产品不使用 VS Code Sessions / tunnels）。
- 任何法律判断（受限许可的具体适用、是否构成「集成产品」）仍需合格法律意见；本记录只做工程侧的可分发性判定。

## 7. 决策

选 #24 方向 2：**研究不依赖受限 server/VSDA 的替代实现再重定义发布范围**。路线已复测通过：(a) 自建 server 产物替换官方预编译包（`build-native.cjs` 完整跑通，`dist` 已重打包，桌面复测全绿），(b) VSDA 从链路中移除（Rust 助手可选、web 端走 native connection token，`dist` 内无 `vsda` 资产且相关 URL 均 404），(c) 随包携带 MIT 许可与 ThirdPartyNotices（新 `dist` 已校验落盘）。公开发布继续停止，只等 (d) 用户明确批准后再进入 RC / PR 合并 / tag / Release。
