//! WSL2 remote backend: launches a per-distro Linux vscode-server and proxies
//! its WebSocket / remote-resource traffic over a local loopback port.
//!
//! The Workbench page stays on the host origin; only `remoteAuthority` (and
//! the folder URI) point at the proxy, so themes, secrets, the window chrome
//! and the WebView2 profile keep working unchanged.

use crate::{
    remote_proxy,
    remote_server::{LinuxArch, LinuxServerCache},
};
use rand::RngCore;
use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::Notify,
};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const LISTEN_PREFIX: &str = "Extension host agent listening on ";
const BACKOFF_SECS: &[u64] = &[1, 2, 4, 8, 15];
/// After this many consecutive failed recovery attempts the supervisor stops
/// so the next request surfaces the failure instead of serving 503 forever.
const MAX_RECOVERY_ATTEMPTS: usize = 12;

/// Pure exponential-backoff reconnect policy for WSL `code-server` recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslReconnectPolicy {
    attempt: usize,
    max_attempts: usize,
}

impl Default for WslReconnectPolicy {
    fn default() -> Self {
        Self::new(MAX_RECOVERY_ATTEMPTS)
    }
}

impl WslReconnectPolicy {
    pub fn new(max_attempts: usize) -> Self {
        Self {
            attempt: 0,
            max_attempts,
        }
    }

    /// Number of consecutive recovery attempts consumed since the last reset.
    pub fn attempts(&self) -> usize {
        self.attempt
    }

    /// Whether the retry budget has been exhausted.
    pub fn is_exhausted(&self) -> bool {
        self.attempt >= self.max_attempts
    }

    /// Returns the backoff delay for the next retry and advances the counter,
    /// or `None` once `max_attempts` has been reached.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.is_exhausted() {
            return None;
        }
        let secs = BACKOFF_SECS
            .get(self.attempt)
            .or(BACKOFF_SECS.last())
            .copied()
            .unwrap_or(15);
        self.attempt += 1;
        Some(Duration::from_secs(secs))
    }

    /// Resets the failure count after a successful recovery.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Where the Workbench should send its remote traffic for one distro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslEndpoint {
    pub distro: String,
    pub proxy_port: u16,
    pub signing_key: String,
}

impl WslEndpoint {
    /// The `remoteAuthority` and folder URI authority for this endpoint.
    pub fn proxy_authority(&self) -> String {
        format!("localhost:{}", self.proxy_port)
    }
}

struct WslSession {
    endpoint: WslEndpoint,
    /// Live WSL `code-server` loopback port, or `0` while restarting.
    /// Read on every request by `remote_proxy::start_dynamic`.
    server_port: Arc<AtomicU16>,
    proxy_task: tokio::task::JoinHandle<()>,
    /// Owns the active `wsl.exe` `code-server` child and restarts it on exit
    /// or proxy-reported upstream failure.
    supervisor_task: tokio::task::JoinHandle<()>,
    /// Woken by the proxy when upstream becomes unreachable.
    #[allow(dead_code)] // held to keep the Notify shared with proxy and supervisor
    reconnect_now: Arc<Notify>,
}

impl Drop for WslSession {
    fn drop(&mut self) {
        self.proxy_task.abort();
        // The supervisor owns the active `code-server` child with kill_on_drop(true).
        self.supervisor_task.abort();
    }
}

/// Owns one Linux `vscode-server` and one loopback proxy per WSL distro.
pub struct WslManager {
    /// The commit of the bundled Windows server; the Linux server must match
    /// it or the Workbench/server handshake refuses the connection.
    commit: String,
    allowed_origin: String,
    /// Shared commit-pinned Linux server download/cache.
    server_cache: Arc<LinuxServerCache>,
    /// Unguessable marker the host puts in every WSL page URL: a web page
    /// cannot start a WSL server by framing the fixed loopback port.
    key: String,
    /// Connection tokens outlive sessions so a window's initialization script
    /// and the server it reaches always agree, even across a restart.
    tokens: Mutex<HashMap<String, String>>,
    sessions: Mutex<HashMap<String, Arc<WslSession>>>,
    /// One initialization lock per distro: two page loads for the same distro
    /// must not start two servers (the loser would kill the winner's). The
    /// payload download goes through the cache shared with SSH, so a cold
    /// download by either transport delays the other's first window; a warm
    /// cache is served without waiting for that lock.
    ensure: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Distro names are passed as `wsl.exe` arguments and then spliced into shell
/// commands, so only a conservative character set is accepted.
pub fn validate_distro(distro: &str) -> Result<(), String> {
    if distro.is_empty()
        || distro.len() > 128
        || !distro
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid WSL distro name: {distro:?}"));
    }
    Ok(())
}

/// A Linux absolute path: rooted, no NUL and no control bytes.
pub fn validate_linux_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/') || path.bytes().any(|b| b == 0 || b < 0x20) {
        return Err(format!("invalid WSL path: {path:?}"));
    }
    Ok(())
}

/// A parsed `wsl=` page target, including optional Linux folder and workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslQuery {
    pub distro: String,
    pub folder: Option<String>,
    pub workspace: Option<String>,
}

/// A WSL query parameter was present but malformed (bad percent-encoding or
/// missing value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedWslQuery;

