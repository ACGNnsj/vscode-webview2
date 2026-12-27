---
files:
  - "native-vscode/src-host/src/ssh.rs"
  - "native-vscode/src-host/src/wsl.rs"
  - "native-vscode/src-host/src/remote_proxy.rs"
  - "native-vscode/src-host/src/remote_server.rs"
---

# 远程子进程必须有归属、有超时,后台路径不得交互

SSH / WSL 远程窗口会拉起多种子进程:`ssh -L` 隧道、用户端口转发、启动和停止远端 code-server 的短命 `ssh`、`wsl.exe`,以及用 `nohup` 脱离会话、在远端长期运行的 code-server。这些路径还会被后台 supervisor 在睡眠唤醒、断网恢复时反复执行。任何一处泄漏或无限等待,都会在每次重连时累积远端进程,或让窗口卡在 503。

## 要求

1. **每个子进程都要有归属,并在所有退出路径上清理。** 本机子进程用 `kill_on_drop(true)` 并由会话 / `UserForward` / supervisor 持有;失败分支要先 `start_kill()` 再返回错误。脱离会话的远端 code-server 要记录 pid 文件,并在会话 `Drop`、替换旧会话、`shutdown_all`、以及启动途中失败(隧道或 proxy 起不来)时调用 `stop_remote_server`。恢复后如果换了 token 名或端口,会话和 supervisor 必须共享最新值(例如 `Arc<Mutex<_>>`),否则 `Drop` 停的是旧进程。替换转发时,新的启动成功后才能丢弃旧条目。
2. **所有等待都要有期限。** `child.wait()`、读 stdout、`drain_stderr` 返回的 drain 句柄,都要放在 `tokio::time::timeout` 里或在超时分支 kill 之后再等;超时分支必须先 kill 子进程再等待它退出。ProxyCommand 的子孙进程可能一直持有 stderr 管道,kill 之后的 drain 也要限时(例如 2 秒)。
3. **后台路径必须非交互。** supervisor 重连、端口探测等无人触发的调用,用 `ssh_command`(`BatchMode=yes`);只有用户主动发起的连接和转发才可以用 `ssh_interactive_command`(会弹 askpass 对话框)。
4. **重连唤醒不能丢,也不能过期。** proxy 失败时先置位 `unreachable`(`AtomicBool`)再 `notify_waiters()`;supervisor 要先创建 `reconnect_now.notified()` 并 `enable()`,再 `swap` 检查 `unreachable`,然后才进入退避 `sleep`。只发通知不置位、或在 `enable()` 之前检查标志,失败就会落在空档里被丢掉,要白等完整退避。恢复成功后要清掉恢复期间积累的标志 / 唤醒,免得立刻拆掉新隧道。

违反任一条即视为问题:新增的 spawn 没有 `kill_on_drop` 或失败分支漏了清理,新增远端常驻进程没有停止路径,`wait`/drain 没有限时,后台路径改用了交互式命令,或重连唤醒的写法会丢失或残留唤醒。

## 示例

错误:超时后先无期限地等 drain,ssh 卡住时整个 handler 永不返回。

```rust
Err(_) => {
    let _ = child.start_kill();
    let _ = drain.await;
    Err(format!("SSH tunnel timed out ..."))
}
```

正确:

```rust
Err(_) => {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    Err(format!("SSH tunnel timed out ..."))
}
```

错误:隧道起不来时直接 `?` 返回,刚用 `nohup` 启动的远端 code-server 无人回收,每次重试都多一个。

```rust
let port = start_remote_server(exe, host, commit, arch, &token, &token_name).await?;
let (tunnel, local) = start_tunnel(exe, host, port).await?;
```

正确:

```rust
let port = start_remote_server(exe, host, commit, arch, &token, &token_name).await?;
let (tunnel, local) = match start_tunnel(exe, host, port).await {
    Ok(ok) => ok,
    Err(error) => {
        let _ = stop_remote_server(exe, host, &token_name).await;
        return Err(error);
    }
};
```
