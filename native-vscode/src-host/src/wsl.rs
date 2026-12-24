//! WSL2 remote backend: launches a per-distro Linux vscode-server and proxies
//! its WebSocket / remote-resource traffic over a local loopback port.
//!
//! The Workbench page stays on the host origin; only `remoteAuthority` (and
//! the folder URI) point at the proxy, so themes, secrets, the window chrome
//! and the WebView2 profile keep working unchanged.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use rand::RngCore;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
};

const START_TIMEOUT: Duration = Duration::from_secs(30);
const LISTEN_PREFIX: &str = "Extension host agent listening on ";

type ProxyBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;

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
    child: Mutex<Child>,
    proxy_task: tokio::task::JoinHandle<()>,
}

impl Drop for WslSession {
    fn drop(&mut self) {
        self.proxy_task.abort();
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
        }
    }
}

/// Owns one Linux `vscode-server` and one loopback proxy per WSL distro.
pub struct WslManager {
    /// The commit of the bundled Windows server; the Linux server must match
    /// it or the Workbench/server handshake refuses the connection.
    commit: String,
    allowed_origin: String,
    /// The payload and helper that can download the Linux server when the
    /// user did not point `VSCODE_WSL_SERVER_TAR` at one.
    vendor: std::path::PathBuf,
    scripts: std::path::PathBuf,
    state: std::path::PathBuf,
    /// Unguessable marker the host puts in every WSL page URL: a web page
    /// cannot start a WSL server by framing the fixed loopback port.
    key: String,
    /// Connection tokens outlive sessions so a window's initialization script
    /// and the server it reaches always agree, even across a restart.
    tokens: Mutex<HashMap<String, String>>,
    sessions: Mutex<HashMap<String, Arc<WslSession>>>,
    /// One initialization lock per distro: two page loads for the same distro
    /// must not start two servers (the loser would kill the winner's), while
    /// a slow download in one distro must not stall another window.
    ensure: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Serializes the cache probe and download so two distros started at once
    /// transfer the payload only once.
    download: tokio::sync::Mutex<()>,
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
        return Err("wsl.exe --list failed (is WSL installed?)".to_owned());
    }
    let text = decode_wsl_output(&output.stdout);
    Ok(text
        .lines()
        .map(|line| line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}'))
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn decode_wsl_output(bytes: &[u8]) -> String {
    // WSL writes UTF-16LE (every ASCII byte followed by NUL) unless the user
    // opted into UTF-8 with WSL_UTF8=1.
    if bytes.len() >= 2 && bytes.len().is_multiple_of(2) && bytes.contains(&0) {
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
        Self {
            commit,
            allowed_origin,
            vendor,
            scripts,
            state,
            key: random_token(),
            tokens: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            ensure: Mutex::new(HashMap::new()),
            download: tokio::sync::Mutex::new(()),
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
        self.ensure_server(distro).await?;
        let token = self.token_for(distro);
        let (mut child, wsl_port) = start_wsl_server(distro, &self.commit, &token).await?;
        let (proxy_port, proxy_task) =
            match start_wsl_proxy(wsl_port, self.allowed_origin.clone()).await {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = child.start_kill();
                    return Err(error);
                }
            };
        let endpoint = WslEndpoint {
            distro: distro.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(WslSession {
            endpoint: endpoint.clone(),
            child: Mutex::new(child),
            proxy_task,
        });
        let previous = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(distro.to_owned(), session);
        drop(previous);
        Ok(endpoint)
    }

    /// Makes sure the distro has the server for the pinned commit: installs
    /// from `VSCODE_WSL_SERVER_TAR` when set, otherwise from the release's
    /// verified Linux server payload.
    async fn ensure_server(&self, distro: &str) -> Result<(), String> {
        if server_installed(distro, &self.commit).await {
            return Ok(());
        }
        let tarball = match std::env::var_os("VSCODE_WSL_SERVER_TAR").map(std::path::PathBuf::from)
        {
            Some(path) => path,
            None => self.download_server().await?,
        };
        install_server(distro, &self.commit, &tarball).await
    }

    /// Downloads the Linux server payload of this release into the data root,
    /// reusing a verified download from an earlier distro when possible.
    async fn download_server(&self) -> Result<std::path::PathBuf, String> {
        // Two distros started together must not both miss the cache and write
        // the same payload; the second one finds the first one's sidecar.
        let _download = self.download.lock().await;
        let directory = crate::update::download_directory(&self.state);
        let (_, sidecar) = crate::update::wsl_server_paths(&directory, &self.commit);
        let probe = {
            let directory = directory.clone();
            let commit = self.commit.clone();
            tokio::task::spawn_blocking(move || {
                crate::update::cached_wsl_server(&directory, &commit)
            })
        };
        if let Some(cached) = probe
            .await
            .map_err(|error| format!("WSL server cache check: {error}"))?
        {
            return Ok(cached);
        }
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("create {}: {error}", directory.display()))?;
        let updated = crate::update::download_wsl_server(
            &self.vendor,
            &self.scripts,
            &directory,
            env!("CARGO_PKG_VERSION"),
            &self.commit,
        )
        .await?
        .ok_or_else(|| {
            "the WSL server download produced no usable file; \
             set VSCODE_WSL_SERVER_TAR to a matching vscode-reh-linux-x64.tar.gz"
                .to_owned()
        })?;
        // Pin the verified payload, so the next distro can reuse it. A cache
        // that cannot be pinned is not a reason to refuse the install.
        let entry = serde_json::json!({
            "file": updated.file.file_name().map(|name| name.to_string_lossy().into_owned()),
            "bytes": updated.update.bytes,
            "sha256": updated.update.sha256,
        });
        if let Err(error) = crate::data_root::write_atomic(&sidecar, &entry.to_string()) {
            eprintln!("WSL server cache: {error}");
        }
        // One payload per pinned commit is useful; older releases only take
        // space.
        crate::update::prune_wsl_server_cache(&directory, &self.commit);
        Ok(updated.file)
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
    /// distro. The sessions lock only traverses the in-memory map and calls
    /// non-blocking `try_wait`, so the UI thread can use it safely.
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

    fn live_session(&self, distro: &str) -> Option<Arc<WslSession>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(distro)?.clone();
        // A finished proxy task means the port is gone even if wsl.exe lives:
        // treat the session as dead so the next request restarts both.
        if Self::session_alive(&session) {
            Some(session)
        } else {
            sessions.remove(distro);
            None
        }
    }

    fn session_alive(session: &WslSession) -> bool {
        !session.proxy_task.is_finished()
            && session
                .child
                .lock()
                .ok()
                .and_then(|mut child| child.try_wait().ok())
                .is_some_and(|status| status.is_none())
    }
}

/// Drains a child's stderr into a bounded shared log: the tail is what
/// explains a failure, and an undrained pipe can deadlock the child.
fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    log: Arc<Mutex<String>>,
    cap: usize,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
            log.push_str(&line);
            log.push('\n');
            if log.len() > cap {
                // Drain at a char boundary: cutting a multibyte character
                // would make String::drain panic.
                let mut cut = log.len() - cap;
                while !log.is_char_boundary(cut) {
                    cut += 1;
                }
                log.drain(..cut);
            }
        }
    })
}

