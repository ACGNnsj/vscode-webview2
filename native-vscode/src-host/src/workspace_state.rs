use std::path::{Path, PathBuf};

/// Cap of the recent-workspace list the taskbar jump list shows.
pub const RECENT_LIMIT: usize = 10;

/// One workspace the user opened, locally, in a WSL distro or over SSH.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecentEntry {
    Local { path: PathBuf },
    Wsl { distro: String, path: String },
    Ssh { host: String, path: String },
    Container { container: String, path: String },
}

pub fn path(vendor: &Path) -> PathBuf {
    crate::data_root::state(vendor).join("workspace-state.json")
}

pub fn load(vendor: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path(vendor)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let workspace = value.get("workspace")?.as_str()?;
    if workspace.is_empty() {
        return None;
    }
    Some(PathBuf::from(workspace))
}

/// The launcher and the receiving instance both rewrite the state file, so a
/// named mutex serializes the whole read-modify-write across processes.
struct StateLock {
    #[cfg(windows)]
    handle: Option<std::os::windows::io::OwnedHandle>,
}

impl StateLock {
    fn acquire() -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::System::Threading::{
                CreateMutexW, WaitForSingleObject, INFINITE,
            };
            let name: Vec<u16> = "Local\\native-vscode-workspace-state"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: the name lives for the call; a null result is checked,
            // and a returned handle is owned by the guard.
            let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Self { handle: None };
            }
            // SAFETY: waits on the mutex just created; the critical section
            // is a single small file write.
            let _ = unsafe { WaitForSingleObject(handle, INFINITE) };
            Self {
                handle: Some(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) }),
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(handle) = &self.handle {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: the mutex was acquired in acquire(); OwnedHandle closes
            // the handle afterwards.
            let _ = unsafe {
                windows_sys::Win32::System::Threading::ReleaseMutex(handle.as_raw_handle())
            };
        }
    }
}

fn write_state(vendor: &Path, workspace: Option<PathBuf>, recent: &[RecentEntry]) {
    let workspace = workspace.and_then(|path| path.to_str().map(str::to_owned));
    let mut json = serde_json::Map::new();
    if let Some(workspace) = workspace {
        json.insert("workspace".into(), serde_json::Value::from(workspace));
    }
    json.insert(
        "recent".into(),
        serde_json::Value::Array(recent_json(recent)),
    );
    if let Err(error) =
        crate::data_root::write_atomic(&path(vendor), &serde_json::Value::Object(json).to_string())
    {
        crate::host_log!("WARN", "save workspace state: {error}");
    }
}

pub fn save(vendor: &Path, workspace: &Path) {
    let _lock = StateLock::acquire();
    // The recent list shares the file; a plain save must not drop it.
    write_state(vendor, Some(workspace.to_path_buf()), &load_recent(vendor));
}

/// Drops every recent entry `keep` rejects and returns what remains. The whole
/// read-modify-write runs under the cross-process lock: a concurrent record
/// between the read and the write would otherwise be lost.
pub fn retain_recent(vendor: &Path, keep: impl Fn(&RecentEntry) -> bool) -> Vec<RecentEntry> {
    let _lock = StateLock::acquire();
    let recent = load_recent(vendor);
    let kept: Vec<RecentEntry> = recent.iter().filter(|entry| keep(entry)).cloned().collect();
    if kept.len() != recent.len() {
        write_state(vendor, load(vendor), &kept);
    }
    kept
}

/// The recent workspaces, newest first. A missing or broken file is an empty
/// list: the jump list is optional information.
pub fn load_recent(vendor: &Path) -> Vec<RecentEntry> {
    let Ok(text) = std::fs::read_to_string(path(vendor)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    value
        .get("recent")
        .and_then(|recent| recent.as_array())
        .map(|recent| {
            recent
                .iter()
                .filter_map(recent_from_json)
                .take(RECENT_LIMIT)
                .collect()
        })
        .unwrap_or_default()
}

fn recent_from_json(value: &serde_json::Value) -> Option<RecentEntry> {
    let path = value.get("path")?.as_str()?;
    if let Some(container) = value.get("container").and_then(|c| c.as_str()) {
        if crate::docker::validate_container(container).is_err() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Container {
            container: container.to_owned(),
            path: path.to_owned(),
        });
    }
    if let Some(host) = value.get("ssh").and_then(|host| host.as_str()) {
        if crate::ssh::validate_ssh_host(host).is_err() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Ssh {
            host: host.to_owned(),
            path: path.to_owned(),
        });
    }
    if let Some(distro) = value.get("wsl").and_then(|distro| distro.as_str()) {
        if distro.is_empty() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Wsl {
            distro: distro.to_owned(),
            path: path.to_owned(),
        });
    }
    if path.is_empty() {
        return None;
    }
    Some(RecentEntry::Local {
        path: PathBuf::from(path),
    })
}

