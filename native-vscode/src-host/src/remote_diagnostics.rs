//! Structured remote error classification, stderr sanitization, and status
//! section rendering shared by the HTTP remote page handler and `--status`.

use std::fmt;

/// Maximum number of raw stderr/error lines retained in a diagnostic message.
pub const DEFAULT_STDERR_TAIL_LINES: usize = 8;
/// Maximum display length in characters for a single stderr tail line.
const MAX_LINE_CHARS: usize = 240;

/// Remote transport backend that produced a diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteBackend {
    Wsl,
    Ssh,
    Docker,
    DevContainer,
}

impl RemoteBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wsl => "WSL",
            Self::Ssh => "SSH",
            Self::Docker => "Docker",
            Self::DevContainer => "DevContainer",
        }
    }
}

impl fmt::Display for RemoteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical failure category for remote session startup and connectivity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteErrorKind {
    CliNotFound,
    DaemonUnreachable,
    AuthFailed,
    HostKeyChanged,
    UnsupportedArch,
    MissingGlibc,
    MountPolicyBlocked,
    Timeout,
    Unknown,
}

impl RemoteErrorKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::CliNotFound => "cli-not-found",
            Self::DaemonUnreachable => "daemon-unreachable",
            Self::AuthFailed => "auth-failed",
            Self::HostKeyChanged => "host-key-changed",
            Self::UnsupportedArch => "unsupported-arch",
            Self::MissingGlibc => "missing-glibc",
            Self::MountPolicyBlocked => "mount-policy-blocked",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}

/// Structured, user-facing remote error diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDiagnostic {
    pub backend: RemoteBackend,
    pub kind: RemoteErrorKind,
    pub summary: String,
    pub stderr_tail: String,
    pub remediation: String,
}

impl RemoteDiagnostic {
    /// Formats a concise, actionable multi-line message for HTTP error bodies
    /// and user-visible logs.
    pub fn format_user_message(&self) -> String {
        let mut out = format!(
            "[{} / {}] {}\nRemediation: {}",
            self.backend.as_str(),
            self.kind.code(),
            self.summary,
            self.remediation
        );
        if !self.stderr_tail.is_empty() {
            out.push_str("\nDetails:\n");
            out.push_str(&self.stderr_tail);
        }
        out
    }
}

/// Classifies a raw remote error string into a structured diagnostic.
pub fn classify_remote_error(backend: RemoteBackend, raw_message: &str) -> RemoteDiagnostic {
    let lower = raw_message.to_ascii_lowercase();
    let kind = detect_error_kind(backend, &lower);
    let summary = summary_for(backend, kind).to_owned();
    let remediation = remediation_for(backend, kind).to_owned();
    let stderr_tail = extract_stderr_tail(raw_message, DEFAULT_STDERR_TAIL_LINES);
    RemoteDiagnostic {
        backend,
        kind,
        summary,
        stderr_tail,
        remediation,
    }
}

