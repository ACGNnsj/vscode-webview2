use crate::management::{Forward, TERMINAL_QUEUE};

// Matches the maximum frame emitted by terminal-host.cjs.
const MAX_REPLY: usize = 16 * 1024 * 1024;
use std::{
    io::{Error, Result},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::mpsc,
    task::JoinSet,
};

pub fn connect(vendor: &Path, script: PathBuf) -> Forward {
    let vendor = vendor.to_owned();
    let (input, mut requests) = mpsc::channel::<Vec<u8>>(TERMINAL_QUEUE);
    let (responses, output) = mpsc::channel(4);
    let mut workers = JoinSet::new();
    workers.spawn(async move {
        let result: Result<()> = async {
            let Some(first) = requests.recv().await else {
                return Ok(());
            };
            let state = crate::data_root::state(&vendor);
            let root = vendor.join("vscode-server");
            // The child runs in the server dir; resolve a relative data root.
            let compile_cache = crate::data_root::root(&vendor).join("node-compile-cache");
            let compile_cache = std::path::absolute(&compile_cache).unwrap_or(compile_cache);
            let _ = tokio::fs::create_dir_all(&compile_cache).await;
            let mut command = Command::new(root.join("node.exe"));
            command
                .env("NODE_COMPILE_CACHE", &compile_cache)
                .env_remove("NODE_OPTIONS")
                .arg(script)
                .arg(&root)
                .arg(state)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let mut child = crate::process_tree::spawn(&mut command)?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| Error::other("missing terminal stdin"))?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| Error::other("missing terminal stdout"))?;
            let writer = async {
                let mut packet = Some(first);
                while let Some(bytes) = packet {
                    if bytes.len() > crate::eh_frame::MAX_PAYLOAD {
                        return Err(Error::other("terminal frame too large"));
                    }
                    stdin
                        .write_u32_le(u32::try_from(bytes.len()).map_err(Error::other)?)
                        .await?;
                    stdin.write_all(&bytes).await?;
                    packet = requests.recv().await;
                }
                Ok::<(), Error>(())
            };
            let reader = async {
                loop {
                    let size = stdout.read_u32_le().await? as usize;
                    if size == 0 || size > MAX_REPLY {
                        return Err(Error::other("invalid terminal frame length"));
                    }
                    let mut bytes = vec![0; size];
                    stdout.read_exact(&mut bytes).await?;
                    responses
                        .send(Ok(bytes))
                        .await
                        .map_err(|_| Error::other("terminal receiver closed"))?;
                }
                #[allow(unreachable_code)]
                Ok::<(), Error>(())
            };
            // Dropping this worker closes the Job, including PTY and Shell descendants.
            tokio::select! { result = writer => result, result = reader => result }
        }
        .await;
        if let Err(error) = result {
            let _ = responses.send(Err(error)).await;
        }
    });
    Forward {
        input,
        output,
        _workers: workers,
    }
}
