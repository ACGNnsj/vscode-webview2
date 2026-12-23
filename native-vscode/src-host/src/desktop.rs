use std::{
    io,
    path::{Component, Path, PathBuf, Prefix},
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

/// Cold-start timing origin (P1); called on the first line of main().
pub fn perf_init() {
    let _ = PERF_T0.set(std::time::Instant::now());
}

/// Emit one relative-ms timing point when VSCODE_PERF_TIMING is set.
pub fn perf_mark(label: &str) {
    let on = PERF_ON
        .get_or_init(|| std::env::var_os("VSCODE_PERF_TIMING").is_some_and(|value| value != "0"));
    if *on {
        if let Some(origin) = PERF_T0.get() {
            eprintln!("[perf] {label} {}ms", origin.elapsed().as_millis());
        }
    }
}
pub struct Desktop {
    pub url: String,
    pub native_io: crate::native_io::NativeIo,
    pub connection_token: std::sync::Arc<str>,
    pub data_root: PathBuf,
    /// Per-distro WSL servers and proxies; empty until a remote window asks.
    pub wsl: std::sync::Arc<crate::wsl::WslManager>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl Desktop {
    pub fn start(vendor: PathBuf, workspace: PathBuf, reference: PathBuf) -> Result<Self> {
        let roots = vec![workspace.clone()];
        Self::start_with_roots(vendor, workspace, roots, reference)
    }

    /// Starts the backend rooted at `workspace`, while the native file service
    /// may serve every directory in `roots` (a multi-root workspace).
    pub fn start_with_roots(
        vendor: PathBuf,
        workspace: PathBuf,
        roots: Vec<PathBuf>,
        reference: PathBuf,
    ) -> Result<Self> {
        Self::start_inner(vendor, Some(workspace), roots, reference)
    }

    /// Starts a backend that serves no Windows workspace: remote (WSL)
    /// windows use it, and every file goes through the remote server.
    pub fn start_remote(vendor: PathBuf, reference: PathBuf) -> Result<Self> {
        Self::start_inner(vendor, None, Vec::new(), reference)
    }

    fn start_inner(
        vendor: PathBuf,
        workspace: Option<PathBuf>,
        roots: Vec<PathBuf>,
        reference: PathBuf,
    ) -> Result<Self> {
        let workspace = match workspace {
            Some(workspace) => {
                reject_unc_workspace(&workspace)?;
                let workspace = workspace.canonicalize()?;
                reject_unc_workspace(&workspace)?;
                Some(workspace)
            }
            None => None,
        };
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
                let native_io = crate::native_io::NativeIo::with_roots(roots, &url)?;
                let extension = std::sync::Arc::<str>::from(native_io.extension_script());
                let external = native_io.external_files();
                let wsl = std::sync::Arc::new(crate::wsl::WslManager::new(
                    server_commit,
                    format!("http://{authority}"),
                    vendor.clone(),
                    scripts.clone(),
                    crate::data_root::state(&vendor),
                ));
                perf_mark("P3 bridge-ready");
                ready
                    .send(Ok((url, native_io, wsl.clone())))
                    .map_err(|_| io::Error::other("desktop startup cancelled"))?;
                let result = crate::bridge::run(
                    listener,
                    authority,
                    bridge_token,
                    vendor,
                    reference,
                    scripts.join("vsda-stdio.cjs"),
                    Some(extension),
                    workspace,
                    external,
                    wsl,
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
            Ok(Ok((url, native_io, wsl))) => Ok(Self {
                url,
                native_io,
                connection_token,
                data_root,
                wsl,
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
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => (),
                Ok(Err(error)) => eprintln!("desktop shutdown: {error}"),
                Err(_) => eprintln!("desktop backend panicked"),
            }
        }
    }
}

fn reject_unc_workspace(workspace: &Path) -> io::Result<()> {
    // ponytail: UNC needs a URI round trip through the renderer and Node extension host.
    if matches!(workspace.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "UNC workspaces are not supported",
        ));
    }
    Ok(())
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
