//! Local extension gallery catalog: entries come from the release
//! runtime manifest and the VSIX files prepared next to the data root.
//! The workbench talks to this host on the loopback HTTP router for
//! `/gallery/extensionquery`, so browsing extensions works offline.

use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const VSIX_ASSET_TYPE: &str = "Microsoft.VisualStudio.Services.VSIXPackage";
/// Environment variable specifying one or more (`;`-separated) offline VSIX directories.
pub const OFFLINE_VSIX_DIR_ENV: &str = "NATIVE_VSCODE_OFFLINE_VSIX_DIR";
/// User `settings.json` key specifying an offline VSIX directory (string or string array).
pub const OFFLINE_VSIX_DIR_SETTINGS_KEY: &str = "nativeVscode.offlineVsixDir";

/// Parse a single path or `;`-separated list of offline VSIX directories.
pub fn parse_offline_vsix_dirs(raw: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for part in raw.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Resolve offline VSIX directories from `NATIVE_VSCODE_OFFLINE_VSIX_DIR`
/// (highest priority) and `<data_root>/User/settings.json`
/// (`nativeVscode.offlineVsixDir`, string or string array).
pub fn resolve_offline_vsix_dirs(
    env_override: Option<&str>,
    data_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    if let Some(raw) = env_override {
        for dir in parse_offline_vsix_dirs(raw) {
            push_unique(dir);
        }
    }
    if let Some(settings) = data_root.and_then(crate::workbench_html::read_user_settings_json) {
        if let Some(value) = settings.get(OFFLINE_VSIX_DIR_SETTINGS_KEY) {
            match value {
                Value::String(raw) => {
                    for dir in parse_offline_vsix_dirs(raw) {
                        push_unique(dir);
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        if let Some(raw) = item.as_str() {
                            for dir in parse_offline_vsix_dirs(raw) {
                                push_unique(dir);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    dirs
}

fn scan_vsix_dir(dir: &Path, entries: &mut Vec<Entry>) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for file in read.flatten() {
        let path = file.path();
        let is_vsix = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("vsix"));
        if !is_vsix || !path.is_file() {
            continue;
        }
        let Ok(manifest) = crate::vsix::manifest(&path) else {
            continue;
        };
        let publisher = manifest["publisher"].as_str().unwrap_or_default();
        let name = manifest["name"].as_str().unwrap_or_default();
        let version = manifest["version"].as_str().unwrap_or_default();
        if publisher.is_empty() || name.is_empty() || version.is_empty() {
            continue;
        }
        entries.push(Entry {
            publisher: publisher.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            display_name: manifest["displayName"].as_str().unwrap_or(name).to_owned(),
            description: manifest["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            vsix_path: path,
        });
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub publisher: String,
    pub name: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    pub vsix_path: PathBuf,
}

impl Entry {
    fn key(&self) -> String {
        format!("{}.{}", self.publisher, self.name).to_lowercase()
    }
}

pub struct Gallery {
    entries: Vec<Entry>,
}

impl Gallery {
    /// Build the catalog from the VSIX files already prepared under
    /// `state/.prepare`, configured offline VSIX directories, and the pinned
    /// entry in `vendor/runtime-manifest.json` when its VSIX is present.
    /// Missing pieces simply yield fewer entries.
    pub fn load(vendor: &Path, state: &Path) -> Self {
        let env_override = std::env::var(OFFLINE_VSIX_DIR_ENV).ok();
        let offline_dirs = resolve_offline_vsix_dirs(env_override.as_deref(), state.parent());
        Self::load_with_offline_dirs(vendor, state, &offline_dirs)
    }

    /// Build the catalog from `state/.prepare`, the provided `offline_dirs`,
    /// and the pinned entry in `vendor/runtime-manifest.json` when present.
    pub fn load_with_offline_dirs(vendor: &Path, state: &Path, offline_dirs: &[PathBuf]) -> Self {
        let prepare = state.join(".prepare");
        let mut entries = Vec::new();
        scan_vsix_dir(&prepare, &mut entries);
        for dir in offline_dirs {
            scan_vsix_dir(dir, &mut entries);
        }
        if let Ok(raw) = fs::read_to_string(vendor.join("runtime-manifest.json")) {
            if let Ok(manifest) = serde_json::from_str::<Value>(&raw) {
                let pinned = &manifest["prettier"];
                let id = pinned["id"].as_str().unwrap_or_default();
                let version = pinned["version"].as_str().unwrap_or_default();
                if let Some((publisher, name)) = id.split_once('.') {
                    let vsix_path = prepare.join(format!("{id}-{version}.vsix"));
                    let known = entries
                        .iter()
                        .any(|entry| entry.key() == id.to_lowercase() && entry.version == version);
                    if vsix_path.is_file() && !known {
                        entries.push(Entry {
                            publisher: publisher.to_owned(),
                            name: name.to_owned(),
                            version: version.to_owned(),
                            display_name: name.to_owned(),
                            description: String::new(),
                            vsix_path,
                        });
                    }
                }
            }
        }
        entries.sort_by(|a, b| {
            a.key()
                .cmp(&b.key())
                .then_with(|| version_cmp(&a.version, &b.version))
                // Stable total order so equal semantic versions stay adjacent.
                .then_with(|| a.version.cmp(&b.version))
        });
        entries.dedup_by(|a, b| a.key() == b.key() && a.version == b.version);
        Self { entries }
    }

    fn grouped(&self) -> BTreeMap<String, Vec<&Entry>> {
        let mut groups: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
        for entry in &self.entries {
            groups.entry(entry.key()).or_default().push(entry);
        }
        groups
    }

    /// Serve one `/gallery/extensionquery` request body.
    pub fn query(&self, body: &Value, authority: &str) -> Value {
        let mut text = String::new();
        let mut id_filter = String::new();
        let mut name_filter = String::new();
        let mut exclude_unpublished = false;
        let first = body["filters"].as_array().and_then(|f| f.first());
        if let Some(criteria) = first.and_then(|f| f["criteria"].as_array()) {
            for criterion in criteria {
                let value = criterion["value"].as_str().unwrap_or_default();
                let kind = criterion["filterType"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| match criterion["filterType"].as_u64() {
                        Some(10) => Some("SearchText".to_owned()),
                        Some(4) => Some("ExtensionId".to_owned()),
                        Some(7) => Some("ExtensionName".to_owned()),
                        Some(12) => Some("ExcludeWithFlags".to_owned()),
                        _ => None,
                    })
                    .unwrap_or_default();
                match kind.as_str() {
                    "SearchText" => text = value.to_owned(),
                    "ExtensionId" => id_filter = value.to_owned(),
                    "ExtensionName" => name_filter = value.to_owned(),
                    "ExcludeWithFlags" if value.contains("4096") => exclude_unpublished = true,
                    _ => {}
                }
            }
        }
        let include_versions = body["flags"].as_u64().is_some_and(|flags| flags & 0x1 != 0);
        let mut matched = Vec::new();
        for (key, members) in self.grouped() {
            let latest = members
                .iter()
                .copied()
                .max_by(|a, b| version_cmp(&a.version, &b.version))
                .expect("group is non-empty");
            if exclude_unpublished && is_prerelease(&latest.version) {
                continue;
            }
            if !id_filter.is_empty() && !key.eq_ignore_ascii_case(&id_filter) {
                continue;
            }
            if !name_filter.is_empty()
                && !latest.name.eq_ignore_ascii_case(&name_filter)
                && !key.eq_ignore_ascii_case(&name_filter)
            {
                continue;
            }
            if !text.is_empty() {
                let needle = text.to_lowercase();
                let haystack = format!(
                    "{} {} {} {} {}",
                    key, latest.publisher, latest.name, latest.display_name, latest.description
                )
                .to_lowercase();
                if !haystack.contains(&needle) {
                    continue;
                }
            }
            matched.push(raw_extension(&members, authority, include_versions));
        }
        let total = matched.len();
        let page = first
            .map(|f| {
                (
                    f["pageNumber"].as_u64().unwrap_or(1).max(1) as usize,
                    f["pageSize"].as_u64().unwrap_or(50).max(1) as usize,
                )
            })
            .unwrap_or((1, 50));
        let extensions: Vec<Value> = matched
            .into_iter()
            .skip((page.0 - 1) * page.1)
            .take(page.1)
            .collect();
        json!({
            "results": [{
                "extensions": extensions,
                "resultMetadata": [{
                    "metadataType": "ResultCount",
                    "metadataItems": [{"name": "TotalCount", "count": total}]
                }]
            }]
        })
    }

    /// Serve `GET /gallery/vscode/{publisher}/{name}/latest`.
    pub fn latest(&self, publisher: &str, name: &str, authority: &str) -> Option<Value> {
        let key = format!("{publisher}.{name}").to_lowercase();
        let members: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|entry| entry.key() == key)
            .collect();
        (!members.is_empty()).then(|| raw_extension(&members, authority, false))
    }

    /// Local VSIX backing one-version download URLs.
    pub fn vsix_path(&self, publisher: &str, name: &str, version: &str) -> Option<PathBuf> {
        self.entries
            .iter()
            .find(|entry| {
                entry.publisher.eq_ignore_ascii_case(publisher)
                    && entry.name.eq_ignore_ascii_case(name)
                    && entry.version == version
            })
            .map(|entry| entry.vsix_path.clone())
    }

    /// Prepared local VSIX for an install-by-id request, when the
    /// catalog carries that id (and version, when one is pinned).
    pub fn local_vsix(&self, id: &str, version: Option<&str>) -> Option<PathBuf> {
        let mut best: Option<&Entry> = None;
        for entry in &self.entries {
            if !entry.key().eq_ignore_ascii_case(id) {
                continue;
            }
            if version.is_some_and(|want| entry.version != want) {
                continue;
            }
            // Match max_by's tie policy: the last equal maximum wins.
            if best.is_none_or(|current| version_cmp(&entry.version, &current.version).is_ge()) {
                best = Some(entry);
            }
        }
        best.map(|entry| entry.vsix_path.clone())
            .filter(|path| path.is_file())
    }
}

/// True when the version has a prerelease part; build metadata is ignored.
fn is_prerelease(version: &str) -> bool {
    version.split('+').next().unwrap_or(version).contains('-')
}

/// Marketplace versions are dotted numbers with an optional prerelease. A
/// plain string compare ranks "9.9.0" above "12.4.0", so compare numerically
/// and rank a prerelease below its release.
fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn split(version: &str) -> (Vec<u64>, Option<&str>) {
        // Build metadata does not take part in precedence, and it may itself
        // contain a hyphen, so strip it before looking for a prerelease.
        let version = version.split('+').next().unwrap_or(version);
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };
        let mut numbers: Vec<u64> = core
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        while numbers.len() > 1 && numbers.last() == Some(&0) {
            numbers.pop();
        }
        (numbers, pre)
    }
    let (a_numbers, a_pre) = split(a);
    let (b_numbers, b_pre) = split(b);
    a_numbers
        .cmp(&b_numbers)
        .then_with(|| match (a_pre, b_pre) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        })
}

fn raw_extension(members: &[&Entry], authority: &str, include_versions: bool) -> Value {
    let latest = members
        .iter()
        .copied()
        .max_by(|a, b| version_cmp(&a.version, &b.version))
        .expect("group is non-empty");
    let mut versions: Vec<&Entry> = members.to_vec();
    versions.sort_by(|a, b| version_cmp(&b.version, &a.version));
    let chosen: Vec<&Entry> = if include_versions {
        versions
    } else {
        vec![latest]
    };
    let id = latest.key();
    json!({
        "extensionId": synthetic_uuid(&id),
        "extensionName": latest.name,
        "displayName": latest.display_name,
        "shortDescription": latest.description,
        "publisher": {
            "publisherName": latest.publisher,
            "displayName": latest.publisher,
            "publisherId": format!("local-{}", latest.publisher),
        },
        "versions": chosen
            .iter()
            .map(|entry| version_json(entry, authority))
            .collect::<Vec<_>>(),
        "statistics": [],
        "tags": [],
        "releaseDate": "",
        "publishedDate": "",
        "lastUpdated": "",
        "categories": [],
        "flags": "",
    })
}

fn version_json(entry: &Entry, authority: &str) -> Value {
    let base = format!(
        "http://{authority}/gallery/vsix/{}/{}/{}",
        entry.publisher, entry.name, entry.version
    );
    json!({
        "version": entry.version,
        "lastUpdated": "",
        "assetUri": base,
        "fallbackAssetUri": base.clone(),
        "files": [{
            "assetType": VSIX_ASSET_TYPE,
            "source": format!("{base}/{VSIX_ASSET_TYPE}"),
        }],
        "properties": [],
    })
}

/// Stable synthetic gallery uuid for one extension id (FNV-1a pair).
fn synthetic_uuid(id: &str) -> String {
    let mut first: u64 = 0xcbf2_9ce4_8422_2325;
    let mut second: u64 = 0x8422_2325_cbf2_9ce4;
    for byte in id.bytes() {
        first ^= u64::from(byte);
        first = first.wrapping_mul(0x0000_0100_0000_01b3);
        second ^= u64::from(byte).rotate_left(23);
        second = second.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let hex = format!("{first:016x}{second:016x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn orders_versions_numerically() {
        use std::cmp::Ordering;
        assert_eq!(version_cmp("12.4.0", "9.9.0"), Ordering::Greater);
        assert_eq!(version_cmp("1.10.0", "1.9.0"), Ordering::Greater);
        assert_eq!(version_cmp("1.2", "1.2.0"), Ordering::Equal);
        assert_eq!(version_cmp("2.0.0-beta.1", "2.0.0"), Ordering::Less);
        assert_eq!(version_cmp("2.0.0", "2.0.0-beta.1"), Ordering::Greater);
        // Build metadata is ignored for precedence.
        assert_eq!(version_cmp("1.2.3+build", "1.2.3"), Ordering::Equal);
        assert_eq!(version_cmp("1.2.3+build", "1.2.2"), Ordering::Greater);
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gallery-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(dir.join(".prepare")).unwrap();
            Self(dir)
        }

        fn seed(&self) -> Gallery {
            fs::write(
                self.0.join("runtime-manifest.json"),
                r#"{"prettier":{"id":"esbenp.prettier-vscode","version":"12.4.0"}}"#,
            )
            .unwrap();
            fs::write(
                self.0.join(".prepare/esbenp.prettier-vscode-12.4.0.vsix"),
                b"fake-vsix",
            )
            .unwrap();
            Gallery::load(&self.0, &self.0)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn search_text_matches_catalog() {
        let temp = Temp::new();
        let gallery = temp.seed();
        let body = json!({"filters": [{"criteria": [{"filterType": "SearchText", "value": "prett"}, {"filterType": "Target", "value": "Microsoft.VisualStudio.Code"}], "pageNumber": 1, "pageSize": 50}], "flags": 658});
        let result = gallery.query(&body, "localhost:1");
        let extensions = result["results"][0]["extensions"].as_array().unwrap();
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0]["extensionName"], "prettier-vscode");
        assert_eq!(extensions[0]["publisher"]["publisherName"], "esbenp");
        assert_eq!(
            result["results"][0]["resultMetadata"][0]["metadataItems"][0]["count"],
            1
        );
    }

    #[test]
    fn extension_id_latest_and_local_vsix() {
        let temp = Temp::new();
        let gallery = temp.seed();
        let miss = json!({"filters": [{"criteria": [{"filterType": 4, "value": "other.ext"}], "pageNumber": 1, "pageSize": 10}]});
        assert_eq!(
            gallery.query(&miss, "localhost:1")["results"][0]["extensions"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let latest = gallery
            .latest("esbenp", "prettier-vscode", "localhost:1")
            .unwrap();
        assert_eq!(latest["versions"][0]["version"], "12.4.0");
        assert_eq!(
            latest["versions"][0]["files"][0]["assetType"],
            VSIX_ASSET_TYPE
        );
        let vsix = gallery.local_vsix("ESBENP.PRETTIER-VSCODE", None).unwrap();
        assert!(vsix.is_file());
        assert!(gallery
            .local_vsix("esbenp.prettier-vscode", Some("0.0.1"))
            .is_none());
        assert_eq!(synthetic_uuid("esbenp.prettier-vscode").len(), 36);
        assert_eq!(
            synthetic_uuid("esbenp.prettier-vscode"),
            synthetic_uuid("esbenp.prettier-vscode")
        );
    }

    fn write_stored_vsix(path: &Path, manifest: &str) {
        let name = b"extension/package.json";
        let data = manifest.as_bytes();
        let name_len = name.len() as u16;
        let data_len = data.len() as u32;
        let mut buf = Vec::new();
        // Local file header
        buf.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unchecked by vsix::manifest)
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(data);
        let cd_offset = buf.len() as u32;
        // Central directory header
        buf.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        buf.extend_from_slice(name);
        let cd_size = (buf.len() as u32) - cd_offset;
        // End of central directory
        buf.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn offline_vsix_dir_parsing_and_priority() {
        let parsed = parse_offline_vsix_dirs("  /a ; /b ; /a ; ; /c ");
        assert_eq!(
            parsed,
            vec![PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c")]
        );

        let temp = Temp::new();
        let user_dir = temp.0.join("User");
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(
            user_dir.join("settings.json"),
            concat!(
                "{\n",
                "  // JSONC comment\n",
                "  \"nativeVscode.offlineVsixDir\": [\"/settings-a\", \"/shared\"],\n",
                "}\n",
            ),
        )
        .unwrap();
        let resolved = resolve_offline_vsix_dirs(Some("/env-a;/shared"), Some(&temp.0));
        assert_eq!(
            resolved,
            vec![
                PathBuf::from("/env-a"),
                PathBuf::from("/shared"),
                PathBuf::from("/settings-a"),
            ]
        );
    }

    #[test]
    fn offline_vsix_discovery_and_local_vsix_lookup() {
        let temp = Temp::new();
        let offline_a = temp.0.join("offline-a");
        let offline_b = temp.0.join("offline-b");
        fs::create_dir_all(&offline_a).unwrap();
        fs::create_dir_all(&offline_b).unwrap();
        let vsix_v1 = offline_a.join("acme.demo-1.0.0.vsix");
        let vsix_v2 = offline_b.join("acme.demo-2.1.0.vsix");
        write_stored_vsix(
            &vsix_v1,
            r#"{"publisher":"acme","name":"demo","version":"1.0.0","displayName":"Demo"}"#,
        );
        write_stored_vsix(
            &vsix_v2,
            r#"{"publisher":"acme","name":"demo","version":"2.1.0","displayName":"Demo"}"#,
        );

        let gallery = Gallery::load_with_offline_dirs(
            &temp.0,
            &temp.0,
            &[offline_a, offline_b],
        );
        assert_eq!(
            gallery.local_vsix("ACME.DEMO", None),
            Some(vsix_v2.clone())
        );
        assert_eq!(
            gallery.local_vsix("acme.demo", Some("1.0.0")),
            Some(vsix_v1)
        );
        assert!(gallery.local_vsix("acme.demo", Some("9.9.9")).is_none());

        let latest = gallery.latest("acme", "demo", "localhost:1").unwrap();
        assert_eq!(latest["versions"][0]["version"], "2.1.0");
    }
}