/// The `wsl=` target carried by a Workbench query: the distro and the
/// optional Linux folder (`wslFolder`, because the Workbench bootstrap owns
/// the plain `folder` parameter and requires a full URI there).
pub fn wsl_query(query: &str) -> Option<(String, Option<String>)> {
    wsl_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.distro, target.folder))
}

/// The `wsl=` target including an optional Linux `.code-workspace` file
/// (`wslWorkspace`), which the Workbench sends with `?workspace=` instead of
/// `?folder=`. `Ok(None)` means there are no WSL parameters at all; `Err`
/// means a WSL parameter is malformed (including a key with no value), so the
/// caller must refuse the page rather than render a targetless window.
pub fn wsl_query_full(query: &str) -> Result<Option<WslQuery>, MalformedWslQuery> {
    let mut distro = None;
    let mut folder = None;
    let mut workspace = None;
    let mut has_wsl_param = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            if matches!(pair, "wsl" | "wslFolder" | "wslWorkspace") {
                return Err(MalformedWslQuery);
            }
            continue;
        };
        if !matches!(key, "wsl" | "wslFolder" | "wslWorkspace") {
            continue;
        }
        has_wsl_param = true;
        let decoded = percent_decode(value).ok_or(MalformedWslQuery)?;
        match key {
            "wsl" if distro.is_none() => distro = Some(decoded),
            "wslFolder" if folder.is_none() => folder = Some(decoded),
            "wslWorkspace" if workspace.is_none() => workspace = Some(decoded),
            _ => {}
        }
    }
    if !has_wsl_param {
        return Ok(None);
    }
    if let Some(hint) = folder.as_deref().and_then(cross_fs_performance_hint) {
        crate::host_log!("INFO", "{hint}");
    }
    if let Some(hint) = workspace.as_deref().and_then(cross_fs_performance_hint) {
        crate::host_log!("INFO", "{hint}");
    }
    Ok(Some(WslQuery {
        distro: distro.ok_or(MalformedWslQuery)?,
        folder,
        workspace,
    }))
}

/// One percent-decoded query parameter (the first occurrence).
pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key != name {
            return None;
        }
        percent_decode(value)
    })
}

/// Percent-decode a URI component; `+` stays literal, as in a path.
/// (workbench_http has the same helper, but wsl.rs is also compiled alone by
/// several integration tests.)
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            // from_str_radix would also accept a leading '+' ('%+F').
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

/// Converts a local Windows drive path (e.g. `D:\work\repo`, `D:/work/repo`,
/// `/d:/work/repo`, or `\\?\D:\work\repo`) to its default WSL `/mnt/<drive>`
/// path. Returns `None` for UNC paths, relative paths, or invalid drive paths.
pub fn windows_path_to_wsl(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
        .unwrap_or(trimmed);
    // Reject UNC paths (`\\server\share` or `//server/share`).
    if normalized.starts_with(r"\\") || normalized.starts_with("//") {
        return None;
    }
    let without_leading_slash =
        if normalized.starts_with('/') && normalized.as_bytes().get(2) == Some(&b':') {
            &normalized[1..]
        } else {
            normalized
        };
    let bytes = without_leading_slash.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    let rest = &without_leading_slash[2..];
    if !rest.is_empty() && !rest.starts_with('\\') && !rest.starts_with('/') {
        return None;
    }
    let mut segments = Vec::new();
    for segment in rest.split(['\\', '/']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        Some(format!("/mnt/{drive}"))
    } else {
        Some(format!("/mnt/{drive}/{}", segments.join("/")))
    }
}

/// Converts a WSL `/mnt/<drive>/...` path back to a local Windows drive path
/// (e.g. `/mnt/d/work/repo` -> `D:\work\repo`, `/mnt/d` -> `D:\`). Returns
/// `None` for Linux-only paths outside `/mnt/<drive>` or paths containing `..`.
pub fn wsl_mnt_path_to_windows(path: &str) -> Option<String> {
    let rest = path.trim().strip_prefix("/mnt/")?;
    let mut parts = rest.split('/');
    let drive_part = parts.next()?;
    let mut drive_chars = drive_part.chars();
    let drive = drive_chars.next()?;
    if !drive.is_ascii_alphabetic() || drive_chars.next().is_some() {
        return None;
    }
    let drive_upper = drive.to_ascii_uppercase();
    let mut segments = Vec::new();
    for segment in parts {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        Some(format!(r"{drive_upper}:\"))
    } else {
        Some(format!(r"{drive_upper}:\{}", segments.join(r"\")))
    }
}

/// The `wsl=` target of a full Workbench URL.
pub fn wsl_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    wsl_query(query)
}

/// The `wsl=` workspace target of a full Workbench URL, if any.
pub fn wsl_workspace_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    wsl_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.distro, target.workspace))
}

/// Returns `true` when `linux_path` resides on a Windows drive mounted via
/// DrvFs/9P under `/mnt/<drive>` (e.g. `/mnt/c/Users/me/repo` or `/mnt/d`).
/// Non-drive mounts such as `/mnt/wsl/docker` or native Linux paths like
/// `/home/me/repo` return `false`.
pub fn is_windows_mounted_path(linux_path: &str) -> bool {
    let Some(rest) = linux_path.trim().strip_prefix("/mnt/") else {
        return false;
    };
    let drive_part = rest.split('/').next().unwrap_or("");
    let mut chars = drive_part.chars();
    let Some(drive) = chars.next() else {
        return false;
    };
    drive.is_ascii_alphabetic() && chars.next().is_none()
}

/// Returns a performance recommendation when opening a workspace on a Windows
/// mounted drive (`/mnt/<drive>/...`) inside WSL.
pub fn cross_fs_performance_hint(linux_path: &str) -> Option<String> {
    if !is_windows_mounted_path(linux_path) {
        return None;
    }
    Some(format!(
        "WSL path {linux_path:?} is on a Windows-mounted drive (/mnt/<drive>); \
         file I/O crosses the 9P bridge and can be significantly slower. \
         Consider moving the repository into the WSL native filesystem (e.g. ~/projects)."
    ))
}

/// Detailed metadata for one installed WSL distribution from `wsl.exe --list --verbose`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WslDistroInfo {
    pub name: String,
    pub is_default: bool,
    pub state: String,
    pub version: u8,
}