fn recent_json(recent: &[RecentEntry]) -> Vec<serde_json::Value> {
    recent
        .iter()
        .map(|entry| match entry {
            RecentEntry::Local { path } => {
                serde_json::json!({ "path": path.to_string_lossy() })
            }
            RecentEntry::Wsl { distro, path } => {
                serde_json::json!({ "wsl": distro, "path": path })
            }
            RecentEntry::Ssh { host, path } => {
                serde_json::json!({ "ssh": host, "path": path })
            }
            RecentEntry::Container { container, path } => {
                serde_json::json!({ "container": container, "path": path })
            }
        })
        .collect()
}

/// Records a workspace at the front of the recent list (deduplicated, capped)
/// and returns the updated list. A local entry that no longer exists is not
/// recorded.
pub fn record_recent(vendor: &Path, entry: RecentEntry) -> Vec<RecentEntry> {
    let _lock = StateLock::acquire();
    let mut recent = load_recent(vendor);
    if let RecentEntry::Local { path } = &entry {
        if !path.exists() {
            return recent;
        }
    }
    recent.retain(|existing| existing != &entry);
    recent.insert(0, entry);
    recent.truncate(RECENT_LIMIT);
    write_state(vendor, load(vendor), &recent);
    recent
}

/// Parses a recent entry from either the persisted JSON format (`wsl`/`ssh`/`container`)
/// or the structured API format (`kind`: `local`/`wsl`/`ssh`/`container`).
pub fn recent_entry_from_json(value: &serde_json::Value) -> Option<RecentEntry> {
    let path = value.get("path")?.as_str()?;
    let kind = value.get("kind").and_then(serde_json::Value::as_str);
    if kind == Some("container") || value.get("container").is_some() {
        let container = value.get("container")?.as_str()?;
        if crate::docker::validate_container(container).is_err() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Container {
            container: container.to_owned(),
            path: path.to_owned(),
        });
    }
    if kind == Some("ssh") || value.get("ssh").is_some() || value.get("host").is_some() {
        let host = value
            .get("ssh")
            .or_else(|| value.get("host"))
            .and_then(serde_json::Value::as_str)?;
        if crate::ssh::validate_ssh_host(host).is_err() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Ssh {
            host: host.to_owned(),
            path: path.to_owned(),
        });
    }
    if kind == Some("wsl") || value.get("wsl").is_some() || value.get("distro").is_some() {
        let distro = value
            .get("wsl")
            .or_else(|| value.get("distro"))
            .and_then(serde_json::Value::as_str)?;
        if distro.is_empty() || !path.starts_with('/') {
            return None;
        }
        return Some(RecentEntry::Wsl {
            distro: distro.to_owned(),
            path: path.to_owned(),
        });
    }
    if path.is_empty() {
        return None;
    }
    Some(RecentEntry::Local {
        path: PathBuf::from(path),
    })
}

fn posix_label(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed
            .rsplit('/')
            .next()
            .filter(|part| !part.is_empty())
            .unwrap_or(trimmed)
            .to_owned()
    }
}

/// Serializes one recent entry into a UI-friendly JSON summary for the Workbench.
pub fn recent_entry_summary(entry: &RecentEntry) -> serde_json::Value {
    match entry {
        RecentEntry::Local { path } => {
            let raw = path.to_string_lossy().into_owned();
            let label = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| raw.clone());
            serde_json::json!({
                "kind": "local",
                "path": raw,
                "label": label,
                "exists": path.exists(),
            })
        }
        RecentEntry::Wsl { distro, path } => serde_json::json!({
            "kind": "wsl",
            "distro": distro,
            "path": path,
            "label": posix_label(path),
            "exists": true,
        }),
        RecentEntry::Ssh { host, path } => serde_json::json!({
            "kind": "ssh",
            "host": host,
            "path": path,
            "label": posix_label(path),
            "exists": true,
        }),
        RecentEntry::Container { container, path } => serde_json::json!({
            "kind": "container",
            "container": container,
            "path": path,
            "label": posix_label(path),
            "exists": true,
        }),
    }
}

