//! Private, bounded connection to the official VSDA helper.
use std::{
    ffi::OsString,
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::{timeout, timeout_at, Instant},
};

const LIMIT: usize = 16 * 1024;

pub struct Session {
    child: crate::process_tree::ChildTree,
    input: ChildStdin,
    deadline: Instant,
}

pub struct Reply {
    pub challenge: String,
    pub signature: String,
}

struct Worker {
    child: crate::process_tree::ChildTree,
    input: ChildStdin,
    reader: BufReader<ChildStdout>,
}

impl Worker {
    fn spawn(program: &Path, args: &[OsString]) -> Result<Self> {
        let mut command = Command::new(program);
        command
            .args(args)
            .env_remove("NODE_OPTIONS")
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = crate::process_tree::spawn(&mut command)?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| Error::other("VSDA stdin missing"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| Error::other("VSDA stdout missing"))?;
        Ok(Self {
            child,
            input,
            reader: BufReader::new(output),
        })
    }

    async fn exchange(&mut self, request: &[u8]) -> Result<serde_json::Value> {
        self.input.write_all(request).await?;
        self.input.flush().await?;
        let mut raw = Vec::new();
        let read = (&mut self.reader)
            .take((LIMIT + 1) as u64)
            .read_until(b'\n', &mut raw)
            .await?;
        if read == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "VSDA worker exited unexpectedly",
            ));
        }
        if raw.last() != Some(&b'\n') || raw.len() > LIMIT {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "missing or oversized VSDA reply",
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&raw)?;
        Ok(value)
    }
}

fn is_recoverable(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
    )
}

fn encode_request(value: &serde_json::Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() > LIMIT {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "encoded VSDA input exceeds limit",
        ));
    }
    bytes.push(b'\n');
    Ok(bytes)
}

pub struct Validator {
    worker: Mutex<Option<Worker>>,
    program: PathBuf,
    args: Vec<OsString>,
}

impl Validator {
    pub fn new(program: impl Into<PathBuf>, args: Vec<OsString>) -> Self {
        Self {
            worker: Mutex::new(None),
            program: program.into(),
            args,
        }
    }

    pub async fn sign(&self, peer_challenge: &str, budget: Duration) -> Result<Reply> {
        if peer_challenge.is_empty() || peer_challenge.len() > LIMIT {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid VSDA input length",
            ));
        }
        let request = encode_request(&serde_json::json!({
            "op": "sign",
            "arg": peer_challenge,
        }))?;
        let value = self.exchange(&request, Instant::now() + budget).await?;
        let field = |key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid VSDA reply"))
        };
        Ok(Reply {
            challenge: field("challenge")?,
            signature: field("signature")?,
        })
    }

    pub async fn validate(
        &self,
        challenge: &str,
        response: &str,
        budget: Duration,
    ) -> Result<bool> {
        if challenge.is_empty()
            || challenge.len() > LIMIT
            || response.is_empty()
            || response.len() > LIMIT
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid VSDA input length",
            ));
        }
        let request = encode_request(&serde_json::json!({
            "op": "validate",
            "challenge": challenge,
            "response": response,
        }))?;
        let value = self.exchange(&request, Instant::now() + budget).await?;
        value
            .get("ok")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid VSDA validation reply"))
    }

    pub async fn shutdown(&self) {
        let worker = self.worker.lock().await.take();
        if let Some(mut worker) = worker {
            drop(worker.input);
            let _ = timeout(Duration::from_millis(500), worker.child.wait()).await;
        }
    }

    async fn exchange(&self, request: &[u8], deadline: Instant) -> Result<serde_json::Value> {
        timeout_at(deadline, async {
            let mut guard = self.worker.lock().await;
            for attempt in 0..2 {
                let mut worker = match guard.take() {
                    Some(mut existing) => match existing.child.try_wait() {
                        Ok(None) => existing,
                        _ => Worker::spawn(&self.program, &self.args)?,
                    },
                    None => Worker::spawn(&self.program, &self.args)?,
                };
                match worker.exchange(request).await {
                    Ok(value) => {
                        *guard = Some(worker);
                        return Ok(value);
                    }
                    Err(error) => {
                        if attempt == 0 && is_recoverable(&error) {
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            Err(Error::other("VSDA worker retry exhausted"))
        })
        .await
        .map_err(|_| Error::new(ErrorKind::TimedOut, "VSDA worker timed out"))?
    }
}

fn line(value: &str) -> Result<Vec<u8>> {
    if value.is_empty() || value.len() > LIMIT {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid VSDA input length",
        ));
    }
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() > LIMIT {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "encoded VSDA input exceeds limit",
        ));
    }
    bytes.push(b'\n');
    Ok(bytes)
}

impl Session {
    pub async fn begin(
        mut command: Command,
        peer_challenge: &str,
        budget: Duration,
    ) -> Result<(Self, Reply)> {
        let request = line(peer_challenge)?;
        let deadline = Instant::now() + budget;
        command
            .env_remove("NODE_OPTIONS")
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = crate::process_tree::spawn(&mut command)?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| Error::other("VSDA stdin missing"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| Error::other("VSDA stdout missing"))?;
        let mut reader = BufReader::new(output).take((LIMIT + 1) as u64);
        let mut raw = Vec::new();
        timeout_at(deadline, async {
            input.write_all(&request).await?;
            reader.read_until(b'\n', &mut raw).await
        })
        .await??;
        if raw.last() != Some(&b'\n') || raw.len() > LIMIT {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "missing or oversized VSDA reply",
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&raw)?;
        let field = |key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid VSDA reply"))
        };
        let reply = Reply {
            challenge: field("challenge")?,
            signature: field("signature")?,
        };
        Ok((
            Self {
                child,
                input,
                deadline,
            },
            reply,
        ))
    }

    pub async fn verify(mut self, signature: &str) -> Result<bool> {
        let request = line(signature)?;
        let status = timeout_at(self.deadline, async {
            self.input.write_all(&request).await?;
            drop(self.input);
            self.child.wait().await
        })
        .await??;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Error::other("official VSDA helper failed")),
        }
    }
}
