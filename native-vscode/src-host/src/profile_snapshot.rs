//! Portable profile snapshot export and import (`--export-profile` / `--import-profile`).
//!
//! Captures the default profile's `settings.json`, `keybindings.json`,
//! `snippets/*`, and installed extension IDs/versions into one Git-friendly
//! JSON file so users can back up or migrate their setup across machines.

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::data_root;

pub const SCHEMA_VERSION: u32 = 1;
const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ERROR_REASON_CHARS: usize = 160;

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
    pub already_present_extensions: Vec<ExtensionEntry>,
    pub missing_extensions: Vec<ExtensionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionInstallFailure {
    pub entry: ExtensionEntry,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionInstallReport {
    pub installed: Vec<ExtensionEntry>,
    pub already_present: Vec<ExtensionEntry>,
    pub failed: Vec<ExtensionInstallFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VscodeSourceDirs {
    pub user_dir: PathBuf,
    pub extensions_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    pub user_dir: PathBuf,
    pub extensions_dir: PathBuf,
    pub settings: Option<String>,
    pub keybindings: Option<String>,
    pub snippets: BTreeMap<String, String>,
    pub extensions: Vec<ExtensionEntry>,
    pub already_present_extensions: Vec<ExtensionEntry>,
    pub missing_extensions: Vec<ExtensionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationSummary {
    pub dry_run: bool,
    pub user_dir: PathBuf,
    pub extensions_dir: PathBuf,
    pub settings_present: bool,
    pub keybindings_present: bool,
    pub snippets_count: usize,
    pub extensions_count: usize,
    pub already_present_extensions: Vec<ExtensionEntry>,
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

fn normalize_extensions(mut rows: Vec<ExtensionEntry>) -> Vec<ExtensionEntry> {
    rows.sort_by_key(|a| a.id.to_ascii_lowercase());
    rows.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    rows
}

fn read_extensions_index(index: &Path) -> Vec<ExtensionEntry> {
    let Ok(raw) = fs::read_to_string(index) else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(&raw) else {
        return Vec::new();
    };
    let rows = entries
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
    normalize_extensions(rows)
}

fn read_installed_extensions(state_dir: &Path) -> Vec<ExtensionEntry> {
    let index = data_root::extensions_dir(state_dir).join("extensions.json");
    read_extensions_index(&index)
}

/// Reads extension IDs/versions from an official VS Code extensions directory.
/// Uses `extensions.json` when present; otherwise scans `<dir>/package.json`.
fn read_extensions_from_dir(extensions_dir: &Path) -> Vec<ExtensionEntry> {
    let index = extensions_dir.join("extensions.json");
    if index.is_file() {
        return read_extensions_index(&index);
    }
    let Ok(read) = fs::read_dir(extensions_dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !path.is_dir() {
            continue;
        }
        let pkg_path = path.join("package.json");
        let Ok(raw) = fs::read_to_string(&pkg_path) else {
            continue;
        };
        let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let publisher = pkg["publisher"].as_str().unwrap_or_default().trim();
        let ext_name = pkg["name"].as_str().unwrap_or_default().trim();
        if publisher.is_empty() || ext_name.is_empty() {
            continue;
        }
        let version = pkg["version"].as_str().unwrap_or_default().trim();
        rows.push(ExtensionEntry {
            id: format!("{publisher}.{ext_name}"),
            version: version.to_owned(),
        });
    }
    normalize_extensions(rows)
}

fn read_optional_file(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_snippets_dir(snippets_dir: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut snippets = BTreeMap::new();
    if !snippets_dir.is_dir() {
        return Ok(snippets);
    }
    for entry in fs::read_dir(snippets_dir)? {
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
    Ok(snippets)
}

fn partition_extensions(
    requested: Vec<ExtensionEntry>,
    state_dir: &Path,
) -> (Vec<ExtensionEntry>, Vec<ExtensionEntry>) {
    let installed_ids: HashSet<String> = read_installed_extensions(state_dir)
        .into_iter()
        .map(|entry| entry.id.to_ascii_lowercase())
        .collect();
    let mut already_present = Vec::new();
    let mut missing = Vec::new();
    for entry in requested {
        if installed_ids.contains(&entry.id.to_ascii_lowercase()) {
            already_present.push(entry);
        } else {
            missing.push(entry);
        }
    }
    (already_present, missing)
}

/// Builds a snapshot from `<data_root>/rust-host/profiles/default` and the
/// installed extensions index.
pub fn collect_snapshot(data_root_dir: &Path) -> io::Result<ProfileSnapshot> {
    let state = data_root::state_of(data_root_dir);
    let profile_dir = state.join("profiles/default");
    let settings = read_optional_file(&profile_dir.join("settings.json"))?;
    let keybindings = read_optional_file(&profile_dir.join("keybindings.json"))?;
    let snippets = read_snippets_dir(&profile_dir.join("snippets"))?;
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

fn write_profile_files(
    state: &Path,
    settings: Option<&str>,
    keybindings: Option<&str>,
    snippets: &BTreeMap<String, String>,
) -> Result<(bool, bool, usize), String> {
    for name in snippets.keys() {
        validate_snippet_name(name)?;
    }
    let profile_dir = state.join("profiles/default");
    let mut restored_settings = false;
    if let Some(content) = settings {
        data_root::write_atomic(&profile_dir.join("settings.json"), content)
            .map_err(|err| format!("write settings.json: {err}"))?;
        restored_settings = true;
    }
    let mut restored_keybindings = false;
    if let Some(content) = keybindings {
        data_root::write_atomic(&profile_dir.join("keybindings.json"), content)
            .map_err(|err| format!("write keybindings.json: {err}"))?;
        restored_keybindings = true;
    }
    let snippets_dir = profile_dir.join("snippets");
    let mut restored_snippets = 0usize;
    for (name, content) in snippets {
        data_root::write_atomic(&snippets_dir.join(name), content)
            .map_err(|err| format!("write snippet {name}: {err}"))?;
        restored_snippets += 1;
    }
    Ok((restored_settings, restored_keybindings, restored_snippets))
}

/// Imports a snapshot from `input_path` into `<data_root>/rust-host/profiles/default`
/// and reports which extensions from the snapshot are already present vs missing.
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
    let state = data_root::state_of(data_root_dir);
    let (restored_settings, restored_keybindings, restored_snippets) = write_profile_files(
        &state,
        snapshot.settings.as_deref(),
        snapshot.keybindings.as_deref(),
        &snapshot.snippets,
    )?;
    let (already_present_extensions, missing_extensions) =
        partition_extensions(snapshot.extensions, &state);
    Ok(ImportSummary {
        restored_settings,
        restored_keybindings,
        restored_snippets,
        already_present_extensions,
        missing_extensions,
    })
}

/// Resolves the default official VS Code User and extensions directories.
pub fn default_vscode_dirs(
    user_override: Option<PathBuf>,
    extensions_override: Option<PathBuf>,
) -> Result<VscodeSourceDirs, String> {
    let user_dir = match user_override {
        Some(dir) => dir,
        None => {
            let appdata = std::env::var_os("APPDATA")
                .ok_or_else(|| "APPDATA is not set; pass --vscode-user-dir <dir>".to_owned())?;
            PathBuf::from(appdata).join("Code").join("User")
        }
    };
    let extensions_dir = match extensions_override {
        Some(dir) => dir,
        None => {
            let home = std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .ok_or_else(|| {
                    "USERPROFILE is not set; pass --vscode-extensions-dir <dir>".to_owned()
                })?;
            PathBuf::from(home).join(".vscode").join("extensions")
        }
    };
    Ok(VscodeSourceDirs {
        user_dir,
        extensions_dir,
    })
}

/// Strictly read-only scan of an official VS Code installation's user config
/// and extensions directory.
pub fn scan_vscode_profile(
    source: &VscodeSourceDirs,
    data_root_dir: &Path,
) -> Result<MigrationPlan, String> {
    let settings = read_optional_file(&source.user_dir.join("settings.json"))
        .map_err(|err| format!("read {}: {err}", source.user_dir.display()))?;
    let keybindings = read_optional_file(&source.user_dir.join("keybindings.json"))
        .map_err(|err| format!("read {}: {err}", source.user_dir.display()))?;
    let snippets = read_snippets_dir(&source.user_dir.join("snippets"))
        .map_err(|err| format!("read snippets under {}: {err}", source.user_dir.display()))?;
    let extensions = read_extensions_from_dir(&source.extensions_dir);
    let state = data_root::state_of(data_root_dir);
    let (already_present_extensions, missing_extensions) =
        partition_extensions(extensions.clone(), &state);
    Ok(MigrationPlan {
        user_dir: source.user_dir.clone(),
        extensions_dir: source.extensions_dir.clone(),
        settings,
        keybindings,
        snippets,
        extensions,
        already_present_extensions,
        missing_extensions,
    })
}

/// Migrates official VS Code user config files non-destructively into
/// `<data_root>/rust-host/profiles/default`. Source directories are strictly
/// read-only and never modified. When `dry_run` is true, nothing is written.
pub fn migrate_vscode_profile(
    source: &VscodeSourceDirs,
    data_root_dir: &Path,
    dry_run: bool,
) -> Result<MigrationSummary, String> {
    let plan = scan_vscode_profile(source, data_root_dir)?;
    if !dry_run {
        let state = data_root::state_of(data_root_dir);
        write_profile_files(
            &state,
            plan.settings.as_deref(),
            plan.keybindings.as_deref(),
            &plan.snippets,
        )?;
    }
    Ok(MigrationSummary {
        dry_run,
        user_dir: plan.user_dir,
        extensions_dir: plan.extensions_dir,
        settings_present: plan.settings.is_some(),
        keybindings_present: plan.keybindings.is_some(),
        snippets_count: plan.snippets.len(),
        extensions_count: plan.extensions.len(),
        already_present_extensions: plan.already_present_extensions,
        missing_extensions: plan.missing_extensions,
    })
}

/// Attempts to install every entry in `missing` via `installer`, returning a
/// structured report distinguishing installed, already-present, and failed.
pub fn install_missing_extensions<F>(
    already_present: &[ExtensionEntry],
    missing: &[ExtensionEntry],
    mut installer: F,
) -> ExtensionInstallReport
where
    F: FnMut(&ExtensionEntry) -> Result<(), String>,
{
    let mut report = ExtensionInstallReport {
        already_present: already_present.to_vec(),
        ..ExtensionInstallReport::default()
    };
    for entry in missing {
        match installer(entry) {
            Ok(()) => report.installed.push(entry.clone()),
            Err(reason) => report.failed.push(ExtensionInstallFailure {
                entry: entry.clone(),
                reason,
            }),
        }
    }
    report
}

fn format_extension_spec(entry: &ExtensionEntry) -> String {
    if entry.version.is_empty() {
        entry.id.clone()
    } else {
        format!("{}@{}", entry.id, entry.version)
    }
}

/// Extracts a concise single-line failure reason from an extension CLI error.
pub fn format_concise_install_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let candidate = raw
        .lines()
        .map(str::trim)
        .find(|line| {
            let l = line.to_ascii_lowercase();
            l.contains("not found")
                || l.contains("cannot find")
                || l.contains("not compatible")
                || l.contains("404")
                || l.contains("timed out")
                || l.contains("cancelled")
                || l.contains("offline")
        })
        .or_else(|| {
            raw.lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.eq_ignore_ascii_case("stdout:"))
        })
        .unwrap_or(if lower.is_empty() {
            "installation failed"
        } else {
            raw.trim()
        });
    let mut chars = candidate.chars();
    let truncated: String = chars.by_ref().take(MAX_ERROR_REASON_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Formats a human-readable summary of extension installation outcomes.
pub fn format_extension_install_report(report: &ExtensionInstallReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Installed extensions ({}):",
        report.installed.len()
    ));
    for entry in &report.installed {
        lines.push(format!("  + {}", format_extension_spec(entry)));
    }
    lines.push(format!(
        "Already-present extensions ({}):",
        report.already_present.len()
    ));
    for entry in &report.already_present {
        lines.push(format!("  = {}", format_extension_spec(entry)));
    }
    lines.push(format!(
        "Missed / failed extensions ({}):",
        report.failed.len()
    ));
    for failure in &report.failed {
        lines.push(format!(
            "  ! {}: {}",
            format_extension_spec(&failure.entry),
            failure.reason
        ));
    }
    lines.join("\n")
}

/// Formats a human-readable summary of an official VS Code migration scan or run.
pub fn format_migration_summary(summary: &MigrationSummary) -> String {
    let header = if summary.dry_run {
        "Dry run: previewing official VS Code migration (no files written, no extensions installed)"
    } else {
        "Migrated official VS Code profile (source directories were left untouched)"
    };
    let flag = |present: bool| {
        if !present {
            "not found"
        } else if summary.dry_run {
            "would migrate"
        } else {
            "migrated"
        }
    };
    let mut lines = vec![
        header.to_owned(),
        format!("  User dir:       {}", summary.user_dir.display()),
        format!("  Extensions dir: {}", summary.extensions_dir.display()),
        format!("  settings.json:    {}", flag(summary.settings_present)),
        format!("  keybindings.json: {}", flag(summary.keybindings_present)),
        format!("  snippets:         {}", summary.snippets_count),
        format!(
            "  extensions:       {} ({} already present, {} to install)",
            summary.extensions_count,
            summary.already_present_extensions.len(),
            summary.missing_extensions.len()
        ),
    ];
    if summary.dry_run && !summary.missing_extensions.is_empty() {
        lines.push("Extensions that would be installed:".to_owned());
        for entry in &summary.missing_extensions {
            lines.push(format!("  + {}", format_extension_spec(entry)));
        }
    }
    lines.join("\n")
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

    fn snapshot_tree(root: &Path) -> BTreeMap<String, (Vec<u8>, Option<std::time::SystemTime>)> {
        fn walk(
            base: &Path,
            dir: &Path,
            out: &mut BTreeMap<String, (Vec<u8>, Option<std::time::SystemTime>)>,
        ) {
            let Ok(read) = fs::read_dir(dir) else {
                return;
            };
            for entry in read.flatten() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.is_dir() {
                    walk(base, &path, out);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    let modified = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
                    out.insert(rel, (bytes, modified));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn migrate_vscode_dry_run_and_apply_keep_source_untouched() {
        let root = scratch_dir("migrate");
        let user_dir = root.join("Code/User");
        let exts_dir = root.join(".vscode/extensions");
        let dst_root = root.join("native-data");
        fs::create_dir_all(user_dir.join("snippets")).unwrap();
        fs::create_dir_all(&exts_dir).unwrap();

        fs::write(
            user_dir.join("settings.json"),
            "// official\n{\"editor.tabSize\": 2}\n",
        )
        .unwrap();
        fs::write(
            user_dir.join("keybindings.json"),
            "[{\"key\":\"ctrl+k\"}]\n",
        )
        .unwrap();
        fs::write(
            user_dir.join("snippets/python.json"),
            "{\"def\":{\"prefix\":\"def\"}}\n",
        )
        .unwrap();
        fs::write(
            exts_dir.join("extensions.json"),
            r#"[{"identifier":{"id":"ms-python.python"},"version":"2025.0.0"},{"identifier":{"id":"esbenp.prettier-vscode"},"version":"11.0.0"}]"#,
        )
        .unwrap();

        let source = VscodeSourceDirs {
            user_dir: user_dir.clone(),
            extensions_dir: exts_dir.clone(),
        };
        let before_user = snapshot_tree(&user_dir);
        let before_exts = snapshot_tree(&exts_dir);

        // Pre-seed one extension in target data root (different casing).
        let dst_exts = data_root::state_of(&dst_root).join("extensions");
        fs::create_dir_all(&dst_exts).unwrap();
        fs::write(
            dst_exts.join("extensions.json"),
            r#"[{"identifier":{"id":"ESBENP.PRETTIER-VSCODE"},"version":"11.0.0"}]"#,
        )
        .unwrap();

        let dry = migrate_vscode_profile(&source, &dst_root, true).unwrap();
        assert!(dry.dry_run);
        assert!(dry.settings_present);
        assert!(dry.keybindings_present);
        assert_eq!(dry.snippets_count, 1);
        assert_eq!(dry.extensions_count, 2);
        assert_eq!(dry.already_present_extensions.len(), 1);
        assert_eq!(dry.missing_extensions.len(), 1);
        assert_eq!(dry.missing_extensions[0].id, "ms-python.python");
        let dst_profile = data_root::state_of(&dst_root).join("profiles/default");
        assert!(!dst_profile.exists(), "dry-run must not write target files");

        let preview_text = format_migration_summary(&dry);
        assert!(preview_text.contains("Dry run"));
        assert!(preview_text.contains("would migrate"));
        assert!(preview_text.contains("ms-python.python@2025.0.0"));

        let applied = migrate_vscode_profile(&source, &dst_root, false).unwrap();
        assert!(!applied.dry_run);
        assert_eq!(
            fs::read_to_string(dst_profile.join("settings.json")).unwrap(),
            "// official\n{\"editor.tabSize\": 2}\n"
        );
        assert_eq!(
            fs::read_to_string(dst_profile.join("keybindings.json")).unwrap(),
            "[{\"key\":\"ctrl+k\"}]\n"
        );
        assert_eq!(
            fs::read_to_string(dst_profile.join("snippets/python.json")).unwrap(),
            "{\"def\":{\"prefix\":\"def\"}}\n"
        );

        assert_eq!(snapshot_tree(&user_dir), before_user);
        assert_eq!(snapshot_tree(&exts_dir), before_exts);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_vscode_falls_back_to_directory_scan_without_extensions_json() {
        let root = scratch_dir("migrate-fallback");
        let user_dir = root.join("Code/User");
        let exts_dir = root.join(".vscode/extensions");
        let dst_root = root.join("native-data");
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(exts_dir.join("rust-lang.rust-analyzer-0.4.0")).unwrap();
        fs::create_dir_all(exts_dir.join(".obsolete-cache")).unwrap();
        fs::write(
            exts_dir.join("rust-lang.rust-analyzer-0.4.0/package.json"),
            r#"{"publisher":"rust-lang","name":"rust-analyzer","version":"0.4.0"}"#,
        )
        .unwrap();

        let source = VscodeSourceDirs {
            user_dir,
            extensions_dir: exts_dir,
        };
        let plan = scan_vscode_profile(&source, &dst_root).unwrap();
        assert_eq!(
            plan.extensions,
            vec![ExtensionEntry {
                id: "rust-lang.rust-analyzer".to_owned(),
                version: "0.4.0".to_owned(),
            }]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extension_install_report_distinguishes_installed_present_and_failed() {
        let already = vec![ExtensionEntry {
            id: "esbenp.prettier-vscode".to_owned(),
            version: "11.0.0".to_owned(),
        }];
        let missing = vec![
            ExtensionEntry {
                id: "rust-lang.rust-analyzer".to_owned(),
                version: "0.4.0".to_owned(),
            },
            ExtensionEntry {
                id: "ms-vscode-remote.remote-ssh".to_owned(),
                version: "0.114.0".to_owned(),
            },
        ];
        let report = install_missing_extensions(&already, &missing, |entry| {
            if entry.id == "rust-lang.rust-analyzer" {
                Ok(())
            } else {
                Err(format_concise_install_error(
                    "extension CLI failed (exit 1)\nstdout:\n\
                     stderr: Extension 'ms-vscode-remote.remote-ssh' not found on Open VSX",
                ))
            }
        });
        assert_eq!(report.installed.len(), 1);
        assert_eq!(report.already_present.len(), 1);
        assert_eq!(report.failed.len(), 1);

        let formatted = format_extension_install_report(&report);
        assert!(formatted.contains("Installed extensions (1):"));
        assert!(formatted.contains("  + rust-lang.rust-analyzer@0.4.0"));
        assert!(formatted.contains("Already-present extensions (1):"));
        assert!(formatted.contains("  = esbenp.prettier-vscode@11.0.0"));
        assert!(formatted.contains("Missed / failed extensions (1):"));
        assert!(formatted.contains("  ! ms-vscode-remote.remote-ssh@0.114.0:"));
        assert!(formatted.contains("not found"));
    }
}
