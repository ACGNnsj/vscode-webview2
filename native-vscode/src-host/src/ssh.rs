//! Windows OpenSSH remote backend: launches a Linux `code-server` over
//! `ssh.exe`, forwards its loopback port to the host, and proxies Workbench
//! traffic through the shared `remote_proxy`.

use crate::{
    remote_proxy,
    remote_server::{LinuxArch, LinuxServerCache},
};
use rand::RngCore;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
};

const START_TIMEOUT: Duration = Duration::from_secs(45);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(10);
const LISTEN_PREFIX: &str = "Extension host agent listening on ";
const COMMON_SSH_ARGS: &[&str] = &[
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=30",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "ExitOnForwardFailure=yes",
];

/// Accepts `host`, `user@host`, `host:port` or `~/.ssh/config` aliases.
/// Rejects option injection, whitespace and shell metacharacters.
pub fn validate_ssh_host(host: &str) -> Result<(), String> {
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('-')
        || !host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']')
        })
    {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    let (user, endpoint) = match host.rsplit_once('@') {
        Some((user, endpoint)) => {
            if user.is_empty()
                || !user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(format!("invalid SSH user: {host:?}"));
            }
            (true, endpoint)
        }
        None => (false, host),
    };
    let _ = user;
    if endpoint.is_empty() || endpoint.starts_with('-') {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    if endpoint.contains(['[', ']']) {
        // Accept `[hex:...]` or `[hex:...]:port`; reject any other bracket use.
        let (bracketed, port) = match endpoint.rsplit_once("]:") {
            Some((bracketed, port)) => (bracketed, Some(port)),
            None if endpoint.ends_with(']') => (endpoint, None),
            None => return Err(format!("invalid SSH IPv6 host: {host:?}")),
        };
        let inner = if port.is_some() {
            bracketed.strip_prefix('[')
        } else {
            bracketed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
        };
        let Some(inner) = inner else {
            return Err(format!("invalid SSH IPv6 host: {host:?}"));
        };
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return Err(format!("invalid SSH IPv6 host: {host:?}"));
        }
        if let Some(port) = port {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("invalid SSH port: {host:?}"))?;
            if port == 0 {
                return Err(format!("invalid SSH port: {host:?}"));
            }
        }
        return Ok(());
    }
    let (hostname, port) = match endpoint.rsplit_once(':') {
        Some((hostname, port)) => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("invalid SSH port: {host:?}"))?;
            if port == 0 {
                return Err(format!("invalid SSH port: {host:?}"));
            }
            (hostname, true)
        }
        None => (endpoint, false),
    };
    let _ = port;
    if hostname.is_empty() || hostname.starts_with('-') || hostname.ends_with('.') {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    Ok(())
}

/// Host aliases declared in `%USERPROFILE%\.ssh\config`, order-preserving and
/// deduplicated, ignoring comments and wildcard patterns.
pub fn list_config_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os("USERPROFILE") else {
        return Vec::new();
    };
    let config = Path::new(&home).join(".ssh/config");
    let Ok(text) = std::fs::read_to_string(config) else {
        return Vec::new();
    };
    parse_config_hosts(&text)
}