fn detect_error_kind(backend: RemoteBackend, lower: &str) -> RemoteErrorKind {
    if contains_any(
        lower,
        &[
            "remote host identification has changed",
            "host key verification failed",
            "offending key",
            "offending ecdsa key",
            "offending ed25519 key",
            "offending rsa key",
            "possible dns spoofing",
        ],
    ) {
        return RemoteErrorKind::HostKeyChanged;
    }

    if contains_any(
        lower,
        &[
            "authentication failed",
            "auth failed",
            "permission denied (publickey",
            "permission denied (keyboard-interactive",
            "permission denied (password",
            "too many authentication failures",
            "bad passphrase",
            "invalid credentials",
            "unauthorized",
            "publickey",
        ],
    ) || (matches!(backend, RemoteBackend::Ssh) && lower.contains("permission denied"))
    {
        return RemoteErrorKind::AuthFailed;
    }

    if contains_any(
        lower,
        &[
            "mounts denied",
            "mount denied",
            "bind mount",
            "not shared",
            "drives are not shared",
            "filesharing",
            "mount policy",
            "shared path",
        ],
    ) || (matches!(backend, RemoteBackend::Docker | RemoteBackend::DevContainer)
        && lower.contains("operation not permitted")
        && lower.contains("mount"))
    {
        return RemoteErrorKind::MountPolicyBlocked;
    }

    if contains_any(
        lower,
        &[
            "glibc",
            "libc.so",
            "libstdc++",
            "ld-linux",
            "musl",
            "not found: /lib",
            "version `glibc_",
        ],
    ) {
        return RemoteErrorKind::MissingGlibc;
    }

    if contains_any(
        lower,
        &[
            "unsupported arch",
            "unsupported architecture",
            "exec format error",
            "unknown arch",
            "architecture is not supported",
            "riscv",
            "s390x",
            "ppc64",
            "i386",
            "i686",
        ],
    ) {
        return RemoteErrorKind::UnsupportedArch;
    }

    if contains_any(
        lower,
        &["timed out", "timeout", "deadline exceeded", "etimedout"],
    ) {
        return RemoteErrorKind::Timeout;
    }

    if contains_any(
        lower,
        &[
            "is not recognized as an internal or external command",
            "cannot find the file specified",
            "program not found",
            "executable file not found",
            "wsl.exe not found",
            "ssh.exe not found",
            "docker.exe not found",
            "cli not found",
            "command not found",
            "os error 2",
        ],
    ) {
        return RemoteErrorKind::CliNotFound;
    }

    if contains_any(
        lower,
        &[
            "cannot connect to the docker daemon",
            "docker daemon is not running",
            "is the docker daemon running",
            "error during connect",
            "pipe/docker_engine",
            "connection refused",
            "could not connect",
            "host is unreachable",
            "network is unreachable",
            "no route to host",
            "connection reset",
            "broken pipe",
            "daemon unreachable",
            "wsl_e_",
            "there is no distribution",
            "distribution not found",
            "virtualization",
            "hcs",
        ],
    ) {
        return RemoteErrorKind::DaemonUnreachable;
    }

    RemoteErrorKind::Unknown
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn summary_for(backend: RemoteBackend, kind: RemoteErrorKind) -> &'static str {
    match kind {
        RemoteErrorKind::CliNotFound => match backend {
            RemoteBackend::Wsl => "WSL command-line tool (wsl.exe) was not found.",
            RemoteBackend::Ssh => "OpenSSH client (ssh.exe) was not found.",
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Docker CLI (docker.exe) was not found."
            }
        },
        RemoteErrorKind::DaemonUnreachable => match backend {
            RemoteBackend::Wsl => "WSL distribution or service is unreachable.",
            RemoteBackend::Ssh => "Could not establish a connection to the remote SSH host.",
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Docker daemon is not running or unreachable."
            }
        },
        RemoteErrorKind::AuthFailed => match backend {
            RemoteBackend::Wsl => "Authentication failed while starting the WSL session.",
            RemoteBackend::Ssh => "SSH authentication failed.",
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Authentication failed while accessing the container or registry."
            }
        },
        RemoteErrorKind::HostKeyChanged => "Remote SSH host key does not match known_hosts.",
        RemoteErrorKind::UnsupportedArch => "Remote CPU architecture is not supported.",
        RemoteErrorKind::MissingGlibc => {
            "Remote environment is missing a compatible glibc runtime."
        }
        RemoteErrorKind::MountPolicyBlocked => {
            "Container bind mount was blocked by Docker file-sharing policy."
        }
        RemoteErrorKind::Timeout => match backend {
            RemoteBackend::Wsl => "Timed out waiting for the WSL server to respond.",
            RemoteBackend::Ssh => "Timed out connecting to the remote SSH host.",
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Timed out waiting for Docker or container setup."
            }
        },
        RemoteErrorKind::Unknown => match backend {
            RemoteBackend::Wsl => "WSL remote session failed unexpectedly.",
            RemoteBackend::Ssh => "SSH remote session failed unexpectedly.",
            RemoteBackend::Docker => "Docker remote session failed unexpectedly.",
            RemoteBackend::DevContainer => "DevContainer remote session failed unexpectedly.",
        },
    }
}