/// Removes one matching entry from the recent list and returns what remains.
pub fn remove_recent(vendor: &Path, target: &RecentEntry) -> Vec<RecentEntry> {
    retain_recent(vendor, |entry| entry != target)
}

/// Clears all entries from the recent list, returning the count removed.
pub fn clear_recent(vendor: &Path) -> usize {
    let _lock = StateLock::acquire();
    let recent = load_recent(vendor);
    let removed = recent.len();
    if removed > 0 {
        write_state(vendor, load(vendor), &[]);
    }
    removed
}

/// Removes local entries whose path no longer exists on disk, keeping remote entries.
pub fn prune_missing_recent(vendor: &Path) -> (usize, Vec<RecentEntry>) {
    let _lock = StateLock::acquire();
    let recent = load_recent(vendor);
    let kept: Vec<RecentEntry> = recent
        .iter()
        .filter(|entry| match entry {
            RecentEntry::Local { path } => path.exists(),
            RecentEntry::Wsl { .. } | RecentEntry::Ssh { .. } | RecentEntry::Container { .. } => {
                true
            }
        })
        .cloned()
        .collect();
    let removed = recent.len().saturating_sub(kept.len());
    if removed > 0 {
        write_state(vendor, load(vendor), &kept);
    }
    (removed, kept)
}