fn log_tail(log: &Arc<Mutex<String>>) -> String {
    log.lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim()
        .to_owned()
}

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
    hide_window_tokio(&mut cmd);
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
    hide_window_tokio(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn wsl tar install: {e}"))?;
    // Drain stderr while the tarball streams: a full stderr pipe would block
    // tar, stop it reading stdin, and hang the copy forever.
    let install_log = Arc::new(Mutex::new(String::new()));
    let reader = child
        .stderr
        .take()
        .map(|stderr| drain_stderr(stderr, install_log.clone(), 8192));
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
            log_tail(&install_log)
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
    hide_window_tokio(&mut cmd);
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
    hide_window_tokio(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("spawn WSL server: {e}"))?;
    // Keep the server's stderr: a startup failure (missing library, bad token
    // file, wrong CPU build) is otherwise only a generic timeout.
    let server_log = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        drain_stderr(stderr, server_log.clone(), 4096);
    }
    let failure = |reason: &str| {
        let log = log_tail(&server_log);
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

/// Loopback proxy in front of the WSL server: tunnels WebSocket upgrades and
/// answers plain HTTP (remote resources) with CORS for the Workbench origin.
async fn start_wsl_proxy(
    wsl_port: u16,
    allowed_origin: String,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("bind WSL proxy: {e}"))?;
    let proxy_port = listener
        .local_addr()
        .map_err(|e| format!("proxy local_addr: {e}"))?
        .port();
    let allowed = Arc::new(allowed_origin);
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    // The session check sees this finished task and restarts
                    // both the server and the proxy on the next request.
                    eprintln!("WSL proxy accept: {error}");
                    break;
                }
            };
            let allowed = allowed.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| proxy_request(req, wsl_port, allowed.clone()));
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(5))
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    Ok((proxy_port, task))
}

