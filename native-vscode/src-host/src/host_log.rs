//! Bounded, sanitized host log: startup diagnostics and panics are persisted
//! under the data root so a failed remote session or WebView can be inspected
//! after the fact. Output stays on stderr as before.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 1024 * 1024; // 1 MiB x 2 files = 2 MiB cap
const MAX_LINE_BYTES: usize = 8 * 1024;
const SENSITIVE_KEYS: &[&str] = &[
    "wslKey=",
    "sshKey=",
    "containerKey=",
    "x-native-wsl-key:",
    "x-native-ssh-key:",
    "x-native-container-key:",
    "tkn=",
    "connectionToken=",
    "\"auth\":",
    "\"Secret\":",
    "Authorization: Basic ",
    "authorization: basic ",
];

static LOGGER: OnceLock<Mutex<HostLogger>> = OnceLock::new();

struct HostLogger {
    path: PathBuf,
    backup: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    written: u64,
}

impl HostLogger {
    fn open(dir: &Path, max_bytes: u64) -> Self {
        let path = dir.join("host.log");
        let backup = dir.join("host.log.1");
        let _ = fs::create_dir_all(dir);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        let written = file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len());
        Self {
            path,
            backup,
            max_bytes,
            file,
            written,
        }
    }

    fn rotate(&mut self) {
        self.file = None; // Windows: close the handle before rename.
        let _ = fs::remove_file(&self.backup);
        if fs::rename(&self.path, &self.backup).is_err() {
            self.file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)
                .ok();
        } else {
            self.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok();
        }
        self.written = 0;
    }

    fn write_line(&mut self, level: &str, message: &str) {
        // A transient reopen failure during rotation must not disable the
        // persisted log for the rest of the process.
        if self.file.is_none() {
            self.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok();
            self.written = self
                .file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .map_or(0, |m| m.len());
        }
        let line = format_line(level, message);
        if self.written.saturating_add(line.len() as u64) > self.max_bytes {
            self.rotate();
        }
        if let Some(file) = self.file.as_mut() {
            if file.write_all(line.as_bytes()).is_ok() {
                let _ = file.flush();
                self.written = self.written.saturating_add(line.len() as u64);
            }
        }
    }
}

/// Initializes the persistent logger. Later calls are ignored.
pub fn init(data_root: &Path) {
    let dir = crate::data_root::host_logs(data_root);
    let _ = LOGGER.set(Mutex::new(HostLogger::open(&dir, MAX_BYTES)));
}

/// Returns the active `host.log` path once [`init`] has run.
pub fn log_path() -> Option<PathBuf> {
    LOGGER.get().map(|logger| {
        logger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .path
            .clone()
    })
}

pub fn write(level: &str, message: &str) {
    // Never panic on a closed/broken stderr pipe (e.g. the installed panic
    // hook firing while stderr is unavailable); the persistent log still runs.
    let _ = writeln!(std::io::stderr(), "{message}");
    if let Some(logger) = LOGGER.get() {
        logger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_line(level, message);
    }
}

/// Fallback for startup errors raised before `init()` (bounded rotation, no
/// global logger yet).
pub fn append_if_uninitialized(data_root: &Path, level: &str, message: &str) {
    if LOGGER.get().is_some() {
        write(level, message);
        return;
    }
    let _ = writeln!(std::io::stderr(), "{message}");
    let dir = crate::data_root::host_logs(data_root);
    HostLogger::open(&dir, MAX_BYTES).write_line(level, message);
}

pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write("PANIC", &panic_message(info));
        prev(info);
    }));
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    let loc = info.location().map_or_else(
        || "<unknown>".to_owned(),
        |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
    );
    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic>");
    let bt = std::backtrace::Backtrace::force_capture();
    format!("{loc}: {payload}\n{bt}")
}