/// Parses the raw output of `wsl.exe --list --verbose` (UTF-16LE by default,
/// or UTF-8 when `WSL_UTF8=1` is set).
pub fn parse_wsl_list_verbose(raw: &[u8]) -> Vec<WslDistroInfo> {
    let text = decode_wsl_output(raw);
    let mut distros = Vec::new();
    let mut skipped_header = false;
    for raw_line in text.lines() {
        let line =
            raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}');
        if line.is_empty() {
            continue;
        }
        let (is_default, rest) = match line.strip_prefix('*') {
            Some(after_star) => (true, after_star.trim_start()),
            None => (false, line),
        };
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let version_str = cols[cols.len() - 1];
        let state = cols[cols.len() - 2];
        let name = cols[..cols.len() - 2].join(" ");
        if !skipped_header
            && !is_default
            && name.eq_ignore_ascii_case("NAME")
            && state.eq_ignore_ascii_case("STATE")
            && version_str.eq_ignore_ascii_case("VERSION")
        {
            skipped_header = true;
            continue;
        }
        let Ok(version) = version_str.parse::<u8>() else {
            continue;
        };
        distros.push(WslDistroInfo {
            name,
            is_default,
            state: state.to_owned(),
            version,
        });
    }
    distros
}

fn stderr_tail_summary(stderr: &[u8]) -> String {
    const MAX_LEN: usize = 300;
    let decoded = decode_wsl_output(stderr);
    let trimmed = decoded.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() <= MAX_LEN {
        trimmed.to_owned()
    } else {
        let mut start = trimmed.len() - MAX_LEN;
        while !trimmed.is_char_boundary(start) {
            start += 1;
        }
        trimmed[start..].to_owned()
    }
}

