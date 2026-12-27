//! Attach-to-running-Docker-container backend for remote windows.
//!
//! Runs the commit-pinned Linux `vscode-reh` server inside a running Linux
//! Docker container via `docker exec`, bridges local loopback TCP connections
//! into the container's loopback port using the bundled Node runtime (no `-p`
//! port publishing or extra container tools required), and reuses the shared
//! `remote_proxy` HTTP/WebSocket proxy and `LinuxServerCache`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use rand::RngCore;
use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::Notify,
};

use crate::{
    remote_proxy,
    remote_server::{LinuxArch, LinuxServerCache},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const START_TIMEOUT: Duration = Duration::from_secs(45);
const LIST_TIMEOUT: Duration = Duration::from_secs(6);
const LISTEN_PREFIX: &str = "Extension host agent listening on ";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DockerContainer {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerEndpoint {
    pub container: String,
    pub proxy_port: u16,
    pub signing_key: String,
}

impl DockerEndpoint {
    pub fn proxy_authority(&self) -> String {
        format!("localhost:{}", self.proxy_port)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerQuery {
    pub container: String,
    pub folder: Option<String>,
    pub workspace: Option<String>,
}

/// Validates a Docker container name or ID: non-empty, <= 128 chars, cannot
/// start with `-` (prevents option injection), and only ASCII alphanumerics
/// plus `.`, `_`, `-`.
pub fn validate_container(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 {
        return Err("invalid Docker container name".to_owned());
    }
    if name.starts_with('-') {
        return Err(format!("invalid Docker container name: {name}"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid Docker container name: {name}"));
    }
    Ok(())
}

/// Parses an `attached-container+<value>` authority. Accepts both official VS
/// Code hex-encoded JSON (`{"containerName":"/dev"}`) and plain container
/// names/IDs (`dev` or `a1b2c3d4e5f6`).
pub fn parse_attached_container_authority(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("empty attached-container authority".to_owned());
    }
    if let Some(decoded) = decode_hex_bytes(raw) {
        if let Ok(text) = std::str::from_utf8(&decoded) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                if let Some(name) = value["containerName"].as_str() {
                    let clean = name.trim_start_matches('/');
                    validate_container(clean)?;
                    return Ok(clean.to_owned());
                }
            }
        }
    }
    let clean = raw.trim_start_matches('/');
    validate_container(clean)?;
    Ok(clean.to_owned())
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() < 2 || !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

pub fn query_param(query: &str, name: &str) -> Option<String> {
    crate::ssh::query_param(query, name)
}

pub fn container_query_full(query: &str) -> Result<Option<DockerQuery>, ()> {
    let Some(container) = query_param(query, "container") else {
        if query_param(query, "containerFolder").is_some()
            || query_param(query, "containerWorkspace").is_some()
        {
            return Err(());
        }
        return Ok(None);
    };
    if container.is_empty() || validate_container(&container).is_err() {
        return Err(());
    }
    let folder = query_param(query, "containerFolder");
    let workspace = query_param(query, "containerWorkspace");
    Ok(Some(DockerQuery {
        container,
        folder,
        workspace,
    }))
}

pub fn container_target(url: &str) -> Option<(String, Option<String>)> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    let parsed = container_query_full(query).ok()??;
    Some((parsed.container, parsed.folder))
}

pub fn container_workspace_target(url: &str) -> Option<(String, Option<String>)> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    let parsed = container_query_full(query).ok()??;
    Some((parsed.container, parsed.workspace))
}

pub fn container_page_url(
    base: &str,
    container: &str,
    key: &str,
    folder: Option<&str>,
    workspace: Option<&str>,
) -> String {
    let base = base.trim_end_matches('/');
    let mut url = format!(
        "{base}/?container={}&containerKey={}",
        encode_query(container),
        encode_query(key)
    );
    if let Some(workspace) = workspace {
        url.push_str("&containerWorkspace=");
        url.push_str(&encode_query(workspace));
    } else if let Some(folder) = folder {
        url.push_str("&containerFolder=");
        url.push_str(&encode_query(folder));
    }
    url
}

fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(windows)]
fn hide_window_std(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window_std(_cmd: &mut std::process::Command) {}

pub(crate) fn parse_docker_ps_output(output: &str) -> Vec<DockerContainer> {
    let mut list = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(4, '\t');
        let Some(id) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(name) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let image = parts.next().map(str::trim).unwrap_or("").to_owned();
        let status = parts.next().map(str::trim).unwrap_or("").to_owned();
        if validate_container(name).is_ok() {
            list.push(DockerContainer {
                id: id.to_owned(),
                name: name.to_owned(),
                image,
                status,
            });
        }
    }
    list
}

/// Lists currently running Docker containers via `docker ps`.
pub fn list_running_containers() -> Result<Vec<DockerContainer>, String> {
    let mut cmd = std::process::Command::new("docker");
    cmd.args([
        "ps",
        "--format",
        "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    hide_window_std(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run docker ps (is Docker installed and running?): {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("docker ps exited with {}", output.status)
        } else {
            format!("docker ps failed: {stderr}")
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_docker_ps_output(&stdout))
}

struct ContainerSession {
    endpoint: DockerEndpoint,
    #[allow(dead_code)]
    upstream_port: Arc<AtomicU16>,
    proxy_task: tokio::task::JoinHandle<()>,
    bridge_task: tokio::task::JoinHandle<()>,
    container: String,
    token_name: String,
}

impl Drop for ContainerSession {
    fn drop(&mut self) {
        self.proxy_task.abort();
        self.bridge_task.abort();
        let container = self.container.clone();
        let token_name = self.token_name.clone();
        let _ = std::thread::spawn(move || {
            let script = format!(
                "f=\"$HOME/.vscode-server-native/.pid-{token_name}\"; \
                 if [ -f \"$f\" ]; then kill \"$(cat \"$f\")\" 2>/dev/null || true; rm -f \"$f\"; fi; \
                 rm -f \"$HOME/.vscode-server-native/.token-{token_name}\""
            );
            let mut cmd = std::process::Command::new("docker");
            cmd.args(["exec", &container, "sh", "-c", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_window_std(&mut cmd);
            let _ = cmd.status();
        });
    }
}

pub struct DockerManager {
    commit: String,
    public_origin: String,
    key: String,
    server_cache: Arc<LinuxServerCache>,
    tokens: Mutex<HashMap<String, String>>,
    sessions: Mutex<HashMap<String, Arc<ContainerSession>>>,
    start_lock: tokio::sync::Mutex<()>,
}

impl DockerManager {
    pub fn new(
        commit: String,
        public_origin: String,
        state: PathBuf,
        vendor: PathBuf,
        scripts: PathBuf,
    ) -> Self {
        Self::new_with_cache(
            commit,
            public_origin,
            Arc::new(LinuxServerCache::new(state, vendor, scripts)),
        )
    }

    pub fn new_with_cache(
        commit: String,
        public_origin: String,
        server_cache: Arc<LinuxServerCache>,
    ) -> Self {
        Self {
            commit,
            public_origin,
            key: random_token(),
            server_cache,
            tokens: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            start_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn token_for(&self, container: &str) -> String {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .entry(container.to_owned())
            .or_insert_with(random_token)
            .clone()
    }

    pub fn host_for_authority(&self, authority: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut dead = Vec::new();
        let found = sessions.iter().find_map(|(name, session)| {
            if session.proxy_task.is_finished() || session.bridge_task.is_finished() {
                dead.push(name.clone());
                return None;
            }
            (session.endpoint.proxy_authority() == authority).then(|| name.clone())
        });
        for name in dead {
            sessions.remove(&name);
        }
        found
    }

    pub fn shutdown_all(&self) {
        let sessions: Vec<_> =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(sessions);
    }

    pub async fn ensure_session(&self, container: &str) -> Result<DockerEndpoint, String> {
        validate_container(container)?;
        if let Some(endpoint) = self.live_endpoint(container) {
            return Ok(endpoint);
        }
        let _guard = self.start_lock.lock().await;
        if let Some(endpoint) = self.live_endpoint(container) {
            return Ok(endpoint);
        }
        let (arch, installed) = probe_container(container, &self.commit).await?;
        if !installed {
            let tarball = self.server_cache.ensure(&self.commit, arch).await?;
            install_container_server(container, &self.commit, arch, &tarball).await?;
        }
        let token = self.token_for(container);
        let token_name = random_token();
        let (remote_port, node_path) =
            start_container_server(container, &self.commit, arch, &token, &token_name).await?;
        let (bridge_port, bridge_task) =
            start_container_tcp_bridge(container.to_owned(), node_path, remote_port).await?;
        let upstream_port = Arc::new(AtomicU16::new(bridge_port));
        let reconnect_now = Arc::new(Notify::new());
        let (proxy_port, proxy_task) = remote_proxy::start_dynamic(
            upstream_port.clone(),
            self.public_origin.clone(),
            Some(reconnect_now),
            None,
        )
        .await?;
        let endpoint = DockerEndpoint {
            container: container.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(ContainerSession {
            endpoint: endpoint.clone(),
            upstream_port,
            proxy_task,
            bridge_task,
            container: container.to_owned(),
            token_name,
        });
        let previous = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(container.to_owned(), session);
        drop(previous);
        crate::host_log!(
            "INFO",
            "Docker container session ready: {container} (proxy=127.0.0.1:{proxy_port})"
        );
        Ok(endpoint)
    }

    fn live_endpoint(&self, container: &str) -> Option<DockerEndpoint> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(container)?;
        if session.proxy_task.is_finished() || session.bridge_task.is_finished() {
            sessions.remove(container);
            None
        } else {
            Some(session.endpoint.clone())
        }
    }
}

async fn probe_container(container: &str, commit: &str) -> Result<(LinuxArch, bool), String> {
    let script = format!(
        "LC_ALL=C uname -s -m; \
         for a in x64 arm64; do \
           if [ -x \"$HOME/.vscode-server-native/{commit}-$a/bin/code-server\" ]; then echo \"INSTALLED:$a\"; fi; \
         done"
    );
    let mut cmd = Command::new("docker");
    cmd.args(["exec", container, "sh", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let output = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("docker exec probe timed out for {container}"))?
        .map_err(|e| format!("failed to run docker exec for {container}: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "docker exec probe failed for {container} ({}): {stderr}",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let os = parts.next().unwrap_or("");
    let machine = parts.next().unwrap_or("");
    if os != "Linux" {
        return Err(format!(
            "unsupported container OS for {container}: {os} (only Linux containers are supported)"
        ));
    }
    let arch = match machine {
        "x86_64" | "amd64" => LinuxArch::X64,
        "aarch64" | "arm64" => LinuxArch::Arm64,
        other => {
            return Err(format!(
                "unsupported container architecture for {container}: {other}"
            ));
        }
    };
    let marker = format!("INSTALLED:{}", arch.tag());
    let installed = stdout.lines().any(|line| line.trim() == marker);
    Ok((arch, installed))
}

async fn install_container_server(
    container: &str,
    commit: &str,
    arch: LinuxArch,
    tarball: &Path,
) -> Result<(), String> {
    let dir = format!("$HOME/.vscode-server-native/{commit}-{}", arch.tag());
    let script = format!(
        "set -eu; tmp=\"{dir}.tmp.$$\"; rm -rf \"$tmp\"; mkdir -p \"$tmp\"; \
         tar -xzf - --strip-components=1 -C \"$tmp\"; \
         rm -rf \"{dir}\"; mv \"$tmp\" \"{dir}\""
    );
    let mut cmd = Command::new("docker");
    cmd.args(["exec", "-i", container, "sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn docker exec install for {container}: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut file = tokio::fs::File::open(tarball)
        .await
        .map_err(|e| format!("open Linux server tarball {}: {e}", tarball.display()))?;
    let copy_result = tokio::time::timeout(INSTALL_TIMEOUT, async {
        tokio::io::copy(&mut file, &mut stdin).await?;
        stdin.shutdown().await?;
        Ok::<(), std::io::Error>(())
    })
    .await;
    drop(stdin);
    let output = tokio::time::timeout(LIST_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("docker install cleanup timed out for {container}"))?
        .map_err(|e| format!("wait for docker install: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "install Linux server in container {container} failed ({}): {stderr}",
            output.status
        ));
    }
    match copy_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("stream Linux server tarball to {container}: {e}")),
        Err(_) => Err(format!(
            "installing Linux server in container {container} timed out"
        )),
    }
}

async fn start_container_server(
    container: &str,
    commit: &str,
    arch: LinuxArch,
    token: &str,
    token_name: &str,
) -> Result<(u16, String), String> {
    let dir = format!("$HOME/.vscode-server-native/{commit}-{}", arch.tag());
    let script = format!(
        "set -eu; \
         root=\"$HOME/.vscode-server-native\"; mkdir -p \"$root\"; \
         tok=\"$root/.token-{token_name}\"; pidf=\"$root/.pid-{token_name}\"; logf=\"$root/.log-{token_name}\"; \
         umask 077; cat > \"$tok\"; \
         echo \"NODE_BIN:{dir}/node\"; \
         nohup \"{dir}/bin/code-server\" --host 127.0.0.1 --port 0 --connection-token-file \"$tok\" \
           --accept-server-license-terms --telemetry-level off > \"$logf\" 2>&1 < /dev/null & \
         pid=$!; echo \"$pid\" > \"$pidf\"; \
         i=0; while [ $i -lt 300 ]; do \
           if grep -q '{LISTEN_PREFIX}' \"$logf\" 2>/dev/null; then \
             grep -m1 '{LISTEN_PREFIX}' \"$logf\"; exit 0; \
           fi; \
           if ! kill -0 \"$pid\" 2>/dev/null; then \
             cat \"$logf\" >&2; exit 1; \
           fi; \
           sleep 0.1; i=$((i+1)); \
         done; \
         cat \"$logf\" >&2; exit 1"
    );
    let mut cmd = Command::new("docker");
    cmd.args(["exec", "-i", container, "sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("start code-server in container {container}: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(token.as_bytes())
        .await
        .map_err(|e| format!("write container server token: {e}"))?;
    stdin
        .shutdown()
        .await
        .map_err(|e| format!("close container server stdin: {e}"))?;
    drop(stdin);

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let drain = remote_proxy::drain_stderr(stderr, stderr_log.clone(), 8192);
    let mut lines = BufReader::new(stdout).lines();

    let result = tokio::time::timeout(START_TIMEOUT, async {
        let mut node_bin = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(rest) = line.strip_prefix("NODE_BIN:") {
                node_bin = rest.trim().to_owned();
                continue;
            }
            if let Some(port) = line
                .split(LISTEN_PREFIX)
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|num| num.parse::<u16>().ok())
                .filter(|&port| port > 0)
            {
                return Ok((port, node_bin));
            }
        }
        Err(format!(
            "code-server in container {container} exited before reporting a port"
        ))
    })
    .await;

    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    match result {
        Ok(Ok((port, node_bin))) if !node_bin.is_empty() => Ok((port, node_bin)),
        Ok(Ok(_)) => Err(format!(
            "code-server in container {container} did not report its node path"
        )),
        Ok(Err(error)) => Err(format!(
            "{error}; stderr: {}",
            remote_proxy::log_tail(&stderr_log)
        )),
        Err(_) => {
            let _ = child.start_kill();
            Err(format!(
                "code-server in container {container} timed out after {}s; stderr: {}",
                START_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ))
        }
    }
}

/// Bridges each local loopback TCP connection into `127.0.0.1:<remote_port>`
/// inside the Docker container via `docker exec -i <container> <node_path>`.
async fn start_container_tcp_bridge(
    container: String,
    node_path: String,
    remote_port: u16,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("bind Docker TCP bridge: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Docker TCP bridge local_addr: {e}"))?
        .port();
    let bridge_script = format!(
        "const net=require('net');\
         const s=net.connect({remote_port},'127.0.0.1');\
         process.stdin.pipe(s);\
         s.pipe(process.stdout);\
         s.on('error',()=>process.exit(1));\
         s.on('end',()=>process.exit(0));\
         process.stdin.on('end',()=>s.end());"
    );
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let container = container.clone();
            let node_path = node_path.clone();
            let bridge_script = bridge_script.clone();
            tokio::spawn(async move {
                let _ = relay_connection(stream, &container, &node_path, &bridge_script).await;
            });
        }
    });
    Ok((port, task))
}

async fn relay_connection(
    mut stream: TcpStream,
    container: &str,
    node_path: &str,
    bridge_script: &str,
) -> Result<(), String> {
    let mut cmd = Command::new("docker");
    cmd.args(["exec", "-i", container, node_path, "-e", bridge_script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn docker exec relay: {e}"))?;
    let mut child_in = child.stdin.take().unwrap();
    let mut child_out = child.stdout.take().unwrap();
    let (mut tcp_read, mut tcp_write) = stream.split();
    let to_container = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = tcp_read.read(&mut buf).await?;
            if n == 0 {
                let _ = child_in.shutdown().await;
                break;
            }
            child_in.write_all(&buf[..n]).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let from_container = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = child_out.read(&mut buf).await?;
            if n == 0 {
                let _ = tcp_write.shutdown().await;
                break;
            }
            tcp_write.write_all(&buf[..n]).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let _ = tokio::join!(to_container, from_container);
    let _ = child.start_kill();
    let _ = child.wait().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_container_names_and_rejects_injection() {
        assert!(validate_container("my-app_1.dev").is_ok());
        assert!(validate_container("a1b2c3d4e5f6").is_ok());
        assert!(validate_container("").is_err());
        assert!(validate_container("-bad").is_err());
        assert!(validate_container("bad;rm").is_err());
        assert!(validate_container("bad name").is_err());
        assert!(validate_container("bad/name").is_err());
    }

    #[test]
    fn parses_hex_and_plain_attached_container_authority() {
        // Hex of `{"containerName":"/my-dev"}`
        let hex = "7b22636f6e7461696e65724e616d65223a222f6d792d646576227d";
        assert_eq!(parse_attached_container_authority(hex).unwrap(), "my-dev");
        assert_eq!(
            parse_attached_container_authority("plain-box").unwrap(),
            "plain-box"
        );
        assert!(parse_attached_container_authority("-flag").is_err());
        assert!(parse_attached_container_authority("").is_err());
    }

    #[test]
    fn parses_docker_ps_output() {
        let sample = "abc123\tdev-box\tubuntu:24.04\tUp 2 hours\n\
                      def456\t-bad\timage\tUp 1 min\n\
                      ghi789\tweb_1\tnode:22\tUp 5 minutes\n";
        let list = parse_docker_ps_output(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "abc123");
        assert_eq!(list[0].name, "dev-box");
        assert_eq!(list[0].image, "ubuntu:24.04");
        assert_eq!(list[1].name, "web_1");
    }

    #[test]
    fn container_page_url_round_trips_targets() {
        let url = container_page_url(
            "http://127.0.0.1:8015",
            "dev-box",
            "secret-key",
            Some("/workspace/app"),
            None,
        );
        assert_eq!(
            container_target(&url),
            Some(("dev-box".to_owned(), Some("/workspace/app".to_owned())))
        );
        let ws_url = container_page_url(
            "http://127.0.0.1:8015",
            "dev-box",
            "secret-key",
            None,
            Some("/workspace/demo.code-workspace"),
        );
        assert_eq!(
            container_workspace_target(&ws_url),
            Some((
                "dev-box".to_owned(),
                Some("/workspace/demo.code-workspace".to_owned())
            ))
        );
    }
}
