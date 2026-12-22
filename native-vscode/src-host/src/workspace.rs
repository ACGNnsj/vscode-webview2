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
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
                eprintln!("skip unsupported workspace folder URI: {uri}");
                continue;
            };
            // `file:///d:/work` carries a rooted URI path, not a Windows path.
            let bytes = rest.as_bytes();
            let path = if bytes.len() > 2
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                &rest[1..]
            } else {
                rest
            };
            PathBuf::from(percent_decode(path))
        } else {
            continue;
        };
        if is_unc(&candidate) {
            eprintln!("skip UNC workspace folder: {}", candidate.display());
            continue;
        }
        let Ok(folder) = candidate.canonicalize() else {
            eprintln!("skip missing workspace folder: {}", candidate.display());
            continue;
        };
        if !folder.is_dir() {
            eprintln!("skip non-folder workspace entry: {}", folder.display());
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
    use super::{folders, is_workspace_file, resolve, strip_jsonc, WorkspaceTarget};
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
}
