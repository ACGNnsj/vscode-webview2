//! Portable profile snapshot export and import (`--export-profile` / `--import-profile`).
//!
//! Captures the default profile's `settings.json`, `keybindings.json`,
//! `snippets/*`, and installed extension IDs/versions into one Git-friendly
//! JSON file so users can back up or migrate their setup across machines.

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::data_root;

pub const SCHEMA_VERSION: u32 = 1;
const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSnapshot {
    pub schema_version: u32,
    pub host_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybindings: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub snippets: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<ExtensionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    pub has_settings: bool,
    pub has_keybindings: bool,
    pub snippets_count: usize,
    pub extensions_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSummary {
    pub restored_settings: bool,
    pub restored_keybindings: bool,
    pub restored_snippets: usize,
    pub missing_extensions: Vec<ExtensionEntry>,
}

fn validate_snippet_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '\0'])
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid snippet filename in snapshot: {name:?}"));
    }
    Ok(())
}

fn read_installed_extensions(state_dir: &Path) -> Vec<ExtensionEntry> {
    let index = data_root::extensions_dir(state_dir).join("extensions.json");
    let Ok(raw) = fs::read_to_string(&index) else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(&raw) else {
        return Vec::new();
    };
    let mut rows: Vec<ExtensionEntry> = entries
        .iter()
        .filter_map(|entry| {
            let id = entry["identifier"]["id"].as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let version = entry["version"].as_str().unwrap_or_default().trim();
            Some(ExtensionEntry {
                id: id.to_owned(),
                version: version.to_owned(),
            })
        })
        .collect();
    rows.sort_by_key(|a| a.id.to_ascii_lowercase());
    rows.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    rows
}

/// Builds a snapshot from `<data_root>/rust-host/profiles/default` and the
/// installed extensions index.
pub fn collect_snapshot(data_root_dir: &Path) -> io::Result<ProfileSnapshot> {
    let state = data_root::state_of(data_root_dir);
    let profile_dir = state.join("profiles/default");
    let settings = match fs::read_to_string(profile_dir.join("settings.json")) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let keybindings = match fs::read_to_string(profile_dir.join("keybindings.json")) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut snippets = BTreeMap::new();
    let snippets_dir = profile_dir.join("snippets");
    if snippets_dir.is_dir() {
        for entry in fs::read_dir(&snippets_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if validate_snippet_name(&name).is_ok() {
                snippets.insert(name, fs::read_to_string(&path)?);
            }
        }
    }
    let extensions = read_installed_extensions(&state);
    Ok(ProfileSnapshot {
        schema_version: SCHEMA_VERSION,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        settings,
        keybindings,
        snippets,
        extensions,
    })
}

/// Exports the default profile snapshot atomically to `output_path`.
pub fn export_to_file(data_root_dir: &Path, output_path: &Path) -> Result<ExportSummary, String> {
    let snapshot = collect_snapshot(data_root_dir).map_err(|err| format!("read profile: {err}"))?;
    let mut json = serde_json::to_string_pretty(&snapshot)
        .map_err(|err| format!("serialize snapshot: {err}"))?;
    json.push('\n');
    if json.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err("exported profile snapshot exceeds the 16 MiB limit".to_owned());
    }
    let target = std::path::absolute(output_path)
        .map_err(|err| format!("resolve {}: {err}", output_path.display()))?;
    data_root::write_atomic(&target, &json)
        .map_err(|err| format!("write {}: {err}", target.display()))?;
    Ok(ExportSummary {
        has_settings: snapshot.settings.is_some(),
        has_keybindings: snapshot.keybindings.is_some(),
        snippets_count: snapshot.snippets.len(),
        extensions_count: snapshot.extensions.len(),
    })
}

