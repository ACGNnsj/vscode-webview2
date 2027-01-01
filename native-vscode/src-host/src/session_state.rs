//! Per-window session snapshot for cold-start restoration.
//!
//! Stored separately from `workspace-state.json`: that file is shared by cold
//! starts, the running instance and Jump List workers under a cross-process
//! lock, while `session-state.json` is owned by the single running UI host.

use crate::{data_root, window_state::WindowState};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

/// What one Workbench window was showing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionTarget {
    LocalFolder {
        path: PathBuf,
    },
    LocalWorkspace {
        path: PathBuf,
    },
    Wsl {
        distro: String,
        folder: Option<String>,
        workspace: Option<String>,
    },
    Ssh {
        host: String,
        folder: Option<String>,
        workspace: Option<String>,
    },
    Container {
        container: String,
        folder: Option<String>,
        workspace: Option<String>,
    },
    Empty,
}

impl SessionTarget {
    /// Stable tie-breaker for deterministic restoration order.
    pub fn sort_key(&self) -> String {
        match self {
            Self::LocalFolder { path } | Self::LocalWorkspace { path } => {
                path.to_string_lossy().into_owned()
            }
            Self::Wsl {
                distro,
                folder,
                workspace,
            } => format!("wsl:{distro}:{folder:?}:{workspace:?}"),
            Self::Ssh {
                host,
                folder,
                workspace,
            } => format!("ssh:{host}:{folder:?}:{workspace:?}"),
            Self::Container {
                container,
                folder,
                workspace,
            } => format!("container:{container}:{folder:?}:{workspace:?}"),
            Self::Empty => String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWindow {
    pub target: SessionTarget,
    pub geometry: WindowState,
    pub active: bool,
}

#[derive(Serialize)]
struct SessionStateFile<'a> {
    version: u32,
    windows: &'a [SessionWindow],
}

pub fn path(vendor: &Path) -> PathBuf {
    data_root::state(vendor).join("session-state.json")
}

/// Missing, corrupt or unknown-version snapshots restore nothing. A malformed
/// entry is skipped without discarding the remaining windows.
pub fn load(vendor: &Path) -> Vec<SessionWindow> {
    let Ok(text) = std::fs::read_to_string(path(vendor)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    if value.get("version").and_then(|v| v.as_u64()) != Some(VERSION as u64) {
        return Vec::new();
    }
    let Some(windows) = value.get("windows").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    windows
        .iter()
        .take(crate::bridge::MAX_WINDOWS)
        .filter_map(|entry| serde_json::from_value::<SessionWindow>(entry.clone()).ok())
        .filter(|window| match &window.target {
            SessionTarget::Wsl { distro, .. } => crate::wsl::validate_distro(distro).is_ok(),
            SessionTarget::Ssh { host, .. } => crate::ssh::validate_ssh_host(host).is_ok(),
            SessionTarget::Container { container, .. } => {
                crate::docker::validate_container(container).is_ok()
            }
            _ => true,
        })
        .collect()
}

/// Atomically writes at most `MAX_WINDOWS` entries. Returns false on failure
/// so the caller can retry instead of assuming the snapshot was persisted.
pub fn save(vendor: &Path, windows: &[SessionWindow]) -> bool {
    let kept = &windows[..windows.len().min(crate::bridge::MAX_WINDOWS)];
    let state = SessionStateFile {
        version: VERSION,
        windows: kept,
    };
    let Ok(text) = serde_json::to_string_pretty(&state) else {
        return false;
    };
    if let Err(error) = data_root::write_atomic(&path(vendor), &text) {
        crate::host_log!("ERROR", "save session state: {error}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ENV_LOCK;

    fn window(target: SessionTarget, x: i32, active: bool) -> SessionWindow {
        SessionWindow {
            target,
            geometry: WindowState {
                width: 960,
                height: 640,
                x,
                y: 40,
                maximized: false,
                theme_background: None,
                theme_is_dark: None,
            },
            active,
        }
    }

    struct EnvGuard(Option<std::ffi::OsString>);

    impl EnvGuard {
        fn set(root: &Path) -> Self {
            let previous = std::env::var_os("VSCODE_DATA");
            std::env::set_var("VSCODE_DATA", root);
            Self(previous)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("VSCODE_DATA", value),
                None => std::env::remove_var("VSCODE_DATA"),
            }
        }
    }

    /// Isolates both the vendor path and VSCODE_DATA under one parent, so an
    /// inherited VSCODE_DATA can never redirect a test onto real user state.
    fn test_env() -> (PathBuf, EnvGuard) {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("nv-session-state-{}-{id}", std::process::id()));
        let vendor = base.join("vendor");
        std::fs::create_dir_all(base.join("rust-host")).unwrap();
        let env = EnvGuard::set(&base);
        (vendor, env)
    }

    fn cleanup(vendor: &Path) {
        if let Some(parent) = vendor.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn round_trips_every_target_variant() {
        let _guard = ENV_LOCK.lock().unwrap();
        let windows = vec![
            window(
                SessionTarget::LocalFolder {
                    path: "d:/work/app".into(),
                },
                0,
                false,
            ),
            window(
                SessionTarget::LocalWorkspace {
                    path: "d:/work/app.code-workspace".into(),
                },
                100,
                false,
            ),
            window(
                SessionTarget::Wsl {
                    distro: "Ubuntu-26.04".into(),
                    folder: Some("/home/me/app".into()),
                    workspace: None,
                },
                200,
                false,
            ),
            window(
                SessionTarget::Wsl {
                    distro: "Debian".into(),
                    folder: None,
                    workspace: Some("/home/me/app.code-workspace".into()),
                },
                300,
                false,
            ),
            window(SessionTarget::Empty, 400, true),
            window(
                SessionTarget::Ssh {
                    host: "user@example.com".into(),
                    folder: Some("/home/me/app".into()),
                    workspace: None,
                },
                500,
                false,
            ),
            window(
                SessionTarget::Container {
                    container: "dev-box".into(),
                    folder: Some("/workspace".into()),
                    workspace: None,
                },
                600,
                false,
            ),
        ];
        let (base, _env) = test_env();
        assert!(save(&base, &windows));
        assert_eq!(load(&base), windows);
        // Invalid container names saved on disk are skipped by load().
        let bad = vec![window(
            SessionTarget::Container {
                container: "-flag".into(),
                folder: Some("/workspace".into()),
                workspace: None,
            },
            700,
            false,
        )];
        assert!(save(&base, &bad));
        assert!(load(&base).is_empty());
        cleanup(&base);
    }

    #[test]
    fn tolerates_missing_corrupt_and_unknown_version_files() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (base, _env) = test_env();
        assert_eq!(load(&base), Vec::<SessionWindow>::new());
        std::fs::write(path(&base), "{broken").unwrap();
        assert_eq!(load(&base), Vec::<SessionWindow>::new());
        std::fs::write(path(&base), r#"{"version":99,"windows":[]}"#).unwrap();
        assert_eq!(load(&base), Vec::<SessionWindow>::new());
        cleanup(&base);
    }

    #[test]
    fn skips_bad_entries_and_caps_window_count() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (base, _env) = test_env();
        let good = window(SessionTarget::Empty, 7, false);
        let mut too_many = vec![good.clone(); crate::bridge::MAX_WINDOWS + 4];
        too_many.insert(
            2,
            SessionWindow {
                target: SessionTarget::Wsl {
                    distro: String::new(),
                    folder: None,
                    workspace: None,
                },
                geometry: good.geometry,
                active: false,
            },
        );
        save(&base, &too_many);
        let loaded = load(&base);
        // The bad entry sits inside the first MAX_WINDOWS entries, so one of
        // the capped slots is skipped rather than backfilled.
        assert_eq!(loaded.len(), crate::bridge::MAX_WINDOWS - 1);
        assert!(loaded.iter().all(|entry| *entry == good));
        // A single malformed element in an otherwise valid array is ignored.
        let value = serde_json::json!({
            "version": 1,
            "windows": [
                serde_json::to_value(&good).unwrap(),
                {"target": {"kind": "unknown"}, "active": false},
                serde_json::to_value(&good).unwrap(),
            ]
        });
        std::fs::write(path(&base), value.to_string()).unwrap();
        assert_eq!(load(&base), vec![good.clone(), good]);
        cleanup(&base);
    }

    #[test]
    fn save_reports_failure_when_state_root_cannot_be_created() {
        let _guard = ENV_LOCK.lock().unwrap();
        let (base, _env) = test_env();
        std::fs::create_dir_all(&base).unwrap();
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        std::env::set_var("VSCODE_DATA", &blocker);
        assert!(!save(&base.join("vendor"), &[]));
        cleanup(&base);
    }
}