/// Lists the installed WSL distributions (UTF-16LE by default, UTF-8 when
/// `WSL_UTF8=1` is set).
pub fn list_distros() -> Result<Vec<String>, String> {
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(["--list", "--quiet"]);
    hide_window_std(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("run wsl.exe --list: {e}"))?;
    if !output.status.success() {
        let tail = stderr_tail_summary(&output.stderr);
        if tail.is_empty() {
            return Err("wsl.exe --list failed (is WSL installed?)".to_owned());
        }
        return Err(format!("wsl.exe --list failed: {tail}"));
    }
    let text = decode_wsl_output(&output.stdout);
    Ok(text
        .lines()
        .map(|line| line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}'))
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn looks_like_utf16le(bytes: &[u8]) -> bool {
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
        return false;
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return true;
    }
    let odd_zeros = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
    let even_zeros = bytes.iter().step_by(2).filter(|&&b| b == 0).count();
    odd_zeros > 0 && odd_zeros >= even_zeros
}

fn decode_wsl_output(bytes: &[u8]) -> String {
    // WSL writes UTF-16LE (every ASCII byte followed by NUL) unless the user
    // opted into UTF-8 with WSL_UTF8=1.
    if looks_like_utf16le(bytes) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

impl WslManager {
    pub fn new(
        commit: String,
        allowed_origin: String,
        vendor: std::path::PathBuf,
        scripts: std::path::PathBuf,
        state: std::path::PathBuf,
    ) -> Self {
        Self::new_with_cache(
            commit,
            allowed_origin,
            Arc::new(LinuxServerCache::new(state, vendor, scripts)),
        )
    }

    /// Shares one payload cache with the other remote backend so a cold start
    /// downloads the Linux server once and both transports serialize on the
    /// same download lock.
    pub fn new_with_cache(
        commit: String,
        allowed_origin: String,
        server_cache: Arc<LinuxServerCache>,
    ) -> Self {
        Self {
            commit,
            allowed_origin,
            server_cache,
            key: random_token(),
            tokens: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            ensure: Mutex::new(HashMap::new()),
        }
    }

    /// The marker a WSL page URL must carry (`wslKey`).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The connection token a window for `distro` must sign with. Sync on
    /// purpose: the WebView initialization script runs before the page can
    /// start a session.
    pub fn token_for(&self, distro: &str) -> String {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .entry(distro.to_owned())
            .or_insert_with(random_token)
            .clone()
    }

    /// Gets or starts the distro's Linux `vscode-server` plus its proxy port.
    pub async fn ensure_session(&self, distro: &str) -> Result<WslEndpoint, String> {
        validate_distro(distro)?;
        if self.commit.is_empty()
            || !self
                .commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b'-')
        {
            return Err("bundled server commit is missing or invalid".to_owned());
        }
        let ensure = self
            .ensure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(distro.to_owned())
            .or_default()
            .clone();
        let _ensure = ensure.lock().await;
        if let Some(existing) = self.live_session(distro) {
            return Ok(existing.endpoint.clone());
        }
        ensure_server_installed(distro, &self.commit, &self.server_cache).await?;
        let token = self.token_for(distro);
        let (mut child, wsl_port) = start_wsl_server(distro, &self.commit, &token).await?;
        let server_port = Arc::new(AtomicU16::new(wsl_port));
        let reconnect_now = Arc::new(Notify::new());
        let unreachable = Arc::new(AtomicBool::new(false));
        let (proxy_port, proxy_task) = match remote_proxy::start_dynamic(
            server_port.clone(),
            self.allowed_origin.clone(),
            Some(reconnect_now.clone()),
            Some(unreachable.clone()),
        )
        .await
        {
            Ok(pair) => pair,
            Err(error) => {
                let _ = child.start_kill();
                return Err(error);
            }
        };
        let supervisor_task = spawn_wsl_supervisor(
            distro.to_owned(),
            self.commit.clone(),
            token.clone(),
            child,
            server_port.clone(),
            reconnect_now.clone(),
            unreachable,
            self.server_cache.clone(),
        );
        let endpoint = WslEndpoint {
            distro: distro.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(WslSession {
            endpoint: endpoint.clone(),
            server_port,
            proxy_task,
            supervisor_task,
            reconnect_now,
        });
        let previous = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(distro.to_owned(), session);
        drop(previous);
        Ok(endpoint)
    }

    /// Kill every distro server and proxy. Called before the process exits so
    /// the tokio children are stopped while their runtime is still alive.
    pub fn shutdown_all(&self) {
        let sessions: Vec<_> =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(sessions);
    }

    /// Resolves an active proxy authority (`localhost:<port>`) back to its
    /// distro. The sessions lock only traverses the in-memory map and checks
    /// task liveness flags, so the UI thread can use it safely.
    pub fn distro_for_authority(&self, authority: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut dead = Vec::new();
        let distro = sessions.iter().find_map(|(distro, session)| {
            if !Self::session_alive(session) {
                dead.push(distro.clone());
                return None;
            }
            (session.endpoint.proxy_authority() == authority).then(|| distro.clone())
        });
        for distro in dead {
            sessions.remove(&distro);
        }
        distro
    }

    /// Probes `/proc/net/tcp` and `/proc/net/tcp6` inside a running WSL distro
    /// for user-listening TCP ports, excluding the distro's own `code-server`.
    pub async fn detect_listening_ports(&self, distro: &str) -> Result<Vec<u16>, String> {
        validate_distro(distro)?;
        let Some(session) = self.live_session(distro) else {
            return Ok(Vec::new());
        };
        let cmd = wsl_command(
            distro,
            &[
                "sh",
                "-c",
                "cat /proc/net/tcp /proc/net/tcp6 2>/dev/null || true",
            ],
        );
        let label = format!("detecting listening ports in WSL distro {distro}");
        let text = remote_proxy::run_probe_stdout(cmd, &label, Duration::from_secs(6)).await?;
        let mut ports = crate::ssh::parse_proc_net_tcp_listening(&text);
        let server_port = session.server_port.load(Ordering::Acquire);
        ports.retain(|port| *port != server_port);
        Ok(ports)
    }

    fn live_session(&self, distro: &str) -> Option<Arc<WslSession>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(distro)?.clone();
        // A finished proxy or supervisor task means recovery stopped or the
        // port is gone: treat the session as dead so the next request restarts.
        if Self::session_alive(&session) {
            Some(session)
        } else {
            sessions.remove(distro);
            None
        }
    }

    fn session_alive(session: &WslSession) -> bool {
        !session.proxy_task.is_finished() && !session.supervisor_task.is_finished()
    }
}

/// Makes sure the distro has the server for the pinned commit: installs
/// from the matching `VSCODE_LINUX_SERVER_TAR_*` override when set,
/// otherwise from the release's verified Linux server payload matching
/// this host architecture (`linux-arm64` on ARM64, `linux-x64` on x64).
async fn ensure_server_installed(
    distro: &str,
    commit: &str,
    server_cache: &LinuxServerCache,
) -> Result<(), String> {
    if server_installed(distro, commit).await {
        return Ok(());
    }
    let arch = if cfg!(target_arch = "aarch64") {
        LinuxArch::Arm64
    } else {
        LinuxArch::X64
    };
    let tarball = server_cache.ensure(commit, arch).await?;
    install_server(distro, commit, &tarball).await
}

/// Owns the active WSL `code-server` child and restarts it with exponential
/// backoff when it exits or the proxy reports an unreachable upstream.
/// The shared `server_port` is set to `0` while restarting so the proxy
/// returns `503` instead of cascading upstream errors.
#[allow(clippy::too_many_arguments)]
fn spawn_wsl_supervisor(
    distro: String,
    commit: String,
    token: String,
    mut child: Child,
    server_port: Arc<AtomicU16>,
    reconnect_now: Arc<Notify>,
    unreachable: Arc<AtomicBool>,
    server_cache: Arc<LinuxServerCache>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut policy = WslReconnectPolicy::default();
        loop {
            let notified = reconnect_now.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !unreachable.swap(false, Ordering::AcqRel) {
                tokio::select! {
                    status = child.wait() => {
                        crate::host_log!(
                            "WARN",
                            "WSL code-server for {distro} exited ({status:?}); scheduling restart"
                        );
                    }
                    _ = notified => {
                        crate::host_log!(
                            "WARN",
                            "WSL proxy reported upstream unreachable for {distro}; \
                             scheduling restart"
                        );
                    }
                }
            }
            // Mark upstream offline immediately so the proxy answers 503 and
            // browser retries do not collapse the exponential backoff.
            server_port.store(0, Ordering::Release);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            unreachable.store(false, Ordering::Release);

            loop {
                let notified = reconnect_now.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let woken = unreachable.swap(false, Ordering::AcqRel);
                let Some(delay) = policy.next_delay() else {
                    crate::host_log!(
                        "ERROR",
                        "WSL code-server recovery gave up for {distro} after {} attempts",
                        policy.attempts()
                    );
                    return;
                };
                // Even if woken early, keep a short cooldown after the first
                // attempt so a burst of failures cannot spin.
                let sleep = if woken && policy.attempts() == 1 {
                    Duration::ZERO
                } else if woken {
                    Duration::from_secs(1)
                } else {
                    delay
                };
                if !sleep.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(sleep) => {}
                        _ = notified => {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
                let recovered = async {
                    ensure_server_installed(&distro, &commit, &server_cache).await?;
                    start_wsl_server(&distro, &commit, &token).await
                }
                .await;
                match recovered {
                    Ok((new_child, new_port)) => {
                        child = new_child;
                        policy.reset();
                        unreachable.store(false, Ordering::Release);
                        server_port.store(new_port, Ordering::Release);
                        crate::host_log!(
                            "INFO",
                            "WSL code-server for {distro} recovered on port {new_port}"
                        );
                        break;
                    }
                    Err(error) => {
                        crate::host_log!(
                            "WARN",
                            "WSL code-server recovery attempt {}/{} failed for {distro}: {error}",
                            policy.attempts(),
                            MAX_RECOVERY_ATTEMPTS
                        );
                    }
                }
            }
        }
    })
}