/// Imports a snapshot from `input_path` into `<data_root>/rust-host/profiles/default`
/// and reports which extensions from the snapshot are not yet installed.
pub fn import_from_file(data_root_dir: &Path, input_path: &Path) -> Result<ImportSummary, String> {
    let meta =
        fs::metadata(input_path).map_err(|err| format!("read {}: {err}", input_path.display()))?;
    if meta.len() > MAX_SNAPSHOT_BYTES {
        return Err(format!(
            "snapshot {} exceeds the 16 MiB limit",
            input_path.display()
        ));
    }
    let raw = fs::read_to_string(input_path)
        .map_err(|err| format!("read {}: {err}", input_path.display()))?;
    let snapshot: ProfileSnapshot = serde_json::from_str(&raw)
        .map_err(|err| format!("parse {}: {err}", input_path.display()))?;
    if snapshot.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "unsupported profile snapshot schemaVersion {} (expected {SCHEMA_VERSION})",
            snapshot.schema_version
        ));
    }
    for name in snapshot.snippets.keys() {
        validate_snippet_name(name)?;
    }
    let state = data_root::state_of(data_root_dir);
    let profile_dir = state.join("profiles/default");
    let mut restored_settings = false;
    if let Some(settings) = &snapshot.settings {
        data_root::write_atomic(&profile_dir.join("settings.json"), settings)
            .map_err(|err| format!("write settings.json: {err}"))?;
        restored_settings = true;
    }
    let mut restored_keybindings = false;
    if let Some(keybindings) = &snapshot.keybindings {
        data_root::write_atomic(&profile_dir.join("keybindings.json"), keybindings)
            .map_err(|err| format!("write keybindings.json: {err}"))?;
        restored_keybindings = true;
    }
    let snippets_dir = profile_dir.join("snippets");
    let mut restored_snippets = 0usize;
    for (name, content) in &snapshot.snippets {
        data_root::write_atomic(&snippets_dir.join(name), content)
            .map_err(|err| format!("write snippet {name}: {err}"))?;
        restored_snippets += 1;
    }
    let installed_ids: HashSet<String> = read_installed_extensions(&state)
        .into_iter()
        .map(|entry| entry.id.to_ascii_lowercase())
        .collect();
    let missing_extensions = snapshot
        .extensions
        .into_iter()
        .filter(|entry| !installed_ids.contains(&entry.id.to_ascii_lowercase()))
        .collect();
    Ok(ImportSummary {
        restored_settings,
        restored_keybindings,
        restored_snippets,
        missing_extensions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("native-profile-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn export_and_import_round_trip_preserves_files_and_reports_missing_extensions() {
        let src_root = scratch_dir("export-src");
        let dst_root = scratch_dir("import-dst");
        let snap_path = src_root.join("backup.json");

        let src_profile = data_root::state_of(&src_root).join("profiles/default");
        fs::create_dir_all(src_profile.join("snippets")).unwrap();
        fs::write(
            src_profile.join("settings.json"),
            "// keep comment\n{\"editor.fontSize\": 14}\n",
        )
        .unwrap();
        fs::write(src_profile.join("keybindings.json"), "[]\n").unwrap();
        fs::write(
            src_profile.join("snippets/rust.json"),
            "{\"fn\":{\"prefix\":\"fn\"}}\n",
        )
        .unwrap();

        let src_exts = data_root::state_of(&src_root).join("extensions");
        fs::create_dir_all(&src_exts).unwrap();
        fs::write(
            src_exts.join("extensions.json"),
            r#"[{"identifier":{"id":"rust-lang.rust-analyzer"},"version":"0.4.0"},{"identifier":{"id":"esbenp.prettier-vscode"},"version":"11.0.0"}]"#,
        )
        .unwrap();

        let exported = export_to_file(&src_root, &snap_path).unwrap();
        assert_eq!(
            exported,
            ExportSummary {
                has_settings: true,
                has_keybindings: true,
                snippets_count: 1,
                extensions_count: 2,
            }
        );

        let dst_exts = data_root::state_of(&dst_root).join("extensions");
        fs::create_dir_all(&dst_exts).unwrap();
        fs::write(
            dst_exts.join("extensions.json"),
            r#"[{"identifier":{"id":"ESBENP.PRETTIER-VSCODE"},"version":"11.0.0"}]"#,
        )
        .unwrap();

        let imported = import_from_file(&dst_root, &snap_path).unwrap();
        assert!(imported.restored_settings);
        assert!(imported.restored_keybindings);
        assert_eq!(imported.restored_snippets, 1);
        assert_eq!(
            imported.missing_extensions,
            vec![ExtensionEntry {
                id: "rust-lang.rust-analyzer".to_owned(),
                version: "0.4.0".to_owned(),
            }]
        );
        let dst_profile = data_root::state_of(&dst_root).join("profiles/default");
        assert_eq!(
            fs::read_to_string(dst_profile.join("settings.json")).unwrap(),
            "// keep comment\n{\"editor.fontSize\": 14}\n"
        );
        assert_eq!(
            fs::read_to_string(dst_profile.join("snippets/rust.json")).unwrap(),
            "{\"fn\":{\"prefix\":\"fn\"}}\n"
        );

        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&dst_root);
    }

    #[test]
    fn import_rejects_path_traversal_snippet_names_and_bad_schema() {
        let dir = scratch_dir("reject");
        let bad_snippet = dir.join("bad-snippet.json");
        fs::write(
            &bad_snippet,
            r#"{"schemaVersion":1,"hostVersion":"0.11.1","snippets":{"../escape.json":"{}"}}"#,
        )
        .unwrap();
        assert!(import_from_file(&dir, &bad_snippet).is_err());

        let drive_snippet = dir.join("drive-snippet.json");
        fs::write(
            &drive_snippet,
            r#"{"schemaVersion":1,"hostVersion":"0.11.1","snippets":{"C:escape.json":"{}"}}"#,
        )
        .unwrap();
        assert!(import_from_file(&dir, &drive_snippet).is_err());

        let bad_schema = dir.join("bad-schema.json");
        fs::write(
            &bad_schema,
            r#"{"schemaVersion":99,"hostVersion":"0.11.1"}"#,
        )
        .unwrap();
        assert!(import_from_file(&dir, &bad_schema).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
