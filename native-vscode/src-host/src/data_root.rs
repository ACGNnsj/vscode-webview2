use std::path::{Path, PathBuf};

/// Everything the host persists lives under one writable root: the bridge state,
/// the extension host logs, the terminal state and the WebView2 profile.
/// `VSCODE_DATA` overrides the default next to the runtime, so a portable install
/// can keep its data in a stable per-user location across upgrades.
pub fn root(vendor: &Path) -> PathBuf {
    match std::env::var_os("VSCODE_DATA") {
        Some(value) => PathBuf::from(value),
        None => default_root(vendor),
    }
}

/// The default root sits next to the runtime, which is where the host has always
/// kept its state.
pub fn default_root(vendor: &Path) -> PathBuf {
    vendor.parent().unwrap_or(vendor).join(".srv-data")
}

/// Writes a small state file atomically: a sibling staging file is written and
/// renamed over the target, so a crash never leaves a truncated document.
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "state path has no parent",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A fixed staging name collides when two instances write the same root at
    // once; the pid and a per-process counter keep each write separate.
    static STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stage = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        STAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&stage, contents)?;
    std::fs::rename(&stage, path)
}

/// The bridge and terminal state directory.
pub fn state(vendor: &Path) -> PathBuf {
    root(vendor).join("rust-host")
}

/// The extension host log directory.
pub fn eh_logs(vendor: &Path) -> PathBuf {
    root(vendor).join("eh-logs")
}

/// The WebView2 profile directory.
pub fn webview2(vendor: &Path) -> PathBuf {
    root(vendor).join("webview2")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_root_sits_next_to_the_runtime() {
        let vendor = Path::new(r"C:\portable\vendor");
        assert_eq!(
            default_root(vendor),
            PathBuf::from(r"C:\portable\.srv-data")
        );
    }

    #[test]
    fn every_subsystem_shares_the_root() {
        let vendor = Path::new(r"C:\portable\vendor");
        let base = root(vendor);
        assert_eq!(state(vendor), base.join("rust-host"));
        assert_eq!(eh_logs(vendor), base.join("eh-logs"));
        assert_eq!(webview2(vendor), base.join("webview2"));
    }
}