/// Drains a child's stderr into a bounded shared log: the tail is what
/// explains a failure, and an undrained pipe can deadlock the child.
/// `wsl.exe -d <distro> -e <args>`. The caller validates the distro name.
///
/// `-e` (not `--`) keeps argument boundaries: `--` joins every argument into
/// one line that the Linux shell re-splits at spaces, which shreds a script.
fn wsl_command(distro: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.arg("-d").arg(distro).arg("-e").args(args);
    cmd
}

/// Whether the distro already has the server for `commit`.
async fn server_installed(distro: &str, commit: &str) -> bool {
    let check = format!("test -x \"$HOME/.native-vscode-server/bin/{commit}/bin/code-server\"");
    let mut cmd = wsl_command(distro, &["sh", "-c", &check]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    remote_proxy::hide_window_tokio(&mut cmd);
    cmd.status().await.is_ok_and(|status| status.success())
}

/// Streams `tarball` through stdin into a fresh server directory (the distro
/// needs no network for this step).
async fn install_server(distro: &str, commit: &str, tarball: &Path) -> Result<(), String> {
    let install = format!(
        "set -e; dir=\"$HOME/.native-vscode-server/bin/{commit}\"; tmp=\"$dir.tmp.$$\"; \
         rm -rf \"$tmp\"; mkdir -p \"$tmp\"; \
         tar -xzf - --strip-components=1 -C \"$tmp\"; \
         test -x \"$tmp/bin/code-server\"; \
         rm -rf \"$dir\"; mv \"$tmp\" \"$dir\""
    );
    let mut cmd = wsl_command(distro, &["sh", "-c", &install]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn wsl tar install: {e}"))?;
    // Drain stderr while the tarball streams: a full stderr pipe would block
    // tar, stop it reading stdin, and hang the copy forever.
    let install_log = Arc::new(Mutex::new(String::new()));
    let reader = child
        .stderr
        .take()
        .map(|stderr| remote_proxy::drain_stderr(stderr, install_log.clone(), 8192));
    let mut file = tokio::fs::File::open(tarball)
        .await
        .map_err(|e| format!("read {}: {e}", tarball.display()))?;
    // A failed write usually means the Linux side already exited; its stderr
    // is the useful error, so always collect it before reporting the write.
    let copied = match child.stdin.take() {
        Some(mut stdin) => {
            let copied = tokio::io::copy(&mut file, &mut stdin).await;
            drop(stdin);
            copied
        }
        None => Ok(0),
    };
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| format!("wait wsl tar install: {e}"))?;
    if let Some(reader) = reader {
        let _ = reader.await;
    }
    if !output.status.success() {
        return Err(format!(
            "install server in WSL failed ({:?}): {}",
            output.status.code(),
            remote_proxy::log_tail(&install_log)
        ));
    }
    copied.map_err(|e| format!("stream server tarball to WSL: {e}"))?;
    Ok(())
}

/// Writes a 0600 token file inside WSL, starts the Linux `code-server` on an
/// ephemeral loopback port, and parses the port it reports on stdout.
async fn start_wsl_server(distro: &str, commit: &str, token: &str) -> Result<(Child, u16), String> {
    let token_file = format!(
        "$HOME/.native-vscode-server/tokens/token-{}",
        std::process::id()
    );
    let write_token = format!(
        "umask 077; mkdir -p \"$HOME/.native-vscode-server/tokens\"; cat > \"{token_file}\""
    );
    let mut cmd = wsl_command(distro, &["sh", "-c", &write_token]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut writer = cmd.spawn().map_err(|e| format!("write WSL token: {e}"))?;
    if let Some(mut stdin) = writer.stdin.take() {
        stdin
            .write_all(token.as_bytes())
            .await
            .map_err(|e| format!("send WSL token: {e}"))?;
    }
    if !writer
        .wait()
        .await
        .map_err(|e| format!("wait token write: {e}"))?
        .success()
    {
        return Err("could not write the connection token inside WSL".to_owned());
    }

    let launch = format!(
        "exec \"$HOME/.native-vscode-server/bin/{commit}/bin/code-server\" \
         --host=127.0.0.1 --port=0 --connection-token-file=\"{token_file}\" \
         --telemetry-level=off --without-browser-env-var --accept-server-license-terms"
    );
    let mut cmd = wsl_command(distro, &["sh", "-c", &launch]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("spawn WSL server: {e}"))?;
    // Keep the server's stderr: a startup failure (missing library, bad token
    // file, wrong CPU build) is otherwise only a generic timeout.
    let server_log = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        remote_proxy::drain_stderr(stderr, server_log.clone(), 4096);
    }
    let failure = |reason: &str| {
        let log = remote_proxy::log_tail(&server_log);
        if log.is_empty() {
            reason.to_owned()
        } else {
            format!("{reason}: {log}")
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "WSL server stdout unavailable".to_owned())?;
    let mut lines = BufReader::new(stdout).lines();
    let port = tokio::time::timeout(START_TIMEOUT, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(rest) = line.split(LISTEN_PREFIX).nth(1) {
                if let Ok(port) = rest.trim().parse::<u16>() {
                    return Ok(port);
                }
            }
        }
        Err("WSL server exited before reporting its listening port".to_owned())
    })
    .await
    .map_err(|_| failure("timed out waiting for the WSL server to start"))?
    .map_err(|reason| failure(&reason))?;

    // Keep draining stdout: a full pipe would block the remote server.
    tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
    Ok((child, port))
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

#[cfg(test)]
mod tests {
    use super::{
        cross_fs_performance_hint, decode_wsl_output, is_windows_mounted_path,
        parse_wsl_list_verbose, stderr_tail_summary, validate_distro, validate_linux_path,
        windows_path_to_wsl, wsl_mnt_path_to_windows, wsl_query, wsl_query_full, wsl_target,
        wsl_workspace_target, MalformedWslQuery, WslDistroInfo, WslEndpoint, WslManager, WslQuery,
        WslReconnectPolicy, WslSession,
    };
    use crate::remote_proxy;
    use std::{
        sync::{atomic::AtomicU16, Arc},
        time::Duration,
    };
    use tokio::sync::Notify;

    #[test]
    fn decodes_utf16le_and_utf8_distro_lists() {
        let utf16: Vec<u8> = "Ubuntu-26.04\r\n\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_wsl_output(&utf16), "Ubuntu-26.04\r\n\r\n");
        assert_eq!(decode_wsl_output(b"Ubuntu-26.04\n"), "Ubuntu-26.04\n");
    }

    #[test]
    fn rejects_unsafe_distro_names() {
        assert!(validate_distro("Ubuntu-26.04").is_ok());
        for bad in ["", "a b", "a;b", "a\"b", "$(x)", "a/b"] {
            assert!(validate_distro(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn requires_rooted_linux_paths() {
        assert!(validate_linux_path("/home/me/app").is_ok());
        assert!(validate_linux_path("C:/work").is_err());
        assert!(validate_linux_path("/home/\0x").is_err());
    }

    fn control(body: &str) -> Vec<u8> {
        let mut wire = vec![2, 0, 0, 0, 0, 0, 0, 0, 0];
        wire.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
        wire.extend(body.as_bytes());
        wire
    }

    /// End-to-end proxy check against a live Linux `code-server` in WSL:
    /// plain HTTP gets the Workbench CORS origin, and a WebSocket handshake
    /// tunnels through to the server's auth handshake.
    #[tokio::test]
    #[ignore = "needs a running WSL code-server (VSCODE_WSL_TEST_PORT, VSCODE_WSL_TEST_TOKEN)"]
    async fn proxies_a_real_wsl_server() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // The CI integration lane passes --include-ignored, so #[ignore]
        // alone is not enough: skip unless the WSL server is actually there.
        // CI has no WSL distro; the fake-upstream tests below cover the proxy
        // itself on every run.
        let (Ok(port), Ok(token)) = (
            std::env::var("VSCODE_WSL_TEST_PORT"),
            std::env::var("VSCODE_WSL_TEST_TOKEN"),
        ) else {
            crate::host_log!(
                "WARN",
                "skipping: VSCODE_WSL_TEST_PORT / VSCODE_WSL_TEST_TOKEN not set"
            );
            return;
        };
        let port: u16 = port.parse().unwrap();
        let origin = "http://localhost:51789".to_owned();
        let (proxy_port, proxy) = remote_proxy::start(port, origin.clone()).await.unwrap();

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
            .await
            .unwrap();
        stream
            .write_all(
                format!("GET / HTTP/1.1\r\nHost: localhost:51789\r\nOrigin: {origin}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut buffer = [0u8; 2048];
        let read = stream.read(&mut buffer).await.unwrap();
        let head = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1"), "{head}");
        assert!(
            head.contains("access-control-allow-origin: http://localhost:51789"),
            "{head}"
        );

        let url = format!("ws://127.0.0.1:{proxy_port}/?reconnectionToken=test&reconnection=false&skipWebSocketFrames=false");
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let auth = format!("{{\"type\":\"auth\",\"auth\":\"{token}\",\"data\":\"x\"}}");
        ws.send(tokio_tungstenite::tungstenite::Message::Binary(
            control(&auth).into(),
        ))
        .await
        .unwrap();
        let first = ws.next().await.unwrap().unwrap().into_data();
        assert_eq!(first[0], 2, "expected a control frame");
        let len = u32::from_be_bytes([first[9], first[10], first[11], first[12]]) as usize;
        let reply: serde_json::Value = serde_json::from_slice(&first[13..13 + len]).unwrap();
        assert_eq!(reply["type"], "sign", "{reply}");
        drop(ws);
        proxy.abort();
    }

    #[test]
    fn parses_wsl_targets_from_queries() {
        assert_eq!(
            wsl_query("wsl=Ubuntu-26.04&wslFolder=%2Fhome%2Fme%2Fapp&wslKey=abc"),
            Some(("Ubuntu-26.04".to_owned(), Some("/home/me/app".to_owned())))
        );
        assert_eq!(
            super::query_param("wsl=Ubuntu&wslKey=abc%20def", "wslKey"),
            Some("abc def".to_owned())
        );
        assert_eq!(super::query_param("wsl=Ubuntu", "wslKey"), None);
        assert_eq!(wsl_query("wsl=Ubuntu"), Some(("Ubuntu".to_owned(), None)));
        assert_eq!(wsl_query("folder=%2Ftmp"), None);
        assert_eq!(
            wsl_target("http://localhost:51789/?wsl=Ubuntu&wslFolder=%2Fhome%2Fu"),
            Some(("Ubuntu".to_owned(), Some("/home/u".to_owned())))
        );
        assert_eq!(wsl_target("http://localhost:51789/"), None);
    }

    #[test]
    fn parses_wsl_workspace_targets_from_queries() {
        assert_eq!(
            wsl_query_full(
                "wsl=Ubuntu&wslWorkspace=%2Fhome%2Fme%2Fmy%20app.code-workspace&wslKey=k"
            ),
            Ok(Some(WslQuery {
                distro: "Ubuntu".to_owned(),
                folder: None,
                workspace: Some("/home/me/my app.code-workspace".to_owned()),
            }))
        );
        for malformed in [
            "wsl=Ubuntu&wslFolder=%FF",
            "wsl=Ubuntu&wslWorkspace=%ZZ",
            "wsl=Ubuntu&wslFolder",
            "wslFolder=%2Fhome",
        ] {
            assert_eq!(
                wsl_query_full(malformed),
                Err(MalformedWslQuery),
                "{malformed}"
            );
            assert_eq!(wsl_query(malformed), None, "{malformed}");
        }
        assert_eq!(wsl_query_full("folder=%2Ftmp"), Ok(None));
        assert_eq!(
            wsl_query("wsl=Ubuntu&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace"),
            Some(("Ubuntu".to_owned(), None))
        );
        assert_eq!(
            wsl_workspace_target(
                "http://localhost:51789/?wsl=Ubuntu&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace"
            ),
            Some((
                "Ubuntu".to_owned(),
                Some("/home/me/app.code-workspace".to_owned())
            ))
        );
        assert_eq!(wsl_workspace_target("http://localhost:51789/"), None);
    }

    #[test]
    fn unknown_proxy_authority_has_no_distro() {
        let endpoint = WslEndpoint {
            distro: "Ubuntu".to_owned(),
            proxy_port: 5290,
            signing_key: "token".to_owned(),
        };
        assert_eq!(endpoint.proxy_authority(), "localhost:5290");
        let manager = WslManager::new(
            String::new(),
            String::new(),
            std::path::PathBuf::new(),
            std::path::PathBuf::new(),
            std::path::PathBuf::new(),
        );
        assert_eq!(manager.distro_for_authority("localhost:5290"), None);
    }

    #[test]
    fn resolves_live_proxy_authority_to_its_distro() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let manager = WslManager::new(
                    String::new(),
                    String::new(),
                    std::path::PathBuf::new(),
                    std::path::PathBuf::new(),
                    std::path::PathBuf::new(),
                );
                let session = Arc::new(WslSession {
                    endpoint: WslEndpoint {
                        distro: "Ubuntu-26.04".into(),
                        proxy_port: 5290,
                        signing_key: "token".into(),
                    },
                    server_port: Arc::new(AtomicU16::new(5290)),
                    proxy_task: tokio::spawn(async { std::future::pending::<()>().await }),
                    supervisor_task: tokio::spawn(async { std::future::pending::<()>().await }),
                    reconnect_now: Arc::new(Notify::new()),
                });
                manager
                    .sessions
                    .lock()
                    .unwrap()
                    .insert("Ubuntu-26.04".into(), session);
                assert_eq!(
                    manager.distro_for_authority("localhost:5290"),
                    Some("Ubuntu-26.04".into())
                );
                assert_eq!(manager.distro_for_authority("localhost:5291"), None);
            });
    }

    #[test]
    fn converts_windows_and_wsl_mnt_paths_both_ways() {
        assert_eq!(
            windows_path_to_wsl(r"D:\work\my-repo"),
            Some("/mnt/d/work/my-repo".into())
        );
        assert_eq!(
            windows_path_to_wsl("/c:/Users/Me/Proj/"),
            Some("/mnt/c/Users/Me/Proj".into())
        );
        assert_eq!(
            windows_path_to_wsl(r"\\?\E:\data"),
            Some("/mnt/e/data".into())
        );
        assert_eq!(windows_path_to_wsl(r"C:\"), Some("/mnt/c".into()));
        assert_eq!(windows_path_to_wsl(r"\\server\share\proj"), None);
        assert_eq!(windows_path_to_wsl(r"C:\work\..\secret"), None);
        assert_eq!(windows_path_to_wsl("relative/path"), None);

        assert_eq!(
            wsl_mnt_path_to_windows("/mnt/d/work/my-repo"),
            Some(r"D:\work\my-repo".into())
        );
        assert_eq!(wsl_mnt_path_to_windows("/mnt/c/"), Some(r"C:\".into()));
        assert_eq!(wsl_mnt_path_to_windows("/mnt/c"), Some(r"C:\".into()));
        assert_eq!(wsl_mnt_path_to_windows("/home/me/proj"), None);
        assert_eq!(wsl_mnt_path_to_windows("/mnt/wsl/docker"), None);
        assert_eq!(wsl_mnt_path_to_windows("/mnt/c/../etc"), None);
    }

    #[test]
    fn reconnect_policy_backs_off_exhausts_and_resets() {
        let mut policy = WslReconnectPolicy::default();
        assert_eq!(policy.attempts(), 0);
        assert!(!policy.is_exhausted());
        let expected_secs = [1, 2, 4, 8, 15, 15, 15, 15, 15, 15, 15, 15];
        for (idx, secs) in expected_secs.iter().enumerate() {
            assert_eq!(policy.next_delay(), Some(Duration::from_secs(*secs)));
            assert_eq!(policy.attempts(), idx + 1);
        }
        assert!(policy.is_exhausted());
        assert_eq!(policy.next_delay(), None);

        policy.reset();
        assert_eq!(policy.attempts(), 0);
        assert!(!policy.is_exhausted());
        assert_eq!(policy.next_delay(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn parses_wsl_list_verbose_utf16le_and_utf8() {
        let sample = "\u{feff}  NAME                   STATE           VERSION\r\n\
                      * Ubuntu-26.04           Running         2\r\n\
                        Debian                 Stopped         2\r\n\
                        Ubuntu-Legacy          Stopped         1\r\n\r\n";
        let utf16: Vec<u8> = sample.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let expected = vec![
            WslDistroInfo {
                name: "Ubuntu-26.04".to_owned(),
                is_default: true,
                state: "Running".to_owned(),
                version: 2,
            },
            WslDistroInfo {
                name: "Debian".to_owned(),
                is_default: false,
                state: "Stopped".to_owned(),
                version: 2,
            },
            WslDistroInfo {
                name: "Ubuntu-Legacy".to_owned(),
                is_default: false,
                state: "Stopped".to_owned(),
                version: 1,
            },
        ];
        assert_eq!(parse_wsl_list_verbose(&utf16), expected);

        let utf8 = b"  NAME STATE VERSION\n* Ubuntu Running 2\n  Alpine Stopped 1\n";
        assert_eq!(
            parse_wsl_list_verbose(utf8),
            vec![
                WslDistroInfo {
                    name: "Ubuntu".to_owned(),
                    is_default: true,
                    state: "Running".to_owned(),
                    version: 2,
                },
                WslDistroInfo {
                    name: "Alpine".to_owned(),
                    is_default: false,
                    state: "Stopped".to_owned(),
                    version: 1,
                },
            ]
        );
    }

    #[test]
    fn summarizes_wsl_stderr_tail_safely() {
        assert_eq!(stderr_tail_summary(b""), "");
        assert_eq!(stderr_tail_summary(b"  \r\n\0 "), "");
        let utf16_err: Vec<u8> = "WSL2 requires an update\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(stderr_tail_summary(&utf16_err), "WSL2 requires an update");

        let long = format!("{}尾部错误信息", "a".repeat(350));
        let tail = stderr_tail_summary(long.as_bytes());
        assert!(tail.len() <= 300);
        assert!(tail.ends_with("尾部错误信息"));
    }

    #[test]
    fn detects_windows_mounted_paths_and_emits_hints() {
        for path in [
            "/mnt/c/Users/me/repo",
            "/mnt/C/work",
            "/mnt/d",
            "/mnt/d/",
            "/mnt/e/project/sub",
        ] {
            assert!(is_windows_mounted_path(path), "{path} should match");
            let hint = cross_fs_performance_hint(path).expect("expected hint");
            assert!(hint.contains("WSL native filesystem"), "{hint}");
        }
        for path in [
            "/home/me/repo",
            "/tmp/work",
            "/mnt/wsl/docker",
            "/mnt/wslg",
            "/mnt/",
            "/mnt",
            "/mnt/12/foo",
            "",
        ] {
            assert!(!is_windows_mounted_path(path), "{path} should not match");
            assert_eq!(cross_fs_performance_hint(path), None, "{path}");
        }
    }
}
