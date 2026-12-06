//! CLI launch helpers: the official Web payload contract and single-instance rendezvous.
//!
//! Pure helpers so argument/payload/URI logic is unit-testable without a WebView.

use std::{
    fs, io,
    io::{BufRead, Read, Write},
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
                let value = args.get(i + 1).map(|v| v.to_string_lossy());
                // A flag is never a valid operand: report the missing value and
                // leave the flag in place so option validation can reject it.
                match value.as_deref() {
                    Some(v) if v.starts_with(char::from(45)) => {
                        return Err(format!("--goto needs a value\n{USAGE}"));
                    }
                    None => {
                        return Err(format!("--goto needs a value\n{USAGE}"));
                    }
                    _ => {}
                }
                if req.goto.is_some() {
                    return Err(format!("--goto specified more than once\n{USAGE}"));
                }
                req.goto = Some(value.unwrap().into_owned());
                i += 1;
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
    // Preserve path separators and the leading drive slash; encode the rest so
    // characters such as `#` and `%` cannot break the URI.
    let encoded = normalized
        .split(char::from(47))
        .enumerate()
        .map(|(i, seg)| {
            // The second segment of a drive path is `c:`; keep its colon.
            if i == 1 && seg.len() == 2 && seg.as_bytes()[1] == 58 {
                seg.to_owned()
            } else {
                url_encode(seg)
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    format!("vscode-remote://{authority}{encoded}")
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
    if stream
        .write_all(format!("{token} {flag} {request_json}\n").as_bytes())
        .is_err()
    {
        return false;
    }
    // Require an explicit acceptance; EOF, rejection or a slow receiver must
    // not be reported as a successful handoff.
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    let mut ack = [0u8; 2];
    matches!(stream.read(&mut ack), Ok(2) if &ack == b"ok")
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
/// Bind the control listener up front so the endpoint can be published only
/// after binding actually succeeded.
pub fn bind_control() -> io::Result<TcpListener> {
    TcpListener::bind(("127.0.0.1", CONTROL_PORT))
}

/// The callback returns true when the request was accepted; only then is the
/// acknowledgement written, so the launcher can fall back to its own startup.
pub fn serve_control<F: FnMut(HandoffMode, String) -> bool>(
    listener: TcpListener,
    token: &str,
    mut on_request: F,
) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        let mut line = String::new();
        // Cap the frame so one client cannot send an unbounded line and pin
        // the accept loop. A timeout or oversized frame is dropped.
        let reader = io::BufReader::new(stream.try_clone().unwrap());
        let read = reader.take(64 * 1024).read_line(&mut line);
        let accepted = match read {
            Ok(n) if n > 0 && (n < 64 * 1024 || line.ends_with(char::from(10))) => {
                parse_control_frame(&line, token)
            }
            _ => None,
        };
        if let Some((mode, url)) = accepted {
            if on_request(mode, url) {
                let _ = stream.write_all(b"ok");
            }
        }
        // Rejected frames get no acknowledgement, so the launcher falls back
        // to starting its own backend.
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
    #[test]
    fn goto_rejects_a_flag_as_its_operand() {
        let args = [
            std::ffi::OsString::from("--goto"),
            std::ffi::OsString::from("--new-window"),
        ];
        assert!(parse_args(&args).is_err());
        // A real operand is still accepted.
        let args = [
            std::ffi::OsString::from("--goto"),
            std::ffi::OsString::from("C:/work/a.rs:42"),
        ];
        match parse_args(&args) {
            Ok(LaunchArgs::Open(req)) => {
                assert_eq!(req.goto.as_deref(), Some("C:/work/a.rs:42"));
            }
            _ => panic!("expected an open request"),
        }
    }
    #[test]
    fn remote_uri_encodes_reserved_filename_characters() {
        assert_eq!(
            remote_uri("localhost:51789", Path::new("C:/Work/a#b%.rs")),
            "vscode-remote://localhost:51789/c:/Work/a%23b%25.rs"
        );
    }
    #[test]
    fn handoff_requires_an_acknowledgement() {
        // Nothing is listening on the control port in the test sandbox, so the
        // handoff must report failure instead of claiming success.
        let dir = std::env::temp_dir().join(format!("launch-ack-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let json = encode_request(&OpenRequest {
            folders: vec![],
            files: vec![],
            goto: None,
            new_window: false,
            reuse_window: false,
        });
        assert!(!try_handoff(&dir, &json, HandoffMode::New));
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn files_payload_keeps_every_requested_file() {
        let payload = files_payload(
            "localhost:51789",
            &[PathBuf::from("C:/a.rs"), PathBuf::from("C:/b.rs")],
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
    }
}
