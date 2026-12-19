use std::path::{Path, PathBuf};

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
    let json = serde_json::json!({ "workspace": text });
    if let Err(error) = crate::data_root::write_atomic(&path(vendor), &json.to_string()) {
        eprintln!("save workspace state: {error}");
    }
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