fn remediation_for(backend: RemoteBackend, kind: RemoteErrorKind) -> &'static str {
    match kind {
        RemoteErrorKind::CliNotFound => match backend {
            RemoteBackend::Wsl => {
                "Install WSL with `wsl --install` and ensure `wsl.exe` is on PATH."
            }
            RemoteBackend::Ssh => {
                "Install the OpenSSH Client optional feature in Windows Settings and ensure `ssh.exe` is on PATH."
            }
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Install Docker Desktop (or Docker CLI) and ensure `docker.exe` is on PATH."
            }
        },
        RemoteErrorKind::DaemonUnreachable => match backend {
            RemoteBackend::Wsl => {
                "Run `wsl --status` and `wsl --list --verbose` to verify the distribution is installed and healthy."
            }
            RemoteBackend::Ssh => {
                "Check hostname, port, VPN/firewall rules, and verify `ssh <host>` works from a terminal."
            }
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Start Docker Desktop or your Docker daemon and verify with `docker info`."
            }
        },
        RemoteErrorKind::AuthFailed => match backend {
            RemoteBackend::Ssh => {
                "Check your SSH key, `~/.ssh/config`, and run `ssh-add -l` to verify keys loaded in ssh-agent."
            }
            RemoteBackend::Docker | RemoteBackend::DevContainer => {
                "Run `docker login` or verify permissions on the target container/registry."
            }
            RemoteBackend::Wsl => "Verify your WSL user configuration and permissions.",
        },
        RemoteErrorKind::HostKeyChanged => {
            "Confirm the server fingerprint changed legitimately, then remove the old entry with `ssh-keygen -R <host>`."
        }
        RemoteErrorKind::UnsupportedArch => {
            "Use an x86_64 or arm64 Linux target supported by the remote server."
        }
        RemoteErrorKind::MissingGlibc => {
            "Use a glibc-based Linux distribution (e.g. Debian/Ubuntu) or install compatible glibc libraries."
        }
        RemoteErrorKind::MountPolicyBlocked => {
            "Allow the workspace drive/folder in Docker Desktop Settings -> Resources -> File Sharing."
        }
        RemoteErrorKind::Timeout => {
            "Check network connectivity or host load, then retry. Run `native-vscode --status` to inspect remote tools."
        }
        RemoteErrorKind::Unknown => {
            "Inspect the details below and run `native-vscode --status` to check local remote tooling."
        }
    }
}

/// Extracts the last `max_lines` non-empty lines from raw error/stderr output,
/// truncating long lines and redacting simple credentials and tokens.
pub fn extract_stderr_tail(raw: &str, max_lines: usize) -> String {
    if max_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..]
        .iter()
        .map(|line| {
            let redacted = redact_secrets(line);
            truncate_chars(&redacted, MAX_LINE_CHARS)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn redact_secrets(line: &str) -> String {
    let step1 = redact_url_credentials(line);
    let step2 = redact_bearer_tokens(&step1);
    redact_key_value_secrets(&step2)
}

/// Redacts URL credentials, bearer tokens, and common key-value secrets across
/// multi-line text while preserving line endings.
pub fn redact_sensitive_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        if let Some(body) = segment.strip_suffix('\n') {
            let (line, cr) = match body.strip_suffix('\r') {
                Some(stripped) => (stripped, "\r"),
                None => (body, ""),
            };
            out.push_str(&redact_secrets(line));
            out.push_str(cr);
            out.push('\n');
        } else {
            out.push_str(&redact_secrets(segment));
        }
    }
    out
}

fn redact_url_credentials(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(scheme_pos) = rest.find("://") {
        let prefix_end = scheme_pos + 3;
        out.push_str(&rest[..prefix_end]);
        rest = &rest[prefix_end..];
        let auth_end = rest.find(['/', ' ', '\t', '"', '\'']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            if authority[..at_pos].contains(':') {
                out.push_str("***");
                out.push_str(&authority[at_pos..]);
            } else {
                out.push_str(authority);
            }
        } else {
            out.push_str(authority);
        }
        rest = &rest[auth_end..];
    }
    out.push_str(rest);
    out
}

fn redact_bearer_tokens(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let needle = "bearer ";
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        let value_start = start + needle.len();
        out.push_str(&line[cursor..value_start]);
        let value_end = line[value_start..]
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\''))
            .map_or(line.len(), |offset| value_start + offset);
        if value_end > value_start {
            out.push_str("[REDACTED]");
        }
        cursor = value_end;
    }
    out.push_str(&line[cursor..]);
    out
}

