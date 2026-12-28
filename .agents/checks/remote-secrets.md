---
files:
  - "native-vscode/src-host/src/**/*.rs"
  - "!native-vscode/src-host/src/native_io/tests.rs"
---

# 远程连接密钥不得进入进程参数或 host.log

WSL / SSH 远程窗口依赖几类密钥:code-server 的 connection token(`tkn=`、`connectionToken=`、`--connection-token-file` 的内容)、页面访问密钥 `wslKey=` / `sshKey=`,以及 askpass 收到的密码、口令和 2FA 码。持有其中任何一个,本机或远端的其他用户就能连上 code-server 或打开远程 Workbench。

## 要求

1. **密钥不得出现在子进程的命令行里。** `ssh.exe`、`wsl.exe`、远端 `sh -c` 的参数、`format!` 拼出来的远端脚本,都不能内嵌 token 或密码。远端的 `ps` / `/proc/<pid>/cmdline` 和本机进程列表对其他用户可见;`posix_quote` 只防解释,不防泄露。token 要通过 stdin 送入(远端用 `IFS= read -r tok` 读取),再以 `umask 077` 写进 token 文件,只把**文件路径**放进命令行。
2. **密钥不得写进持久化日志。** `host_log!` 会写到 `.srv-data/logs/host.log` 并长期保留。`host_log::sanitize` 只脱敏 `SENSITIVE_KEYS` 列出的四个键,因此:
   - 来自页面或外部的 URL(`window:open-external`、新窗口拒绝、跳转地址等)要先经 `host_log::loggable_url` 去掉 query 和 fragment,不能整条记录;
   - 新增的承载密钥的查询键或字段,要同时加入 `SENSITIVE_KEYS`,并在 `host_log.rs` 的测试里覆盖;
   - token、askpass 输入、ssh 认证内容不得以变量形式直接拼进日志或返回给页面的错误信息。

违反任一条即视为问题:新代码把上述值放进 `Command` 参数或远端脚本字符串,把整条外部 URL 或含密钥的字符串直接交给 `host_log!` / `eprintln!`,或新增携带密钥的键但没加入 `SENSITIVE_KEYS`。

## 示例

错误:token 内嵌在 `sh -c` 的脚本参数里,远端整个轮询期间都能在 `ps` 中看到(PR #223 曾这样回退过)。

```rust
let token_quoted = posix_quote(token);
let script = format!(r#"printf '%s' {token_quoted} > "{token_file}"; nohup ... &"#);
let remote = format!("sh -c {}", posix_quote(&script));
let mut cmd = Command::from(ssh_interactive_command(exe, host, &[], &[remote.as_str()]));
cmd.stdin(Stdio::null());
```

正确:脚本只含文件路径,token 走 stdin。

```rust
let script = format!(r#"umask 077; IFS= read -r tok; printf '%s' "$tok" > "{token_file}"; ..."#);
cmd.stdin(Stdio::piped());
let mut stdin = child.stdin.take().unwrap();
stdin.write_all(format!("{token}\n").as_bytes()).await?;
```

错误:整条页面提供的 URL 写入 host.log,`?code=...` / `access_token=` 会被持久保存。

```rust
crate::host_log!("INFO", "open-external: {target}");
```

正确:

```rust
crate::host_log!("INFO", "open-external: {}", crate::host_log::loggable_url(target));
```