/// Redacts query/URL secrets and strips control characters and overlines.
/// Input is bounded before the redaction loop so a huge string of repeated
/// sensitive keys cannot stall the global logger with quadratic replacements.
pub fn sanitize(input: &str) -> String {
    // Everything beyond 2 x MAX_LINE_BYTES would be truncated anyway.
    let mut out: String = input.chars().take(MAX_LINE_BYTES * 2).collect();
    for key in SENSITIVE_KEYS {
        let mut cursor = 0;
        while let Some(pos) = out[cursor..].find(key) {
            let mut val_start = cursor + pos + key.len();
            if key.ends_with(':') {
                val_start +=
                    out[val_start..].len() - out[val_start..].trim_start_matches([' ', '\t']).len();
            }
            let rest = &out[val_start..];
            // Quoted values start with a quote: redact through the matching
            // closing quote (or the end of the input) instead of stopping at
            // the opening quote.
            let val_end =
                if let Some(quote) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') {
                    rest[quote.len_utf8()..].find(quote).map_or(out.len(), |i| {
                        val_start + quote.len_utf8() + i + quote.len_utf8()
                    })
                } else {
                    rest.find(['&', ' ', '\t', '\r', '\n', '"', '\'', ')'])
                        .map_or(out.len(), |i| val_start + i)
                };
            out.replace_range(val_start..val_end, "<redacted>");
            cursor = val_start + "<redacted>".len();
        }
    }
    let mut cleaned: String = out
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect();
    if cleaned.len() > MAX_LINE_BYTES {
        let mut cut = MAX_LINE_BYTES;
        while !cleaned.is_char_boundary(cut) {
            cut -= 1;
        }
        cleaned.truncate(cut);
        cleaned.push_str("...[truncated]");
    }
    cleaned
}

/// Strips query and fragment from a page-supplied URL before logging: URL
/// parameters can carry OAuth codes, tokens or passwords that the fixed
/// `SENSITIVE_KEYS` list cannot enumerate.
pub fn loggable_url(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or("").to_owned()
}

fn format_line(level: &str, message: &str) -> String {
    format!(
        "{} [pid={}] [{}] {}\n",
        utc_timestamp(),
        std::process::id(),
        level,
        sanitize(message)
    )
}

fn utc_timestamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let ms = dur.subsec_millis();
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (h, m, s) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