fn redact_key_value_secrets(line: &str) -> String {
    const SECRET_KEYS: [&str; 7] = [
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "token",
        "authorization",
    ];
    let mut out = line.to_owned();
    for key in SECRET_KEYS {
        let mut search_from = 0;
        loop {
            let current_lower = out.to_ascii_lowercase();
            let Some(rel) = current_lower[search_from..].find(key) else {
                break;
            };
            let key_start = search_from + rel;
            let key_end = key_start + key.len();
            let before_ok = key_start == 0
                || !out[..key_start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            let sep_bytes = out[key_end..]
                .chars()
                .next()
                .filter(|c| matches!(c, '=' | ':'));
            if before_ok && sep_bytes.is_some() {
                let value_start = key_end + 1;
                let ws_len = out[value_start..]
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .map(char::len_utf8)
                    .sum::<usize>();
                let token_start = value_start + ws_len;
                let first_token_end = out[token_start..]
                    .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '&'))
                    .map_or(out.len(), |offset| token_start + offset);
                if key == "authorization"
                    && out[token_start..first_token_end].eq_ignore_ascii_case("bearer")
                {
                    search_from = first_token_end;
                    continue;
                }
                let token_end = if key == "authorization" {
                    out[token_start..]
                        .find([',', ';', '&', '\r', '\n'])
                        .map_or(out.len(), |offset| token_start + offset)
                } else {
                    first_token_end
                };
                if token_end > token_start && &out[token_start..token_end] != "[REDACTED]" {
                    out.replace_range(token_start..token_end, "[REDACTED]");
                    search_from = token_start + "[REDACTED]".len();
                    continue;
                }
            }
            search_from = key_end;
            if search_from >= out.len() {
                break;
            }
        }
    }
    out
}

/// Snapshot of local remote-development tool health for `native-vscode --status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteStatusReport {
    pub wsl_available: bool,
    pub wsl_summary: Option<String>,
    pub ssh_path: Option<String>,
    pub ssh_version: Option<String>,
    pub ssh_agent_status: String,
    pub docker_context: Option<String>,
    pub docker_daemon: String,
}

