---
files:
  - "native-vscode/src-host/src/ssh.rs"
  - "native-vscode/src-host/src/wsl.rs"
  - "native-vscode/src-host/src/docker.rs"
  - "native-vscode/src-host/src/remote_proxy.rs"
  - "native-vscode/src-host/src/remote_server.rs"
---

# 远程子进程必须有归属、有超时,后台路径不得交互

SSH / WSL 远程窗口会拉起多种子进程:`ssh -L` 隧道、用户端口转发、启动和停止远端 code-server 的短命 `ssh`、`wsl.exe`,以及用 `nohup` 脱离会话、在远端长期运行的 code-server。这些路径还会被后台 supervisor 在睡眠唤醒、断网恢复时反复执行。任何一处泄漏或无限等待,都会在每次重连时累积远端进程,或让窗口卡在 503。

## 要求

1. **每个子进程都要有归属,并在所有退出路径上清理。** 本机子进程用 `kill_on_drop(true)` 并由会话 / `UserForward` / supervisor 持有;失败分支要先 `start_kill()` 再返回错误。脱离会话的远端 code-server 要记录 pid 文件,并在会话 `Drop`、替换旧会话、`shutdown_all`、以及启动途中失败时调用 `stop_remote_server`。启动途中失败包括 `start_remote_server` 自身失败:`nohup` 一旦执行,远端进程就可能已经存在,之后轮询日志超时、读 stdout 出错、等待 ssh 退出出错,都必须用本次尝试的 token 名清理;隧道或 proxy 起不来时同理。注意 `stop_remote_server` 走 `ssh_command`(`BatchMode=yes`)另开一条连接,在只支持密码 / 2FA 且没有连接复用的主机上无法认证,而且它忽略退出状态、总是返回 `Ok(())`,所以不能是唯一的清理手段:远端启动脚本本身已经通过认证,它自己的失败分支(轮询端口超时、code-server 提前退出等)必须在脚本内 `kill` 刚启动的进程并删除 pid / token 文件后再 `exit 1`(例如在 `nohup` 之后设置 `trap`)。报告端口不等于启动成功:`start_tunnel` 另开一条连接,它的认证可能被取消或失败;如果此时启动脚本已经撤销 `trap` 并退出,就没有任何已认证的会话能回收这次尝试。所以已认证的清理手段必须一直保留到主机侧启动完成:启动脚本打印端口后不能退出,要继续在 stdin 上等待主机确认(例如 `IFS= read -r ack`),收到确认后才撤销 `trap` 并 `exit 0`;读到 EOF、连接断开或内容不是确认时,都要先清理再 `exit 1`。这段等待也要有远端期限(例如后台 `sleep` 看门狗),免得网络黑洞时一直挂着。主机侧要持有启动用的 ssh 子进程和它的 stdin,直到隧道(和 proxy)起来后才写入确认,然后限时等待它退出;隧道失败、读 stdout 出错、超时等任何失败分支都要关闭 stdin 或 kill 这个子进程,让远端脚本读到 EOF 后自行清理。让隧道和启动脚本共用同一条已认证连接也满足要求,但不能在启动连接退出之后才建立隧道。确认通道复用已经认证的启动连接,不需要另开连接,所以后台路径仍然保持非交互(见第 3 条)。主机侧失败时仍要调用 `stop_remote_server` 作为补充,但不能只靠它清理。恢复路径用新 token 名启动失败时,也要用这个新 token 名清理,因为它还没有发布到会话共享状态,`Drop` 找不到它。恢复后如果换了 token 名或端口,会话和 supervisor 必须共享最新值(例如 `Arc<Mutex<_>>`),否则 `Drop` 停的是旧进程。替换转发时,新的启动成功后才能丢弃旧条目。
2. **所有等待都要有期限。** `child.wait()`、读 stdout、`drain_stderr` 返回的 drain 句柄,都要放在 `tokio::time::timeout` 里或在超时分支 kill 之后再等;超时分支必须先 kill 子进程再等待它退出。ProxyCommand 的子孙进程可能一直持有 stderr 管道,kill 之后的 drain 也要限时(例如 2 秒),并且超时后要 `abort()` 读取任务:`drain_stderr` 返回的是 `JoinHandle`,按值传给 `timeout` 时,超时只会丢弃句柄,读取任务脱离后继续运行,任务和管道会跨重试一直存活。所以要对 `&mut drain` 限时,并在超时分支调用 `drain.abort()`。
3. **后台路径必须非交互。** supervisor 重连、端口探测等无人触发的调用,用 `ssh_command`(`BatchMode=yes`);只有用户主动发起的连接和转发才可以用 `ssh_interactive_command`(会弹 askpass 对话框)。
4. **重连唤醒不能丢,也不能过期。** proxy 失败时先置位 `unreachable`(`AtomicBool`)再 `notify_waiters()`;supervisor 要先创建 `reconnect_now.notified()` 并 `enable()`,再 `swap` 检查 `unreachable`,然后才进入退避 `sleep`。只发通知不置位、或在 `enable()` 之前检查标志,失败就会落在空档里被丢掉,要白等完整退避。恢复成功后要清掉恢复期间积累的标志 / 唤醒,免得立刻拆掉新隧道。