#[macro_export]
macro_rules! host_log {
    ($level:expr, $($arg:tt)*) => {
        $crate::host_log::write($level, &format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("{name}-{}", std::process::id()))
    }

    #[test]
    fn sanitize_redacts_secrets_and_control_bytes() {
        let input = "GET /?wsl=Ubuntu&wslKey=secret123&sshKey=abc&tkn=xyz&connectionToken=tok1 \
                     trailing\r\u{0000}";
        let out = sanitize(input);
        for secret in ["secret123", "abc", "xyz", "tok1", "\u{0000}", "\r"] {
            assert!(!out.contains(secret), "leaked {secret:?}: {out}");
        }
        assert_eq!(out.matches("<redacted>").count(), 4);
        assert!(out.contains("wslKey=<redacted>&sshKey=<redacted>"));
        assert!(out.contains("trailing"));
    }

    #[test]
    fn sanitize_truncates_oversized_lines_at_char_boundary() {
        let long = "x".repeat(MAX_LINE_BYTES + 500);
        let out = sanitize(&long);
        assert!(out.ends_with("...[truncated]"));
        assert!(out.len() <= MAX_LINE_BYTES + "...[truncated]".len());
        // Multi-byte characters near the cut must not panic.
        let multibyte = "汉".repeat(4000);
        assert!(sanitize(&multibyte).ends_with("...[truncated]"));
        // Quoted secret values must be redacted too.
        let quoted = sanitize("?tkn='secret'&sshKey=\"other\"&wslKey=plain");
        assert!(
            !quoted.contains("secret") && !quoted.contains("other") && !quoted.contains("plain"),
            "{quoted}"
        );
        assert_eq!(quoted.matches("<redacted>").count(), 3);
        // A huge adversarial string cannot stall the global logger.
        let huge = "sshKey= ".repeat(256 * 1024);
        let started = std::time::Instant::now();
        let out = sanitize(&huge);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(out.len() <= MAX_LINE_BYTES + "...[truncated]".len());
    }

    #[test]
    fn logger_rotates_at_cap_and_keeps_one_backup() {
        let dir = scratch("host-log-rotate");
        let _ = fs::remove_dir_all(&dir);
        let mut logger = HostLogger::open(&dir, 120);
        for i in 0..8 {
            logger.write_line("INFO", &format!("line {i}: {}", "x".repeat(40)));
        }
        assert!(logger.path.exists());
        assert!(logger.backup.exists());
        assert!(logger.written <= 120);
        let current = fs::read_to_string(&logger.path).unwrap();
        let backup = fs::read_to_string(&logger.backup).unwrap();
        assert!(current.contains("line 7"), "{current}");
        assert!(
            backup.contains("line 6") || current.contains("line 6"),
            "{backup} | {current}"
        );
        // A rotated log never exceeds the cap after each single write.
        assert!(fs::metadata(&logger.path).unwrap().len() <= 120);
        assert!(fs::metadata(&logger.backup).unwrap().len() <= 120);
        // A failed reopen must not disable persisted logging permanently.
        logger.file = None;
        logger.write_line("WARN", "after reopen");
        assert!(logger.file.is_some());
        assert!(fs::read_to_string(&logger.path)
            .unwrap()
            .contains("after reopen"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loggable_url_drops_query_and_fragment() {
        assert_eq!(
            loggable_url("https://example.com/cb?code=secret&access_token=tok#frag"),
            "https://example.com/cb"
        );
        assert_eq!(
            loggable_url("vscode://file/D:/a.rs:42?tkn=abc"),
            "vscode://file/D:/a.rs:42"
        );
        let redacted = sanitize("http://localhost:51789/?container=dev&containerKey=secret123&x=1");
        assert!(!redacted.contains("secret123"), "{redacted}");
        assert!(redacted.contains("containerKey=<redacted>"), "{redacted}");
    }

    #[test]
    fn sanitize_redacts_remote_key_headers_with_and_without_whitespace() {
        let input = concat!(
            "x-native-wsl-key: wsltok1\n",
            "x-native-ssh-key:\tsshtok2\n",
            "x-native-container-key:dockertok3 ",
            "x-native-ssh-key:  sshtok4 trailing",
        );
        let out = sanitize(input);
        for secret in ["wsltok1", "sshtok2", "dockertok3", "sshtok4"] {
            assert!(!out.contains(secret), "leaked {secret:?}: {out}");
        }
        assert_eq!(out.matches("<redacted>").count(), 4, "{out}");
        assert!(out.contains("x-native-wsl-key: <redacted>"), "{out}");
        assert!(out.contains("x-native-ssh-key:\t<redacted>"), "{out}");
        assert!(out.contains("x-native-container-key:<redacted>"), "{out}");
        assert!(out.contains("trailing"), "{out}");
    }

    #[test]
    fn utc_timestamp_is_iso8601_utc() {
        let stamp = utc_timestamp();
        assert_eq!(stamp.len(), 24, "{stamp}");
        assert!(stamp.ends_with('Z'));
        assert_eq!(stamp.as_bytes()[4], b'-');
        assert_eq!(stamp.as_bytes()[10], b'T');
        assert_eq!(stamp.as_bytes()[19], b'.');
    }

    #[test]
    fn panic_message_includes_location_payload_and_backtrace() {
        let captured = std::sync::Arc::new(Mutex::new(String::new()));
        let prev = std::panic::take_hook();
        let sink = captured.clone();
        std::panic::set_hook(Box::new(move |info| {
            *sink.lock().unwrap_or_else(|e| e.into_inner()) = panic_message(info);
        }));
        let result = std::panic::catch_unwind(|| panic!("boom-secret"));
        std::panic::set_hook(prev);
        assert!(result.is_err());
        let message = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(message.contains("host_log.rs"), "{message}");
        assert!(message.contains("boom-secret"), "{message}");
        assert!(message.contains("   0: "), "{message}");
        let line = format_line("PANIC", &message);
        assert!(line.contains("[PANIC]"));
        assert!(line.contains("boom-secret"));
    }

    #[test]
    fn sanitize_redacts_docker_credential_fields_and_basic_auth() {
        let input = concat!(
            "{\"auth\": \"dock_auth_val1\", \"Secret\": \"dock_sec_val2\"}\n",
            "Authorization: Basic dock_basic_val3 trailing\n",
            "authorization: basic dock_basic_val4 end",
        );
        let out = sanitize(input);
        for secret in [
            "dock_auth_val1",
            "dock_sec_val2",
            "dock_basic_val3",
            "dock_basic_val4",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?}: {out}");
        }
        assert_eq!(out.matches("<redacted>").count(), 4, "{out}");
        assert!(out.contains("trailing"), "{out}");
        assert!(out.contains("end"), "{out}");
    }
}
