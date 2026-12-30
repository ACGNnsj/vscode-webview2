use std::path::{Path, PathBuf};

/// Overrides the user extensions directory when set (via `--extensions-dir`).
pub const EXTENSIONS_DIR_ENV: &str = "VSCODE_EXTENSIONS_DIR";
/// Disables loading user-installed extensions when set to `1` or `true`.
pub const DISABLE_EXTENSIONS_ENV: &str = "VSCODE_DISABLE_EXTENSIONS";
/// Comma-separated list of extension IDs disabled via `--disable-extension`.
pub const DISABLED_EXTENSION_IDS_ENV: &str = "VSCODE_DISABLE_EXTENSION_IDS";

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
    if let Err(error) = std::fs::rename(&stage, path) {
        // A target briefly held open by a scanner must not leave the staging
        // file in the data root forever.
        let _ = std::fs::remove_file(&stage);
        return Err(error);
    }
    Ok(())
}

/// The bridge and terminal state directory.
pub fn state(vendor: &Path) -> PathBuf {
    state_of(&root(vendor))
}

/// The state directory for a data root already resolved.
pub fn state_of(data_root: &Path) -> PathBuf {
    data_root.join("rust-host")
}

/// The user extensions directory, honoring `VSCODE_EXTENSIONS_DIR` when set.
pub fn extensions_dir(state: &Path) -> PathBuf {
    match std::env::var_os(EXTENSIONS_DIR_ENV) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => state.join("extensions"),
    }
}

/// Whether user-installed extensions are disabled (`--disable-extensions`).
pub fn extensions_disabled() -> bool {
    std::env::var(DISABLE_EXTENSIONS_ENV)
        .ok()
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// Parses a comma-separated list of disabled extension IDs into lowercase set entries.
pub fn parse_disabled_extension_ids(raw: &str) -> std::collections::HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Extension IDs disabled via `--disable-extension <id>` (lowercased).
pub fn disabled_extension_ids() -> std::collections::HashSet<String> {
    std::env::var(DISABLED_EXTENSION_IDS_ENV)
        .ok()
        .map(|raw| parse_disabled_extension_ids(&raw))
        .unwrap_or_default()
}

/// The extension host log directory.
pub fn eh_logs(vendor: &Path) -> PathBuf {
    root(vendor).join("eh-logs")
}

/// The host diagnostic log directory for a resolved data root.
pub fn host_logs(data_root: &Path) -> PathBuf {
    data_root.join("logs")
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
    fn a_failed_publish_leaves_no_staging_file() {
        let dir = std::env::temp_dir().join(format!("native-write-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        // Renaming a file over a directory fails, which is the error path.
        // Assert the failure comes from the rename, not from creating the
        // staging file, or the cleanup would not be exercised at all.
        let error = write_atomic(&dir.join("target"), "value").unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied,
            "{error}"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_comma_separated_disabled_extension_ids() {
        let ids = parse_disabled_extension_ids("ms-python.python, , Prettier.Prettier-VSCode ,");
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("ms-python.python"));
        assert!(ids.contains("prettier.prettier-vscode"));
        assert!(parse_disabled_extension_ids(" , ").is_empty());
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
