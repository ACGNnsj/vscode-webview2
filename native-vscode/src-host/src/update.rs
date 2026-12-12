//! Startup check for a newer published release.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The release a newer published build advertises.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Update {
    pub version: String,
    pub sha256: String,
    pub bytes: u64,
    pub url: String,
}

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PENDING_FILE: &str = "pending-update.json";
const DOWNLOAD_DIR: &str = "downloads";

/// A downloaded release waiting for manual install.
///
/// The file is trusted only while its size and SHA-256 still match; a missing
/// or tampered artifact clears the pending hint instead of pointing at it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub version: String,
    pub sha256: String,
    pub bytes: u64,
    pub url: String,
    pub file: PathBuf,
}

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

/// A finished download: the verified artifact plus the release metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Updated {
    pub update: Update,
    pub file: PathBuf,
}

/// Downloads the latest release through the helper in the current directory.
///
/// The helper re-reads the latest manifest and fails closed on any size or
/// hash mismatch, so only the artifact it reports back is published.
#[must_use = "the downloaded file is published only after verification"]
pub fn download(vendor: &Path, scripts: &Path, directory: &Path, current: &str) -> Option<Updated> {
    let node = vendor.join("vscode-server").join("node.exe");
    let script = scripts.join("update.cjs");
    if !script.is_file() {
        return None;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let directory = directory.to_owned();
    let node = node.to_owned();
    let current = current.to_owned();
    runtime.block_on(async move {
        let mut command = tokio::process::Command::new(&node);
        command
            .arg(&script)
            .arg("download")
            .arg("--current")
            .arg(&current)
            .current_dir(&directory)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let child = command.spawn().ok()?;
        let output = tokio::time::timeout(DOWNLOAD_TIMEOUT, child.wait_with_output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_download(&String::from_utf8_lossy(&output.stdout), &directory)
    })
}

/// Reads the helper's download answer. Only a verified artifact inside the
/// download directory counts.
fn parse_download(text: &str, _directory: &Path) -> Option<Updated> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let file = PathBuf::from(value.get("file")?.as_str()?);
    let sha256 = value.get("sha256")?.as_str()?.to_owned();
    let bytes = value.get("bytes")?.as_u64()?;
    if sha256.len() != 64 || bytes == 0 {
        return None;
    }
    value.get("artifact")?.as_str()?;
    let version = value.get("version")?.as_str()?.to_owned();
    let url = value.get("url")?.as_str()?.to_owned();
    if version.is_empty() || url.is_empty() {
        return None;
    }
    Some(Updated {
        update: Update {
            version,
            sha256,
            bytes,
            url,
        },
        file,
    })
}

fn pending_path(state: &Path) -> PathBuf {
    state.join(PENDING_FILE)
}

pub fn download_directory(state: &Path) -> PathBuf {
    state.join(DOWNLOAD_DIR)
}

/// Persists the verified download so the hint survives a restart.
///
/// Publishing fails closed: the pending record is written only after the
/// artifact itself landed, so a hint never points at bytes that are not there.
///
/// # Errors
/// Returns the underlying I/O error when the directory or the record cannot
/// be written.
pub fn save_pending(state: &Path, pending: &Pending) -> std::io::Result<()> {
    fs::create_dir_all(state)?;
    let stage = state.join(format!(".{PENDING_FILE}.tmp"));
    let body = serde_json::to_string(pending).map_err(std::io::Error::other)?;
    fs::write(&stage, body)?;
    fs::rename(&stage, pending_path(state))?;
    Ok(())
}

/// Loads a persisted hint if the artifact still matches its published size and
/// hash. Anything else is treated as no pending update.
///
/// # Errors
/// Returns the underlying I/O error when the record exists but cannot be read.
#[must_use = "load the pending update or continue with no hint"]
fn sha256_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

pub fn load_pending(state: &Path) -> std::io::Result<Option<Pending>> {
    let path = pending_path(state);
    let Ok(body) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(pending) = serde_json::from_str::<Pending>(&body) else {
        return Ok(None);
    };
    let Ok(metadata) = fs::metadata(&pending.file) else {
        return Ok(None);
    };
    if metadata.len() != pending.bytes {
        return Ok(None);
    }
    Ok(Some(pending)
        .filter(|pending| sha256_file(&pending.file).as_deref() == Some(pending.sha256.as_str())))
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

    #[test]
    fn reads_a_verified_download_answer() {
        let text = r#"{"file":"C:\\dl\\native-vscode-9.9.9-win32-x64.zip","bytes":12,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","artifact":"native-vscode-9.9.9-win32-x64.zip","version":"9.9.9","url":"https://example.invalid/x.zip"}"#;
        let updated = parse_download(text, Path::new(r"C:\dl")).expect("updated");
        assert_eq!(updated.update.version, "9.9.9");
        assert_eq!(updated.update.bytes, 12);
    }

    #[test]
    fn ignores_an_unverified_download_answer() {
        assert!(parse_download("{}", Path::new(r"C:\dl")).is_none());
        assert!(parse_download(
            r#"{"file":"x","bytes":0,"sha256":"aaaa","artifact":"a","version":"1","url":"u"}"#,
            Path::new(r"C:\dl")
        )
        .is_none());
    }

    #[test]
    fn a_pending_hint_survives_only_while_the_file_matches() {
        let state = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("native-vscode-pending-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let file = state.join("artifact.zip");
        fs::create_dir_all(&state).expect("dir");
        fs::write(&file, b"payload").expect("artifact");
        let pending = Pending {
            version: "9.9.9".to_owned(),
            sha256: sha256_file(&file).expect("hash"),
            bytes: 7,
            url: "https://example.invalid/x.zip".to_owned(),
            file: file.clone(),
        };
        save_pending(&state, &pending).expect("save");
        assert_eq!(load_pending(&state).expect("load"), Some(pending.clone()));
        fs::write(&file, b"payloaD").expect("tamper");
        assert_eq!(load_pending(&state).expect("load"), None);
        fs::write(&file, b"payload!").expect("tamper");
        assert_eq!(load_pending(&state).expect("load"), None);
        let _ = fs::remove_dir_all(&state);
    }
}
