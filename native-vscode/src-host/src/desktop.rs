use std::{
    io,
    path::{Component, Path, PathBuf, Prefix},
    process::Stdio,
    sync::mpsc,
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::oneshot,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Loopback port the Workbench is served from. It has to stay the same across
/// runs: the renderer keeps profiles, layout and other UI state in
/// localStorage, which the browser partitions by origin.
const BRIDGE_PORT: u16 = 51789;

pub struct Desktop {
    pub url: String,
    pub native_io: crate::native_io::NativeIo,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl Desktop {
    pub fn start(vendor: PathBuf, workspace: PathBuf, reference: PathBuf) -> Result<Self> {
        reject_unc_workspace(&workspace)?;
        let workspace = workspace.canonicalize()?;
        reject_unc_workspace(&workspace)?;
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts");
        let (shutdown, stopped) = oneshot::channel();
        let (ready, received) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(async {
                let mut command = Command::new(vendor.join("vscode-server/node.exe"));
                command
                    .env_remove("NODE_OPTIONS")
                    .arg(scripts.join("serve-web.cjs"))
                    .arg(&vendor)
                    .arg(&workspace)
                    .arg(reference)
                    .arg("0")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit());
                let mut server = crate::process_tree::spawn(&mut command)?;
                let stdout = server
                    .stdout
                    .take()
                    .ok_or_else(|| io::Error::other("static server stdout missing"))?;
                let upstream = tokio::time::timeout(Duration::from_secs(10), async {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Some(line) = lines.next_line().await? {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                            if let Some(port) = value["port"]
                                .as_u64()
                                .filter(|p| *p > 0 && *p <= u16::MAX.into())
                            {
                                return Ok::<_, io::Error>(std::net::SocketAddr::from((
                                    [127, 0, 0, 1],
                                    port as u16,
                                )));
                            }
                        }
                        eprintln!("static server: {line}");
                    }
                    Err(io::Error::other("static server exited before ready"))
                })
                .await??;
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
                let native_io = crate::native_io::NativeIo::new(&workspace, &url)?;
                let extension = std::sync::Arc::<str>::from(native_io.extension_script());
                let external = native_io.external_files();
                ready
                    .send(Ok((url, native_io)))
                    .map_err(|_| io::Error::other("desktop startup cancelled"))?;
                let result = crate::bridge::run(
                    listener,
                    upstream,
                    authority,
                    vendor,
                    scripts.join("vsda-stdio.cjs"),
                    Some(extension),
                    Some(workspace),
                    external,
                    stopped,
                )
                .await;
                drop(server);
                result
            });
            runtime.shutdown_background();
            if let Err(error) = &result {
                let _ = ready.send(Err(error.to_string()));
            }
            result
        });
        match received.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok((url, native_io))) => Ok(Self {
                url,
                native_io,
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