/// First existing folder wins; callers order candidates by priority.
pub fn resolve(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_dir()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ponytail: the system temp dir can be unwritable under a sandbox; fall back to the build tree.
    fn scratch() -> PathBuf {
        let name = format!("native-workspace-state-{}", rand::random::<u64>());
        let dir = std::env::temp_dir().join(&name);
        match std::fs::create_dir(&dir) {
            Ok(()) => dir,
            Err(_) => {
                let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/tmp")
                    .join(name);
                std::fs::create_dir_all(&dir).expect("scratch directory");
                dir
            }
        }
    }

    use crate::ENV_LOCK;

    #[test]
    fn round_trips_through_the_data_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let workspace = base.join("last-workspace");
        save(&vendor, &workspace);
        assert_eq!(load(&vendor), Some(workspace));
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn recent_entries_dedupe_cap_and_keep_the_workspace() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let folder = base.join("folder");
        std::fs::create_dir(&folder).unwrap();
        save(&vendor, &folder);
        let first = RecentEntry::Local {
            path: folder.clone(),
        };
        let second = RecentEntry::Wsl {
            distro: "Ubuntu".into(),
            path: "/home/me".into(),
        };
        assert_eq!(record_recent(&vendor, second.clone()), vec![second.clone()]);
        assert_eq!(
            record_recent(&vendor, first.clone()),
            vec![first.clone(), second.clone()]
        );
        // A repeat moves to the front instead of duplicating.
        assert_eq!(
            record_recent(&vendor, second.clone()),
            vec![second.clone(), first.clone()]
        );
        for index in 0..11 {
            let path = base.join(format!("folder-{index}"));
            std::fs::create_dir(&path).unwrap();
            record_recent(&vendor, RecentEntry::Local { path });
        }
        let recent = load_recent(&vendor);
        assert_eq!(recent.len(), RECENT_LIMIT);
        assert_eq!(
            recent[0],
            RecentEntry::Local {
                path: base.join("folder-10")
            }
        );
        // A local entry that no longer exists is skipped.
        assert_eq!(
            record_recent(
                &vendor,
                RecentEntry::Local {
                    path: base.join("missing")
                }
            ),
            recent
        );
        // The last workspace and the recent list share the file without
        // clobbering each other.
        assert_eq!(load(&vendor), Some(folder));
        save(&vendor, &base.join("other"));
        assert_eq!(load_recent(&vendor), recent);
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn retaining_recent_keeps_the_last_workspace() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let folder = base.join("folder");
        std::fs::create_dir(&folder).unwrap();
        save(&vendor, &folder);
        let local = RecentEntry::Local {
            path: folder.clone(),
        };
        let wsl = RecentEntry::Wsl {
            distro: "Ubuntu".into(),
            path: "/home/me".into(),
        };
        record_recent(&vendor, local.clone());
        record_recent(&vendor, wsl);
        retain_recent(&vendor, |entry| *entry == local);
        assert_eq!(load_recent(&vendor), vec![local]);
        assert_eq!(load(&vendor), Some(folder));
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn ssh_recent_entry_round_trips() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let ssh = RecentEntry::Ssh {
            host: "user@example.com".into(),
            path: "/home/me/app".into(),
        };
        assert_eq!(record_recent(&vendor, ssh.clone()), vec![ssh.clone()]);
        assert_eq!(load_recent(&vendor), vec![ssh]);
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rejects_broken_state() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let dir = crate::data_root::state(&vendor);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace-state.json"), "{not json").unwrap();
        assert_eq!(load(&vendor), None);
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_save_replaces_a_corrupt_state_file_atomically() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let dir = crate::data_root::state(&vendor);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace-state.json"), "{truncated").unwrap();
        let workspace = base.join("work");
        save(&vendor, &workspace);
        assert_eq!(load(&vendor), Some(workspace));
        assert!(!dir.join(".workspace-state.json.tmp").exists());
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn resolve_prefers_the_first_existing_candidate() {
        let base = scratch();
        let env = base.join("env");
        let saved = base.join("saved");
        let fallback = base.join("demo");
        std::fs::create_dir(&env).unwrap();
        std::fs::create_dir(&saved).unwrap();
        std::fs::create_dir(&fallback).unwrap();
        let missing = base.join("missing");
        assert_eq!(
            resolve(&[
                missing.clone(),
                env.clone(),
                saved.clone(),
                fallback.clone()
            ])
            .as_deref(),
            Some(env.as_path())
        );
        assert_eq!(
            resolve(&[
                missing.clone(),
                missing.clone(),
                saved.clone(),
                fallback.clone()
            ])
            .as_deref(),
            Some(saved.as_path())
        );
        assert_eq!(
            resolve(&[
                missing.clone(),
                missing.clone(),
                missing.clone(),
                fallback.clone()
            ])
            .as_deref(),
            Some(fallback.as_path())
        );
        assert_eq!(resolve(&[missing]), None);
        std::fs::remove_dir_all(&base).ok();
    }
    #[test]
    fn whitespace_only_state_file_loads_as_none_and_empty_recent() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let state_file = path(&vendor);
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, "   \n\t  ").unwrap();
        assert_eq!(load(&vendor), None);
        assert!(load_recent(&vendor).is_empty());
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn record_recent_dedupes_across_local_wsl_and_ssh_entries() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let proj = base.join("proj");
        std::fs::create_dir(&proj).unwrap();
        let local = RecentEntry::Local { path: proj };
        let wsl = RecentEntry::Wsl {
            distro: "Ubuntu".to_owned(),
            path: "/home/dev/proj".to_owned(),
        };
        let ssh = RecentEntry::Ssh {
            host: "dev@host".to_owned(),
            path: "/srv/app".to_owned(),
        };
        record_recent(&vendor, local.clone());
        record_recent(&vendor, wsl.clone());
        record_recent(&vendor, ssh.clone());
        let list = record_recent(&vendor, wsl.clone());
        assert_eq!(list, vec![wsl, ssh, local]);
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn recent_summary_remove_prune_and_clear_work() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let existing = base.join("existing-repo");
        let ephemeral = base.join("temp-repo");
        std::fs::create_dir(&existing).unwrap();
        std::fs::create_dir(&ephemeral).unwrap();

        let local_keep = RecentEntry::Local {
            path: existing.clone(),
        };
        let local_gone = RecentEntry::Local {
            path: ephemeral.clone(),
        };
        let ssh = RecentEntry::Ssh {
            host: "prod".to_owned(),
            path: "/srv/web".to_owned(),
        };
        record_recent(&vendor, local_keep.clone());
        record_recent(&vendor, local_gone.clone());
        record_recent(&vendor, ssh.clone());

        let summary = recent_entry_summary(&ssh);
        assert_eq!(summary["kind"], "ssh");
        assert_eq!(summary["host"], "prod");
        assert_eq!(summary["label"], "web");
        assert_eq!(recent_entry_from_json(&summary), Some(ssh.clone()));

        std::fs::remove_dir(&ephemeral).unwrap();
        let (pruned, remaining) = prune_missing_recent(&vendor);
        assert_eq!(pruned, 1);
        assert_eq!(remaining, vec![ssh.clone(), local_keep.clone()]);

        let after_remove = remove_recent(&vendor, &ssh);
        assert_eq!(after_remove, vec![local_keep]);

        let cleared = clear_recent(&vendor);
        assert_eq!(cleared, 1);
        assert!(load_recent(&vendor).is_empty());

        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }
}