/// Renders the remote diagnostics health section appended to `--status`.
pub fn render_status_section(report: &RemoteStatusReport) -> String {
    let wsl_line = if report.wsl_available {
        match report.wsl_summary.as_deref() {
            Some(summary) if !summary.trim().is_empty() => format!("available ({summary})"),
            _ => "available".to_owned(),
        }
    } else {
        match report.wsl_summary.as_deref() {
            Some(summary) if !summary.trim().is_empty() => format!("unavailable ({summary})"),
            _ => "not found".to_owned(),
        }
    };

    let ssh_line = match (report.ssh_path.as_deref(), report.ssh_version.as_deref()) {
        (Some(path), Some(version)) if !version.trim().is_empty() => {
            format!("{version} ({path})")
        }
        (Some(path), _) => path.to_owned(),
        (None, Some(version)) if !version.trim().is_empty() => version.to_owned(),
        (None, _) => "not found".to_owned(),
    };

    let agent_line = if report.ssh_agent_status.trim().is_empty() {
        "unknown"
    } else {
        report.ssh_agent_status.trim()
    };

    let docker_line = match report.docker_context.as_deref() {
        Some(ctx) if !ctx.trim().is_empty() => {
            format!("context={ctx}, daemon={}", report.docker_daemon)
        }
        _ => format!("daemon={}", report.docker_daemon),
    };

    [
        "Remote diagnostics:".to_owned(),
        format!("  WSL:          {wsl_line}"),
        format!("  OpenSSH:      {ssh_line}"),
        format!("  SSH agent:    {agent_line}"),
        format!("  Docker:       {docker_line}"),
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_remote_error_kinds() {
        let cases = [
            (
                RemoteBackend::Ssh,
                "@@@@@@@@@@@@@@@@\nREMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.",
                RemoteErrorKind::HostKeyChanged,
            ),
            (
                RemoteBackend::Ssh,
                "git@example.com: Permission denied (publickey).",
                RemoteErrorKind::AuthFailed,
            ),
            (
                RemoteBackend::Docker,
                "Error response from daemon: mounts denied: path is not shared",
                RemoteErrorKind::MountPolicyBlocked,
            ),
            (
                RemoteBackend::Ssh,
                "node: /lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.28' not found",
                RemoteErrorKind::MissingGlibc,
            ),
            (
                RemoteBackend::DevContainer,
                "exec format error: unsupported architecture riscv64",
                RemoteErrorKind::UnsupportedArch,
            ),
            (
                RemoteBackend::Wsl,
                "wsl server probe timed out after 10s",
                RemoteErrorKind::Timeout,
            ),
            (
                RemoteBackend::Docker,
                "'docker.exe' is not recognized as an internal or external command",
                RemoteErrorKind::CliNotFound,
            ),
            (
                RemoteBackend::Docker,
                "Cannot connect to the Docker daemon at npipe:////./pipe/docker_engine",
                RemoteErrorKind::DaemonUnreachable,
            ),
            (
                RemoteBackend::Wsl,
                "something completely unexpected happened",
                RemoteErrorKind::Unknown,
            ),
        ];

        for (backend, raw, expected_kind) in cases {
            let diag = classify_remote_error(backend, raw);
            assert_eq!(diag.backend, backend, "backend mismatch for {raw}");
            assert_eq!(diag.kind, expected_kind, "kind mismatch for {raw}");
            assert!(!diag.summary.is_empty());
            assert!(!diag.remediation.is_empty());
        }
    }

    #[test]
    fn extract_stderr_tail_truncates_and_redacts() {
        let raw = "\
line1
line2
line3
connecting to https://alice:supersecret@example.com/repo
Authorization: Bearer sample-bearer-val-0001
password=my-pass token=tok_12345 api_key:key_999

";
        let tail = extract_stderr_tail(raw, 3);
        assert_eq!(tail.lines().count(), 3);
        assert!(!tail.contains("supersecret"));
        assert!(!tail.contains("sample-bearer-val-0001"));
        assert!(!tail.contains("my-pass"));
        assert!(!tail.contains("tok_12345"));
        assert!(!tail.contains("key_999"));
        assert!(tail.contains("https://***@example.com/repo"));
        assert!(tail.contains("Bearer [REDACTED]"));
        assert!(tail.contains("password=[REDACTED]"));
        assert!(tail.contains("token=[REDACTED]"));
        assert!(tail.contains("api_key:[REDACTED]"));
        assert_eq!(extract_stderr_tail(raw, 0), "");
    }

    #[test]
    fn extract_stderr_tail_handles_utf8_line_truncation() {
        let long = "é".repeat(300);
        let tail = extract_stderr_tail(&long, 2);
        assert!(tail.ends_with("..."));
        assert_eq!(tail.chars().count(), MAX_LINE_CHARS + 3);
    }

    #[test]
    fn format_user_message_includes_code_remediation_and_details() {
        let diag =
            classify_remote_error(RemoteBackend::Docker, "Cannot connect to the Docker daemon");
        let msg = diag.format_user_message();
        assert!(msg.contains("[Docker / daemon-unreachable]"));
        assert!(msg.contains("Remediation:"));
        assert!(msg.contains("Details:\nCannot connect to the Docker daemon"));

        let empty = RemoteDiagnostic {
            backend: RemoteBackend::Ssh,
            kind: RemoteErrorKind::Unknown,
            summary: "Failed.".to_owned(),
            stderr_tail: String::new(),
            remediation: "Retry.".to_owned(),
        };
        assert!(!empty.format_user_message().contains("Details:"));
    }

    #[test]
    fn render_status_section_formats_full_and_missing_reports() {
        let full = RemoteStatusReport {
            wsl_available: true,
            wsl_summary: Some("default: Ubuntu-24.04, WSL 2.3.26".to_owned()),
            ssh_path: Some(r"C:\Windows\System32\OpenSSH\ssh.exe".to_owned()),
            ssh_version: Some("OpenSSH_for_Windows_9.5p1".to_owned()),
            ssh_agent_status: "running (2 keys)".to_owned(),
            docker_context: Some("desktop-linux".to_owned()),
            docker_daemon: "reachable (Server 27.5.1)".to_owned(),
        };
        let rendered = render_status_section(&full);
        assert!(rendered.contains("Remote diagnostics:"));
        assert!(rendered.contains("WSL:          available (default: Ubuntu-24.04, WSL 2.3.26)"));
        assert!(rendered.contains(
            r"OpenSSH:      OpenSSH_for_Windows_9.5p1 (C:\Windows\System32\OpenSSH\ssh.exe)"
        ));
        assert!(rendered.contains("SSH agent:    running (2 keys)"));
        assert!(rendered
            .contains("Docker:       context=desktop-linux, daemon=reachable (Server 27.5.1)"));

        let missing = RemoteStatusReport {
            wsl_available: false,
            wsl_summary: None,
            ssh_path: None,
            ssh_version: None,
            ssh_agent_status: String::new(),
            docker_context: None,
            docker_daemon: "not installed".to_owned(),
        };
        let rendered_missing = render_status_section(&missing);
        assert!(rendered_missing.contains("WSL:          not found"));
        assert!(rendered_missing.contains("OpenSSH:      not found"));
        assert!(rendered_missing.contains("SSH agent:    unknown"));
        assert!(rendered_missing.contains("Docker:       daemon=not installed"));
    }
}
