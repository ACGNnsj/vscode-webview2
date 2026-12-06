//! CLI launch helpers: the official Web payload contract and single-instance rendezvous.
//!
//! Pure helpers so argument/payload/URI logic is unit-testable without a WebView.

use std::{
    fs, io,
    io::{BufRead, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
};

pub const USAGE: &str = "usage: native-vscode [options] [folder|file ...]\n\nOptions:\n  --goto <file:line[:col]>  open a file at a position\n  --new-window              open in a new window\n  --reuse-window            reuse the current window\n  -h, --help                print this help";

/// Control port the first instance listens on for handoff requests.
const CONTROL_PORT: u16 = 51790;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRequest {
    pub folders: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub goto: Option<String>,
    pub new_window: bool,
    pub reuse_window: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchArgs {
    Help,
    Open(OpenRequest),
}

/// Parse the host command line. Positional paths are classified by `is_dir()`:
/// directories become workspaces, files become payload `openFile` entries.
pub fn parse_args(args: &[std::ffi::OsString]) -> Result<LaunchArgs, String> {
    let mut req = OpenRequest {
        folders: vec![],
        files: vec![],
        goto: None,
        new_window: false,
        reuse_window: false,
    };
    let mut i = 0;
    while i < args.len() {
        let text = args[i].to_string_lossy();
        match text.as_ref() {
            "--help" | "-h" => return Ok(LaunchArgs::Help),
            "-g" | "--goto" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| format!("--goto needs a value\n{USAGE}"))?;
                if req.goto.is_some() {
                    return Err(format!("--goto specified more than once\n{USAGE}"));
                }
                req.goto = Some(value.to_string_lossy().into_owned());
            }
            "--new-window" => req.new_window = true,
            "--reuse-window" => req.reuse_window = true,
            _ if text.starts_with(char::from(45)) => {
                return Err(format!("unknown option: {text}\n{USAGE}"))
            }
            _ => {
                let path = PathBuf::from(&args[i]);
                if path.is_dir() {
                    req.folders.push(path);
                } else {
                    req.files.push(path);
                }
            }
        }
        i += 1;
    }
    if req.new_window && req.reuse_window {
        return Err(format!(
            "--new-window and --reuse-window are exclusive\n{USAGE}"
        ));
    }
    Ok(LaunchArgs::Open(req))
}

/// Turn a host path into the `vscode-remote` URI matching workbench_html.rs.
pub fn remote_uri(authority: &str, path: &Path) -> String {
    let raw = path.to_string_lossy().replace(char::from(92), "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let normalized = if raw.as_bytes().get(1) == Some(&58) {
        format!("/{}{}", raw[..1].to_lowercase(), &raw[1..])
    } else {
        raw.to_owned()
    };
    format!("vscode-remote://{authority}{normalized}")
}

/// Percent-encode a value like JavaScript `encodeURIComponent`.
pub fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = (0x41..=0x5A).contains(&byte)
            || (0x61..=0x7A).contains(&byte)
            || (0x30..=0x39).contains(&byte)
            || byte == 0x2D
            || byte == 0x5F
            || byte == 0x2E
            || byte == 0x7E;
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Parse `file:line[:col]` the way upstream `parseLineAndColumnAware` does.
pub fn parse_line_col(spec: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let trimmed = spec.trim_end_matches(char::from(58));
    let i = trimmed.rfind(char::from(58))?;
    let (head, tail) = (&trimmed[..i], &trimmed[i + 1..]);
    if let Ok(line) = tail.parse::<u32>() {
        if let Some(j) = head.rfind(char::from(58)) {
            if let Ok(line2) = head[j + 1..].parse::<u32>() {
                return Some((head[..j].to_owned(), Some(line2), Some(line)));
            }
        }
        Some((head.to_owned(), Some(line), None))
    } else {
        Some((trimmed.to_owned(), None, None))
    }
}

/// Build the official Web `?payload=` JSON for `--goto`.
pub fn goto_payload(authority: &str, spec: &str) -> Option<String> {
    let (path, line, col) = parse_line_col(spec)?;
    let uri = remote_uri(authority, Path::new(&path));
    let with_pos = match line {
        Some(line) => format!(
            "{uri}:{line}{}",
            col.map(|c| format!(":{c}")).unwrap_or_default()
        ),
        None => uri,
    };
    serde_json::to_string(&serde_json::json!([
        ["openFile", with_pos],
        ["gotoLineMode", "true"]
    ]))
    .ok()
}

/// Build a payload that opens plain files (no gotoLineMode).
pub fn files_payload(authority: &str, paths: &[PathBuf]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let items: Vec<serde_json::Value> = paths
        .iter()
        .map(|p| serde_json::json!(["openFile", remote_uri(authority, p)]))
        .collect();
    serde_json::to_string(&items).ok()
}

/// Append the encoded official payload query to the Workbench base URL.
pub fn with_payload(base: &str, payload: Option<&str>) -> String {
    match payload {
        Some(p) => format!(
            "{}?payload={}",
            base.trim_end_matches(char::from(63)),
            url_encode(p)
        ),
        None => base.to_owned(),
    }
}

