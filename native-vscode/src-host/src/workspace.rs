//! Workspace targets: one folder, or a `.code-workspace` file and the folders
//! it names.
//!
//! The backend and the native file jail need concrete directories; the
//! Workbench gets the workspace file itself through `?workspace=` and reads
//! the folders from it.

use std::{
    io,
    path::{Component, Path, PathBuf, Prefix},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTarget {
    Folder(PathBuf),
    File {
        file: PathBuf,
        folders: Vec<PathBuf>,
    },
}

impl WorkspaceTarget {
    /// The directory the backend roots at.
    pub fn root(&self) -> &Path {
        match self {
            Self::Folder(folder) => folder,
            Self::File { file, .. } => file.parent().unwrap_or(file),
        }
    }

    /// The directories the native file service may serve. A workspace file
    /// that names no usable folder serves nothing natively; the workspace file
    /// itself is granted separately.
    pub fn roots(&self) -> Vec<PathBuf> {
        match self {
            Self::Folder(folder) => vec![folder.clone()],
            Self::File { folders, .. } => folders.clone(),
        }
    }

    pub fn workspace_file(&self) -> Option<&Path> {
        match self {
            Self::Folder(_) => None,
            Self::File { file, .. } => Some(file),
        }
    }
}

pub fn is_workspace_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("code-workspace"))
}

/// Classifies a path: an existing `.code-workspace` file parses the folders it
/// names, anything else is a plain folder target.
pub fn resolve(path: &Path) -> io::Result<WorkspaceTarget> {
    if !is_workspace_file(path) || !path.is_file() {
        return Ok(WorkspaceTarget::Folder(path.to_path_buf()));
    }
    let file = path.canonicalize()?;
    let folders = folders(&file)?;
    Ok(WorkspaceTarget::File { file, folders })
}

fn is_unc(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
    )
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        // Read the escape from bytes: slicing a str at byte offsets would
        // panic when a `%` is followed by a multi-byte character.
        if bytes[index] == b'%' {
            if let (Some(high), Some(low)) = (
                bytes.get(index + 1).and_then(|byte| hex(*byte)),
                bytes.get(index + 2).and_then(|byte| hex(*byte)),
            ) {
                out.push(high << 4 | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The folders a workspace file names. Relative entries are resolved against
/// the file's directory, UNC entries and missing directories are skipped with
/// a warning, and duplicates (Windows paths are case-insensitive) are folded.
pub fn folders(file: &Path) -> io::Result<Vec<PathBuf>> {
    let text = std::fs::read_to_string(file)?;
    let value: serde_json::Value = serde_json::from_str(&strip_jsonc(&text))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let base = file.parent().unwrap_or(file);
    let mut folders: Vec<PathBuf> = Vec::new();
    for entry in value["folders"].as_array().into_iter().flatten() {
        let candidate = if let Some(path) = entry["path"].as_str().or_else(|| entry.as_str()) {
            base.join(path)
        } else if let Some(uri) = entry["uri"].as_str() {
            let Some(rest) = uri.strip_prefix("file://") else {
                crate::host_log!("WARN", "skip unsupported workspace folder URI: {uri}");
                continue;
            };
            // A local file URI has an empty host (`file:///d:/work`); a named
            // host is a UNC share, which this host does not serve.
            if !rest.starts_with('/') {
                crate::host_log!("WARN", "skip unsupported workspace folder URI: {uri}");
                continue;
            }
            // Decode first: the drive colon may be percent-encoded.
            let decoded = percent_decode(rest);
            // `file:///d:/work` carries a rooted URI path, not a Windows path.
            let path = match decoded.as_bytes() {
                [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &decoded[1..],
                _ => decoded.as_str(),
            };
            PathBuf::from(path)
        } else {
            continue;
        };
        if is_unc(&candidate) {
            crate::host_log!("WARN", "skip UNC workspace folder: {}", candidate.display());
            continue;
        }
        let Ok(folder) = candidate.canonicalize() else {
            crate::host_log!(
                "WARN",
                "skip missing workspace folder: {}",
                candidate.display()
            );
            continue;
        };
        if !folder.is_dir() {
            crate::host_log!(
                "WARN",
                "skip non-folder workspace entry: {}",
                folder.display()
            );
            continue;
        }
        let folded = folder.to_string_lossy().to_lowercase();
        if folders
            .iter()
            .any(|existing| existing.to_string_lossy().to_lowercase() == folded)
        {
            continue;
        }
        folders.push(folder);
    }
    Ok(folders)
}

/// Writes a deterministic untitled `.code-workspace` file under
/// `<data_root>/workspaces/` listing the deduplicated local `folders`.
pub fn write_untitled_workspace(data_root: &Path, folders: &[PathBuf]) -> io::Result<PathBuf> {
    let mut unique: Vec<PathBuf> = Vec::new();
    let mut hash: u64 = 0xcbf29ce484222325;
    for folder in folders {
        let normalized = folder.canonicalize().unwrap_or_else(|_| folder.clone());
        let folded = normalized.to_string_lossy().to_lowercase();
        if unique
            .iter()
            .any(|existing| existing.to_string_lossy().to_lowercase() == folded)
        {
            continue;
        }
        for byte in folded.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= u64::from(b'\n');
        hash = hash.wrapping_mul(0x100000001b3);
        unique.push(normalized);
    }
    if unique.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace requires at least one folder",
        ));
    }
    let entries: Vec<serde_json::Value> = unique
        .iter()
        .map(|folder| {
            let text = folder.to_string_lossy();
            let clean = text.strip_prefix("\\\\?\\").unwrap_or(&text);
            serde_json::json!({ "path": clean })
        })
        .collect();
    let body = serde_json::to_string_pretty(&serde_json::json!({ "folders": entries }))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let path = data_root
        .join("workspaces")
        .join(format!("untitled-{hash:016x}.code-workspace"));
    crate::data_root::write_atomic(&path, &body)?;
    Ok(path)
}

/// Remove `//` and `/* */` comments and trailing commas, leaving string
/// contents untouched.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
                out.push(' ');
            }
            _ => out.push(ch),
        }
    }
    remove_trailing_commas(&out)
}