fn parse_config_hosts(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or(line).trim();
        // ssh_config keywords are case-insensitive and accept whitespace or
        // `=` as the separator (`Host dev`, `host=dev`, `HOST = dev`).
        let Some((keyword, rest)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        for alias in rest.split_whitespace() {
            if alias.contains(['*', '?', '!']) || validate_ssh_host(alias).is_err() {
                continue;
            }
            if !hosts.iter().any(|existing| existing == alias) {
                hosts.push(alias.to_owned());
            }
        }
    }
    hosts
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshHosts {
    pub host: String,
    pub folder: Option<String>,
    pub workspace: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedSshQuery;

/// Parses `?ssh=<host>&sshKey=<key>&sshFolder=|sshWorkspace=<path>`.
pub fn ssh_query_full(query: &str) -> Result<Option<SshHosts>, MalformedSshQuery> {
    let mut host = None;
    let mut folder = None;
    let mut workspace = None;
    let mut has_ssh_param = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            if matches!(pair, "ssh" | "sshKey" | "sshFolder" | "sshWorkspace") {
                return Err(MalformedSshQuery);
            }
            continue;
        };
        if !matches!(key, "ssh" | "sshKey" | "sshFolder" | "sshWorkspace") {
            continue;
        }
        has_ssh_param = true;
        let decoded = percent_decode(value).ok_or(MalformedSshQuery)?;
        match key {
            "ssh" if host.is_none() => host = Some(decoded),
            "sshFolder" if folder.is_none() => folder = Some(decoded),
            "sshWorkspace" if workspace.is_none() => workspace = Some(decoded),
            _ => {}
        }
    }
    if !has_ssh_param {
        return Ok(None);
    }
    Ok(Some(SshHosts {
        host: host.ok_or(MalformedSshQuery)?,
        folder,
        workspace,
    }))
}

pub fn ssh_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    ssh_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.host, target.folder))
}

pub fn ssh_workspace_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    ssh_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.host, target.workspace))
}

pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value)).flatten()
    })
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Resolves the absolute Windows OpenSSH client, never a CWD-relative `ssh.exe`.
fn ssh_exe() -> Result<PathBuf, String> {
    let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
    let exe = Path::new(&root).join("System32/OpenSSH/ssh.exe");
    if exe.is_file() {
        return Ok(exe);
    }
    Err(format!(
        "Windows OpenSSH client not found at {}",
        exe.display()
    ))
}

/// Splits a validated `host`, `user@host`, `host:port`, `[ipv6]` or
/// `user@[ipv6]:port` into an OpenSSH destination and optional `-p` port.
/// OpenSSH rejects brackets in the destination and does not parse `host:port`.
fn split_host_port(host: &str) -> (String, Option<String>) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((inner, port)) = rest.split_once("]:") {
            return (inner.to_owned(), Some(port.to_owned()));
        }
        if let Some(inner) = rest.strip_suffix(']') {
            return (inner.to_owned(), None);
        }
    }
    if let Some((user, rest)) = host.split_once('@') {
        if let Some(ipv6) = rest.strip_prefix('[') {
            if let Some((inner, port)) = ipv6.split_once("]:") {
                return (format!("{user}@{inner}"), Some(port.to_owned()));
            }
            if let Some(inner) = ipv6.strip_suffix(']') {
                return (format!("{user}@{inner}"), None);
            }
        }
        if let Some((hostname, port)) = rest.rsplit_once(':') {
            if !hostname.contains(':') {
                return (format!("{user}@{hostname}"), Some(port.to_owned()));
            }
        }
        return (host.to_owned(), None);
    }
    if let Some((hostname, port)) = host.rsplit_once(':') {
        if !hostname.contains(':') {
            return (hostname.to_owned(), Some(port.to_owned()));
        }
    }
    (host.to_owned(), None)
}

/// Quotes one argument for a POSIX login shell: OpenSSH space-joins remote
/// argv and the login shell re-parses it, so scripts must be one quoted word.
fn posix_quote(script: &str) -> String {
    format!("'{}'", script.replace('\'', "'\\''"))
}

/// Local ssh client options come before `--`; remote command arguments come
/// after `-- <host>` so `-c` is never parsed as an OpenSSH cipher option.
fn ssh_command(
    exe: &Path,
    host: &str,
    client_args: &[&str],
    remote_args: &[&str],
) -> std::process::Command {
    let (dest, port) = split_host_port(host);
    let mut cmd = std::process::Command::new(exe);
    cmd.args(COMMON_SSH_ARGS);
    if !remote_args.is_empty() {
        // Only suppress config-file forwards for remote exec commands; the
        // tunnel's explicit -L must survive.
        cmd.args(["-o", "ClearAllForwardings=yes"]);
    }
    if let Some(port) = port {
        cmd.arg("-p").arg(port);
    }
    cmd.args(client_args);
    cmd.arg("--").arg(dest);
    cmd.args(remote_args);
    cmd
}

