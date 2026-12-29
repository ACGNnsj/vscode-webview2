//! Attach-to-running-Docker-container backend for remote windows.
//!
//! Runs the commit-pinned Linux `vscode-reh` server inside a running Linux
//! Docker container via `docker exec`, bridges local loopback TCP connections
//! into the container's loopback port using the bundled Node runtime (no `-p`
//! port publishing or extra container tools required), and reuses the shared
//! `remote_proxy` HTTP/WebSocket proxy and `LinuxServerCache`.

use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedContainerQuery;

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
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

pub fn query_param(query: &str, name: &str) -> Option<String> {
    crate::ssh::query_param(query, name)
}

fn strict_query_param(query: &str, name: &str) -> Result<Option<String>, MalformedContainerQuery> {
    let mut found = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some(parts) => parts,
            None => {
                if pair == name {
                    return Err(MalformedContainerQuery);
                }
                continue;
            }
        };
        if key != name {
            continue;
        }
        let decoded = percent_decode_strict(value).ok_or(MalformedContainerQuery)?;
        found = Some(decoded);
    }
    Ok(found)
}

fn percent_decode_strict(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn container_query_full(query: &str) -> Result<Option<DockerQuery>, MalformedContainerQuery> {
    let container = strict_query_param(query, "container")?;
    let _ = strict_query_param(query, "containerKey")?;
    let folder = strict_query_param(query, "containerFolder")?;
    let workspace = strict_query_param(query, "containerWorkspace")?;
    let Some(container) = container else {
        if folder.is_some() || workspace.is_some() {
            return Err(MalformedContainerQuery);
        }
        return Ok(None);
    };
    if container.is_empty() || validate_container(&container).is_err() {
        return Err(MalformedContainerQuery);
    }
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

pub(crate) fn random_token() -> String {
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

const MANAGE_TIMEOUT: Duration = Duration::from_secs(30);
const READER_DRAIN_GRACE: Duration = Duration::from_millis(500);
const MAX_DOCKER_CLI_OUTPUT: usize = 2 * 1024 * 1024;
const DEFAULT_LOG_TAIL: u32 = 200;
const MAX_LOG_TAIL: u32 = 2000;

struct ChildKillGuard(Option<std::process::Child>);

impl ChildKillGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> Option<&mut std::process::Child> {
        self.0.as_mut()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn append_bounded(out: &mut Vec<u8>, data: &[u8], limit: usize, keep_tail: bool) {
    if limit == 0 || data.is_empty() {
        return;
    }
    if !keep_tail {
        let remaining = limit.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&data[..data.len().min(remaining)]);
        }
        return;
    }
    if data.len() >= limit {
        out.clear();
        out.extend_from_slice(&data[data.len() - limit..]);
        return;
    }
    let overflow = (out.len() + data.len()).saturating_sub(limit);
    if overflow > 0 {
        out.drain(..overflow);
    }
    out.extend_from_slice(data);
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    name: &str,
    pipe: Option<R>,
    cancel: Arc<AtomicBool>,
    keep_tail: bool,
) -> Result<std::sync::mpsc::Receiver<Vec<u8>>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let mut out = Vec::new();
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                while !cancel.load(Ordering::Acquire) {
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            append_bounded(&mut out, &chunk[..n], MAX_DOCKER_CLI_OUTPUT, keep_tail)
                        }
                    }
                }
            }
            let _ = tx.send(out);
        })
        .map_err(|e| format!("failed to spawn docker reader thread: {e}"))?;
    Ok(rx)
}

