use std::path::{Path, PathBuf};

/// Cap of the recent-workspace list the taskbar jump list shows.
pub const RECENT_LIMIT: usize = 10;

/// One workspace the user opened, locally or in a WSL distro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecentEntry {
    Local { path: PathBuf },
    Wsl { distro: String, path: String },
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

pub fn save(vendor: &Path, workspace: &Path) {
    let Some(text) = workspace.to_str() else {
        return;
    };
    // The recent list shares the file; a plain save must not drop it.
    let json = serde_json::json!({
        "workspace": text,
        "recent": recent_json(&load_recent(vendor)),
    });
    if let Err(error) = crate::data_root::write_atomic(&path(vendor), &json.to_string()) {
        eprintln!("save workspace state: {error}");
    }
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
        })
        .collect()
}

/// Records a workspace at the front of the recent list (deduplicated, capped)
/// and returns the updated list. A local entry that no longer exists is not
/// recorded.
pub fn record_recent(vendor: &Path, entry: RecentEntry) -> Vec<RecentEntry> {
    let mut recent = load_recent(vendor);
    if let RecentEntry::Local { path } = &entry {
        if !path.exists() {
            return recent;
        }
    }
    recent.retain(|existing| existing != &entry);
    recent.insert(0, entry);
    recent.truncate(RECENT_LIMIT);
    let workspace = load(vendor).and_then(|path| path.to_str().map(str::to_owned));
    let mut json = serde_json::Map::new();
    if let Some(workspace) = workspace {
        json.insert("workspace".into(), serde_json::Value::from(workspace));
    }
    json.insert(
        "recent".into(),
        serde_json::Value::Array(recent_json(&recent)),
    );
    if let Err(error) =
        crate::data_root::write_atomic(&path(vendor), &serde_json::Value::Object(json).to_string())
    {
        eprintln!("save recent workspaces: {error}");
    }
    recent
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
}