fn hide_window(cmd: &mut Command) {
    remote_proxy::hide_window_tokio(cmd);
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshEndpoint {
    pub host: String,
    pub proxy_port: u16,
    pub signing_key: String,
}

impl SshEndpoint {
    pub fn proxy_authority(&self) -> String {
        format!("localhost:{}", self.proxy_port)
    }
}

struct SshSession {
    endpoint: SshEndpoint,
    server_child: Mutex<Child>,
    tunnel_child: Mutex<Child>,
    proxy_task: tokio::task::JoinHandle<()>,
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.proxy_task.abort();
        if let Ok(mut child) = self.tunnel_child.lock() {
            let _ = child.start_kill();
        }
        if let Ok(mut child) = self.server_child.lock() {
            let _ = child.start_kill();
        }
    }
}

/// Owns one Linux `code-server`, one local SSH port forward and one HTTP/WS
/// proxy per SSH host.
pub struct SshManager {
    /// Unguessable marker for SSH page URLs, separate from `wslKey`.
    key: String,
    ensure: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    sessions: Mutex<HashMap<String, Arc<SshSession>>>,
    tokens: Mutex<HashMap<String, String>>,
    commit: String,
    allowed_origin: String,
    server_cache: Arc<LinuxServerCache>,
}

impl SshManager {
    pub fn new(
        commit: String,
        allowed_origin: String,
        state: PathBuf,
        vendor: PathBuf,
        scripts: PathBuf,
    ) -> Self {
        Self::new_with_cache(
            commit,
            allowed_origin,
            Arc::new(LinuxServerCache::new(state, vendor, scripts)),
        )
    }

    /// Builds the manager on a cache shared with the WSL backend. A cold
    /// payload download is serialized across transports (see
    /// `LinuxServerCache::ensure`); a warm cache bypasses that lock.
    pub fn new_with_cache(
        commit: String,
        allowed_origin: String,
        server_cache: Arc<LinuxServerCache>,
    ) -> Self {
        Self {
            key: random_token(),
            ensure: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            commit,
            allowed_origin,
            server_cache,
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn token_for(&self, host: &str) -> String {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .entry(host.to_owned())
            .or_insert_with(random_token)
            .clone()
    }

    pub async fn ensure_session(&self, host: &str) -> Result<SshEndpoint, String> {
        validate_ssh_host(host)?;
        if self.commit.is_empty()
            || !self
                .commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b'-')
        {
            return Err("bundled server commit is missing or invalid".to_owned());
        }
        let exe = ssh_exe()?;
        let ensure = self
            .ensure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(host.to_owned())
            .or_default()
            .clone();
        let _ensure = ensure.lock().await;
        if let Some(existing) = self.live_session(host) {
            return Ok(existing.endpoint.clone());
        }
        let (arch, installed) = probe_remote(&exe, host, &self.commit).await?;
        if !installed {
            let tarball = self.server_cache.ensure(&self.commit, arch).await?;
            install_server(&exe, host, &self.commit, arch, &tarball).await?;
        }
        let token = self.token_for(host);
        let token_name = random_token();
        let (mut server_child, remote_port) =
            start_remote_server(&exe, host, &self.commit, arch, &token, &token_name).await?;
        let (mut tunnel_child, tunnel_port) = start_tunnel(&exe, host, remote_port).await?;
        let (proxy_port, proxy_task) =
            match remote_proxy::start(tunnel_port, self.allowed_origin.clone()).await {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = tunnel_child.start_kill();
                    let _ = server_child.start_kill();
                    return Err(error);
                }
            };
        let endpoint = SshEndpoint {
            host: host.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(SshSession {
            endpoint: endpoint.clone(),
            server_child: Mutex::new(server_child),
            tunnel_child: Mutex::new(tunnel_child),
            proxy_task,
        });
        let previous = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.to_owned(), session);
        drop(previous);
        Ok(endpoint)
    }