fn run_docker_cli_capture(
    args: &[&str],
    action: &str,
    timeout: Duration,
    keep_tail: bool,
) -> Result<(String, String), String> {
    let mut cmd = std::process::Command::new("docker");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_window_std(&mut cmd);
    let mut child = ChildKillGuard::new(cmd.spawn().map_err(|e| {
        format!("failed to run docker {action} (is Docker installed and running?): {e}")
    })?);
    let stdout_pipe = child.as_mut().and_then(|c| c.stdout.take());
    let stderr_pipe = child.as_mut().and_then(|c| c.stderr.take());
    let cancel = Arc::new(AtomicBool::new(false));
    let stdout_rx =
        spawn_bounded_pipe_reader("docker-stdout", stdout_pipe, Arc::clone(&cancel), keep_tail)?;
    let stderr_rx = match spawn_bounded_pipe_reader(
        "docker-stderr",
        stderr_pipe,
        Arc::clone(&cancel),
        keep_tail,
    ) {
        Ok(rx) => rx,
        Err(err) => {
            cancel.store(true, Ordering::Release);
            return Err(err);
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        let Some(proc_handle) = child.as_mut() else {
            return Err(format!("docker {action} child missing"));
        };
        match proc_handle.try_wait() {
            Ok(Some(status)) => {
                child.disarm();
                break status;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    child.kill_and_reap();
                    cancel.store(true, Ordering::Release);
                    return Err(format!(
                        "docker {action} timed out after {}s (is Docker Desktop running?)",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                child.kill_and_reap();
                cancel.store(true, Ordering::Release);
                return Err(format!("wait for docker {action}: {e}"));
            }
        }
    };
    let drain_deadline = Instant::now() + READER_DRAIN_GRACE;
    let stdout_bytes = stdout_rx
        .recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    let stderr_bytes = stderr_rx
        .recv_timeout(drain_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    cancel.store(true, Ordering::Release);
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("docker {action} exited with {status}")
        } else {
            format!("docker {action} failed: {stderr}")
        });
    }
    Ok((
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

fn run_docker_cli_with_timeout(
    args: &[&str],
    action: &str,
    timeout: Duration,
) -> Result<String, String> {
    run_docker_cli_capture(args, action, timeout, false).map(|(stdout, _)| stdout)
}

fn clamp_log_tail(tail: u32) -> u32 {
    if tail == 0 {
        DEFAULT_LOG_TAIL
    } else {
        tail.min(MAX_LOG_TAIL)
    }
}

fn extract_rfc3339_prefix(line: &str) -> Option<&str> {
    let token = line.split_whitespace().next()?;
    let bytes = token.as_bytes();
    if bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && (bytes[10] == b'T' || bytes[10] == b't')
        && bytes[13] == b':'
        && bytes[16] == b':'
    {
        Some(token)
    } else {
        None
    }
}

fn merge_timestamped_log_streams(stdout: &str, stderr: &str) -> String {
    let out_trimmed = stdout.trim_end();
    let err_trimmed = stderr.trim_end();
    if out_trimmed.is_empty() {
        return err_trimmed.to_owned();
    }
    if err_trimmed.is_empty() {
        return out_trimmed.to_owned();
    }
    let mut entries: Vec<(Option<&str>, u8, usize, &str)> = Vec::new();
    for (idx, line) in out_trimmed.lines().enumerate() {
        entries.push((extract_rfc3339_prefix(line), 0, idx, line));
    }
    for (idx, line) in err_trimmed.lines().enumerate() {
        entries.push((extract_rfc3339_prefix(line), 1, idx, line));
    }
    if entries.iter().all(|(ts, _, _, _)| ts.is_some()) {
        entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    }
    entries
        .into_iter()
        .map(|(_, _, _, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn list_containers_with_mode(include_all: bool) -> Result<Vec<DockerContainer>, String> {
    let mut args = vec!["ps"];
    if include_all {
        args.push("-a");
    }
    args.extend_from_slice(&["--format", "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}"]);
    let stdout = run_docker_cli_with_timeout(&args, "ps", LIST_TIMEOUT)?;
    Ok(parse_docker_ps_output(&stdout))
}

/// Lists currently running Docker containers via `docker ps` with a strict
/// deadline so a wedged Docker daemon never stalls the native I/O worker pool.
pub fn list_running_containers() -> Result<Vec<DockerContainer>, String> {
    list_containers_with_mode(false)
}

/// Lists all Docker containers (running and stopped) via `docker ps -a`.
pub fn list_all_containers() -> Result<Vec<DockerContainer>, String> {
    list_containers_with_mode(true)
}

/// Stops a running Docker container via `docker stop`.
pub fn stop_container(container: &str) -> Result<(), String> {
    validate_container(container)?;
    let _ = run_docker_cli_with_timeout(&["stop", "--", container], "stop", MANAGE_TIMEOUT)?;
    Ok(())
}

/// Removes a Docker container via `docker rm` (optionally with `-f`).
pub fn remove_container(container: &str, force: bool) -> Result<(), String> {
    validate_container(container)?;
    let args: Vec<&str> = if force {
        vec!["rm", "-f", "--", container]
    } else {
        vec!["rm", "--", container]
    };
    let _ = run_docker_cli_with_timeout(&args, "rm", MANAGE_TIMEOUT)?;
    Ok(())
}

/// Starts a stopped Docker container via `docker start`.
pub fn start_container(container: &str) -> Result<(), String> {
    validate_container(container)?;
    let _ = run_docker_cli_with_timeout(&["start", "--", container], "start", MANAGE_TIMEOUT)?;
    Ok(())
}

/// Fetches recent logs for a Docker container via `docker logs --timestamps --tail`.
pub fn container_logs(container: &str, tail: u32) -> Result<String, String> {
    validate_container(container)?;
    let tail_str = clamp_log_tail(tail).to_string();
    let (stdout, stderr) = run_docker_cli_capture(
        &["logs", "--timestamps", "--tail", &tail_str, "--", container],
        "logs",
        MANAGE_TIMEOUT,
        true,
    )?;
    Ok(merge_timestamped_log_streams(&stdout, &stderr))
}

fn spawn_container_cleanup(container: String, user: Option<String>, token_name: String) {
    let _ = std::thread::spawn(move || {
        let script = format!(
            "root=\"$HOME/.vscode-server-native\"; \
             f=\"$root/.pid-{token_name}\"; \
             if [ -f \"$f\" ]; then kill \"$(cat \"$f\")\" 2>/dev/null || true; fi; \
             rm -f \"$f\" \"$root/.token-{token_name}\" \"$root/.log-{token_name}\""
        );
        let mut cmd = std::process::Command::new("docker");
        cmd.arg("exec");
        if let Some(ref u) = user {
            cmd.args(["-u", u]);
        }
        cmd.args([&container, "sh", "-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_window_std(&mut cmd);
        if let Ok(mut child) = cmd.spawn() {
            let deadline = Instant::now() + LIST_TIMEOUT;
            while matches!(child.try_wait(), Ok(None)) {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
}

/// Owns cleanup of a remote container `code-server` attempt from the moment
/// startup begins until transferred into a live `ContainerSession`.
struct ContainerServerGuard {
    container: String,
    user: Option<String>,
    token_name: String,
    armed: bool,
}

impl ContainerServerGuard {
    fn new(container: String, user: Option<String>, token_name: String) -> Self {
        Self {
            container,
            user,
            token_name,
            armed: true,
        }
    }

    fn token_name(&self) -> &str {
        &self.token_name
    }
}

impl Drop for ContainerServerGuard {
    fn drop(&mut self) {
        if self.armed {
            spawn_container_cleanup(
                self.container.clone(),
                self.user.clone(),
                self.token_name.clone(),
            );
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerForwardedPort {
    pub host: String,
    pub local_port: u16,
    pub remote_port: u16,
}

struct ContainerForward {
    local_port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ContainerForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ContainerSession {
    endpoint: DockerEndpoint,
    remote_server_port: u16,
    node_path: String,
    #[allow(dead_code)]
    upstream_port: Arc<AtomicU16>,
    alive: Arc<AtomicBool>,
    proxy_task: tokio::task::JoinHandle<()>,
    bridge_task: tokio::task::JoinHandle<()>,
    guard: ContainerServerGuard,
}

impl ContainerSession {
    fn is_locally_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
            && !self.proxy_task.is_finished()
            && !self.bridge_task.is_finished()
    }
}

impl Drop for ContainerSession {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        self.proxy_task.abort();
        self.bridge_task.abort();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortAttributes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_auto_forward: Option<String>,
}

pub struct DockerManager {
    commit: String,
    public_origin: String,
    key: String,
    server_cache: Arc<LinuxServerCache>,
    tokens: Mutex<HashMap<String, String>>,
    sessions: Mutex<HashMap<String, Arc<ContainerSession>>>,
    forwards: Mutex<HashMap<(String, u16), ContainerForward>>,
    container_users: Mutex<HashMap<String, String>>,
    container_envs: Mutex<HashMap<String, BTreeMap<String, String>>>,
    ports_attributes: Mutex<HashMap<String, BTreeMap<u16, PortAttributes>>>,
    other_ports_attributes: Mutex<HashMap<String, PortAttributes>>,
    start_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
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
            forwards: Mutex::new(HashMap::new()),
            container_users: Mutex::new(HashMap::new()),
            container_envs: Mutex::new(HashMap::new()),
            ports_attributes: Mutex::new(HashMap::new()),
            other_ports_attributes: Mutex::new(HashMap::new()),
            start_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Associates a Dev Container's configured `remoteUser` with `container`
    /// so `code-server` installation, startup, and cleanup run under that account.
    pub fn set_container_user(&self, container: &str, user: Option<&str>) {
        let mut users = self
            .container_users
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match user {
            Some(u) if !u.is_empty() && !u.starts_with('-') => {
                users.insert(container.to_owned(), u.to_owned());
            }
            _ => {
                users.remove(container);
            }
        }
    }

    fn container_user(&self, container: &str) -> Option<String> {
        self.container_users
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(container)
            .cloned()
    }

    /// Associates a Dev Container's configured `remoteEnv` with `container`
    /// so `code-server` inherits those variables on startup.
    pub fn set_container_env(&self, container: &str, env: &BTreeMap<String, String>) {
        let mut envs = self
            .container_envs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if env.is_empty() {
            envs.remove(container);
        } else {
            envs.insert(container.to_owned(), env.clone());
        }
    }

    fn container_env(&self, container: &str) -> BTreeMap<String, String> {
        self.container_envs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(container)
            .cloned()
            .unwrap_or_default()
    }

    /// Associates a Dev Container's `portsAttributes` with `container` so
    /// `/docker/detected-ports` can expose port labels and auto-forward policies.
    pub fn set_ports_attributes(&self, container: &str, attrs: &BTreeMap<u16, PortAttributes>) {
        let mut map = self
            .ports_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if attrs.is_empty() {
            map.remove(container);
        } else {
            map.insert(container.to_owned(), attrs.clone());
        }
    }

    pub fn ports_attributes(&self, container: &str) -> BTreeMap<u16, PortAttributes> {
        self.ports_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(container)
            .cloned()
            .unwrap_or_default()
    }

    /// Associates a Dev Container's `otherPortsAttributes` default policy with `container`.
    pub fn set_other_ports_attributes(&self, container: &str, attr: Option<&PortAttributes>) {
        let mut map = self
            .other_ports_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match attr {
            Some(a) => {
                map.insert(container.to_owned(), a.clone());
            }
            None => {
                map.remove(container);
            }
        }
    }

    pub fn other_ports_attributes(&self, container: &str) -> Option<PortAttributes> {
        self.other_ports_attributes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(container)
            .cloned()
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
            if !session.is_locally_alive() {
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
        let forwards: Vec<_> =
            std::mem::take(&mut *self.forwards.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(forwards);
    }

    pub fn list_forwards(&self, container: Option<&str>) -> Vec<DockerForwardedPort> {
        let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
        forwards.retain(|_, fwd| !fwd.task.is_finished());
        let mut list: Vec<_> = forwards
            .iter()
            .filter(|((name, _), _)| container.is_none_or(|want| name == want))
            .map(|((name, remote_port), fwd)| DockerForwardedPort {
                host: name.clone(),
                local_port: fwd.local_port,
                remote_port: *remote_port,
            })
            .collect();
        list.sort_by(|a, b| a.host.cmp(&b.host).then(a.remote_port.cmp(&b.remote_port)));
        list
    }

    pub fn stop_forward(&self, container: &str, remote_port: u16) -> Result<bool, String> {
        validate_container(container)?;
        if remote_port == 0 {
            return Err("remote port must be between 1 and 65535".to_owned());
        }
        let removed = self
            .forwards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(container.to_owned(), remote_port));
        Ok(removed.is_some())
    }

    pub async fn forward_port(
        &self,
        container: &str,
        remote_port: u16,
        preferred_local: Option<u16>,
    ) -> Result<DockerForwardedPort, String> {
        validate_container(container)?;
        if remote_port == 0 {
            return Err("remote port must be between 1 and 65535".to_owned());
        }
        if preferred_local == Some(0) {
            return Err("local port must be between 1 and 65535".to_owned());
        }
        let key = (container.to_owned(), remote_port);
        {
            let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = forwards.get(&key) {
                if !existing.task.is_finished()
                    && preferred_local.is_none_or(|want| want == existing.local_port)
                {
                    return Ok(DockerForwardedPort {
                        host: container.to_owned(),
                        local_port: existing.local_port,
                        remote_port,
                    });
                }
                if existing.task.is_finished() {
                    forwards.remove(&key);
                }
            }
        }
        let node_path = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(container)
                .filter(|s| s.is_locally_alive())
                .map(|s| s.node_path.clone())
        }
        .ok_or_else(|| format!("no active Docker session for container {container}"))?;

        let listener = bind_forward_listener(preferred_local, remote_port).await?;
        let (local_port, task) = spawn_container_tcp_bridge(
            listener,
            container.to_owned(),
            node_path,
            remote_port,
            None,
        )?;
        let new_forward = ContainerForward { local_port, task };
        {
            let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = forwards.get(&key) {
                if !existing.task.is_finished()
                    && preferred_local.is_none_or(|want| want == existing.local_port)
                {
                    let existing_local = existing.local_port;
                    drop(new_forward);
                    return Ok(DockerForwardedPort {
                        host: container.to_owned(),
                        local_port: existing_local,
                        remote_port,
                    });
                }
            }
            let previous = forwards.insert(key, new_forward);
            drop(previous);
        }
        crate::host_log!(
            "INFO",
            "started Docker port forward {container}: 127.0.0.1:{local_port} -> 127.0.0.1:{remote_port}"
        );
        Ok(DockerForwardedPort {
            host: container.to_owned(),
            local_port,
            remote_port,
        })
    }

    pub async fn detect_listening_ports(&self, container: &str) -> Result<Vec<u16>, String> {
        validate_container(container)?;
        let server_port = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(container)
                .filter(|s| s.is_locally_alive())
                .map(|s| s.remote_server_port)
        };
        let Some(server_port) = server_port else {
            return Ok(Vec::new());
        };
        let mut cmd = Command::new("docker");
        cmd.args([
            "exec",
            container,
            "sh",
            "-c",
            "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null || true",
        ]);
        let label = format!("detecting listening ports in container {container}");
        let text = remote_proxy::run_probe_stdout(cmd, &label, LIST_TIMEOUT).await?;
        let mut ports = crate::ssh::parse_proc_net_tcp_listening(&text);
        let active: std::collections::HashSet<u16> = self
            .list_forwards(Some(container))
            .into_iter()
            .map(|f| f.remote_port)
            .collect();
        ports.retain(|port| *port != server_port && !active.contains(port));
        Ok(ports)
    }

    fn container_lock(&self, container: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.start_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks
            .entry(container.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub async fn ensure_session(&self, container: &str) -> Result<DockerEndpoint, String> {
        validate_container(container)?;
        let lock = self.container_lock(container);
        let _guard = lock.lock().await;
        let user = self.container_user(container);
        if let Some((endpoint, token_name)) = self.live_session(container) {
            if probe_container_server_alive(container, user.as_deref(), &token_name).await {
                return Ok(endpoint);
            }
            let stale = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(container);
            drop(stale);
        }
        ensure_container_running(container).await?;
        let (arch, installed) = probe_container(container, user.as_deref(), &self.commit).await?;
        if !installed {
            let tarball = self.server_cache.ensure(&self.commit, arch).await?;
            install_container_server(container, user.as_deref(), &self.commit, arch, &tarball)
                .await?;
        }
        let token = self.token_for(container);
        let token_name = random_token();
        let cleanup_guard =
            ContainerServerGuard::new(container.to_owned(), user.clone(), token_name.clone());
        let remote_env = self.container_env(container);
        let (remote_port, node_path) = start_container_server(
            container,
            user.as_deref(),
            &remote_env,
            &self.commit,
            arch,
            &token,
            &token_name,
        )
        .await?;
        let alive = Arc::new(AtomicBool::new(true));
        let (bridge_port, bridge_task) = start_container_tcp_bridge(
            container.to_owned(),
            node_path.clone(),
            remote_port,
            alive.clone(),
        )
        .await?;
        let upstream_port = Arc::new(AtomicU16::new(bridge_port));
        let reconnect_now = Arc::new(Notify::new());
        let (proxy_port, proxy_task) = match remote_proxy::start_dynamic(
            upstream_port.clone(),
            self.public_origin.clone(),
            Some(reconnect_now),
            None,
        )
        .await
        {
            Ok(started) => started,
            Err(error) => {
                bridge_task.abort();
                return Err(error);
            }
        };
        let endpoint = DockerEndpoint {
            container: container.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(ContainerSession {
            endpoint: endpoint.clone(),
            remote_server_port: remote_port,
            node_path,
            upstream_port,
            alive,
            proxy_task,
            bridge_task,
            guard: cleanup_guard,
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

    fn live_session(&self, container: &str) -> Option<(DockerEndpoint, String)> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(container)?;
        if !session.is_locally_alive() {
            sessions.remove(container);
            None
        } else {
            Some((
                session.endpoint.clone(),
                session.guard.token_name().to_owned(),
            ))
        }
    }
}

fn docker_exec_cmd(container: &str, user: Option<&str>, interactive: bool) -> Command {
    let mut cmd = Command::new("docker");
    cmd.arg("exec");
    if interactive {
        cmd.arg("-i");
    }
    if let Some(u) = user {
        if !u.is_empty() && !u.starts_with('-') {
            cmd.args(["-u", u]);
        }
    }
    cmd.arg(container);
    cmd
}

async fn probe_container_server_alive(
    container: &str,
    user: Option<&str>,
    token_name: &str,
) -> bool {
    let script = format!(
        "f=\"$HOME/.vscode-server-native/.pid-{token_name}\"; \
         [ -f \"$f\" ] && kill -0 \"$(cat \"$f\")\" 2>/dev/null"
    );
    let mut cmd = docker_exec_cmd(container, user, false);
    cmd.args(["sh", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    matches!(
        tokio::time::timeout(LIST_TIMEOUT, cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn ensure_container_running(container: &str) -> Result<(), String> {
    let mut inspect = Command::new("docker");
    inspect.args(["inspect", "--format", "{{.State.Running}}", container]);
    let running = remote_proxy::run_probe_stdout(
        inspect,
        &format!("inspect container {container}"),
        Duration::from_secs(10),
    )
    .await?;
    if running.trim().eq_ignore_ascii_case("true") {
        return Ok(());
    }
    let mut start = Command::new("docker");
    start.args(["start", container]);
    remote_proxy::run_probe_stdout(
        start,
        &format!("start stopped container {container}"),
        Duration::from_secs(30),
    )
    .await?;
    Ok(())
}

async fn probe_container(
    container: &str,
    user: Option<&str>,
    commit: &str,
) -> Result<(LinuxArch, bool), String> {
    let script = format!(
        "LC_ALL=C uname -s -m; \
         for a in linux-x64 linux-arm64; do \
           if [ -x \"$HOME/.vscode-server-native/{commit}-$a/bin/code-server\" ]; then echo \"INSTALLED:$a\"; fi; \
         done"
    );
    let mut cmd = docker_exec_cmd(container, user, false);
    cmd.args(["sh", "-c", &script])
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
    user: Option<&str>,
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
    let mut cmd = docker_exec_cmd(container, user, true);
    cmd.args(["sh", "-c", &script])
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
    user: Option<&str>,
    remote_env: &BTreeMap<String, String>,
    commit: &str,
    arch: LinuxArch,
    token: &str,
    token_name: &str,
) -> Result<(u16, String), String> {
    let dir = format!("$HOME/.vscode-server-native/{commit}-{}", arch.tag());
    let has_remote_env = !remote_env.is_empty();
    let env_step = if has_remote_env {
        format!(
            "envf=\"$root/.env-{token_name}\"; \
             \"{dir}/node\" -e 'const fs=require(\"fs\");\
             const raw=fs.readFileSync(0,\"utf8\").trim();\
             const env=raw?JSON.parse(raw):{{}};\
             const lines=[];\
             for(const [k,v] of Object.entries(env)){{\
             if(!/^[A-Za-z_][A-Za-z0-9_]*$/.test(k)||typeof v!==\"string\")continue;\
             const exp=v.replace(/\\$\\{{containerEnv:([^}}]+)\\}}/g,(_,n)=>process.env[n]??\"\");\
             lines.push(\"export \"+k+\"=\\x27\"+exp.replace(/\\x27/g,\"\\x27\\\\\\x27\\x27\")+\"\\x27\");}}\
             fs.writeFileSync(process.argv[1],lines.join(\"\\n\")+\"\\n\",{{mode:0o600}});' \"$envf\"; \
             . \"$envf\"; rm -f \"$envf\"; "
        )
    } else {
        String::new()
    };
    let script = format!(
        "set -eu; \
         root=\"$HOME/.vscode-server-native\"; mkdir -p \"$root\"; \
         tok=\"$root/.token-{token_name}\"; pidf=\"$root/.pid-{token_name}\"; logf=\"$root/.log-{token_name}\"; \
         umask 077; IFS= read -r tok_val; printf '%s' \"$tok_val\" > \"$tok\"; \
         {env_step}\
         echo \"NODE_BIN:{dir}/node\"; \
         nohup \"{dir}/bin/code-server\" --host 127.0.0.1 --port 0 --connection-token-file \"$tok\" \
           --accept-server-license-terms --telemetry-level off > \"$logf\" 2>&1 < /dev/null & \
         pid=$!; echo \"$pid\" > \"$pidf\"; \
         cleanup() {{ kill \"$pid\" 2>/dev/null || true; rm -f \"$pidf\" \"$tok\" \"$logf\"; }}; \
         i=0; while [ $i -lt 300 ]; do \
           if grep -q '{LISTEN_PREFIX}' \"$logf\" 2>/dev/null; then \
             grep -m1 '{LISTEN_PREFIX}' \"$logf\"; exit 0; \
           fi; \
           if ! kill -0 \"$pid\" 2>/dev/null; then \
             cat \"$logf\" >&2; cleanup; exit 1; \
           fi; \
           sleep 0.1; i=$((i+1)); \
         done; \
         cat \"$logf\" >&2; cleanup; exit 1"
    );
    let mut cmd = docker_exec_cmd(container, user, true);
    cmd.args(["sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("start code-server in container {container}: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut payload = format!("{token}\n");
    if has_remote_env {
        if let Ok(json) = serde_json::to_string(remote_env) {
            payload.push_str(&json);
        }
    }
    stdin
        .write_all(payload.as_bytes())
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
    let mut drain = remote_proxy::drain_stderr(stderr, stderr_log.clone(), 8192);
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

    if result.is_err() {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    if tokio::time::timeout(Duration::from_secs(2), &mut drain)
        .await
        .is_err()
    {
        drain.abort();
    }
    match result {
        Ok(Ok((port, node_bin))) if !node_bin.is_empty() => Ok((port, node_bin)),
        Ok(Ok(_)) => Err(format!(
            "code-server in container {container} did not report its node path"
        )),
        Ok(Err(error)) => Err(format!(
            "{error}; stderr: {}",
            remote_proxy::log_tail(&stderr_log)
        )),
        Err(_) => Err(format!(
            "code-server in container {container} timed out after {}s; stderr: {}",
            START_TIMEOUT.as_secs(),
            remote_proxy::log_tail(&stderr_log)
        )),
    }
}

/// Bridges each local loopback TCP connection into `127.0.0.1:<remote_port>`
/// inside the Docker container via `docker exec -i <container> <node_path>`.
async fn bind_forward_listener(
    preferred: Option<u16>,
    remote_port: u16,
) -> Result<TcpListener, String> {
    if let Some(port) = preferred {
        return TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| format!("local port {port} is unavailable: {e}"));
    }
    if remote_port > 0 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", remote_port)).await {
            return Ok(listener);
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("bind Docker forward port: {e}"))
}

fn spawn_container_tcp_bridge(
    listener: TcpListener,
    container: String,
    node_path: String,
    remote_port: u16,
    alive: Option<Arc<AtomicBool>>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let port = listener
        .local_addr()
        .map_err(|e| format!("Docker TCP bridge local_addr: {e}"))?
        .port();
    let bridge_script = format!(
        "const net=require('net');\
         function open(h,fb){{\
           const s=net.connect({remote_port},h,()=>{{process.stdin.pipe(s);s.pipe(process.stdout);}});\
           s.on('error',()=>{{if(fb)open('::1',false);else process.exit(1);}});\
           s.on('end',()=>process.exit(0));\
           process.stdin.on('end',()=>s.end());\
         }}\
         open('127.0.0.1',true);"
    );
    let task = tokio::spawn(async move {
        let mut relays = tokio::task::JoinSet::new();
        loop {
            while relays.try_join_next().is_some() {}
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let container = container.clone();
            let node_path = node_path.clone();
            let bridge_script = bridge_script.clone();
            let alive = alive.clone();
            relays.spawn(async move {
                if relay_connection(stream, &container, &node_path, &bridge_script)
                    .await
                    .is_err()
                {
                    if let Some(flag) = alive {
                        flag.store(false, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    Ok((port, task))
}

async fn start_container_tcp_bridge(
    container: String,
    node_path: String,
    remote_port: u16,
    alive: Arc<AtomicBool>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("bind Docker TCP bridge: {e}"))?;
    spawn_container_tcp_bridge(listener, container, node_path, remote_port, Some(alive))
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
            match tcp_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if child_in.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        // Always close node's stdin so the relay child exits even on read/write error.
        let _ = child_in.shutdown().await;
    };
    let from_container = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match child_out.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tcp_write.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = tcp_write.shutdown().await;
    };
    tokio::pin!(to_container);
    tokio::pin!(from_container);
    tokio::select! {
        _ = &mut to_container => {
            let _ = tokio::time::timeout(Duration::from_secs(2), from_container).await;
        }
        _ = &mut from_container => {
            let _ = tokio::time::timeout(Duration::from_secs(2), to_container).await;
        }
    }
    let status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        _ => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            None
        }
    };
    if matches!(status, Some(s) if !s.success()) {
        return Err(format!(
            "docker exec relay exited abnormally for {container}"
        ));
    }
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

    #[test]
    fn container_query_full_rejects_malformed_and_stray_keys() {
        assert!(container_query_full("folder=%2Ftmp").unwrap().is_none());
        let ok =
            container_query_full("container=dev-box&containerKey=k&containerFolder=%2Fwork%2Fapp")
                .unwrap()
                .unwrap();
        assert_eq!(ok.container, "dev-box");
        assert_eq!(ok.folder.as_deref(), Some("/work/app"));
        assert!(ok.workspace.is_none());
        assert_eq!(
            container_query_full("container=dev-box&containerFolder=%ZZ"),
            Err(MalformedContainerQuery)
        );
        assert_eq!(
            container_query_full("container=dev-box&containerKey"),
            Err(MalformedContainerQuery)
        );
        assert_eq!(
            container_query_full("container=-bad"),
            Err(MalformedContainerQuery)
        );
    }

    #[test]
    fn docker_manager_reuses_per_container_token_and_rejects_unknown_authority() {
        let dir = std::env::temp_dir().join("native-vscode-docker-test");
        let mgr = DockerManager::new(
            "abc123".to_owned(),
            "http://127.0.0.1:8015".to_owned(),
            dir.clone(),
            dir.clone(),
            dir,
        );
        let t1 = mgr.token_for("dev-box");
        let t2 = mgr.token_for("dev-box");
        let t3 = mgr.token_for("other-box");
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);
        assert!(mgr.host_for_authority("localhost:9999").is_none());
        assert!(mgr.list_forwards(None).is_empty());
        assert!(mgr.stop_forward("-bad", 3000).is_err());
        assert!(mgr.stop_forward("dev-box", 0).is_err());
        assert!(!mgr.stop_forward("dev-box", 3000).unwrap());
        mgr.set_container_user("dev-box", Some("vscode"));
        assert_eq!(mgr.container_user("dev-box").as_deref(), Some("vscode"));
        mgr.set_container_user("dev-box", Some("-bad"));
        assert!(mgr.container_user("dev-box").is_none());
        mgr.set_container_user("dev-box", Some("dev"));
        mgr.set_container_user("dev-box", None);
        assert!(mgr.container_user("dev-box").is_none());
    }

    #[test]
    fn strict_percent_decoder_rejects_signed_hex_escapes() {
        assert_eq!(
            container_query_full("container=dev-box&containerFolder=%+F"),
            Err(MalformedContainerQuery)
        );
    }

    #[test]
    fn docker_exec_cmd_and_random_token_behave_as_expected() {
        let plain = docker_exec_cmd("dev-box", None, false);
        let plain_args: Vec<String> = plain
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(plain_args, vec!["exec", "dev-box"]);

        let interactive = docker_exec_cmd("dev-box", Some("vscode"), true);
        let interactive_args: Vec<String> = interactive
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            interactive_args,
            vec!["exec", "-i", "-u", "vscode", "dev-box"]
        );

        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);

        let mgr = DockerManager::new(
            "deadbeef".into(),
            "http://127.0.0.1:0".into(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let mut env = BTreeMap::new();
        env.insert("APP_ENV".to_owned(), "dev".to_owned());
        mgr.set_container_env("dev-box", &env);
        assert_eq!(mgr.container_env("dev-box"), env);
        mgr.set_container_env("dev-box", &BTreeMap::new());
        assert!(mgr.container_env("dev-box").is_empty());

        let mut attrs = BTreeMap::new();
        attrs.insert(
            3000,
            PortAttributes {
                label: Some("Web".into()),
                on_auto_forward: Some("openBrowser".into()),
            },
        );
        mgr.set_ports_attributes("dev-box", &attrs);
        assert_eq!(mgr.ports_attributes("dev-box"), attrs);
    }

    #[test]
    fn container_log_helpers_clamp_tail_merge_timestamps_and_keep_tail() {
        assert_eq!(clamp_log_tail(0), DEFAULT_LOG_TAIL);
        assert_eq!(clamp_log_tail(50), 50);
        assert_eq!(clamp_log_tail(99999), MAX_LOG_TAIL);
        assert_eq!(merge_timestamped_log_streams("", ""), "");
        assert_eq!(merge_timestamped_log_streams("out\n", ""), "out");
        assert_eq!(merge_timestamped_log_streams("", "err\n"), "err");
        let out = "2026-12-30T01:00:01.000Z first\n2026-12-30T01:00:03.000Z third\n";
        let err = "2026-12-30T01:00:02.000Z second\n";
        assert_eq!(
            merge_timestamped_log_streams(out, err),
            "2026-12-30T01:00:01.000Z first\n2026-12-30T01:00:02.000Z second\n2026-12-30T01:00:03.000Z third"
        );

        let mut tail_buf = Vec::new();
        append_bounded(&mut tail_buf, b"abcdef", 5, true);
        assert_eq!(tail_buf, b"bcdef");
        append_bounded(&mut tail_buf, b"gh", 5, true);
        assert_eq!(tail_buf, b"defgh");

        let mut head_buf = Vec::new();
        append_bounded(&mut head_buf, b"abcdef", 5, false);
        assert_eq!(head_buf, b"abcde");
    }
}