fn remove_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let mut look = chars.clone();
            while let Some(&next) = look.peek() {
                if next.is_whitespace() {
                    look.next();
                } else {
                    break;
                }
            }
            if matches!(look.peek(), Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        folders, is_workspace_file, percent_decode, resolve, strip_jsonc, WorkspaceTarget,
    };
    use std::path::Path;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn jsonc_keeps_string_contents() {
        let text = "{\n // comment\n \"a\": \"x,}\", /* block */\n \"b\": [1,2,],\n}";
        let value: serde_json::Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(value["a"], "x,}");
        assert_eq!(value["b"], serde_json::json!([1, 2]));
    }

    #[test]
    fn percent_decoding_handles_multibyte_and_bad_escapes() {
        assert_eq!(percent_decode("%E4%B8%AD"), "中");
        // A literal % before a multi-byte character must not panic.
        assert_eq!(percent_decode("%中"), "%中");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%2"), "%2");
    }

    #[test]
    fn file_uri_folders_decode_the_drive_colon() {
        let root = scratch("native-workspace-uri");
        let folder = root.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let file = root.join("app.code-workspace");
        let path = folder.to_string_lossy().replace(char::from(92), "/");
        let uri = format!("file:///{}", path.replacen(char::from(58), "%3A", 1));
        std::fs::write(&file, format!(r#"{{"folders":[{{"uri":"{uri}"}}]}}"#)).unwrap();
        assert_eq!(
            folders(&file).unwrap(),
            vec![folder.canonicalize().unwrap()]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_folders_resolve_dedupe_and_skip_missing() {
        let root = scratch("native-workspace-target");
        std::fs::create_dir_all(root.join("one")).unwrap();
        std::fs::create_dir_all(root.join("two")).unwrap();
        std::fs::create_dir_all(root.join("three")).unwrap();
        let three = root.join("three").to_string_lossy().replace('\\', "/");
        let file = root.join("app.code-workspace");
        std::fs::write(
            &file,
            format!("{{\n // folders\n \"folders\": [\n  {{ \"path\": \"one\" }},\n  {{ \"path\": \"one/../one\" }},\n  {{ \"path\": \"two\" }},\n  {{ \"uri\": \"file:///{three}\" }},\n  {{ \"path\": \"missing\" }},\n ],\n}}"),
        )
        .unwrap();
        assert!(is_workspace_file(&file));
        let parsed = folders(&file).unwrap();
        let names: Vec<_> = parsed
            .iter()
            .map(|folder| folder.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["one", "two", "three"]);
        match resolve(&file).unwrap() {
            WorkspaceTarget::File { folders, .. } => assert_eq!(folders.len(), 3),
            WorkspaceTarget::Folder(_) => panic!("expected a workspace file"),
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_workspace_with_no_usable_folder_serves_no_roots() {
        let root = scratch("native-workspace-empty");
        let file = root.join("empty.code-workspace");
        std::fs::write(&file, "{ \"folders\": [] }").unwrap();
        let target = resolve(&file).unwrap();
        assert!(target.roots().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plain_paths_are_folder_targets() {
        let root = scratch("native-workspace-plain");
        match resolve(&root).unwrap() {
            WorkspaceTarget::Folder(folder) => assert_eq!(folder, root),
            WorkspaceTarget::File { .. } => panic!("expected a folder"),
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn untitled_workspace_dedupes_and_round_trips() {
        let root = scratch("native-workspace-untitled");
        let a = root.join("alpha");
        let b = root.join("beta");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let ws = super::write_untitled_workspace(&root, &[a.clone(), b.clone(), a]).unwrap();
        assert!(ws.is_file());
        let parsed = folders(&ws).unwrap();
        assert_eq!(parsed.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