    pub fn shutdown_all(&self) {
        let sessions: Vec<_> =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(sessions);
    }

    pub fn host_for_authority(&self, authority: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut dead = Vec::new();
        let host = sessions.iter().find_map(|(host, session)| {
            if !Self::session_alive(session) {
                dead.push(host.clone());
                return None;
            }
            (session.endpoint.proxy_authority() == authority).then(|| host.clone())
        });
        for host in dead {
            sessions.remove(&host);
        }
        host
    }

    fn live_session(&self, host: &str) -> Option<Arc<SshSession>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(host)?.clone();
        if Self::session_alive(&session) {
            Some(session)
        } else {
            sessions.remove(host);
            None
        }
    }

    fn session_alive(session: &SshSession) -> bool {
        !session.proxy_task.is_finished()
            && session
                .server_child
                .lock()
                .ok()
                .and_then(|mut child| child.try_wait().ok())
                .is_some_and(|status| status.is_none())
            && session
                .tunnel_child
                .lock()
                .ok()
                .and_then(|mut child| child.try_wait().ok())
                .is_some_and(|status| status.is_none())
    }
}

/// The per-commit, per-architecture remote install directory name. Including
/// the architecture avoids x64/arm64 binaries clobbering each other on a
/// shared NFS home.
fn remote_bin_dir(commit: &str, arch: LinuxArch) -> String {
    format!("{commit}-{}", arch.tag())
}

/// Parses the first line of `uname -s -m` and the architecture-specific
/// install markers from a probe response.
fn parse_probe(text: &str, host: &str) -> Result<(LinuxArch, bool), String> {
    let first = text.lines().next().unwrap_or("");
    let arch = LinuxArch::parse_uname(first).ok_or_else(|| {
        format!(
            "unsupported SSH remote platform for {host}: {first:?}; supported platforms are Linux x86_64 and Linux aarch64/arm64"
        )
    })?;
    let marker = format!("INSTALLED-{}", arch.tag());
    Ok((arch, text.split_whitespace().any(|token| token == marker)))
}

/// One SSH round trip reports remote OS/architecture and whether this commit
/// is already installed for that architecture.
async fn probe_remote(exe: &Path, host: &str, commit: &str) -> Result<(LinuxArch, bool), String> {
    let script = format!(
        "LC_ALL=C uname -s -m; \
         if test -x \"$HOME/.native-vscode-server/bin/{commit}-linux-x64/bin/code-server\"; then echo INSTALLED-linux-x64; fi; \
         if test -x \"$HOME/.native-vscode-server/bin/{commit}-linux-arm64/bin/code-server\"; then echo INSTALLED-linux-arm64; fi",
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command(exe, host, &[], &[remote.as_str()]));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start ssh probe: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let drain = remote_proxy::drain_stderr(child.stderr.take().unwrap(), stderr_log.clone(), 8192);
    let mut stdout = child.stdout.take().unwrap();
    let result = tokio::time::timeout(INSTALL_TIMEOUT, async {
        let mut text = String::new();
        BufReader::new(&mut stdout)
            .read_to_string(&mut text)
            .await
            .map_err(|e| format!("read ssh probe: {e}"))?;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("ssh probe wait: {e}"))?;
        Ok::<_, String>((status, text))
    })
    .await
    .map_err(|_| {
        let _ = child.start_kill();
        format!(
            "SSH probe timed out after {}s for {host}",
            INSTALL_TIMEOUT.as_secs()
        )
    })?;
    let _ = drain.await;
    let (status, text) = result?;
    if !status.success() {
        return Err(format!(
            "SSH probe failed for {host} ({}): {}",
            status,
            remote_proxy::log_tail(&stderr_log)
        ));
    }
    parse_probe(&text, host)
}

