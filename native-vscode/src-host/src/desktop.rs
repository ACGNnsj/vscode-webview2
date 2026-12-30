use std::{
    io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn runtime_root_from(executable: &Path) -> io::Result<PathBuf> {
    let portable = executable
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent directory"))?;
    if portable.join("vendor/vscode-web/package.json").is_file() {
        return Ok(portable.to_path_buf());
    }
    Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

/// The runtime root holds the read-only payload: `vendor/` and `scripts/`.
/// `VSCODE_RUNTIME` points the host at a prepared runtime outside the install
/// directory, so the package and the runtime can be replaced independently.
pub fn runtime_root_from_with_override(
    executable: &Path,
    override_root: Option<std::ffi::OsString>,
) -> io::Result<PathBuf> {
    match override_root {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => runtime_root_from(executable),
    }
}

pub fn runtime_root() -> io::Result<PathBuf> {
    runtime_root_from_with_override(
        &std::env::current_exe()?,
        std::env::var_os("VSCODE_RUNTIME"),
    )
}

/// The directory the executable was installed in. It never follows
/// `VSCODE_RUNTIME`, so user data and the bundled reference server stay
/// with the package when the runtime is relocated.
pub fn install_root() -> io::Result<PathBuf> {
    runtime_root_from(&std::env::current_exe()?)
}

pub fn default_reference(native: &Path) -> PathBuf {
    let bundled = native.join("reference/vscode-test-web");
    if bundled.is_dir() {
        bundled
    } else {
        native.join("../reference/vscode-test-web")
    }
}

/// Loopback port the Workbench is served from. It has to stay the same across
/// runs: the renderer keeps profiles, layout and other UI state in
/// localStorage, which the browser partitions by origin.
const BRIDGE_PORT: u16 = 51789;

static PERF_T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static PERF_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static PERF_DATA_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
static PERF_MARKS: std::sync::OnceLock<std::sync::Mutex<Vec<(String, u64)>>> =
    std::sync::OnceLock::new();

const LAST_STARTUP_PERF_FILE: &str = "last-startup-perf.json";

/// Cold-start timing origin (P1); called on the first line of main().
pub fn perf_init() {
    let _ = PERF_T0.set(std::time::Instant::now());
}

/// Records the data root where cold-start timing telemetry will be flushed.
pub fn perf_set_data_root(data_root: &Path) {
    let _ = PERF_DATA_ROOT.set(data_root.to_path_buf());
}

/// Emit one relative-ms timing point; records first-occurrence cold-start
/// timings and flushes them to `<data_root>/rust-host/last-startup-perf.json`
/// once the initial window becomes ready (`P6 window-ready`).
pub fn perf_mark(label: &str) {
    let Some(origin) = PERF_T0.get() else {
        return;
    };
    let elapsed_ms = origin.elapsed().as_millis() as u64;
    let on = PERF_ON
        .get_or_init(|| std::env::var_os("VSCODE_PERF_TIMING").is_some_and(|value| value != "0"));
    if *on {
        crate::host_log!("INFO", "[perf] {label} {elapsed_ms}ms");
    }
    let marks = PERF_MARKS.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let snapshot = if let Ok(mut guard) = marks.lock() {
        if !guard.iter().any(|(existing, _)| existing == label) {
            guard.push((label.to_owned(), elapsed_ms));
            (label == "P6 window-ready").then(|| guard.clone())
        } else {
            None
        }
    } else {
        None
    };
    if let (Some(entries), Some(root)) = (snapshot, PERF_DATA_ROOT.get()) {
        let _ = write_startup_perf(root, &entries);
    }
}

/// Writes cold-start timing entries atomically for `--status` diagnostics.
pub fn write_startup_perf(data_root: &Path, marks: &[(String, u64)]) -> std::io::Result<()> {
    let path = crate::data_root::state_of(data_root).join(LAST_STARTUP_PERF_FILE);
    let payload = serde_json::json!({ "marks": marks });
    crate::data_root::write_atomic(&path, &format!("{payload}\n"))
}

/// Reads the most recent cold-start timing breakdown if recorded.
pub fn read_last_startup_perf(data_root: &Path) -> Option<Vec<(String, u64)>> {
    let path = crate::data_root::state_of(data_root).join(LAST_STARTUP_PERF_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let entries = value.get("marks")?.as_array()?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let pair = entry.as_array()?;
        let label = pair.first()?.as_str()?.to_owned();
        let ms = pair.get(1)?.as_u64()?;
        parsed.push((label, ms));
    }
    (!parsed.is_empty()).then_some(parsed)
}

/// Formats startup timing pairs as a compact one-line breakdown for `--status`.
pub fn format_startup_perf(marks: &[(String, u64)]) -> String {
    marks
        .iter()
        .map(|(label, ms)| format!("{label} {ms}ms"))
        .collect::<Vec<_>>()
        .join(" -> ")
}
pub struct Desktop {
    pub url: String,
    pub native_io: crate::native_io::NativeIo,
    pub connection_token: std::sync::Arc<str>,
    pub data_root: PathBuf,
    /// Per-distro WSL servers and proxies; empty until a remote window asks.
    pub wsl: std::sync::Arc<crate::wsl::WslManager>,
    /// Per-host SSH servers, forwards and proxies; empty until an SSH window asks.
    pub ssh: std::sync::Arc<crate::ssh::SshManager>,
    /// Per-container Docker servers and proxies; empty until a container window asks.
    pub docker: std::sync::Arc<crate::docker::DockerManager>,
    /// Handle to the one long-lived multi-thread runtime that serves the
    /// bridge. Background window work spawns onto it instead of creating
    /// private runtimes or one-off threads; its tasks are cancelled when the
    /// backend thread exits in `stop`.
    pub runtime: tokio::runtime::Handle,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl Desktop {
    /// Starts the one backend of this process. It serves every window:
    /// each page gets its workspace from its own URL.
    pub fn start(vendor: PathBuf, reference: PathBuf) -> Result<Self> {
        let scripts = runtime_root()?.join("scripts");
        let connection_token =
            std::sync::Arc::<str>::from(format!("{:032x}", rand::random::<u128>()));
        let bridge_token = connection_token.clone();
        let (shutdown, stopped) = oneshot::channel();
        let (ready, received) = mpsc::sync_channel(1);
        let data_root = crate::data_root::root(&vendor);
        let thread = thread::spawn(move || {
            // The Linux server in WSL must be the same build as the bundled
            // Windows one, so the Workbench/server handshake accepts it; the
            // commit names its install directory too. Read it before the
            // runtime starts: it is blocking file I/O.
            let server_commit = std::fs::read(vendor.join("vscode-server/product.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|product| product["commit"].as_str().map(str::to_owned))
                .unwrap_or_default();
            // HTTP, WebSockets, the extension-host relay and the terminal
            // relay all share this runtime; one thread would serialize them.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let handle = runtime.handle().clone();
            let result = runtime.block_on(async {
                // The Workbench keeps profiles, layout and every other UI setting in
                // localStorage, which is keyed by origin. A random port would give each
                // run a fresh origin and throw all of it away, so the bridge prefers a
                // fixed one.
                let listener =
                    match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, BRIDGE_PORT)).await {
                        Ok(listener) => listener,
                        // ponytail: a second instance cannot share the origin; it gets an
                        // ephemeral port and therefore its own empty localStorage.
                        Err(_) => TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?,
                    };
                let authority = format!("localhost:{}", listener.local_addr()?.port());
                let url = format!("http://{authority}/");
                // The backend-level service has no roots of its own: it owns
                // the process channel and the external-file grants that the
                // per-window services share.
                let native_io =
                    crate::native_io::NativeIo::with_roots([], &url)?.with_vendor(vendor.clone());
                let extension = std::sync::Arc::<str>::from(native_io.extension_script());
                let external = native_io.external_files();
                // One payload cache for both remote backends: a cold start
                // downloads the Linux server once instead of racing itself.
                let server_cache =
                    std::sync::Arc::new(crate::remote_server::LinuxServerCache::new(
                        crate::data_root::state(&vendor),
                        vendor.clone(),
                        scripts.clone(),
                    ));
                let wsl = std::sync::Arc::new(crate::wsl::WslManager::new_with_cache(
                    server_commit.clone(),
                    format!("http://{authority}"),
                    server_cache.clone(),
                ));
                let ssh = std::sync::Arc::new(crate::ssh::SshManager::new_with_cache(
                    server_commit.clone(),
                    format!("http://{authority}"),
                    server_cache.clone(),
                ));
                let docker = std::sync::Arc::new(crate::docker::DockerManager::new_with_cache(
                    server_commit.clone(),
                    format!("http://{authority}"),
                    server_cache,
                ));
                perf_mark("P3 bridge-ready");
                ready
                    .send(Ok((
                        url,
                        native_io,
                        wsl.clone(),
                        ssh.clone(),
                        docker.clone(),
                        handle,
                    )))
                    .map_err(|_| io::Error::other("desktop startup cancelled"))?;
                let result = crate::bridge::run(
                    listener,
                    authority,
                    bridge_token,
                    vendor,
                    reference,
                    scripts.join("vsda-stdio.cjs"),
                    Some(extension),
                    external,
                    wsl,
                    ssh,
                    docker,
                    stopped,
                )
                .await;
                result
            });
            runtime.shutdown_background();
            if let Err(error) = &result {
                let _ = ready.send(Err(error.to_string()));
            }
            result
        });
        match received.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok((url, native_io, wsl, ssh, docker, runtime))) => Ok(Self {
                url,
                native_io,
                connection_token,
                data_root,
                wsl,
                ssh,
                docker,
                runtime,
                shutdown: Some(shutdown),
                thread: Some(thread),
            }),
            result => {
                drop(shutdown);
                let _ = thread.join();
                Err(io::Error::other(match result {
                    Ok(Err(message)) => message,
                    Err(error) => error.to_string(),
                    _ => unreachable!(),
                })
                .into())
            }
        }
    }

    /// Stops the backend thread, freeing the fixed origin port for a replacement.
    pub fn stop(&mut self) {
        self.docker.shutdown_all();
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => (),
                Ok(Err(error)) => crate::host_log!("ERROR", "desktop shutdown: {error}"),
                Err(_) => crate::host_log!("ERROR", "desktop backend panicked"),
            }
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process};

    #[test]
    fn startup_perf_round_trips_and_formats_compactly() {
        let root = std::env::temp_dir().join(format!("native-perf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let marks = vec![
            ("P2 start-desktop".to_owned(), 12),
            ("P3 bridge-ready".to_owned(), 48),
            ("P6 window-ready".to_owned(), 310),
        ];
        write_startup_perf(&root, &marks).unwrap();
        let loaded = read_last_startup_perf(&root).unwrap();
        assert_eq!(loaded, marks);
        assert_eq!(
            format_startup_perf(&loaded),
            "P2 start-desktop 12ms -> P3 bridge-ready 48ms -> P6 window-ready 310ms"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_root(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("native-vscode-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn explicit_runtime_root_wins_without_a_portable_payload() {
        let root = test_root("explicit-runtime");
        let runtime = root.join("downloaded-runtime");
        assert_eq!(
            runtime_root_from_with_override(
                &root.join("native-vscode.exe"),
                Some(runtime.clone().into_os_string())
            )
            .unwrap(),
            runtime
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_runtime_root_wins_with_sibling_payload() {
        let root = test_root("portable-root");
        fs::create_dir_all(root.join("vendor/vscode-web")).unwrap();
        fs::write(root.join("vendor/vscode-web/package.json"), "{}").unwrap();
        assert_eq!(
            runtime_root_from(&root.join("native-vscode.exe")).unwrap(),
            root
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_runtime_root_is_the_fallback() {
        let root = test_root("source-root");
        assert_eq!(
            runtime_root_from(&root.join("native-vscode.exe")).unwrap(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bundled_reference_is_preferred() {
        let root = test_root("bundled-reference");
        let bundled = root.join("reference/vscode-test-web");
        fs::create_dir_all(&bundled).unwrap();
        assert_eq!(default_reference(&root), bundled);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_reference_is_the_fallback() {
        let root = test_root("source-reference");
        assert_eq!(
            default_reference(&root),
            root.join("../reference/vscode-test-web")
        );
        fs::remove_dir_all(root).unwrap();
    }
}
