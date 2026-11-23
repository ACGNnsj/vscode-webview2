use std::{
    io::{self, ErrorKind},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};

const OUTPUT_LIMIT: usize = 64 * 1024;

/// Run the official extension CLI from a blocking thread.
pub fn run(
    vendor: &Path,
    state: &Path,
    operation: &str,
    id: &str,
    version: Option<&str>,
    pre_release: bool,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let invalid = || io::Error::new(ErrorKind::InvalidInput, "invalid extension CLI arguments");
    let valid_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !id
        .split_once('.')
        .is_some_and(|(publisher, name)| valid_part(publisher) && valid_part(name))
    {
        return Err(invalid());
    }
    let flag = match operation {
        "install" => "--install-extension",
        "uninstall" if version.is_none() => "--uninstall-extension",
        _ => return Err(invalid()),
    };
    let target = match version {
        Some(version)
            if version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
                && !version.contains("..") =>
        {
            format!("{id}@{version}")
        }
        Some(_) => return Err(invalid()),
        None => id.to_owned(),
    };
    // The official CLI treats any install argument ending in .vsix as a local path.
    if target
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vsix"))
    {
        return Err(invalid());
    }
    let server = vendor.join("vscode-server");
    let mut command = Command::new(server.join("node.exe"));
    command
        .arg(server.join("out/server-main.js"))
        .arg("--server-data-dir")
        .arg(state.join("extension-server"))
        .arg("--extensions-dir")
        .arg(state.join("extensions"))
        .arg(flag)
        .arg(target);
    if operation == "install" && pre_release {
        command.arg("--pre-release");
    }
    run_command(command, stop, Duration::from_secs(180))
}

/// Install one local VSIX. The official CLI treats an argument ending in .vsix
/// as a path, so ID validation does not apply.
pub fn install_vsix(
    vendor: &Path,
    state: &Path,
    vsix: &Path,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let target = vsix
        .to_str()
        .filter(|path| path.to_ascii_lowercase().ends_with(".vsix"))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid VSIX path"))?;
    let server = vendor.join("vscode-server");
    let mut command = Command::new(server.join("node.exe"));
    command
        .arg(server.join("out/server-main.js"))
        .arg("--server-data-dir")
        .arg(state.join("extension-server"))
        .arg("--extensions-dir")
        .arg(state.join("extensions"))
        .arg("--install-extension")
        .arg(target);
    run_command(command, stop, Duration::from_secs(180))
}

pub(super) fn run_command(
    mut command: Command,
    mut stop: watch::Receiver<bool>,
    budget: Duration,
) -> io::Result<()> {
    let cancelled = || io::Error::new(ErrorKind::Interrupted, "extension CLI cancelled");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Err(cancelled());
        }
        command
            .env_remove("NODE_OPTIONS")
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::process_tree::spawn(&mut command)?;
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("missing CLI stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| io::Error::other("missing CLI stderr"))?;
        let mut out = Output::default();
        let mut err = Output::default();
        let deadline = tokio::time::sleep(budget);
        let result = tokio::select! {
            biased;
            _ = stop.changed() => Err(cancelled()),
            _ = deadline => Err(io::Error::new(ErrorKind::TimedOut, "extension CLI timed out")),
            outcome = async { tokio::try_join!(child.wait(), out.drain(stdout), err.drain(stderr)) } => {
                outcome.and_then(|(status, (), ())| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other(format!("extension CLI failed ({status})")))
                    }
                })
            }
        };
        drop(child);
        result.map_err(|error| {
            io::Error::new(error.kind(), format!("{error}\nstdout: {}\nstderr: {}", out.diagnostic(), err.diagnostic()))
        })
    });
    runtime.shutdown_background();
    result
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Output {
    async fn drain(&mut self, mut reader: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut chunk = [0; 4096];
        loop {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            let keep = read.min(OUTPUT_LIMIT - self.bytes.len());
            self.bytes.extend_from_slice(&chunk[..keep]);
            self.truncated |= keep < read;
        }
    }

    fn diagnostic(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.truncated {
            text.push_str("\n[truncated at 64 KiB]");
        }
        text
    }
}