/// Streams the verified local tarball into the remote machine over ssh stdin;
/// the remote host needs no internet access.
async fn install_server(
    exe: &Path,
    host: &str,
    commit: &str,
    arch: LinuxArch,
    tarball: &Path,
) -> Result<(), String> {
    let dir = remote_bin_dir(commit, arch);
    let script = format!(
        "set -e; dir=\"$HOME/.native-vscode-server/bin/{dir}\"; \
         tmp=\"$dir.tmp.$$\"; rm -rf \"$tmp\"; mkdir -p \"$tmp\"; \
         tar -xzf - --strip-components=1 -C \"$tmp\"; \
         test -x \"$tmp/bin/code-server\"; \
         rm -rf \"$dir\"; mv \"$tmp\" \"$dir\""
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command(exe, host, &[], &[remote.as_str()]));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut file = tokio::fs::File::open(tarball)
        .await
        .map_err(|e| format!("read Linux server tarball: {e}"))?;
    let mut child = cmd.spawn().map_err(|e| format!("start ssh install: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let drain = remote_proxy::drain_stderr(child.stderr.take().unwrap(), stderr_log.clone(), 8192);
    let mut stdin = child.stdin.take().unwrap();
    let outcome = tokio::time::timeout(INSTALL_TIMEOUT, async {
        // Stream the tarball instead of reading it all into memory, and keep
        // the copy result instead of failing on it immediately: when the
        // remote side dies early (unreachable host, rejected key, tar error)
        // the copy surfaces BrokenPipe, which would hide the real exit
        // status and stderr. Report those first; a copy error is only
        // surfaced when the remote side itself succeeded.
        let copy_result = tokio::io::copy(&mut file, &mut stdin).await;
        drop(stdin);
        let wait_result = child.wait().await;
        (copy_result, wait_result)
    })
    .await;
    match outcome {
        Ok((copy_result, wait_result)) => {
            let _ = drain.await;
            let status = wait_result.map_err(|e| format!("ssh install wait: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "SSH server install failed for {host} ({}): {}",
                    status,
                    remote_proxy::log_tail(&stderr_log)
                ));
            }
            copy_result.map_err(|e| format!("stream tarball to {host}: {e}"))?;
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = drain.await;
            return Err(format!(
                "SSH server install timed out after {}s for {host}: {}",
                INSTALL_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ));
        }
    }
    Ok(())
}

/// Starts `code-server` with a one-line token on stdin and parses its listening
/// port from stdout in the same SSH session.
async fn start_remote_server(
    exe: &Path,
    host: &str,
    commit: &str,
    arch: LinuxArch,
    token: &str,
    token_name: &str,
) -> Result<(Child, u16), String> {
    let dir = remote_bin_dir(commit, arch);
    let script = format!(
        "umask 077; mkdir -p \"$HOME/.native-vscode-server/tokens\"; \
         IFS= read -r tok; \
         printf '%s' \"$tok\" > \"$HOME/.native-vscode-server/tokens/{token_name}\"; \
         exec \"$HOME/.native-vscode-server/bin/{dir}/bin/code-server\" \
           --host=127.0.0.1 --port=0 \
           --connection-token-file=\"$HOME/.native-vscode-server/tokens/{token_name}\" \
           --telemetry-level=off --without-browser-env-var --accept-server-license-terms </dev/null"
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command(exe, host, &[], &[remote.as_str()]));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start ssh server: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let token_line = format!("{token}\n");
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(token_line.as_bytes()).await;
    });
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let drain = remote_proxy::drain_stderr(child.stderr.take().unwrap(), stderr_log.clone(), 8192);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = Vec::new();
    let result = tokio::time::timeout(START_TIMEOUT, async {
        loop {
            line.clear();
            let read = stdout
                .read_until(b'\n', &mut line)
                .await
                .map_err(|e| format!("read ssh server stdout: {e}"))?;
            if read == 0 {
                return Err("SSH server closed stdout before reporting a port".to_owned());
            }
            let text = String::from_utf8_lossy(&line);
            if let Some(port) = text.split_once(LISTEN_PREFIX).and_then(|(_, rest)| {
                rest.split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
            }) {
                return Ok(port);
            }
        }
    })
    .await;
    let port = match result {
        Ok(Ok(port)) => port,
        Ok(Err(error)) => {
            let _ = child.start_kill();
            let _ = writer.await;
            let _ = drain.await;
            return Err(format!(
                "{error}; ssh stderr: {}",
                remote_proxy::log_tail(&stderr_log)
            ));
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = writer.await;
            let _ = drain.await;
            return Err(format!(
                "SSH server timed out after {}s for {host}; ssh stderr: {}",
                START_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ));
        }
    };
    // Keep draining stdout to prevent a full pipe from blocking code-server.
    tokio::spawn(async move {
        while stdout.read_until(b'\n', &mut Vec::new()).await.unwrap_or(0) > 0 {}
    });
    Ok((child, port))
}

