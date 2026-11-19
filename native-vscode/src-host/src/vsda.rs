//! Private, bounded connection to the official VSDA helper.
use std::{
    io::{Error, ErrorKind, Result},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    time::{timeout_at, Instant},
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
