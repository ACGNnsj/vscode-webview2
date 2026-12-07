//! Startup check for a newer published release.

use std::{path::Path, time::Duration};

/// The release a newer published build advertises.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: String,
    pub sha256: String,
    pub bytes: u64,
    pub url: String,
}

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Ask the bundled Node runtime whether a newer release exists.
///
/// Every failure is silent: the hint is optional, so an offline, slow or
/// broken check must never disturb the startup path.
pub fn check(vendor: &Path, scripts: &Path, current: &str) -> Option<Update> {
    let node = vendor.join("vscode-server").join("node.exe");
    let script = scripts.join("update.cjs");
    if !script.is_file() {
        return None;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        let mut command = tokio::process::Command::new(&node);
        command
            .arg(&script)
            .arg("check")
            .arg("--current")
            .arg(current)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let child = command.spawn().ok()?;
        let output = tokio::time::timeout(CHECK_TIMEOUT, child.wait_with_output())
            .await
            .ok()?
            .ok()?;
        parse(&String::from_utf8_lossy(&output.stdout))
    })
}

/// Reads the helper's answer. Only a newer release with a complete manifest
/// entry is an update.
fn parse(text: &str) -> Option<Update> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("update").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let version = value.get("version")?.as_str()?.to_owned();
    let sha256 = value.get("sha256")?.as_str()?.to_owned();
    let url = value.get("url")?.as_str()?.to_owned();
    let bytes = value.get("bytes")?.as_u64()?;
    if version.is_empty() || url.is_empty() || bytes == 0 || sha256.len() != 64 {
        return None;
    }
    Some(Update {
        version,
        sha256,
        bytes,
        url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEWER: &str = r#"{"update":true,"version":"0.4.0","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":12,"url":"https://example.invalid/x.zip"}"#;
    const CURRENT: &str = r#"{"update":false,"version":"0.3.0","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":12,"url":"https://example.invalid/x.zip"}"#;

    #[test]
    fn reads_a_newer_release() {
        let update = parse(NEWER).expect("update");
        assert_eq!(update.version, "0.4.0");
        assert_eq!(update.bytes, 12);
        assert_eq!(update.sha256.len(), 64);
    }

    #[test]
    fn ignores_a_current_or_broken_answer() {
        assert!(parse(CURRENT).is_none());
        assert!(parse("not json").is_none());
        assert!(parse("{}").is_none());
    }
}