pub fn rendezvous_path(data_root: &Path) -> PathBuf {
    data_root.join("rendezvous.json")
}

/// First instance publishes its control port, token and Workbench URL under the data root.
pub fn write_rendezvous(data_root: &Path, token: &str, url: &str) -> io::Result<()> {
    fs::create_dir_all(data_root)?;
    let value = serde_json::json!({"port": CONTROL_PORT, "token": token, "pid": std::process::id(), "url": url});
    fs::write(
        rendezvous_path(data_root),
        serde_json::to_string(&value).unwrap_or_default(),
    )
}

pub fn read_rendezvous(data_root: &Path) -> Option<(u16, String, String)> {
    let value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(rendezvous_path(data_root)).ok()?).ok()?;
    Some((
        value["port"].as_u64()? as u16,
        value["token"].as_str()?.to_owned(),
        value["url"].as_str()?.to_owned(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffMode {
    New,
    Reuse,
}

/// Hand a serialized `OpenRequest` to the running instance. Returns true on success.
pub fn try_handoff(data_root: &Path, request_json: &str, mode: HandoffMode) -> bool {
    let Some((port, token, _)) = read_rendezvous(data_root) else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let flag = if mode == HandoffMode::New {
        "new"
    } else {
        "reuse"
    };
    stream
        .write_all(format!("{token} {flag} {request_json}\n").as_bytes())
        .is_ok()
}

/// Parse a control frame `token mode url` and return `(mode, url)` when the token matches.
pub fn parse_control_frame(frame: &str, token: &str) -> Option<(HandoffMode, String)> {
    let mut parts = frame.trim().splitn(3, char::from(32));
    if parts.next()? != token {
        return None;
    }
    let mode = match parts.next()? {
        "new" => HandoffMode::New,
        "reuse" => HandoffMode::Reuse,
        _ => return None,
    };
    Some((mode, parts.next()?.to_owned()))
}

/// Listen for handoff requests on the fixed control port and dispatch them.
/// A stale/failed bind simply disables handoff without affecting this instance.
pub fn serve_control<F: FnMut(HandoffMode, String)>(
    _base_url: &str,
    token: &str,
    mut on_request: F,
) {
    let Ok(listener) = TcpListener::bind(("127.0.0.1", CONTROL_PORT)) else {
        return;
    };
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let mut line = String::new();
        let mut reader = io::BufReader::new(&stream);
        if reader.read_line(&mut line).is_err() {
            continue;
        }
        if let Some((mode, url)) = parse_control_frame(&line, token) {
            on_request(mode, url);
        }
    }
}

pub fn control_port() -> u16 {
    CONTROL_PORT
}

/// Encode/decode an `OpenRequest` for the control channel without a `serde` derive.
pub fn encode_request(req: &OpenRequest) -> String {
    serde_json::json!({
        "folders": req.folders.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "files": req.files.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "goto": req.goto,
        "new_window": req.new_window,
        "reuse_window": req.reuse_window,
    })
    .to_string()
}

pub fn decode_request(text: &str) -> Option<OpenRequest> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let strings = |key: &str| -> Vec<PathBuf> {
        v[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(OpenRequest {
        folders: strings("folders"),
        files: strings("files"),
        goto: v["goto"].as_str().map(|s| s.to_owned()),
        new_window: v["new_window"].as_bool().unwrap_or(false),
        reuse_window: v["reuse_window"].as_bool().unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_uri_rules() {
        assert_eq!(
            remote_uri("localhost:51789", Path::new("C:/Work/x")),
            "vscode-remote://localhost:51789/c:/Work/x"
        );
        assert_eq!(
            remote_uri("localhost:51789", Path::new("//?/D:/a")),
            "vscode-remote://localhost:51789/d:/a"
        );
    }
    #[test]
    fn line_col_parsing() {
        assert_eq!(
            parse_line_col("C:/a/b.rs:42"),
            Some(("C:/a/b.rs".into(), Some(42), None))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs:42:7"),
            Some(("C:/a/b.rs".into(), Some(42), Some(7)))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs"),
            Some(("C:/a/b.rs".into(), None, None))
        );
        assert_eq!(
            parse_line_col("C:/a/b.rs:42:"),
            Some(("C:/a/b.rs".into(), Some(42), None))
        );
    }
    #[test]
    fn goto_payload_shape() {
        let p = goto_payload("localhost:51789", "C:/a/b.rs:42:7").unwrap();
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v[0][0], "openFile");
        assert_eq!(v[0][1], "vscode-remote://localhost:51789/c:/a/b.rs:42:7");
        assert_eq!(v[1][0], "gotoLineMode");
    }
    #[test]
    fn percent_encoding_matches_encode_uri_component() {
        assert_eq!(url_encode("a b+c/d"), "a%20b%2Bc%2Fd");
    }
}