/// Opens an explicit local-loopback forward to the remote code-server port and
/// waits until it accepts connections.
async fn start_tunnel(exe: &Path, host: &str, remote_port: u16) -> Result<(Child, u16), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("reserve SSH tunnel port: {e}"))?;
    let tunnel_port = listener
        .local_addr()
        .map_err(|e| format!("SSH tunnel local_addr: {e}"))?
        .port();
    drop(listener);
    let forward = format!("127.0.0.1:{tunnel_port}:127.0.0.1:{remote_port}");
    let mut cmd = Command::from(ssh_command(exe, host, &["-N", "-L", &forward], &[]));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start SSH tunnel: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let drain = remote_proxy::drain_stderr(child.stderr.take().unwrap(), stderr_log.clone(), 8192);
    let result = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("SSH tunnel exited early ({status})"));
            }
            if TcpStream::connect(("127.0.0.1", tunnel_port)).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    match result {
        Ok(Ok(())) => Ok((child, tunnel_port)),
        Ok(Err(error)) => {
            let _ = child.start_kill();
            let _ = drain.await;
            Err(format!(
                "{error}; ssh stderr: {}",
                remote_proxy::log_tail(&stderr_log)
            ))
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = drain.await;
            Err(format!(
                "SSH tunnel timed out after {}s for {host}; ssh stderr: {}",
                TUNNEL_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ssh_hosts_and_blocks_option_injection() {
        for good in [
            "example.com",
            "user@example.com",
            "build-host",
            "example.com:2222",
            "[::1]",
            "user@[::1]",
            "[::1]:22",
        ] {
            assert!(validate_ssh_host(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-oProxyCommand=calc",
            "user@",
            "host;calc",
            "host $(calc)",
            "host\nProxyCommand calc",
            "host:99999",
            "host:0",
            "[::1",
            "user@[::1",
            "[::1]:abc",
            "a".repeat(254).as_str(),
        ] {
            assert!(validate_ssh_host(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_ssh_page_queries_and_rejects_malformed_values() {
        assert!(ssh_query_full("folder=%2Ftmp").unwrap().is_none());
        let query = ssh_query_full(
            "ssh=user%40example.com&sshKey=k&sshFolder=%2Fhome%2Fme%2Fapp&sshWorkspace=%2Fhome%2Fme%2Fapp.code-workspace",
        )
        .unwrap()
        .unwrap();
        assert_eq!(query.host, "user@example.com");
        assert_eq!(query.folder.as_deref(), Some("/home/me/app"));
        assert_eq!(
            query.workspace.as_deref(),
            Some("/home/me/app.code-workspace")
        );
        assert_eq!(
            ssh_query_full("ssh=host&sshFolder=%ZZ"),
            Err(MalformedSshQuery)
        );
        assert_eq!(ssh_query_full("ssh=host&sshKey"), Err(MalformedSshQuery));
    }

    #[test]
    fn ssh_command_places_quoted_remote_script_and_port_correctly() {
        let script = "LC_ALL=C uname -s -m; if test -x /bin/sh; then echo OK; fi";
        let remote = format!("sh -c {}", posix_quote(script));
        let cmd = ssh_command(
            Path::new("ssh.exe"),
            "user@example.com:2222",
            &[],
            &[remote.as_str()],
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let sep = args.iter().position(|arg| arg == "--").unwrap();
        assert!(args[..sep].windows(2).any(|w| w == ["-p", "2222"]));
        assert!(args[..sep]
            .windows(2)
            .any(|w| w == ["-o", "ClearAllForwardings=yes"]));
        assert_eq!(args[sep + 1], "user@example.com");
        assert_eq!(&args[sep + 2..], &[remote.as_str()]);
        assert_eq!(posix_quote("a'b"), "'a'\\''b'");

        let tunnel = ssh_command(
            Path::new("ssh.exe"),
            "user@example.com:2222",
            &["-N", "-L", "127.0.0.1:1234:127.0.0.1:5678"],
            &[],
        );
        let targs: Vec<_> = tunnel
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let tsep = targs.iter().position(|arg| arg == "--").unwrap();
        assert!(targs[..tsep].contains(&"-N".to_owned()));
        assert!(!targs[..tsep]
            .windows(2)
            .any(|w| w == ["-o", "ClearAllForwardings=yes"]));
        assert!(targs[..tsep].windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(targs[tsep + 1], "user@example.com");
        assert_eq!(
            split_host_port("[::1]:22"),
            ("::1".into(), Some("22".into()))
        );
        assert_eq!(
            split_host_port("user@[::1]:2222"),
            ("user@::1".into(), Some("2222".into()))
        );
        let ipv6_cmd = ssh_command(
            Path::new("ssh.exe"),
            "user@[::1]:2222",
            &[],
            &[remote.as_str()],
        );
        let iargs: Vec<_> = ipv6_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let isep = iargs.iter().position(|arg| arg == "--").unwrap();
        assert!(iargs[..isep].windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(iargs[isep + 1], "user@::1");
    }

    #[test]
    fn parses_ssh_config_hosts_without_wildcards_or_comments() {
        let config = "# comment\nHost * !bad\n  Host dev prod dev\nHost prod\n  HostName 10.0.0.1\nHost -oProxyCommand=calc\nhost=lower\nhost spaced\nHOST =upper\nHost=eq\n";
        assert_eq!(
            parse_config_hosts(config),
            vec!["dev", "prod", "lower", "spaced", "upper", "eq"]
        );
    }

    #[test]
    fn endpoint_reports_loopback_proxy_authority() {
        let endpoint = SshEndpoint {
            host: "user@example.com".into(),
            proxy_port: 5290,
            signing_key: "token".into(),
        };
        assert_eq!(endpoint.proxy_authority(), "localhost:5290");
    }

    #[test]
    fn probe_recognizes_both_architectures_and_their_install_markers() {
        let commit = "5333c1dd678257d8b3d71cbd683e0923ad2d3d0d";
        assert_eq!(
            remote_bin_dir(commit, LinuxArch::X64),
            format!("{commit}-linux-x64")
        );
        assert_eq!(
            remote_bin_dir(commit, LinuxArch::Arm64),
            format!("{commit}-linux-arm64")
        );
        assert_eq!(
            parse_probe("Linux x86_64\nINSTALLED-linux-x64\n", "dev"),
            Ok((LinuxArch::X64, true))
        );
        assert_eq!(
            parse_probe("Linux aarch64\n", "dev"),
            Ok((LinuxArch::Arm64, false))
        );
        assert_eq!(
            parse_probe("Linux arm64\nINSTALLED-linux-arm64\n", "dev"),
            Ok((LinuxArch::Arm64, true))
        );
        // An x64 install marker must not satisfy an ARM64 host.
        assert_eq!(
            parse_probe("Linux aarch64\nINSTALLED-linux-x64\n", "dev"),
            Ok((LinuxArch::Arm64, false))
        );
        assert!(parse_probe("Darwin arm64\n", "dev").is_err());
        assert!(parse_probe("Linux armv7l\n", "dev").is_err());
    }
}