违反任一条即视为问题:新增的 spawn 没有 `kill_on_drop` 或失败分支漏了清理,远端启动脚本在失败退出前不停止自己刚启动的进程、只依赖 `BatchMode` 的 `stop_remote_server` 回收,启动脚本在主机确认隧道成功之前就撤销清理并退出(或主机等启动连接退出后才建立隧道),新增远端常驻进程没有停止路径,`wait`/drain 没有限时,后台路径改用了交互式命令,或重连唤醒的写法会丢失或残留唤醒。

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

错误:脚本打印端口后立即撤销 `trap` 并 `exit 0`,主机等 ssh 退出后才另开连接建隧道。在只支持密码 / 2FA、没有连接复用的主机上,隧道认证一旦被取消,就没有已认证的会话了,`BatchMode=yes` 的 `stop_remote_server` 也无法认证,code-server 泄漏。

```sh
  ...  # 找到端口:trap - HUP INT TERM; 打印端口; exit 0
```

正确:远端脚本在已认证的会话里自己清理失败的启动,并在打印端口后继续等待主机确认;主机在隧道起来之前一直持有启动连接,失败时关闭它,让脚本读到 EOF 后自行清理,再用本次尝试的 token 名调用 `stop_remote_server` 作为补充。

```sh
IFS= read -r tok; printf '%s' "$tok" > "{token_file}";
nohup "$HOME/.native-vscode-server/bin/{dir}/bin/code-server" ... &
pid=$!; printf '%s\n' "$pid" > "{pid_file}"
cleanup() { kill "$pid" 2>/dev/null; rm -f "{pid_file}" "{token_file}"; }
trap 'cleanup; exit 1' HUP INT TERM PIPE
i=0; while [ $i -lt 450 ]; do
  ...  # 找到端口:打印端口后 break
done
[ -n "$port" ] || { cleanup; tail -n 20 "{log}" >&2; echo 'SSH server start timed out' >&2; exit 1; }
(sleep 120; kill $$ 2>/dev/null) & dog=$!   # 等待确认的远端期限
IFS= read -r ack; kill "$dog" 2>/dev/null
[ "$ack" = ok ] || { cleanup; exit 1; }    # EOF / 断线 / 内容不符都清理
trap - HUP INT TERM PIPE; exit 0
```

```rust
// start_remote_server 返回端口和仍在运行、持有 stdin 的启动子进程,
// 而不是等它退出后才返回。
let (port, mut starter) =
    start_remote_server(exe, host, commit, arch, &token, &token_name).await?;
let (tunnel, local) = match start_tunnel(exe, host, port).await {
    Ok(ok) => ok,
    Err(error) => {
        // 关闭 stdin 并 kill 启动连接:远端脚本读到 EOF,在已认证的会话里清理。
        starter.abort().await;
        // 补充手段,不能替代上面的已认证清理。
        let _ = stop_remote_server(exe, host, &token_name).await;
        return Err(error);
    }
};
// 隧道起来后才写入确认,并限时等待启动连接退出。
starter.confirm(Duration::from_secs(5)).await?;
```
