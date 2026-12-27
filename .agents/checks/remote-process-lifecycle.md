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

1. **每个子进程都要有归属,并在所有退出路径上清理。** 本机子进程用 `kill_on_drop(true)` 并由会话 / `UserForward` / supervisor 持有;失败分支要先 `start_kill()` 再返回错误。脱离会话的远端 code-server 要记录 pid 文件,并在会话 `Drop`、替换旧会话、`shutdown_all`、以及启动途中失败时调用 `stop_remote_server`。启动途中失败包括 `start_remote_server` 自身失败:`nohup` 一旦执行,远端进程就可能已经存在,之后轮询日志超时、读 stdout 出错、等待 ssh 退出出错,都必须用本次尝试的 token 名清理;隧道或 proxy 起不来时同理。注意 `stop_remote_server` 走 `ssh_command`(`BatchMode=yes`)另开一条连接,在只支持密码 / 2FA 且没有连接复用的主机上无法认证,而且它忽略退出状态、总是返回 `Ok(())`,所以不能是唯一的清理手段:远端启动脚本本身已经通过认证,它自己的失败分支(轮询端口超时、code-server 提前退出等)必须在脚本内 `kill` 刚启动的进程并删除 pid / token 文件后再 `exit 1`(例如在 `nohup` 之后设置 `trap`,报告端口成功后再撤销)。主机侧的失败(隧道起不来、读 stdout 出错、超时 kill ssh)仍要调用 `stop_remote_server` 作为补充;不要为了清理把后台路径改成交互式命令(见第 3 条)。恢复路径用新 token 名启动失败时,也要用这个新 token 名清理,因为它还没有发布到会话共享状态,`Drop` 找不到它。恢复后如果换了 token 名或端口,会话和 supervisor 必须共享最新值(例如 `Arc<Mutex<_>>`),否则 `Drop` 停的是旧进程。替换转发时,新的启动成功后才能丢弃旧条目。
2. **所有等待都要有期限。** `child.wait()`、读 stdout、`drain_stderr` 返回的 drain 句柄,都要放在 `tokio::time::timeout` 里或在超时分支 kill 之后再等;超时分支必须先 kill 子进程再等待它退出。ProxyCommand 的子孙进程可能一直持有 stderr 管道,kill 之后的 drain 也要限时(例如 2 秒),并且超时后要 `abort()` 读取任务:`drain_stderr` 返回的是 `JoinHandle`,按值传给 `timeout` 时,超时只会丢弃句柄,读取任务脱离后继续运行,任务和管道会跨重试一直存活。所以要对 `&mut drain` 限时,并在超时分支调用 `drain.abort()`。
3. **后台路径必须非交互。** supervisor 重连、端口探测等无人触发的调用,用 `ssh_command`(`BatchMode=yes`);只有用户主动发起的连接和转发才可以用 `ssh_interactive_command`(会弹 askpass 对话框)。
4. **重连唤醒不能丢,也不能过期。** proxy 失败时先置位 `unreachable`(`AtomicBool`)再 `notify_waiters()`;supervisor 要先创建 `reconnect_now.notified()` 并 `enable()`,再 `swap` 检查 `unreachable`,然后才进入退避 `sleep`。只发通知不置位、或在 `enable()` 之前检查标志,失败就会落在空档里被丢掉,要白等完整退避。恢复成功后要清掉恢复期间积累的标志 / 唤醒,免得立刻拆掉新隧道。

违反任一条即视为问题:新增的 spawn 没有 `kill_on_drop` 或失败分支漏了清理,远端启动脚本在失败退出前不停止自己刚启动的进程、只依赖 `BatchMode` 的 `stop_remote_server` 回收,新增远端常驻进程没有停止路径,`wait`/drain 没有限时,后台路径改用了交互式命令,或重连唤醒的写法会丢失或残留唤醒。

## 示例

错误:超时后先无期限地等 drain,ssh 卡住时整个 handler 永不返回。

```rust
Err(_) => {
    let _ = child.start_kill();
    let _ = drain.await;
    Err(format!("SSH tunnel timed out ..."))
}
```

错误:drain 虽有期限,但按值传入 `timeout`,超时后读取任务脱离运行,继续持有 stderr 管道。

```rust
let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
```

正确:

```rust
Err(_) => {
    let _ = child.start_kill();
    if tokio::time::timeout(Duration::from_secs(2), &mut drain).await.is_err() {
        drain.abort();
    }
    Err(format!("SSH tunnel timed out ..."))
}
```

错误:隧道起不来时直接 `?` 返回,刚用 `nohup` 启动的远端 code-server 无人回收,每次重试都多一个。

```rust
let port = start_remote_server(exe, host, commit, arch, &token, &token_name).await?;
let (tunnel, local) = start_tunnel(exe, host, port).await?;
```

错误:`start_remote_server` 在 `nohup` 之后轮询端口超时、或读 stdout / 等待 ssh 出错时直接返回 `Err`,调用方用 `?` 传出,已经脱离会话的 code-server 同样无人回收。

错误:只靠调用方的 `stop_remote_server` 回收。远端脚本轮询超时后直接 `exit 1`,code-server 还活着;在只支持密码 / 2FA 的主机上,`BatchMode=yes` 的停止命令无法认证,`stop_remote_server` 仍返回 `Ok(())`,进程泄漏。

```sh
i=0; while [ $i -lt 450 ]; do ... done
tail -n 20 "{log}" >&2; echo 'SSH server start timed out' >&2; exit 1
```

正确:远端脚本在已认证的会话里自己清理失败的启动;主机侧失败(隧道、读 stdout、超时)再用本次尝试的 token 名调用 `stop_remote_server` 作为补充。

```sh
nohup "$HOME/.native-vscode-server/bin/{dir}/bin/code-server" ... &
pid=$!; printf '%s\n' "$pid" > "{pid_file}"
cleanup() { kill "$pid" 2>/dev/null; rm -f "{pid_file}" "{token_file}"; }
trap 'cleanup; exit 1' HUP INT TERM
i=0; while [ $i -lt 450 ]; do
  ...  # 找到端口:trap - HUP INT TERM; 打印端口; exit 0
done
cleanup; tail -n 20 "{log}" >&2; echo 'SSH server start timed out' >&2; exit 1
```

```rust
let started = async {
    let port = start_remote_server(exe, host, commit, arch, &token, &token_name).await?;
    start_tunnel(exe, host, port).await
}
.await;
let (tunnel, local) = match started {
    Ok(ok) => ok,
    Err(error) => {
        // 主机侧失败时远端 code-server 可能已经 detach;远端脚本自身的
        // 失败分支已在脚本内清理,这里只是补充,不能替代它。
        let _ = stop_remote_server(exe, host, &token_name).await;
        return Err(error);
    }
};
```