async fn proxy_request(
    mut req: Request<Incoming>,
    wsl_port: u16,
    allowed_origin: Arc<String>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        if origin != allowed_origin.as_str() {
            return Ok(plain_response(StatusCode::FORBIDDEN, "forbidden origin"));
        }
    }
    if req.method() == Method::OPTIONS {
        let mut response = plain_response(StatusCode::NO_CONTENT, "");
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&allowed_origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, POST, OPTIONS"),
        );
        if let Some(requested) = req.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
        }
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        return Ok(response);
    }

    let is_upgrade = req.headers().contains_key(header::UPGRADE);
    let client_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut req));
    let Ok(stream) = TcpStream::connect(("127.0.0.1", wsl_port)).await else {
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "WSL server unreachable",
        ));
    };
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "WSL handshake failed",
        ));
    };
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{wsl_port}")) {
        req.headers_mut().insert(header::HOST, host);
    }
    req.headers_mut().remove("proxy-connection");
    let Ok(mut upstream) = sender.send_request(req).await else {
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "WSL upstream error",
        ));
    };

    if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(client) = client_upgrade {
            let server = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                if let (Ok(client), Ok(server)) = tokio::join!(client, server) {
                    let mut client = TokioIo::new(client);
                    let mut server = TokioIo::new(server);
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    } else if let Ok(value) = HeaderValue::from_str(&allowed_origin) {
        upstream
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        upstream
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    Ok(upstream.map(|body| body.boxed()))
}

fn plain_response(status: StatusCode, text: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(
            Full::new(Bytes::from_static(text.as_bytes()))
                .map_err(|never| match never {})
                .boxed(),
        )
        .expect("static proxy response")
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

#[cfg(windows)]
fn hide_window_tokio(cmd: &mut Command) {
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window_tokio(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::{
        decode_wsl_output, validate_distro, validate_linux_path, wsl_query, wsl_query_full,
        wsl_target, wsl_workspace_target, MalformedWslQuery, WslEndpoint, WslManager, WslQuery,
        WslSession,
    };
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpStream};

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

    /// Plain HTTP is forwarded to the upstream and carries the Workbench
    /// origin in CORS.
    #[tokio::test]
    async fn forwards_plain_http_with_cors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _read = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .await
                .unwrap();
        });
        let (proxy_port, proxy) =
            super::start_wsl_proxy(upstream_port, "http://localhost:51789".to_owned())
                .await
                .unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: localhost:51789\r\nOrigin: http://localhost:51789\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response
                .to_ascii_lowercase()
                .contains("access-control-allow-origin: http://localhost:51789"),
            "{response}"
        );
        server.await.unwrap();
        proxy.abort();
    }

    /// A WebSocket upgrade is tunneled to the upstream byte for byte.
    #[tokio::test]
    async fn tunnels_websocket_upgrades() {
        use futures_util::{SinkExt, StreamExt};

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let reply = tokio_tungstenite::tungstenite::Message::Binary(message.into_data());
                if ws.send(reply).await.is_err() {
                    break;
                }
            }
        });
        let (proxy_port, proxy) =
            super::start_wsl_proxy(upstream_port, "http://localhost:51789".to_owned())
                .await
                .unwrap();
        let url = format!(
            "ws://127.0.0.1:{proxy_port}/?reconnectionToken=t&reconnection=false&skipWebSocketFrames=false"
        );
        let (mut client, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        client
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                control("{\"type\":\"auth\"}").into(),
            ))
            .await
            .unwrap();
        let echoed = client.next().await.unwrap().unwrap();
        assert_eq!(echoed.into_data().first(), Some(&2));
        drop(client);
        proxy.abort();
        server.abort();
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
            eprintln!("skipping: VSCODE_WSL_TEST_PORT / VSCODE_WSL_TEST_TOKEN not set");
            return;
        };
        let port: u16 = port.parse().unwrap();
        let origin = "http://localhost:51789".to_owned();
        let (proxy_port, proxy) = super::start_wsl_proxy(port, origin.clone()).await.unwrap();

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
                // A harmless supervised child keeps the synthetic session
                // alive long enough to verify the authority lookup.
                let mut cmd = tokio::process::Command::new("cmd.exe");
                cmd.args(["/c", "ping", "-n", "30", "127.0.0.1"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                super::hide_window_tokio(&mut cmd);
                let child = cmd.spawn().unwrap();
                let session = Arc::new(WslSession {
                    endpoint: WslEndpoint {
                        distro: "Ubuntu-26.04".into(),
                        proxy_port: 5290,
                        signing_key: "token".into(),
                    },
                    child: std::sync::Mutex::new(child),
                    proxy_task: tokio::spawn(async { std::future::pending::<()>().await }),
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
}
