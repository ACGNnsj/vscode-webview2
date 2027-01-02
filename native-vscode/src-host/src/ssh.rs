//! Windows OpenSSH remote backend: launches a Linux `code-server` over
//! `ssh.exe`, forwards its loopback port to the host, and proxies Workbench
//! traffic through the shared `remote_proxy`.

use crate::{
    remote_proxy,
    remote_server::{LinuxArch, LinuxServerCache},
};
use rand::RngCore;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Notify,
};

const START_TIMEOUT: Duration = Duration::from_secs(45);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const STARTER_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const STARTER_ABORT_TIMEOUT: Duration = Duration::from_secs(3);
const LISTEN_PREFIX: &str = "Extension host agent listening on ";
/// Environment marker passed to `native-vscode.exe` when OpenSSH invokes it as
/// `SSH_ASKPASS` for host-key confirmation, passwords, or passphrases.
pub const ASKPASS_MODE_ENV: &str = "NATIVE_VSCODE_SSH_ASKPASS_MODE";
/// Forces legacy non-interactive `BatchMode=yes` for all SSH calls when `1`.
pub const BATCH_MODE_ENV: &str = "VSCODE_SSH_BATCH_MODE";
const COMMON_SSH_ARGS: &[&str] = &[
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ExitOnForwardFailure=yes",
];
const INTERACTIVE_SSH_ARGS: &[&str] = &[
    "-T",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ExitOnForwardFailure=yes",
    "-o",
    "NumberOfPasswordPrompts=3",
];
/// OpenSSH uses the first occurrence of a `-o` option, so the tunnel's
/// keepalive values live here (ahead of `COMMON_SSH_ARGS` in the argument
/// list) rather than being appended behind defaults. 10s x 2 detects a dead
/// tunnel within ~20s instead of 90s.
const TUNNEL_SSH_ARGS: &[&str] = &[
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=2",
];
const BACKOFF_SECS: &[u64] = &[1, 2, 4, 8, 15];
/// After this many failed recovery rounds the supervisor exits so the next
/// page load surfaces the SSH failure instead of serving 503 forever.
const MAX_RECOVERY_ATTEMPTS: usize = 12;

/// Accepts `host`, `user@host`, `host:port` or `~/.ssh/config` aliases.
/// Rejects option injection, whitespace and shell metacharacters.
pub fn validate_ssh_host(host: &str) -> Result<(), String> {
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('-')
        || !host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']')
        })
    {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    let (user, endpoint) = match host.rsplit_once('@') {
        Some((user, endpoint)) => {
            if user.is_empty()
                || !user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(format!("invalid SSH user: {host:?}"));
            }
            (true, endpoint)
        }
        None => (false, host),
    };
    let _ = user;
    if endpoint.is_empty() || endpoint.starts_with('-') {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    if endpoint.contains(['[', ']']) {
        // Accept `[hex:...]` or `[hex:...]:port`; reject any other bracket use.
        let (bracketed, port) = match endpoint.rsplit_once("]:") {
            Some((bracketed, port)) => (bracketed, Some(port)),
            None if endpoint.ends_with(']') => (endpoint, None),
            None => return Err(format!("invalid SSH IPv6 host: {host:?}")),
        };
        let inner = if port.is_some() {
            bracketed.strip_prefix('[')
        } else {
            bracketed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
        };
        let Some(inner) = inner else {
            return Err(format!("invalid SSH IPv6 host: {host:?}"));
        };
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return Err(format!("invalid SSH IPv6 host: {host:?}"));
        }
        if let Some(port) = port {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("invalid SSH port: {host:?}"))?;
            if port == 0 {
                return Err(format!("invalid SSH port: {host:?}"));
            }
        }
        return Ok(());
    }
    let (hostname, port) = match endpoint.rsplit_once(':') {
        Some((hostname, port)) => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("invalid SSH port: {host:?}"))?;
            if port == 0 {
                return Err(format!("invalid SSH port: {host:?}"));
            }
            (hostname, true)
        }
        None => (endpoint, false),
    };
    let _ = port;
    if hostname.is_empty() || hostname.starts_with('-') || hostname.ends_with('.') {
        return Err(format!("invalid SSH host: {host:?}"));
    }
    Ok(())
}

const MAX_SSH_INCLUDE_DEPTH: usize = 8;

trait SshConfigSource {
    fn read_to_string(&self, path: &Path) -> Option<String>;
    fn list_dir(&self, dir: &Path) -> Vec<PathBuf>;
    fn canonical_key(&self, path: &Path) -> PathBuf {
        path.to_path_buf()
    }
}

struct FsSshConfigSource;

impl SshConfigSource for FsSshConfigSource {
    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn list_dir(&self, dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        paths
    }

    fn canonical_key(&self, path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Host aliases declared in `%USERPROFILE%\.ssh\config` (including `Include`
/// files), order-preserving and deduplicated, ignoring comments and wildcard
/// patterns.
pub fn list_config_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os("USERPROFILE") else {
        return Vec::new();
    };
    let home = PathBuf::from(home);
    let ssh_dir = home.join(".ssh");
    let config = ssh_dir.join("config");
    collect_config_hosts(&FsSshConfigSource, &config, &ssh_dir, &home)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHostEntry {
    pub host_name: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub proxy_jump: Option<String>,
}

fn validate_ssh_alias(alias: &str) -> Result<(), String> {
    if alias.is_empty()
        || alias.starts_with('-')
        || alias.len() > 128
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid SSH host alias".to_owned());
    }
    Ok(())
}

fn validate_ssh_config_value(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty()
        || val.len() > 512
        || val
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\'')
    {
        return Err(format!("invalid {label}"));
    }
    Ok(())
}

pub fn parse_add_host_command(input: &str) -> Result<SshHostEntry, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("SSH connection command cannot be empty".to_owned());
    }
    if trimmed
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\'')
    {
        return Err("SSH connection command contains invalid characters".to_owned());
    }
    let mut tokens = trimmed.split_whitespace().peekable();
    if tokens.peek().is_some_and(|t| t.eq_ignore_ascii_case("ssh")) {
        tokens.next();
    }
    let mut user: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut identity_file: Option<String> = None;
    let mut proxy_jump: Option<String> = None;
    let mut target: Option<String> = None;

    while let Some(tok) = tokens.next() {
        match tok {
            "-p" => {
                let raw = tokens
                    .next()
                    .ok_or_else(|| "missing port after -p".to_owned())?;
                let parsed = raw
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| "invalid SSH port".to_owned())?;
                port = Some(parsed);
            }
            "-i" => {
                let raw = tokens
                    .next()
                    .ok_or_else(|| "missing path after -i".to_owned())?;
                validate_ssh_config_value(raw, "IdentityFile")?;
                identity_file = Some(raw.to_owned());
            }
            "-J" => {
                let raw = tokens
                    .next()
                    .ok_or_else(|| "missing jump host after -J".to_owned())?;
                validate_ssh_host(raw)?;
                proxy_jump = Some(raw.to_owned());
            }
            "-l" => {
                let raw = tokens
                    .next()
                    .ok_or_else(|| "missing user after -l".to_owned())?;
                validate_ssh_config_value(raw, "User")?;
                if raw.contains(char::is_whitespace) || raw.starts_with('-') {
                    return Err("invalid SSH user".to_owned());
                }
                user = Some(raw.to_owned());
            }
            "-A" | "-4" | "-6" | "-T" | "-t" => {}
            _ if tok.starts_with('-') => {
                return Err(format!("unsupported SSH flag: {tok}"));
            }
            _ => {
                if target.is_some() {
                    return Err("unexpected extra argument in SSH command".to_owned());
                }
                target = Some(tok.to_owned());
            }
        }
    }

    let raw_target = target.ok_or_else(|| "missing SSH host".to_owned())?;
    validate_ssh_host(&raw_target)?;
    let (target_user, host_part) = match raw_target.split_once('@') {
        Some((u, h)) => (Some(u.to_owned()), h),
        None => (None, raw_target.as_str()),
    };
    if user.is_none() {
        user = target_user;
    }
    if host_part.is_empty() {
        return Err("missing SSH hostname".to_owned());
    }
    Ok(SshHostEntry {
        host_name: host_part.to_owned(),
        user,
        port,
        identity_file,
        proxy_jump,
    })
}

pub fn format_ssh_config_block(entry: &SshHostEntry, alias: &str) -> String {
    let mut lines = vec![
        format!("Host {alias}"),
        format!("    HostName {}", entry.host_name),
    ];
    if let Some(ref u) = entry.user {
        lines.push(format!("    User {u}"));
    }
    if let Some(p) = entry.port {
        lines.push(format!("    Port {p}"));
    }
    if let Some(ref id) = entry.identity_file {
        lines.push(format!("    IdentityFile {id}"));
    }
    if let Some(ref jump) = entry.proxy_jump {
        lines.push(format!("    ProxyJump {jump}"));
    }
    lines.join("\n") + "\n"
}

fn ssh_config_has_alias(existing: &str, alias: &str) -> bool {
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("host") && parts.any(|pat| pat.eq_ignore_ascii_case(alias))
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

pub fn append_ssh_config_entry(
    config_path: &Path,
    entry: &SshHostEntry,
    alias: &str,
) -> Result<String, String> {
    validate_ssh_alias(alias)?;
    let parent = config_path
        .parent()
        .ok_or_else(|| "invalid ~/.ssh/config path".to_owned())?;
    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if is_reparse_point(&meta) || !meta.is_dir() {
                return Err("~/.ssh is not a regular directory".to_owned());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent).map_err(|e| format!("create ~/.ssh directory: {e}"))?;
        }
        Err(err) => return Err(format!("inspect ~/.ssh directory: {err}")),
    }

    let existing = match std::fs::symlink_metadata(config_path) {
        Ok(meta) => {
            if is_reparse_point(&meta) || !meta.is_file() {
                return Err("~/.ssh/config is not a regular file".to_owned());
            }
            if meta.len() > 512 * 1024 {
                return Err("~/.ssh/config exceeds 512 KiB size limit".to_owned());
            }
            std::fs::read_to_string(config_path).map_err(|e| format!("read ~/.ssh/config: {e}"))?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("inspect ~/.ssh/config: {err}")),
    };

    if ssh_config_has_alias(&existing, alias) {
        return Err(format!(
            "SSH host '{alias}' already exists in ~/.ssh/config"
        ));
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(config_path)
        .map_err(|e| format!("open ~/.ssh/config for append: {e}"))?;
    use std::io::Write;
    let prefix =
        if existing.is_empty() || existing.ends_with("\n\n") || existing.ends_with("\r\n\r\n") {
            ""
        } else if existing.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
    let block = format_ssh_config_block(entry, alias);
    file.write_all(prefix.as_bytes())
        .and_then(|()| file.write_all(block.as_bytes()))
        .map_err(|e| format!("write ~/.ssh/config: {e}"))?;
    Ok(alias.to_owned())
}

pub fn add_config_host_from_command(command: &str, alias: Option<&str>) -> Result<String, String> {
    let entry = parse_add_host_command(command)?;
    let chosen_alias = alias.unwrap_or(&entry.host_name);
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "USERPROFILE/HOME is not set".to_owned())?;
    let config_path = PathBuf::from(home).join(".ssh").join("config");
    append_ssh_config_entry(&config_path, &entry, chosen_alias)
}

fn remove_ssh_config_host_text(content: &str, alias: &str) -> Result<String, String> {
    let mut out_lines: Vec<String> = Vec::new();
    let mut skipping_block = false;
    let mut found = false;

    for raw_line in content.lines() {
        let stripped = strip_ssh_comment(raw_line).trim();
        let directive = stripped.split_once(|c: char| c.is_whitespace() || c == '=');
        if let Some((keyword, rest)) = directive {
            if keyword.eq_ignore_ascii_case("host") {
                let tokens: Vec<&str> = rest
                    .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
                    .split_whitespace()
                    .collect();
                if tokens.contains(&alias) {
                    found = true;
                    let remaining: Vec<&str> =
                        tokens.into_iter().filter(|tok| *tok != alias).collect();
                    if remaining.is_empty() {
                        skipping_block = true;
                        continue;
                    }
                    skipping_block = false;
                    out_lines.push(format!("Host {}", remaining.join(" ")));
                    continue;
                }
                skipping_block = false;
            } else if keyword.eq_ignore_ascii_case("match") {
                skipping_block = false;
            }
        }
        if !skipping_block {
            out_lines.push(raw_line.to_owned());
        }
    }

    if !found {
        return Err(format!(
            "SSH host '{alias}' not found in ~/.ssh/config (it may be defined in an Included file)"
        ));
    }

    let mut collapsed: Vec<String> = Vec::with_capacity(out_lines.len());
    let mut prev_blank = false;
    for line in out_lines {
        let blank = line.trim().is_empty();
        if blank && (prev_blank || collapsed.is_empty()) {
            continue;
        }
        prev_blank = blank;
        collapsed.push(line);
    }
    while collapsed.last().is_some_and(|l| l.trim().is_empty()) {
        collapsed.pop();
    }
    if collapsed.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{}\n", collapsed.join("\n")))
    }
}

fn remove_ssh_config_entry(config_path: &Path, alias: &str) -> Result<String, String> {
    validate_ssh_host(alias)?;
    let parent = config_path
        .parent()
        .ok_or_else(|| "invalid ~/.ssh/config path".to_owned())?;
    let parent_meta =
        std::fs::symlink_metadata(parent).map_err(|e| format!("inspect ~/.ssh directory: {e}"))?;
    if is_reparse_point(&parent_meta) || !parent_meta.is_dir() {
        return Err("~/.ssh is not a regular directory".to_owned());
    }
    let meta = std::fs::symlink_metadata(config_path)
        .map_err(|e| format!("inspect ~/.ssh/config: {e}"))?;
    if is_reparse_point(&meta) || !meta.is_file() {
        return Err("~/.ssh/config is not a regular file".to_owned());
    }
    if meta.len() > 512 * 1024 {
        return Err("~/.ssh/config exceeds 512 KiB size limit".to_owned());
    }
    let existing =
        std::fs::read_to_string(config_path).map_err(|e| format!("read ~/.ssh/config: {e}"))?;
    let updated = remove_ssh_config_host_text(&existing, alias)?;
    std::fs::write(config_path, updated.as_bytes())
        .map_err(|e| format!("write ~/.ssh/config: {e}"))?;
    Ok(alias.to_owned())
}

pub fn remove_config_host(alias: &str) -> Result<String, String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "USERPROFILE/HOME is not set".to_owned())?;
    let config_path = PathBuf::from(home).join(".ssh").join("config");
    remove_ssh_config_entry(&config_path, alias)
}

fn read_ssh_public_key_from_dir(ssh_dir: &Path) -> Result<(String, String), String> {
    const CANDIDATES: &[&str] = &["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"];
    const VALID_PREFIXES: &[&str] = &["ssh-", "ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-"];

    let dir_meta = match std::fs::symlink_metadata(ssh_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("No SSH public key found in ~/.ssh (directory does not exist)".to_owned());
        }
        Err(e) => return Err(format!("inspect ~/.ssh directory: {e}")),
    };
    if is_reparse_point(&dir_meta) || !dir_meta.is_dir() {
        return Err("~/.ssh is not a regular directory".to_owned());
    }

    for name in CANDIDATES {
        let path = ssh_dir.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&meta) || !meta.is_file() || meta.len() > 16 * 1024 {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && VALID_PREFIXES
                    .iter()
                    .any(|prefix| trimmed.starts_with(prefix))
            {
                return Ok(((*name).to_owned(), trimmed.to_owned()));
            }
        }
    }
    Err(
        "No SSH public key found in ~/.ssh (checked id_ed25519.pub, id_ecdsa.pub, id_rsa.pub)"
            .to_owned(),
    )
}

pub fn read_default_ssh_public_key() -> Result<(String, String), String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "USERPROFILE/HOME is not set".to_owned())?;
    read_ssh_public_key_from_dir(&PathBuf::from(home).join(".ssh"))
}

fn collect_config_hosts(
    source: &impl SshConfigSource,
    config_path: &Path,
    ssh_dir: &Path,
    home_dir: &Path,
) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut visited = HashSet::new();
    collect_config_hosts_inner(
        source,
        config_path,
        ssh_dir,
        home_dir,
        0,
        &mut visited,
        &mut hosts,
    );
    hosts
}

fn collect_config_hosts_inner(
    source: &impl SshConfigSource,
    config_path: &Path,
    ssh_dir: &Path,
    home_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    hosts: &mut Vec<String>,
) {
    if depth > MAX_SSH_INCLUDE_DEPTH {
        return;
    }
    let key = source.canonical_key(config_path);
    if !visited.insert(key) {
        return;
    }
    let Some(text) = source.read_to_string(config_path) else {
        return;
    };
    for line in text.lines() {
        let line = strip_ssh_comment(line).trim();
        // ssh_config keywords are case-insensitive and accept whitespace or
        // `=` as the separator (`Host dev`, `host=dev`, `HOST = dev`).
        let Some((keyword, rest)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        if keyword.eq_ignore_ascii_case("host") {
            push_host_aliases(rest, hosts);
        } else if keyword.eq_ignore_ascii_case("include") {
            for pattern in split_ssh_tokens(rest) {
                for path in expand_ssh_include(source, &pattern, ssh_dir, home_dir) {
                    collect_config_hosts_inner(
                        source,
                        &path,
                        ssh_dir,
                        home_dir,
                        depth + 1,
                        visited,
                        hosts,
                    );
                }
            }
        }
    }
}

fn push_host_aliases(rest: &str, hosts: &mut Vec<String>) {
    for alias in rest.split_whitespace() {
        if alias.contains(['*', '?', '!']) || validate_ssh_host(alias).is_err() {
            continue;
        }
        if !hosts.iter().any(|existing| existing == alias) {
            hosts.push(alias.to_owned());
        }
    }
}

fn strip_ssh_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_ssh_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn expand_ssh_include(
    source: &impl SshConfigSource,
    pattern: &str,
    ssh_dir: &Path,
    home_dir: &Path,
) -> Vec<PathBuf> {
    let resolved = if let Some(rest) = pattern
        .strip_prefix("~/")
        .or_else(|| pattern.strip_prefix("~\\"))
    {
        home_dir.join(rest)
    } else {
        let raw = Path::new(pattern);
        if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            // OpenSSH resolves relative Include patterns against ~/.ssh.
            ssh_dir.join(raw)
        }
    };
    let Some(file_name) = resolved.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    if !file_name.contains(['*', '?']) {
        return vec![resolved];
    }
    let Some(parent) = resolved.parent() else {
        return Vec::new();
    };
    source
        .list_dir(parent)
        .into_iter()
        .filter(|candidate| {
            candidate
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| glob_match(file_name, name))
        })
        .collect()
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(star_pi) = star {
            pi = star_pi + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
fn parse_config_hosts(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in text.lines() {
        let line = strip_ssh_comment(line).trim();
        let Some((keyword, rest)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("host") {
            let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
            push_host_aliases(rest, &mut hosts);
        }
    }
    hosts
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshHosts {
    pub host: String,
    pub folder: Option<String>,
    pub workspace: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MalformedSshQuery;

/// Parses `?ssh=<host>&sshKey=<key>&sshFolder=|sshWorkspace=<path>`.
pub fn ssh_query_full(query: &str) -> Result<Option<SshHosts>, MalformedSshQuery> {
    let mut host = None;
    let mut folder = None;
    let mut workspace = None;
    let mut has_ssh_param = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            if matches!(pair, "ssh" | "sshKey" | "sshFolder" | "sshWorkspace") {
                return Err(MalformedSshQuery);
            }
            continue;
        };
        if !matches!(key, "ssh" | "sshKey" | "sshFolder" | "sshWorkspace") {
            continue;
        }
        has_ssh_param = true;
        let decoded = percent_decode(value).ok_or(MalformedSshQuery)?;
        match key {
            "ssh" if host.is_none() => host = Some(decoded),
            "sshFolder" if folder.is_none() => folder = Some(decoded),
            "sshWorkspace" if workspace.is_none() => workspace = Some(decoded),
            _ => {}
        }
    }
    if !has_ssh_param {
        return Ok(None);
    }
    Ok(Some(SshHosts {
        host: host.ok_or(MalformedSshQuery)?,
        folder,
        workspace,
    }))
}

pub fn ssh_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    ssh_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.host, target.folder))
}

pub fn ssh_workspace_target(url: &str) -> Option<(String, Option<String>)> {
    let query = url.split_once('?')?.1.split('#').next()?;
    ssh_query_full(query)
        .ok()
        .flatten()
        .map(|target| (target.host, target.workspace))
}

pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value)).flatten()
    })
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Resolves `ssh.exe` preferring `%SystemRoot%\System32\OpenSSH\ssh.exe` and
/// falling back to `PATH` entries in order, skipping empty segments so a
/// CWD-relative `ssh.exe` is never selected.
fn resolve_ssh_executable(
    system_root: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(root) = system_root {
        let candidate = root.join("System32/OpenSSH/ssh.exe");
        if exists(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(raw_path) = path_var {
        for dir in std::env::split_paths(raw_path) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("ssh.exe");
            if exists(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolves the absolute Windows OpenSSH client, never a CWD-relative `ssh.exe`.
fn ssh_exe() -> Result<PathBuf, String> {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    resolve_ssh_executable(root.as_deref(), path_var.as_deref(), |p| p.is_file()).ok_or_else(
        || {
            if let Some(root) = root {
                let default_exe = root.join("System32/OpenSSH/ssh.exe");
                format!(
                    "Windows OpenSSH client not found at {} or in PATH",
                    default_exe.display()
                )
            } else {
                "SystemRoot is not set and ssh.exe was not found in PATH".to_owned()
            }
        },
    )
}

/// Splits a validated `host`, `user@host`, `host:port`, `[ipv6]` or
/// `user@[ipv6]:port` into an OpenSSH destination and optional `-p` port.
/// OpenSSH rejects brackets in the destination and does not parse `host:port`.
fn split_host_port(host: &str) -> (String, Option<String>) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((inner, port)) = rest.split_once("]:") {
            return (inner.to_owned(), Some(port.to_owned()));
        }
        if let Some(inner) = rest.strip_suffix(']') {
            return (inner.to_owned(), None);
        }
    }
    if let Some((user, rest)) = host.split_once('@') {
        if let Some(ipv6) = rest.strip_prefix('[') {
            if let Some((inner, port)) = ipv6.split_once("]:") {
                return (format!("{user}@{inner}"), Some(port.to_owned()));
            }
            if let Some(inner) = ipv6.strip_suffix(']') {
                return (format!("{user}@{inner}"), None);
            }
        }
        if let Some((hostname, port)) = rest.rsplit_once(':') {
            if !hostname.contains(':') {
                return (format!("{user}@{hostname}"), Some(port.to_owned()));
            }
        }
        return (host.to_owned(), None);
    }
    if let Some((hostname, port)) = host.rsplit_once(':') {
        if !hostname.contains(':') {
            return (hostname.to_owned(), Some(port.to_owned()));
        }
    }
    (host.to_owned(), None)
}

/// Quotes one argument for a POSIX login shell: OpenSSH space-joins remote
/// argv and the login shell re-parses it, so scripts must be one quoted word.
fn posix_quote(script: &str) -> String {
    format!("'{}'", script.replace('\'', "'\\''"))
}

/// Local ssh client options come before `--`; remote command arguments come
/// after `-- <host>` so `-c` is never parsed as an OpenSSH cipher option.
fn build_ssh_command(
    exe: &Path,
    host: &str,
    base_args: &[&str],
    client_args: &[&str],
    remote_args: &[&str],
) -> std::process::Command {
    let (dest, port) = split_host_port(host);
    let mut cmd = std::process::Command::new(exe);
    cmd.args(base_args);
    if !remote_args.is_empty() {
        // Only suppress config-file forwards for remote exec commands; the
        // tunnel's explicit -L must survive.
        cmd.args(["-o", "ClearAllForwardings=yes"]);
    }
    if let Some(port) = port {
        cmd.arg("-p").arg(port);
    }
    cmd.args(client_args);
    cmd.arg("--").arg(dest);
    cmd.args(remote_args);
    cmd
}

fn ssh_command(
    exe: &Path,
    host: &str,
    client_args: &[&str],
    remote_args: &[&str],
) -> std::process::Command {
    build_ssh_command(exe, host, COMMON_SSH_ARGS, client_args, remote_args)
}

fn ssh_command_for_mode(
    exe: &Path,
    host: &str,
    client_args: &[&str],
    remote_args: &[&str],
    interactive: bool,
) -> std::process::Command {
    if interactive {
        ssh_interactive_command(exe, host, client_args, remote_args)
    } else {
        ssh_command(exe, host, client_args, remote_args)
    }
}

/// Interactive variant used for user-initiated SSH connections and port
/// forwards: wires `SSH_ASKPASS` back to this executable so OpenSSH can prompt
/// for first-time host keys, passwords, passphrases, or 2FA codes.
fn ssh_interactive_command(
    exe: &Path,
    host: &str,
    client_args: &[&str],
    remote_args: &[&str],
) -> std::process::Command {
    let force_batch = std::env::var(BATCH_MODE_ENV)
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if force_batch {
        return ssh_command(exe, host, client_args, remote_args);
    }
    let Ok(askpass_exe) = std::env::current_exe() else {
        return ssh_command(exe, host, client_args, remote_args);
    };
    let mut cmd = build_ssh_command(exe, host, INTERACTIVE_SSH_ARGS, client_args, remote_args);
    cmd.env("SSH_ASKPASS", askpass_exe)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("DISPLAY", "native-vscode")
        .env(ASKPASS_MODE_ENV, "1");
    cmd
}

/// Classifies an OpenSSH `SSH_ASKPASS` prompt as a host-key yes/no confirmation
/// versus a secret/text input prompt.
pub(crate) fn is_host_key_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("(yes/no") || lower.contains("continue connecting")
}

/// Handles `SSH_ASKPASS` invocations when OpenSSH spawns `native-vscode.exe`
/// with `NATIVE_VSCODE_SSH_ASKPASS_MODE=1`.
pub fn run_askpass_helper(
    args: &[std::ffi::OsString],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let prompt = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = if prompt.trim().is_empty() {
        "SSH authentication required:".to_owned()
    } else {
        prompt
    };
    if is_host_key_prompt(&prompt) {
        if confirm_host_key(&prompt) {
            println!("yes");
            return Ok(());
        }
        std::process::exit(1);
    }
    if let Some(secret) = prompt_secret_input(&prompt) {
        println!("{secret}");
        return Ok(());
    }
    std::process::exit(1);
}

#[cfg(windows)]
fn confirm_host_key(prompt: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    };
    let text: Vec<u16> = prompt.encode_utf16().chain(std::iter::once(0)).collect();
    let title: Vec<u16> = "native-vscode — SSH Host Key Verification"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both UTF-16 buffers are NUL-terminated and live across the call.
    let answer = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}

#[cfg(not(windows))]
fn confirm_host_key(_prompt: &str) -> bool {
    false
}

const IDC_PROMPT_LABEL: u16 = 1001;
const IDC_PASSWORD_EDIT: u16 = 1002;
const DLG_IDOK: u16 = 1;
const DLG_IDCANCEL: u16 = 2;

/// Builds a 4-byte-aligned in-memory Win32 `DLGTEMPLATE` + `DLGITEMTEMPLATE`
/// buffer for a modal password prompt dialog containing:
/// 1. Static prompt label (`IDC_PROMPT_LABEL`)
/// 2. Masked password edit box (`IDC_PASSWORD_EDIT`, first `WS_TABSTOP`)
/// 3. Default OK button (`IDOK`)
/// 4. Cancel button (`IDCANCEL`)
fn build_password_dialog_template(title: &str, prompt: &str) -> Vec<u8> {
    const DS_SETFONT: u32 = 0x0040;
    const DS_MODALFRAME: u32 = 0x0080;
    const DS_CENTER: u32 = 0x0800;
    const WS_POPUP: u32 = 0x8000_0000;
    const WS_CAPTION: u32 = 0x00C0_0000;
    const WS_SYSMENU: u32 = 0x0008_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_CHILD: u32 = 0x4000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_BORDER: u32 = 0x0080_0000;
    const WS_TABSTOP: u32 = 0x0001_0000;
    const SS_LEFT: u32 = 0x0000;
    const ES_PASSWORD: u32 = 0x0020;
    const ES_AUTOHSCROLL: u32 = 0x0080;
    const BS_PUSHBUTTON: u32 = 0x0000;
    const BS_DEFPUSHBUTTON: u32 = 0x0001;
    const CLASS_BUTTON: u16 = 0x0080;
    const CLASS_EDIT: u16 = 0x0081;
    const CLASS_STATIC: u16 = 0x0082;

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_i16(buf: &mut Vec<u8>, v: i16) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_utf16_nul(buf: &mut Vec<u8>, s: &str) {
        for unit in s.encode_utf16() {
            push_u16(buf, unit);
        }
        push_u16(buf, 0);
    }
    fn align4(buf: &mut Vec<u8>) {
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn push_item(
        buf: &mut Vec<u8>,
        style: u32,
        x: i16,
        y: i16,
        cx: i16,
        cy: i16,
        id: u16,
        class_atom: u16,
        text: &str,
    ) {
        align4(buf);
        push_u32(buf, style);
        push_u32(buf, 0); // dwExtendedStyle
        push_i16(buf, x);
        push_i16(buf, y);
        push_i16(buf, cx);
        push_i16(buf, cy);
        push_u16(buf, id);
        push_u16(buf, 0xFFFF); // predefined atom marker
        push_u16(buf, class_atom);
        push_utf16_nul(buf, text);
        push_u16(buf, 0); // extra creation data byte count
    }

    let mut buf = Vec::with_capacity(256);
    let dlg_style = DS_MODALFRAME | DS_CENTER | DS_SETFONT | WS_POPUP | WS_CAPTION | WS_SYSMENU;
    push_u32(&mut buf, dlg_style);
    push_u32(&mut buf, WS_EX_TOPMOST);
    push_u16(&mut buf, 4); // cdit: 4 controls
    push_i16(&mut buf, 0); // x
    push_i16(&mut buf, 0); // y
    push_i16(&mut buf, 240); // cx
    push_i16(&mut buf, 90); // cy
    push_u16(&mut buf, 0); // menu
    push_u16(&mut buf, 0); // windowClass (default dialog)
    push_utf16_nul(&mut buf, title);
    push_u16(&mut buf, 9); // font point size (DS_SETFONT)
    push_utf16_nul(&mut buf, "Segoe UI");

    push_item(
        &mut buf,
        WS_CHILD | WS_VISIBLE | SS_LEFT,
        10,
        10,
        220,
        28,
        IDC_PROMPT_LABEL,
        CLASS_STATIC,
        prompt,
    );
    push_item(
        &mut buf,
        WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_PASSWORD | ES_AUTOHSCROLL,
        10,
        42,
        220,
        14,
        IDC_PASSWORD_EDIT,
        CLASS_EDIT,
        "",
    );
    push_item(
        &mut buf,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON,
        124,
        64,
        50,
        14,
        DLG_IDOK,
        CLASS_BUTTON,
        "OK",
    );
    push_item(
        &mut buf,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        180,
        64,
        50,
        14,
        DLG_IDCANCEL,
        CLASS_BUTTON,
        "Cancel",
    );
    buf
}

#[cfg(windows)]
fn prompt_secret_input(prompt: &str) -> Option<String> {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        DialogBoxIndirectParamW, EndDialog, GetDlgItemTextW, GetWindowLongPtrW, SetWindowLongPtrW,
        DLGTEMPLATE, GWLP_USERDATA, IDCANCEL, IDOK, WM_COMMAND, WM_INITDIALOG,
    };

    struct DialogState {
        result: Option<String>,
    }

    unsafe extern "system" fn dialog_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> isize {
        match msg {
            WM_INITDIALOG => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, lparam.0);
                // Return TRUE so Win32 focuses the first WS_TABSTOP control (IDC_PASSWORD_EDIT).
                1
            }
            WM_COMMAND => {
                let cmd_id = (wparam.0 & 0xffff) as i32;
                if cmd_id == IDOK.0 {
                    let mut buf = [0u16; 1024];
                    let len = GetDlgItemTextW(hwnd, IDC_PASSWORD_EDIT as i32, &mut buf) as usize;
                    let secret = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
                    for unit in &mut buf {
                        std::ptr::write_volatile(unit, 0);
                    }
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogState;
                    if !ptr.is_null() {
                        (*ptr).result = Some(secret);
                    }
                    let _ = EndDialog(hwnd, IDOK.0 as isize);
                    return 1;
                }
                if cmd_id == IDCANCEL.0 {
                    let _ = EndDialog(hwnd, IDCANCEL.0 as isize);
                    return 1;
                }
                0
            }
            _ => 0,
        }
    }

    let tpl = build_password_dialog_template("native-vscode — SSH Authentication", prompt);
    let mut state = DialogState { result: None };
    // SAFETY: `tpl` is a valid in-memory DLGTEMPLATE and both `tpl` and `state`
    // outlive the synchronous `DialogBoxIndirectParamW` modal loop.
    let rc = unsafe {
        DialogBoxIndirectParamW(
            None,
            tpl.as_ptr().cast::<DLGTEMPLATE>(),
            None,
            Some(dialog_proc),
            LPARAM((&mut state as *mut DialogState) as isize),
        )
    };
    if rc == IDOK.0 as isize {
        state.result
    } else {
        None
    }
}

#[cfg(not(windows))]
fn prompt_secret_input(_prompt: &str) -> Option<String> {
    None
}

fn hide_window(cmd: &mut Command) {
    remote_proxy::hide_window_tokio(cmd);
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshEndpoint {
    pub host: String,
    pub proxy_port: u16,
    pub signing_key: String,
}

impl SshEndpoint {
    pub fn proxy_authority(&self) -> String {
        format!("localhost:{}", self.proxy_port)
    }
}

struct SshSession {
    endpoint: SshEndpoint,
    /// The live tunnel's local port, or 0 while reconnecting. The proxy reads
    /// it on every request so `endpoint.proxy_port` never changes.
    #[allow(dead_code)] // held to keep the Arc shared with the proxy and supervisor
    upstream_port: Arc<AtomicU16>,
    proxy_task: tokio::task::JoinHandle<()>,
    /// Owns the current `tunnel_child` and self-heals it on disconnect.
    supervisor_task: tokio::task::JoinHandle<()>,
    /// Woken by the proxy on upstream failures.
    #[allow(dead_code)] // held to keep the Notify shared with the proxy and supervisor
    reconnect_now: Arc<Notify>,
    /// Detached remote server identity, used to stop it when the session ends.
    exe: PathBuf,
    host: String,
    /// Current detached server identity, shared with the supervisor so a
    /// level-2 restart is stopped when the session is eventually dropped.
    token_name: Arc<Mutex<String>>,
    /// Remote code-server port so port auto-detection excludes it.
    remote_server_port: u16,
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.proxy_task.abort();
        // The supervisor owns the current ssh -L child with kill_on_drop(true).
        self.supervisor_task.abort();
        let exe = self.exe.clone();
        let host = self.host.clone();
        let token_name = self
            .token_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(async move {
                let _ = stop_remote_server(&exe, &host, &token_name).await;
            }));
        }
    }
}

/// One user-requested local-to-remote SSH TCP port forward.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedPort {
    pub host: String,
    pub remote_port: u16,
    pub local_port: u16,
}

struct UserForward {
    local_port: u16,
    child: TunnelChild,
}

impl Drop for UserForward {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// Owns one Linux `code-server`, one local SSH port forward and one HTTP/WS
/// proxy per SSH host, plus any user-requested SSH port forwards.
pub struct SshManager {
    /// Unguessable marker for SSH page URLs, separate from `wslKey`.
    key: String,
    ensure: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    sessions: Mutex<HashMap<String, Arc<SshSession>>>,
    tokens: Mutex<HashMap<String, String>>,
    forwards: Arc<Mutex<HashMap<(String, u16), UserForward>>>,
    commit: String,
    allowed_origin: String,
    server_cache: Arc<LinuxServerCache>,
}

impl SshManager {
    pub fn new(
        commit: String,
        allowed_origin: String,
        state: PathBuf,
        vendor: PathBuf,
        scripts: PathBuf,
    ) -> Self {
        Self::new_with_cache(
            commit,
            allowed_origin,
            Arc::new(LinuxServerCache::new(state, vendor, scripts)),
        )
    }

    /// Builds the manager on a cache shared with the WSL backend. A cold
    /// payload download is serialized across transports (see
    /// `LinuxServerCache::ensure`); a warm cache bypasses that lock.
    pub fn new_with_cache(
        commit: String,
        allowed_origin: String,
        server_cache: Arc<LinuxServerCache>,
    ) -> Self {
        Self {
            key: random_token(),
            ensure: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            forwards: Arc::new(Mutex::new(HashMap::new())),
            commit,
            allowed_origin,
            server_cache,
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Forwards `127.0.0.1:<local_port>` to `127.0.0.1:<remote_port>` on `host`
    /// via `ssh -N -L`. Reuses an existing live forward for the same
    /// `(host, remote_port)` unless a different explicit `local_port` is asked.
    pub async fn forward_port(
        &self,
        host: &str,
        remote_port: u16,
        local_port: Option<u16>,
    ) -> Result<ForwardedPort, String> {
        validate_ssh_host(host)?;
        if remote_port == 0 {
            return Err("remote port must be between 1 and 65535".to_owned());
        }
        if local_port == Some(0) {
            return Err("local port must be between 1 and 65535".to_owned());
        }
        {
            let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
            let key = (host.to_owned(), remote_port);
            if let Some(existing) = forwards.get_mut(&key) {
                let alive = existing.child.try_wait().ok().flatten().is_none();
                if alive && local_port.is_none_or(|want| want == existing.local_port) {
                    return Ok(ForwardedPort {
                        host: host.to_owned(),
                        remote_port,
                        local_port: existing.local_port,
                    });
                }
                if !alive {
                    forwards.remove(&key);
                }
            }
        }
        let exe = ssh_exe()?;
        let (child, bound_local) = start_user_forward(&exe, host, remote_port, local_port).await?;
        let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
        let key = (host.to_owned(), remote_port);
        let duplicate = forwards.get_mut(&key).and_then(|existing| {
            let alive = existing.child.try_wait().ok().flatten().is_none();
            (alive && local_port.is_none_or(|want| want == existing.local_port))
                .then_some(existing.local_port)
        });
        if let Some(existing_local) = duplicate {
            let mut dup = child;
            let _ = dup.start_kill();
            return Ok(ForwardedPort {
                host: host.to_owned(),
                remote_port,
                local_port: existing_local,
            });
        }
        forwards.insert(
            key,
            UserForward {
                local_port: bound_local,
                child,
            },
        );
        crate::host_log!(
            "INFO",
            "SSH port forward {host}: 127.0.0.1:{bound_local} -> 127.0.0.1:{remote_port}"
        );
        Ok(ForwardedPort {
            host: host.to_owned(),
            remote_port,
            local_port: bound_local,
        })
    }

    /// Lists live user-requested SSH port forwards, pruning any whose `ssh`
    /// child has already exited.
    pub fn list_forwards(&self, host: Option<&str>) -> Vec<ForwardedPort> {
        let mut forwards = self.forwards.lock().unwrap_or_else(|e| e.into_inner());
        forwards.retain(|_, fwd| fwd.child.try_wait().ok().flatten().is_none());
        let mut list: Vec<ForwardedPort> = forwards
            .iter()
            .filter(|((entry_host, _), _)| host.is_none_or(|want| entry_host == want))
            .map(|((entry_host, remote_port), fwd)| ForwardedPort {
                host: entry_host.clone(),
                remote_port: *remote_port,
                local_port: fwd.local_port,
            })
            .collect();
        list.sort_by(|a, b| a.host.cmp(&b.host).then(a.remote_port.cmp(&b.remote_port)));
        list
    }

    /// Detects unforwarded listening user TCP ports (>= 1024) on `host` by
    /// inspecting `/proc/net/tcp` and `/proc/net/tcp6`, excluding the active
    /// code-server port and already-forwarded ports.
    pub async fn detect_listening_ports(&self, host: &str) -> Result<Vec<u16>, String> {
        validate_ssh_host(host)?;
        let exe = ssh_exe()?;
        let mut cmd = Command::from(ssh_command(
            &exe,
            host,
            &[],
            &["cat /proc/net/tcp /proc/net/tcp6 2>/dev/null || true"],
        ));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        hide_window(&mut cmd);
        let output = tokio::time::timeout(Duration::from_secs(6), cmd.output())
            .await
            .map_err(|_| format!("SSH port detection timed out for {host}"))?
            .map_err(|e| format!("SSH port detection failed: {e}"))?;
        if !output.status.success() {
            return Err(format!("SSH port detection exited with {}", output.status));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut ports = parse_proc_net_tcp_listening(&text);
        let server_port = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .map(|session| session.remote_server_port);
        let active: std::collections::HashSet<u16> = self
            .list_forwards(Some(host))
            .into_iter()
            .map(|fwd| fwd.remote_port)
            .collect();
        ports.retain(|port| Some(*port) != server_port && !active.contains(port));
        Ok(ports)
    }

    /// Stops a user-requested SSH port forward for `(host, remote_port)`.
    pub fn stop_forward(&self, host: &str, remote_port: u16) -> Result<bool, String> {
        validate_ssh_host(host)?;
        if remote_port == 0 {
            return Err("remote port must be between 1 and 65535".to_owned());
        }
        let removed = self
            .forwards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(host.to_owned(), remote_port));
        if let Some(fwd) = removed {
            crate::host_log!(
                "INFO",
                "stopped SSH port forward {host}: 127.0.0.1:{} -> 127.0.0.1:{remote_port}",
                fwd.local_port
            );
            drop(fwd);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn token_for(&self, host: &str) -> String {
        let mut tokens = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        tokens
            .entry(host.to_owned())
            .or_insert_with(random_token)
            .clone()
    }

    pub async fn ensure_session(&self, host: &str) -> Result<SshEndpoint, String> {
        validate_ssh_host(host)?;
        if self.commit.is_empty()
            || !self
                .commit
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b'-')
        {
            return Err("bundled server commit is missing or invalid".to_owned());
        }
        let exe = ssh_exe()?;
        let ensure = self
            .ensure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(host.to_owned())
            .or_default()
            .clone();
        let _ensure = ensure.lock().await;
        if let Some(existing) = self.live_session(host) {
            return Ok(existing.endpoint.clone());
        }
        let (arch, installed) = probe_remote(&exe, host, &self.commit, true).await?;
        if !installed {
            let tarball = self.server_cache.ensure(&self.commit, arch).await?;
            install_server(&exe, host, &self.commit, arch, &tarball, true).await?;
        }
        let token = self.token_for(host);
        let token_name = random_token();
        // The remote `code-server` is detached from the SSH connection; its
        // token stays stable across network changes so the WebView's
        // __nativeConnectionToken keeps working after reconnects.
        let (remote_port, starter) =
            match start_remote_server(&exe, host, &self.commit, arch, &token, &token_name, true)
                .await
            {
                Ok(started) => started,
                Err(error) => {
                    let _ = stop_remote_server(&exe, host, &token_name).await;
                    return Err(error);
                }
            };
        let shared_token_name = Arc::new(Mutex::new(token_name));
        let unreachable = Arc::new(AtomicBool::new(false));
        // Keep the authenticated starter alive until both the tunnel and local
        // proxy are ready, so a failed or canceled setup cleans up the remote
        // server even on password/2FA hosts without connection reuse.
        let setup = async {
            let (tunnel_child, tunnel_port) = start_tunnel(&exe, host, remote_port, true).await?;
            let upstream_port = Arc::new(AtomicU16::new(tunnel_port));
            let reconnect_now = Arc::new(Notify::new());
            let (proxy_port, proxy_task) = remote_proxy::start_dynamic(
                upstream_port.clone(),
                self.allowed_origin.clone(),
                Some(reconnect_now.clone()),
                Some(unreachable.clone()),
            )
            .await?;
            Ok::<_, String>((
                tunnel_child,
                upstream_port,
                reconnect_now,
                proxy_port,
                proxy_task,
            ))
        }
        .await;
        let (mut tunnel_child, upstream_port, reconnect_now, proxy_port, proxy_task) = match setup {
            Ok(parts) => parts,
            Err(error) => {
                starter.abort().await;
                let name = {
                    let guard = shared_token_name.lock().unwrap_or_else(|e| e.into_inner());
                    guard.clone()
                };
                let _ = stop_remote_server(&exe, host, &name).await;
                return Err(error);
            }
        };
        let proxy_guard = AbortOnDrop(Some(proxy_task));
        if let Err(error) = starter.confirm(STARTER_CONFIRM_TIMEOUT).await {
            drop(proxy_guard);
            tunnel_child.shutdown().await;
            let name = {
                let guard = shared_token_name.lock().unwrap_or_else(|e| e.into_inner());
                guard.clone()
            };
            let _ = stop_remote_server(&exe, host, &name).await;
            return Err(error);
        }
        let proxy_task = proxy_guard.disarm();
        let supervisor_task = spawn_tunnel_supervisor(
            exe.clone(),
            host.to_owned(),
            self.commit.clone(),
            arch,
            token.clone(),
            shared_token_name.clone(),
            remote_port,
            tunnel_child,
            upstream_port.clone(),
            reconnect_now.clone(),
            unreachable,
            self.server_cache.clone(),
            self.forwards.clone(),
        );
        let endpoint = SshEndpoint {
            host: host.to_owned(),
            proxy_port,
            signing_key: token,
        };
        let session = Arc::new(SshSession {
            endpoint: endpoint.clone(),
            upstream_port,
            proxy_task,
            supervisor_task,
            reconnect_now,
            exe,
            host: host.to_owned(),
            token_name: shared_token_name,
            remote_server_port: remote_port,
        });
        let previous = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.to_owned(), session);
        drop(previous);
        Ok(endpoint)
    }

    pub fn trigger_reconnect(&self, host: &str) -> Result<bool, String> {
        validate_ssh_host(host)?;
        if let Some(session) = self.live_session(host) {
            session.reconnect_now.notify_one();
            return Ok(true);
        }
        Ok(false)
    }

    pub fn shutdown_all(&self) {
        let sessions: Vec<_> =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(sessions);
        let forwards: Vec<_> =
            std::mem::take(&mut *self.forwards.lock().unwrap_or_else(|e| e.into_inner()))
                .into_values()
                .collect();
        drop(forwards);
    }

    pub fn host_for_authority(&self, authority: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let mut dead = Vec::new();
        let host = sessions.iter().find_map(|(host, session)| {
            if !Self::session_alive(session) {
                dead.push(host.clone());
                return None;
            }
            (session.endpoint.proxy_authority() == authority).then(|| host.clone())
        });
        for host in dead {
            sessions.remove(&host);
        }
        host
    }

    fn live_session(&self, host: &str) -> Option<Arc<SshSession>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(host)?.clone();
        if Self::session_alive(&session) {
            Some(session)
        } else {
            sessions.remove(host);
            None
        }
    }

    fn session_alive(session: &SshSession) -> bool {
        !session.proxy_task.is_finished() && !session.supervisor_task.is_finished()
    }
}

/// The per-commit, per-architecture remote install directory name. Including
/// the architecture avoids x64/arm64 binaries clobbering each other on a
/// shared NFS home.
fn remote_bin_dir(commit: &str, arch: LinuxArch) -> String {
    format!("{commit}-{}", arch.tag())
}

/// Parses the first line of `uname -s -m` and the architecture-specific
/// install markers from a probe response.
fn parse_probe(text: &str, host: &str) -> Result<(LinuxArch, bool), String> {
    let first = text.lines().next().unwrap_or("");
    let arch = LinuxArch::parse_uname(first).ok_or_else(|| {
        format!(
            "unsupported SSH remote platform for {host}: {first:?}; supported platforms are Linux x86_64 and Linux aarch64/arm64"
        )
    })?;
    let marker = format!("INSTALLED-{}", arch.tag());
    Ok((arch, text.split_whitespace().any(|token| token == marker)))
}

/// One SSH round trip reports remote OS/architecture and whether this commit
/// is already installed for that architecture.
async fn probe_remote(
    exe: &Path,
    host: &str,
    commit: &str,
    interactive: bool,
) -> Result<(LinuxArch, bool), String> {
    let script = format!(
        "LC_ALL=C uname -s -m; \
         if test -x \"$HOME/.native-vscode-server/bin/{commit}-linux-x64/bin/code-server\"; then echo INSTALLED-linux-x64; fi; \
         if test -x \"$HOME/.native-vscode-server/bin/{commit}-linux-arm64/bin/code-server\"; then echo INSTALLED-linux-arm64; fi",
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command_for_mode(
        exe,
        host,
        &[],
        &[remote.as_str()],
        interactive,
    ));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start ssh probe: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let mut drain = AbortOnDrop(Some(remote_proxy::drain_stderr(
        child.stderr.take().unwrap(),
        stderr_log.clone(),
        8192,
    )));
    let mut stdout = child.stdout.take().unwrap();
    let result = tokio::time::timeout(INSTALL_TIMEOUT, async {
        let mut text = String::new();
        BufReader::new(&mut stdout)
            .read_to_string(&mut text)
            .await
            .map_err(|e| format!("read ssh probe: {e}"))?;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("ssh probe wait: {e}"))?;
        Ok::<_, String>((status, text))
    })
    .await;
    let (status, text) = match result {
        Ok(inner) => {
            drain.finish().await;
            inner?
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            return Err(format!(
                "SSH probe timed out after {}s for {host}",
                INSTALL_TIMEOUT.as_secs()
            ));
        }
    };
    if !status.success() {
        return Err(format!(
            "SSH probe failed for {host} ({}): {}",
            status,
            remote_proxy::log_tail(&stderr_log)
        ));
    }
    parse_probe(&text, host)
}

/// Streams the verified local tarball into the remote machine over ssh stdin;
/// the remote host needs no internet access.
async fn install_server(
    exe: &Path,
    host: &str,
    commit: &str,
    arch: LinuxArch,
    tarball: &Path,
    interactive: bool,
) -> Result<(), String> {
    let dir = remote_bin_dir(commit, arch);
    let script = format!(
        "set -e; dir=\"$HOME/.native-vscode-server/bin/{dir}\"; \
         tmp=\"$dir.tmp.$$\"; rm -rf \"$tmp\"; mkdir -p \"$tmp\"; \
         tar -xzf - --strip-components=1 -C \"$tmp\"; \
         test -x \"$tmp/bin/code-server\"; \
         rm -rf \"$dir\"; mv \"$tmp\" \"$dir\""
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command_for_mode(
        exe,
        host,
        &[],
        &[remote.as_str()],
        interactive,
    ));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut file = tokio::fs::File::open(tarball)
        .await
        .map_err(|e| format!("read Linux server tarball: {e}"))?;
    let mut child = cmd.spawn().map_err(|e| format!("start ssh install: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let mut drain = AbortOnDrop(Some(remote_proxy::drain_stderr(
        child.stderr.take().unwrap(),
        stderr_log.clone(),
        8192,
    )));
    let mut stdin = child.stdin.take().unwrap();
    let outcome = tokio::time::timeout(INSTALL_TIMEOUT, async {
        // Stream the tarball instead of reading it all into memory, and keep
        // the copy result instead of failing on it immediately: when the
        // remote side dies early (unreachable host, rejected key, tar error)
        // the copy surfaces BrokenPipe, which would hide the real exit
        // status and stderr. Report those first; a copy error is only
        // surfaced when the remote side itself succeeded.
        let copy_result = tokio::io::copy(&mut file, &mut stdin).await;
        drop(stdin);
        let wait_result = child.wait().await;
        (copy_result, wait_result)
    })
    .await;
    match outcome {
        Ok((copy_result, wait_result)) => {
            drain.finish().await;
            let status = wait_result.map_err(|e| format!("ssh install wait: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "SSH server install failed for {host} ({}): {}",
                    status,
                    remote_proxy::log_tail(&stderr_log)
                ));
            }
            copy_result.map_err(|e| format!("stream tarball to {host}: {e}"))?;
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            return Err(format!(
                "SSH server install timed out after {}s for {host}: {}",
                INSTALL_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ));
        }
    }
    Ok(())
}

async fn finish_drain(drain: &mut tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut *drain)
        .await
        .is_err()
    {
        drain.abort();
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    async fn finish(&mut self) {
        if let Some(handle) = self.0.as_mut() {
            finish_drain(handle).await;
        }
        self.0.take();
    }

    fn disarm(mut self) -> tokio::task::JoinHandle<()> {
        self.0.take().unwrap()
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Owns a long-lived `ssh -N -L` child together with its stderr reader task so
/// dropping the tunnel (on teardown, probe failure, or task cancellation) never
/// detaches the stderr drain.
struct TunnelChild {
    child: Child,
    _stderr_drain: AbortOnDrop,
}

impl TunnelChild {
    fn start_kill(&mut self) -> std::io::Result<()> {
        self.child.start_kill()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    async fn shutdown(&mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, self.child.wait()).await;
        self._stderr_drain.finish().await;
    }
}

impl Drop for TunnelChild {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// Keeps the authenticated SSH process that launched `code-server` alive until
/// the host confirms the tunnel (and local proxy) are ready. Dropping or
/// aborting closes its stdin so the remote script reads EOF and cleans up the
/// detached server within the already-authenticated session.
struct RemoteServerStarter {
    child: Child,
    stdin: Option<ChildStdin>,
    _stdout: Option<ChildStdout>,
    drain: tokio::task::JoinHandle<()>,
    stderr_log: Arc<Mutex<String>>,
    host: String,
    port: u16,
}

impl RemoteServerStarter {
    /// Sends the confirmation line so the remote startup script clears its
    /// cleanup trap and exits cleanly, leaving the detached `code-server`
    /// running.
    async fn confirm(mut self, timeout: Duration) -> Result<(), String> {
        let write_result = if let Some(mut stdin) = self.stdin.take() {
            let res = tokio::time::timeout(timeout, async {
                stdin.write_all(b"ok\n").await?;
                stdin.flush().await
            })
            .await;
            drop(stdin);
            match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(format!("confirm remote SSH server startup: {e}")),
                Err(_) => Err(format!(
                    "confirming remote SSH server startup timed out after {}s for {}",
                    timeout.as_secs(),
                    self.host
                )),
            }
        } else {
            Err("SSH starter stdin was already closed".to_owned())
        };

        if let Err(error) = write_result {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, self.child.wait()).await;
            finish_drain(&mut self.drain).await;
            return Err(format!(
                "{error}; ssh stderr: {}",
                remote_proxy::log_tail(&self.stderr_log)
            ));
        }

        let wait_result = tokio::time::timeout(timeout, self.child.wait()).await;
        match wait_result {
            Ok(Ok(status)) if status.success() => {
                finish_drain(&mut self.drain).await;
                Ok(())
            }
            Ok(other) => {
                finish_drain(&mut self.drain).await;
                Err(format!(
                    "SSH server exited with {other:?} after reporting port {}; ssh stderr: {}",
                    self.port,
                    remote_proxy::log_tail(&self.stderr_log)
                ))
            }
            Err(_) => {
                let _ = self.child.start_kill();
                let _ = tokio::time::timeout(DRAIN_TIMEOUT, self.child.wait()).await;
                finish_drain(&mut self.drain).await;
                Err(format!(
                    "SSH server starter timed out after {}s waiting for confirmation exit on {}; ssh stderr: {}",
                    timeout.as_secs(),
                    self.host,
                    remote_proxy::log_tail(&self.stderr_log)
                ))
            }
        }
    }

    /// Closes stdin so the remote startup script observes EOF and cleans up
    /// the detached `code-server` inside its already-authenticated session,
    /// then waits briefly before force-killing the SSH child.
    async fn abort(mut self) {
        self.stdin.take();
        if tokio::time::timeout(STARTER_ABORT_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, self.child.wait()).await;
        }
        finish_drain(&mut self.drain).await;
    }
}

impl Drop for RemoteServerStarter {
    fn drop(&mut self) {
        self.stdin.take();
        self._stdout.take();
        let _ = self.child.start_kill();
        self.drain.abort();
    }
}

fn build_start_remote_server_script(
    dir: &str,
    token_file: &str,
    pid_file: &str,
    log: &str,
) -> String {
    // Keep the remote polling deadline (300 * 0.1s = 30s) comfortably below
    // START_TIMEOUT (45s) so the script can report the log tail and clean up
    // before the host kills SSH. After reporting the listening port, keep the
    // authenticated shell alive until the host writes `ok` on stdin (bounded
    // by a remote watchdog) so canceled/failed tunnel setup still cleans up.
    format!(
        r#"umask 077; mkdir -p "$HOME/.native-vscode-server/tokens" "$HOME/.native-vscode-server/logs" "$HOME/.native-vscode-server/pids";
IFS= read -r tok || exit 1; printf '%s' "$tok" > "{token_file}";
nohup "$HOME/.native-vscode-server/bin/{dir}/bin/code-server" \
  --host=127.0.0.1 --port=0 \
  --connection-token-file="{token_file}" \
  --telemetry-level=off --without-browser-env-var --accept-server-license-terms \
  </dev/null >"{log}" 2>&1 &
pid=$!
printf '%s\n' "$pid" > "{pid_file}"
dog=""
cleanup() {{ [ -n "$dog" ] && kill "$dog" 2>/dev/null || true; kill "$pid" 2>/dev/null || true; rm -f "{pid_file}" "{token_file}" "{log}"; }}
trap 'cleanup; exit 1' HUP INT TERM PIPE
port=""
i=0; while [ $i -lt 300 ]; do
  line=$(grep -m1 '{LISTEN_PREFIX}' "{log}" 2>/dev/null || true)
  case "$line" in *'{LISTEN_PREFIX}'*)
    port=$(printf '%s\n' "$line" | sed -n 's/.*{LISTEN_PREFIX}\([0-9][0-9]*\).*/\1/p')
    [ -n "$port" ] && break;;
  esac
  if ! kill -0 "$pid" 2>/dev/null; then
    tail -n 20 "{log}" >&2; cleanup; echo 'SSH server exited before listening' >&2; exit 1
  fi
  i=$((i+1)); sleep 0.1
done
if [ -z "$port" ]; then
  tail -n 20 "{log}" >&2; cleanup; echo 'SSH server start timed out' >&2; exit 1
fi
printf '%s\n' "$port"
(trap 'kill "$sp" 2>/dev/null || true; exit 0' TERM; sleep 120 & sp=$!; wait "$sp" 2>/dev/null && kill $$ 2>/dev/null || true) </dev/null >/dev/null 2>&1 &
dog=$!
ack=""
if IFS= read -r ack; then ack_ok=1; else ack_ok=0; fi
kill "$dog" 2>/dev/null || true
if [ "$ack_ok" -ne 1 ] || [ "$ack" != "ok" ]; then
  cleanup; exit 1
fi
trap - HUP INT TERM PIPE
exit 0"#
    )
}

/// Starts `code-server` detached from the SSH connection, reading the
/// connection token from stdin so it never appears in argv, and returns the
/// listening port together with a live `RemoteServerStarter` holding the
/// authenticated SSH channel open until setup confirms or aborts.
async fn start_remote_server(
    exe: &Path,
    host: &str,
    commit: &str,
    arch: LinuxArch,
    token: &str,
    token_name: &str,
    interactive: bool,
) -> Result<(u16, RemoteServerStarter), String> {
    let dir = remote_bin_dir(commit, arch);
    let log = format!("$HOME/.native-vscode-server/logs/{token_name}.log");
    let token_file = format!("$HOME/.native-vscode-server/tokens/{token_name}");
    let pid_file = format!("$HOME/.native-vscode-server/pids/{token_name}.pid");
    // `nohup` plus redirected stdio detaches code-server from the SSH channel,
    // so a sleep/network change cannot kill the remote server or its running
    // terminals and language servers once confirmed. The token file must be
    // reused on reconnect: the WebView already initialized
    // __nativeConnectionToken from it.
    let script = build_start_remote_server_script(&dir, &token_file, &pid_file, &log);
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command_for_mode(
        exe,
        host,
        &[],
        &[remote.as_str()],
        interactive,
    ));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start ssh server: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let mut drain = AbortOnDrop(Some(remote_proxy::drain_stderr(
        child.stderr.take().unwrap(),
        stderr_log.clone(),
        8192,
    )));
    let token_line = format!("{token}\n");
    // Bound token write and stdout port reading together: on a blackholed
    // network ssh.exe can hang with its pipes open forever, which used to
    // block the supervisor indefinitely with upstream_port stuck at 0.
    let result = tokio::time::timeout(START_TIMEOUT, async {
        stdin
            .write_all(token_line.as_bytes())
            .await
            .map_err(|e| format!("write ssh server token: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("flush ssh server token: {e}"))?;
        let mut reader = BufReader::new(&mut stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .read_until(b'\n', &mut line)
                .await
                .map_err(|e| format!("read ssh server stdout: {e}"))?;
            if read == 0 {
                return Err("SSH server closed stdout before reporting a port".to_owned());
            }
            let text = String::from_utf8_lossy(&line);
            if let Ok(found) = text.trim().parse::<u16>() {
                return Ok(found);
            }
        }
    })
    .await;
    match result {
        Ok(Ok(port)) => Ok((
            port,
            RemoteServerStarter {
                child,
                stdin: Some(stdin),
                _stdout: Some(stdout),
                drain: drain.disarm(),
                stderr_log,
                host: host.to_owned(),
                port,
            },
        )),
        Ok(Err(error)) => {
            drop(stdin);
            drop(stdout);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            Err(format!(
                "{error}; ssh stderr: {}",
                remote_proxy::log_tail(&stderr_log)
            ))
        }
        Err(_) => {
            drop(stdin);
            drop(stdout);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            Err(format!(
                "SSH server timed out after {}s for {host}; ssh stderr: {}",
                START_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ))
        }
    }
}

/// Best-effort stop of a detached remote `code-server` recorded by
/// `start_remote_server`'s pid file. Called when a session is retired so a
/// network change or failed setup never leaves orphaned server processes.
async fn stop_remote_server(exe: &Path, host: &str, token_name: &str) -> Result<(), String> {
    let pid_file = format!("$HOME/.native-vscode-server/pids/{token_name}.pid");
    let token_file = format!("$HOME/.native-vscode-server/tokens/{token_name}");
    let log = format!("$HOME/.native-vscode-server/logs/{token_name}.log");
    let script = format!(
        "pid=$(cat \"{pid_file}\" 2>/dev/null || true); \
         case \"$pid\" in ''|*[!0-9]*) exit 0;; esac; \
         kill \"$pid\" 2>/dev/null || true; \
         rm -f \"{pid_file}\" \"{token_file}\" \"{log}\""
    );
    let remote = format!("sh -c {}", posix_quote(&script));
    let mut cmd = Command::from(ssh_command(exe, host, &[], &[remote.as_str()]));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let _ = tokio::time::timeout(Duration::from_secs(10), cmd.status()).await;
    Ok(())
}

/// Reserves a loopback port for a user SSH forward: honors an explicit
/// `preferred` port (failing if busy), otherwise tries `remote_port` first and
/// falls back to an OS-assigned ephemeral port.
/// Parses `/proc/net/tcp` and `/proc/net/tcp6` output for TCP_LISTEN (`0A`)
/// sockets bound on loopback or wildcard addresses with unprivileged ports
/// (`>= 1024`).
pub(crate) fn parse_proc_net_tcp_listening(content: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let Some(_sl) = cols.next() else { continue };
        let Some(local) = cols.next() else { continue };
        let Some(_remote) = cols.next() else { continue };
        let Some(state) = cols.next() else { continue };
        if !state.eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((addr, port_hex)) = local.split_once(':') else {
            continue;
        };
        let is_loopback_or_any = addr.eq_ignore_ascii_case("0100007F")
            || addr == "00000000"
            || addr.eq_ignore_ascii_case("00000000000000000000000001000000")
            || addr == "00000000000000000000000000000000";
        if !is_loopback_or_any {
            continue;
        }
        if let Ok(port) = u16::from_str_radix(port_hex, 16) {
            if port >= 1024 {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

async fn reserve_local_port(preferred: Option<u16>, remote_port: u16) -> Result<u16, String> {
    if let Some(port) = preferred {
        if port == 0 {
            return Err("local port must be between 1 and 65535".to_owned());
        }
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|e| format!("local port {port} is unavailable: {e}"))?;
        drop(listener);
        return Ok(port);
    }
    if remote_port > 0 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", remote_port)).await {
            drop(listener);
            return Ok(remote_port);
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("reserve SSH forward port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("SSH forward local_addr: {e}"))?
        .port();
    drop(listener);
    Ok(port)
}

async fn spawn_ssh_forward(
    mut cmd: Command,
    local_port: u16,
    kind: &str,
    target: &str,
) -> Result<(TunnelChild, u16), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start {kind}: {e}"))?;
    let stderr_log = Arc::new(Mutex::new(String::new()));
    let mut drain = AbortOnDrop(Some(remote_proxy::drain_stderr(
        child.stderr.take().unwrap(),
        stderr_log.clone(),
        8192,
    )));
    let result = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!("{kind} exited early ({status})"));
            }
            if TcpStream::connect(("127.0.0.1", local_port)).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    match result {
        Ok(Ok(())) => Ok((
            TunnelChild {
                child,
                _stderr_drain: drain,
            },
            local_port,
        )),
        Ok(Err(error)) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            Err(format!(
                "{error}; ssh stderr: {}",
                remote_proxy::log_tail(&stderr_log)
            ))
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, child.wait()).await;
            drain.finish().await;
            Err(format!(
                "{kind} timed out after {}s for {target}; ssh stderr: {}",
                TUNNEL_TIMEOUT.as_secs(),
                remote_proxy::log_tail(&stderr_log)
            ))
        }
    }
}

async fn start_user_forward_with_mode(
    exe: &Path,
    host: &str,
    remote_port: u16,
    preferred_local: Option<u16>,
    interactive: bool,
) -> Result<(TunnelChild, u16), String> {
    let local_port = reserve_local_port(preferred_local, remote_port).await?;
    let forward = format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}");
    let mut client_args = vec!["-N", "-L", forward.as_str()];
    client_args.extend_from_slice(TUNNEL_SSH_ARGS);
    let cmd = Command::from(ssh_command_for_mode(
        exe,
        host,
        &client_args,
        &[],
        interactive,
    ));
    spawn_ssh_forward(
        cmd,
        local_port,
        "SSH port forward",
        &format!("{host}:{remote_port}"),
    )
    .await
}

async fn start_user_forward(
    exe: &Path,
    host: &str,
    remote_port: u16,
    preferred_local: Option<u16>,
) -> Result<(TunnelChild, u16), String> {
    start_user_forward_with_mode(exe, host, remote_port, preferred_local, true).await
}

/// Opens an explicit local-loopback forward to the remote code-server port and
/// waits until it accepts connections.
async fn start_tunnel(
    exe: &Path,
    host: &str,
    remote_port: u16,
    interactive: bool,
) -> Result<(TunnelChild, u16), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("reserve SSH tunnel port: {e}"))?;
    let tunnel_port = listener
        .local_addr()
        .map_err(|e| format!("SSH tunnel local_addr: {e}"))?
        .port();
    drop(listener);
    let forward = format!("127.0.0.1:{tunnel_port}:127.0.0.1:{remote_port}");
    let mut client_args = vec!["-N", "-L", forward.as_str()];
    client_args.extend_from_slice(TUNNEL_SSH_ARGS);
    let cmd = Command::from(ssh_command_for_mode(
        exe,
        host,
        &client_args,
        &[],
        interactive,
    ));
    spawn_ssh_forward(cmd, tunnel_port, "SSH tunnel", host).await
}

fn backoff_delay(attempt: usize) -> Duration {
    Duration::from_secs(BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)])
}

/// A lightweight HTTP check through the local SSH forward. `ssh -N -L`
/// accepts local connections as soon as SSH connects even when the remote
/// port is dead, so a plain TCP connect is not enough: any `HTTP/1.` response
/// line proves code-server is alive on the far end.
async fn tunnel_reports_http(tunnel_port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", tunnel_port)).await else {
        return false;
    };
    if stream
        .write_all(b"GET /version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .is_err()
    {
        return false;
    }
    let mut prefix = Vec::with_capacity(7);
    let mut buf = [0u8; 16];
    matches!(
        tokio::time::timeout(Duration::from_secs(3), async {
            // A single TCP read can legally return fewer than 7 bytes, so
            // collect the status-line prefix instead of one read.
            while prefix.len() < 7 {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return false,
                    Ok(n) => prefix.extend_from_slice(&buf[..n]),
                }
            }
            prefix[..7].eq_ignore_ascii_case(b"HTTP/1.")
        })
        .await,
        Ok(true)
    )
}

async fn ensure_remote_installed(
    exe: &Path,
    host: &str,
    commit: &str,
    arch: LinuxArch,
    server_cache: &LinuxServerCache,
    interactive: bool,
) -> Result<(), String> {
    let (_, installed) = probe_remote(exe, host, commit, interactive).await?;
    if installed {
        return Ok(());
    }
    let tarball = server_cache.ensure(commit, arch).await?;
    install_server(exe, host, commit, arch, &tarball, interactive).await
}

/// Distinguishes a local/network SSH failure from a dead remote server:
/// only `RemoteServerDead` justifies killing and restarting code-server.
enum TunnelReconnect {
    Live(Box<TunnelChild>, u16),
    SshUnreachable,
    RemoteServerDead,
}

/// Controls whether a tunnel reconnect or user-forward recovery attempt may
/// invoke the interactive `SSH_ASKPASS` helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReconnectAuthMode {
    BatchOnly,
    AllowInteractive,
}

impl ReconnectAuthMode {
    pub(crate) fn allows_interactive(self) -> bool {
        matches!(self, Self::AllowInteractive)
    }

    pub(crate) fn for_reconnect(attempt: usize, force_batch: bool) -> Self {
        if force_batch || attempt > 0 {
            Self::BatchOnly
        } else {
            Self::AllowInteractive
        }
    }
}

/// Returns `(remote_port, preferred_local_port)` pairs registered for
/// `target_host` whose forward process is no longer alive, sorted by
/// `remote_port` for deterministic recovery order.
fn plan_user_forward_recoveries(
    entries: &[(&str, u16, u16, bool)],
    target_host: &str,
) -> Vec<(u16, u16)> {
    let mut plan: Vec<(u16, u16)> = entries
        .iter()
        .filter(|(host, _, _, alive)| *host == target_host && !*alive)
        .map(|(_, remote_port, local_port, _)| (*remote_port, *local_port))
        .collect();
    plan.sort_by_key(|(remote_port, _)| *remote_port);
    plan
}

/// Restarts dead user-requested port forwards registered for `host` after the
/// main session tunnel has recovered, updating live handles in `forwards`.
async fn recover_user_forwards(
    exe: &Path,
    host: &str,
    forwards: &Arc<Mutex<HashMap<(String, u16), UserForward>>>,
    auth_mode: ReconnectAuthMode,
) {
    let to_recover = {
        let mut guard = forwards.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot: Vec<(String, u16, u16, bool)> = guard
            .iter_mut()
            .map(|((entry_host, remote_port), fwd)| {
                let alive = fwd.child.try_wait().ok().flatten().is_none();
                (entry_host.clone(), *remote_port, fwd.local_port, alive)
            })
            .collect();
        let refs: Vec<(&str, u16, u16, bool)> = snapshot
            .iter()
            .map(|(h, r, l, a)| (h.as_str(), *r, *l, *a))
            .collect();
        plan_user_forward_recoveries(&refs, host)
    };
    for (remote_port, preferred_local) in to_recover {
        match start_user_forward_with_mode(
            exe,
            host,
            remote_port,
            Some(preferred_local),
            auth_mode.allows_interactive(),
        )
        .await
        {
            Ok((child, bound_local)) => {
                let mut guard = forwards.lock().unwrap_or_else(|e| e.into_inner());
                let key = (host.to_owned(), remote_port);
                let should_replace = guard
                    .get_mut(&key)
                    .is_some_and(|existing| existing.child.try_wait().ok().flatten().is_some());
                if should_replace {
                    guard.insert(
                        key,
                        UserForward {
                            local_port: bound_local,
                            child,
                        },
                    );
                    crate::host_log!(
                        "INFO",
                        "recovered SSH port forward {host}: 127.0.0.1:{bound_local} -> 127.0.0.1:{remote_port}"
                    );
                } else {
                    let mut unused = child;
                    let _ = unused.start_kill();
                }
            }
            Err(error) => {
                crate::host_log!(
                    "WARN",
                    "failed to recover SSH port forward {host}:{remote_port}: {error}"
                );
            }
        }
    }
}

/// Opens a forward to `remote_port` and proves with an HTTP probe that the
/// far end is alive, returning the local tunnel port for the caller to publish
/// once all startup checks (including starter confirmation) succeed.
async fn try_reconnect_tunnel(
    exe: &Path,
    host: &str,
    remote_port: u16,
    auth_mode: ReconnectAuthMode,
) -> TunnelReconnect {
    let (mut child, tunnel_port) =
        match start_tunnel(exe, host, remote_port, auth_mode.allows_interactive()).await {
            Ok(pair) => pair,
            Err(_) => return TunnelReconnect::SshUnreachable,
        };
    if tunnel_reports_http(tunnel_port).await {
        TunnelReconnect::Live(Box::new(child), tunnel_port)
    } else {
        // `ssh -N -L` succeeded but the remote server is gone.
        let _ = child.start_kill();
        TunnelReconnect::RemoteServerDead
    }
}

/// Owns the current `ssh -L` child and rebuilds it after a network change.
/// The proxy's `upstream_port` is set to 0 while reconnecting and switched to
/// the new tunnel port on recovery; `endpoint.proxy_port` never changes.
#[allow(clippy::too_many_arguments)]
fn spawn_tunnel_supervisor(
    exe: PathBuf,
    host: String,
    commit: String,
    arch: LinuxArch,
    token: String,
    token_name: Arc<Mutex<String>>,
    mut remote_port: u16,
    mut tunnel_child: TunnelChild,
    upstream_port: Arc<AtomicU16>,
    reconnect_now: Arc<Notify>,
    unreachable: Arc<AtomicBool>,
    server_cache: Arc<LinuxServerCache>,
    forwards: Arc<Mutex<HashMap<(String, u16), UserForward>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut attempt = 0usize;
        let mut last_remote_dead = false;
        loop {
            let notified = reconnect_now.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !unreachable.swap(false, Ordering::AcqRel) {
                tokio::select! {
                    _ = tunnel_child.wait() => {}
                    _ = notified => {}
                }
            }
            // Take the upstream offline first so the proxy stops routing to the
            // retiring forward immediately, then kill and release its drain.
            upstream_port.store(0, Ordering::Release);
            tunnel_child.shutdown().await;
            unreachable.store(false, Ordering::Release);
            loop {
                if attempt >= MAX_RECOVERY_ATTEMPTS {
                    crate::host_log!(
                        "ERROR",
                        "SSH tunnel recovery gave up for {host} after {attempt} attempts"
                    );
                    // Only stop the detached server when it was observed dead
                    // or restarted by us; a purely unreachable local network
                    // must leave a healthy remote code-server running.
                    if last_remote_dead {
                        let name = {
                            let guard = token_name.lock().unwrap_or_else(|e| e.into_inner());
                            guard.clone()
                        };
                        let _ = stop_remote_server(&exe, &host, &name).await;
                    }
                    return;
                }
                let notified = reconnect_now.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let woken = unreachable.swap(false, Ordering::AcqRel);
                // Even on a wakeup keep a minimal cooldown after the first
                // attempt so a burst of failures cannot spin.
                let sleep = if !woken {
                    backoff_delay(attempt)
                } else if attempt > 0 {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                };
                if !sleep.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(sleep) => {}
                        _ = notified => {
                            // Let the network settle before using the wakeup.
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
                let force_batch = std::env::var(BATCH_MODE_ENV)
                    .ok()
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                let auth_mode = ReconnectAuthMode::for_reconnect(attempt, force_batch);
                // Level 1: reopen the forward to the existing detached server.
                match try_reconnect_tunnel(&exe, &host, remote_port, auth_mode).await {
                    TunnelReconnect::Live(child, tunnel_port) => {
                        tunnel_child = *child;
                        attempt = 0;
                        last_remote_dead = false;
                        unreachable.store(false, Ordering::Release);
                        upstream_port.store(tunnel_port, Ordering::Release);
                        recover_user_forwards(&exe, &host, &forwards, auth_mode).await;
                        break;
                    }
                    // The local network is down: back off and retry without
                    // killing a healthy detached remote server.
                    TunnelReconnect::SshUnreachable => {
                        last_remote_dead = false;
                        attempt += 1;
                        continue;
                    }
                    TunnelReconnect::RemoteServerDead => {
                        last_remote_dead = true;
                    }
                }
                // Level 2: the remote machine rebooted or code-server died.
                // Stop any old detached server before starting a replacement,
                // and reuse the same token so the WebView keeps its connection.
                let previous = {
                    let guard = token_name.lock().unwrap_or_else(|e| e.into_inner());
                    guard.clone()
                };
                let _ = stop_remote_server(&exe, &host, &previous).await;
                let next_token_name = random_token();
                let interactive = auth_mode.allows_interactive();
                let recovered = async {
                    ensure_remote_installed(&exe, &host, &commit, arch, &server_cache, interactive)
                        .await?;
                    start_remote_server(
                        &exe,
                        &host,
                        &commit,
                        arch,
                        &token,
                        &next_token_name,
                        interactive,
                    )
                    .await
                }
                .await;
                match recovered {
                    Ok((port, starter)) => {
                        match try_reconnect_tunnel(&exe, &host, port, auth_mode).await {
                            TunnelReconnect::Live(mut child, tunnel_port) => {
                                // Publish ownership of the replacement token before sending
                                // `ok` so `SshSession::drop` stops it if this task is
                                // cancelled during confirmation.
                                *token_name.lock().unwrap_or_else(|e| e.into_inner()) =
                                    next_token_name.clone();
                                if let Err(error) = starter.confirm(STARTER_CONFIRM_TIMEOUT).await {
                                    child.shutdown().await;
                                    let _ = stop_remote_server(&exe, &host, &next_token_name).await;
                                    crate::host_log!(
                                        "ERROR",
                                        "SSH server recovery confirmation for {host}: {error}"
                                    );
                                } else {
                                    remote_port = port;
                                    tunnel_child = *child;
                                    attempt = 0;
                                    last_remote_dead = false;
                                    unreachable.store(false, Ordering::Release);
                                    upstream_port.store(tunnel_port, Ordering::Release);
                                    recover_user_forwards(&exe, &host, &forwards, auth_mode).await;
                                    break;
                                }
                            }
                            TunnelReconnect::SshUnreachable | TunnelReconnect::RemoteServerDead => {
                                starter.abort().await;
                                let _ = stop_remote_server(&exe, &host, &next_token_name).await;
                            }
                        }
                    }
                    Err(error) => {
                        let _ = stop_remote_server(&exe, &host, &next_token_name).await;
                        crate::host_log!("ERROR", "SSH server recovery for {host}: {error}");
                    }
                }
                attempt += 1;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ssh_hosts_and_blocks_option_injection() {
        for good in [
            "example.com",
            "user@example.com",
            "build-host",
            "example.com:2222",
            "[::1]",
            "user@[::1]",
            "[::1]:22",
        ] {
            assert!(validate_ssh_host(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-oProxyCommand=calc",
            "user@",
            "host;calc",
            "host $(calc)",
            "host\nProxyCommand calc",
            "host:99999",
            "host:0",
            "[::1",
            "user@[::1",
            "[::1]:abc",
            "a".repeat(254).as_str(),
        ] {
            assert!(validate_ssh_host(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_ssh_page_queries_and_rejects_malformed_values() {
        assert!(ssh_query_full("folder=%2Ftmp").unwrap().is_none());
        let query = ssh_query_full(
            "ssh=user%40example.com&sshKey=k&sshFolder=%2Fhome%2Fme%2Fapp&sshWorkspace=%2Fhome%2Fme%2Fapp.code-workspace",
        )
        .unwrap()
        .unwrap();
        assert_eq!(query.host, "user@example.com");
        assert_eq!(query.folder.as_deref(), Some("/home/me/app"));
        assert_eq!(
            query.workspace.as_deref(),
            Some("/home/me/app.code-workspace")
        );
        assert_eq!(
            ssh_query_full("ssh=host&sshFolder=%ZZ"),
            Err(MalformedSshQuery)
        );
        assert_eq!(ssh_query_full("ssh=host&sshKey"), Err(MalformedSshQuery));
    }

    #[test]
    fn ssh_command_places_quoted_remote_script_and_port_correctly() {
        let script = "LC_ALL=C uname -s -m; if test -x /bin/sh; then echo OK; fi";
        let remote = format!("sh -c {}", posix_quote(script));
        let cmd = ssh_command(
            Path::new("ssh.exe"),
            "user@example.com:2222",
            &[],
            &[remote.as_str()],
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let sep = args.iter().position(|arg| arg == "--").unwrap();
        assert!(args[..sep].windows(2).any(|w| w == ["-p", "2222"]));
        assert!(args[..sep]
            .windows(2)
            .any(|w| w == ["-o", "ClearAllForwardings=yes"]));
        assert_eq!(args[sep + 1], "user@example.com");
        assert_eq!(&args[sep + 2..], &[remote.as_str()]);
        assert_eq!(posix_quote("a'b"), "'a'\\''b'");

        let tunnel = ssh_command(
            Path::new("ssh.exe"),
            "user@example.com:2222",
            &["-N", "-L", "127.0.0.1:1234:127.0.0.1:5678"],
            &[],
        );
        let targs: Vec<_> = tunnel
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let tsep = targs.iter().position(|arg| arg == "--").unwrap();
        assert!(targs[..tsep].contains(&"-N".to_owned()));
        assert!(!targs[..tsep]
            .windows(2)
            .any(|w| w == ["-o", "ClearAllForwardings=yes"]));
        assert!(targs[..tsep].windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(targs[tsep + 1], "user@example.com");
        assert_eq!(
            split_host_port("[::1]:22"),
            ("::1".into(), Some("22".into()))
        );
        assert_eq!(
            split_host_port("user@[::1]:2222"),
            ("user@::1".into(), Some("2222".into()))
        );
        let ipv6_cmd = ssh_command(
            Path::new("ssh.exe"),
            "user@[::1]:2222",
            &[],
            &[remote.as_str()],
        );
        let iargs: Vec<_> = ipv6_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let isep = iargs.iter().position(|arg| arg == "--").unwrap();
        assert!(iargs[..isep].windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(iargs[isep + 1], "user@::1");
    }

    #[test]
    fn parses_ssh_config_hosts_without_wildcards_or_comments() {
        let config = "# comment\nHost * !bad\n  Host dev prod dev\nHost prod\n  HostName 10.0.0.1\nHost -oProxyCommand=calc\nhost=lower\nhost spaced\nHOST =upper\nHost=eq\n";
        assert_eq!(
            parse_config_hosts(config),
            vec!["dev", "prod", "lower", "spaced", "upper", "eq"]
        );
    }

    struct MemorySshConfigSource {
        files: HashMap<PathBuf, String>,
    }

    impl SshConfigSource for MemorySshConfigSource {
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn list_dir(&self, dir: &Path) -> Vec<PathBuf> {
            let mut paths: Vec<PathBuf> = self
                .files
                .keys()
                .filter(|path| path.parent() == Some(dir))
                .cloned()
                .collect();
            paths.sort();
            paths
        }
    }

    #[test]
    fn collects_ssh_config_hosts_across_includes_globs_quotes_and_cycles() {
        let home = PathBuf::from("/home/user");
        let ssh_dir = home.join(".ssh");
        let main_config = ssh_dir.join("config");
        let mut files = HashMap::new();
        files.insert(
            main_config.clone(),
            concat!(
                "Include config.d/*.conf \"my#hosts/team.conf\" # inline comment\n",
                "Host main-box\n",
                "Include ~/.ssh/extra.conf\n",
            )
            .to_owned(),
        );
        files.insert(
            ssh_dir.join("config.d/01-work.conf"),
            "Host work-a work-b\nInclude config\n".to_owned(),
        );
        files.insert(
            ssh_dir.join("config.d/02-lab.conf"),
            "Host lab-1 work-a\n".to_owned(),
        );
        files.insert(
            ssh_dir.join("config.d/ignored.txt"),
            "Host should-not-match\n".to_owned(),
        );
        files.insert(
            ssh_dir.join("my#hosts/team.conf"),
            "Host team-box\n".to_owned(),
        );
        files.insert(
            ssh_dir.join("extra.conf"),
            "Host extra-box main-box\n".to_owned(),
        );
        let source = MemorySshConfigSource { files };
        assert_eq!(
            collect_config_hosts(&source, &main_config, &ssh_dir, &home),
            vec![
                "work-a",
                "work-b",
                "lab-1",
                "team-box",
                "main-box",
                "extra-box"
            ]
        );
    }

    #[test]
    fn endpoint_reports_loopback_proxy_authority() {
        let endpoint = SshEndpoint {
            host: "user@example.com".into(),
            proxy_port: 5290,
            signing_key: "token".into(),
        };
        assert_eq!(endpoint.proxy_authority(), "localhost:5290");
    }

    #[test]
    fn probe_recognizes_both_architectures_and_their_install_markers() {
        let commit = "5333c1dd678257d8b3d71cbd683e0923ad2d3d0d";
        assert_eq!(
            remote_bin_dir(commit, LinuxArch::X64),
            format!("{commit}-linux-x64")
        );
        assert_eq!(
            remote_bin_dir(commit, LinuxArch::Arm64),
            format!("{commit}-linux-arm64")
        );
        assert_eq!(
            parse_probe("Linux x86_64\nINSTALLED-linux-x64\n", "dev"),
            Ok((LinuxArch::X64, true))
        );
        assert_eq!(
            parse_probe("Linux aarch64\n", "dev"),
            Ok((LinuxArch::Arm64, false))
        );
        assert_eq!(
            parse_probe("Linux arm64\nINSTALLED-linux-arm64\n", "dev"),
            Ok((LinuxArch::Arm64, true))
        );
        // An x64 install marker must not satisfy an ARM64 host.
        assert_eq!(
            parse_probe("Linux aarch64\nINSTALLED-linux-x64\n", "dev"),
            Ok((LinuxArch::Arm64, false))
        );
        assert!(parse_probe("Darwin arm64\n", "dev").is_err());
        assert!(parse_probe("Linux armv7l\n", "dev").is_err());
    }

    #[test]
    fn tunnel_command_puts_fast_keepalive_before_any_other() {
        let mut args = vec!["-N", "-L", "127.0.0.1:5000:127.0.0.1:3000"];
        args.extend_from_slice(TUNNEL_SSH_ARGS);
        let cmd = ssh_command(Path::new("ssh.exe"), "dev", &args, &[]);
        let client: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .take_while(|arg| arg != "--")
            .collect();
        let first_keepalive = client
            .iter()
            .position(|arg| arg.starts_with("ServerAliveInterval="))
            .expect("tunnel keepalive present");
        assert_eq!(client[first_keepalive], "ServerAliveInterval=10");
        assert_eq!(client[first_keepalive + 2], "ServerAliveCountMax=2");
        assert!(
            !client[first_keepalive + 1..]
                .iter()
                .any(|arg| arg.starts_with("ServerAliveInterval=")),
            "OpenSSH honours the first -o occurrence only"
        );
        // Short commands keep the conservative defaults without the fast
        // tunnel keepalive.
        let plain = ssh_command(Path::new("ssh.exe"), "dev", &[], &["true"]);
        let plain_args: Vec<String> = plain
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!plain_args
            .iter()
            .any(|arg| arg.contains("ServerAliveInterval")));
    }

    #[test]
    fn backoff_sequence_caps_at_fifteen_seconds() {
        assert_eq!(backoff_delay(0), Duration::from_secs(1));
        assert_eq!(backoff_delay(1), Duration::from_secs(2));
        assert_eq!(backoff_delay(2), Duration::from_secs(4));
        assert_eq!(backoff_delay(3), Duration::from_secs(8));
        assert_eq!(backoff_delay(4), Duration::from_secs(15));
        assert_eq!(backoff_delay(99), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn tunnel_probe_distinguishes_http_response_from_eof() {
        use tokio::io::AsyncWriteExt;
        // Any HTTP status line (even 403) proves code-server is alive.
        let live = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let live_port = live.local_addr().unwrap().port();
        let live_task = tokio::spawn(async move {
            let (mut stream, _) = live.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
        });
        assert!(tunnel_reports_http(live_port).await);
        live_task.await.unwrap();

        // Immediate EOF means the forward connected to a dead remote port.
        let dead = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        let dead_task = tokio::spawn(async move {
            let (stream, _) = dead.accept().await.unwrap();
            drop(stream);
        });
        assert!(!tunnel_reports_http(dead_port).await);
        dead_task.await.unwrap();
    }

    #[tokio::test]
    async fn reserve_local_port_prefers_remote_port_and_falls_back_when_busy() {
        let busy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        // Auto mode falls back to another free port when remote_port is busy.
        let picked = reserve_local_port(None, busy_port).await.unwrap();
        assert_ne!(picked, 0);
        assert_ne!(picked, busy_port);
        // Explicit preferred port fails cleanly when busy.
        assert!(reserve_local_port(Some(busy_port), busy_port)
            .await
            .is_err());
        assert!(reserve_local_port(Some(0), 3000).await.is_err());
        drop(busy);
    }

    #[tokio::test]
    async fn forward_port_and_stop_forward_validate_inputs() {
        let dir = std::path::PathBuf::from("test-unused");
        let mgr = SshManager::new(
            "abc123".to_owned(),
            "http://localhost:8015".to_owned(),
            dir.clone(),
            dir.clone(),
            dir,
        );
        assert!(mgr.list_forwards(None).is_empty());
        assert!(mgr.forward_port("-badhost", 3000, None).await.is_err());
        assert!(mgr.forward_port("example.com", 0, None).await.is_err());
        assert!(mgr
            .forward_port("example.com", 3000, Some(0))
            .await
            .is_err());
        assert!(mgr.stop_forward("-badhost", 3000).is_err());
        assert!(mgr.stop_forward("example.com", 0).is_err());
        assert!(!mgr.stop_forward("example.com", 3000).unwrap());
    }

    #[test]
    fn parses_proc_net_tcp_listening_ports() {
        let sample = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 100
   1: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 101
   2: 00000000:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 102
   3: 0100007F:1F90 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 103
   4: 00000000000000000000000001000000:0BB8 00000000000000000000000000000000:0000 0A 00:00 0:0 0 1000 0 104
   5: 00000000000000000000000000000000:1F40 00000000000000000000000000000000:0000 0A 00:00 0:0 0 1000 0 105
";
        assert_eq!(parse_proc_net_tcp_listening(sample), vec![3000, 5173, 8000]);
    }

    #[test]
    fn classifies_ssh_askpass_prompts_and_wires_env() {
        assert!(is_host_key_prompt(
            "The authenticity of host 'example.com' can't be established.\nAre you sure you want to continue connecting (yes/no/[fingerprint])?"
        ));
        assert!(!is_host_key_prompt("user@example.com's password: "));
        assert!(!is_host_key_prompt(
            "Enter passphrase for key '/home/me/.ssh/id_ed25519': "
        ));

        let cmd = ssh_interactive_command(Path::new("ssh.exe"), "dev", &[], &["true"]);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "BatchMode=yes"));
        assert!(args.iter().any(|a| a == "NumberOfPasswordPrompts=3"));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs
            .iter()
            .any(|(k, v)| k == "SSH_ASKPASS_REQUIRE" && v.as_deref() == Some("force")));
        assert!(envs
            .iter()
            .any(|(k, v)| k == ASKPASS_MODE_ENV && v.as_deref() == Some("1")));
    }

    #[test]
    fn start_remote_server_script_guards_cleanup_and_waits_for_ack() {
        let script = build_start_remote_server_script(
            "abc-linux-x64",
            "$HOME/.native-vscode-server/tokens/t1",
            "$HOME/.native-vscode-server/pids/t1.pid",
            "$HOME/.native-vscode-server/logs/t1.log",
        );
        assert!(script.contains(
            r#"rm -f "$HOME/.native-vscode-server/pids/t1.pid" "$HOME/.native-vscode-server/tokens/t1" "$HOME/.native-vscode-server/logs/t1.log""#
        ));
        assert!(script.contains("trap 'cleanup; exit 1' HUP INT TERM PIPE"));
        assert!(script.contains("if IFS= read -r ack; then ack_ok=1; else ack_ok=0; fi"));
        assert!(script.contains(r#"if [ "$ack_ok" -ne 1 ] || [ "$ack" != "ok" ]; then"#));
        let tail_idx = script.find("tail -n 20").unwrap();
        let cleanup_call_idx = script[tail_idx..].find("cleanup;").unwrap();
        assert!(cleanup_call_idx > 0);
        let print_port_idx = script.find(r#"printf '%s\n' "$port""#).unwrap();
        let ack_idx = script
            .find("if IFS= read -r ack; then ack_ok=1; else ack_ok=0; fi")
            .unwrap();
        let clear_trap_idx = script.find("trap - HUP INT TERM PIPE").unwrap();
        assert!(print_port_idx < ack_idx && ack_idx < clear_trap_idx);
        assert!(script.contains(r#"if ! kill -0 "$pid" 2>/dev/null; then"#));
        assert!(script.contains("while [ $i -lt 300 ]; do"));
    }

    #[tokio::test]
    async fn abort_on_drop_cancels_pending_task_and_finish_bounds_hung_drain() {
        let task = tokio::spawn(std::future::pending::<()>());
        let check = task.abort_handle();
        let guard = AbortOnDrop(Some(task));
        drop(guard);
        tokio::task::yield_now().await;
        assert!(check.is_finished());

        let fast = tokio::spawn(async {});
        let mut fast_guard = AbortOnDrop(Some(fast));
        fast_guard.finish().await;
        assert!(fast_guard.0.is_none());

        let hung = tokio::spawn(std::future::pending::<()>());
        let hung_check = hung.abort_handle();
        let mut hung_guard = AbortOnDrop(Some(hung));
        hung_guard.finish().await;
        tokio::task::yield_now().await;
        assert!(hung_guard.0.is_none());
        assert!(hung_check.is_finished());

        let disarmed_task = tokio::spawn(std::future::pending::<()>());
        let disarmed_check = disarmed_task.abort_handle();
        let handle = AbortOnDrop(Some(disarmed_task)).disarm();
        tokio::task::yield_now().await;
        assert!(!disarmed_check.is_finished());
        handle.abort();
    }
    #[test]
    fn parses_add_host_commands_and_rejects_invalid_inputs() {
        let parsed =
            parse_add_host_command("ssh alice@dev.example.com -p 2222 -i ~/.ssh/id_ed25519 -J gw")
                .unwrap();
        assert_eq!(parsed.host_name, "dev.example.com");
        assert_eq!(parsed.user.as_deref(), Some("alice"));
        assert_eq!(parsed.port, Some(2222));
        assert_eq!(parsed.identity_file.as_deref(), Some("~/.ssh/id_ed25519"));
        assert_eq!(parsed.proxy_jump.as_deref(), Some("gw"));

        let simple = parse_add_host_command("bob@10.0.0.5").unwrap();
        assert_eq!(simple.host_name, "10.0.0.5");
        assert_eq!(simple.user.as_deref(), Some("bob"));
        assert_eq!(simple.port, None);

        assert!(parse_add_host_command("").is_err());
        assert!(parse_add_host_command("ssh -p 0 host").is_err());
        assert!(parse_add_host_command("ssh -o ProxyCommand=evil host").is_err());
        assert!(parse_add_host_command("ssh host\nUser root").is_err());
    }

    #[test]
    fn appends_ssh_config_entry_and_rejects_duplicate_alias() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("ssh-add-host-{}", rand::random::<u64>()));
        let cfg = dir.join(".ssh").join("config");
        let entry = parse_add_host_command("ssh dev@192.168.1.10 -p 2200").unwrap();
        let added = append_ssh_config_entry(&cfg, &entry, "mybox").unwrap();
        assert_eq!(added, "mybox");
        let body = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            body.contains("Host mybox\n    HostName 192.168.1.10\n    User dev\n    Port 2200\n")
        );
        assert!(append_ssh_config_entry(&cfg, &entry, "mybox").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn removes_single_and_multi_alias_ssh_hosts_cleanly() {
        let sample = concat!(
            "Host alpha\n",
            "    HostName 10.0.0.1\n",
            "    User alice\n\n",
            "Host beta gamma\n",
            "    HostName 10.0.0.2\n\n",
            "Match host *.internal\n",
            "    User ops\n",
        );
        let after_alpha = remove_ssh_config_host_text(sample, "alpha").unwrap();
        assert!(!after_alpha.contains("Host alpha"));
        assert!(!after_alpha.contains("10.0.0.1"));
        assert!(after_alpha.contains("Host beta gamma"));
        assert!(after_alpha.contains("Match host *.internal"));

        let after_beta = remove_ssh_config_host_text(&after_alpha, "beta").unwrap();
        assert!(after_beta.contains("Host gamma\n"));
        assert!(after_beta.contains("10.0.0.2"));

        assert!(remove_ssh_config_host_text(&after_beta, "missing").is_err());
    }

    #[test]
    fn reads_default_ssh_public_key_in_preference_order() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("ssh-pubkey-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_ssh_public_key_from_dir(&dir).is_err());

        std::fs::write(dir.join("id_rsa.pub"), "ssh-rsa AAAAB3NzaC1 sample@host\n").unwrap();
        let (name, key) = read_ssh_public_key_from_dir(&dir).unwrap();
        assert_eq!(name, "id_rsa.pub");
        assert!(key.starts_with("ssh-rsa "));

        std::fs::write(
            dir.join("id_ed25519.pub"),
            "ssh-ed25519 AAAAC3NzaC1 ed@host\n",
        )
        .unwrap();
        let (name2, key2) = read_ssh_public_key_from_dir(&dir).unwrap();
        assert_eq!(name2, "id_ed25519.pub");
        assert!(key2.starts_with("ssh-ed25519 "));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolves_ssh_executable_with_system_root_priority_and_path_fallback() {
        let sys_root = Path::new("/win-root");
        let sys_ssh = sys_root.join("System32/OpenSSH/ssh.exe");
        let first_dir = Path::new("/tools/git/bin");
        let second_dir = Path::new("/tools/openssh");
        let first_ssh = first_dir.join("ssh.exe");
        let second_ssh = second_dir.join("ssh.exe");
        let path_val = std::env::join_paths([Path::new(""), first_dir, second_dir]).unwrap();

        // Prefers System32\OpenSSH\ssh.exe over PATH entries.
        let got = resolve_ssh_executable(Some(sys_root), Some(path_val.as_os_str()), |p| {
            p == sys_ssh || p == first_ssh || p == second_ssh
        });
        assert_eq!(got.as_deref(), Some(sys_ssh.as_path()));

        // Falls back to first matching PATH entry, skipping empty segments (no CWD ssh.exe).
        let got = resolve_ssh_executable(Some(sys_root), Some(path_val.as_os_str()), |p| {
            p == Path::new("ssh.exe") || p == first_ssh || p == second_ssh
        });
        assert_eq!(got.as_deref(), Some(first_ssh.as_path()));

        // Skips non-existent earlier PATH dirs and finds later entry even without SystemRoot.
        let got = resolve_ssh_executable(None, Some(path_val.as_os_str()), |p| p == second_ssh);
        assert_eq!(got.as_deref(), Some(second_ssh.as_path()));

        // Never returns a CWD-relative ssh.exe from an empty PATH segment.
        let got = resolve_ssh_executable(None, Some(path_val.as_os_str()), |p| {
            p == Path::new("ssh.exe")
        });
        assert_eq!(got, None);
    }

    #[test]
    fn builds_aligned_win32_password_dialog_template() {
        fn read_u16(buf: &[u8], off: &mut usize) -> u16 {
            let v = u16::from_le_bytes([buf[*off], buf[*off + 1]]);
            *off += 2;
            v
        }
        fn read_u32(buf: &[u8], off: &mut usize) -> u32 {
            let v = u32::from_le_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
            *off += 4;
            v
        }
        fn read_utf16_nul(buf: &[u8], off: &mut usize) -> String {
            let mut units = Vec::new();
            loop {
                let u = read_u16(buf, off);
                if u == 0 {
                    break;
                }
                units.push(u);
            }
            String::from_utf16(&units).unwrap()
        }

        let title = "SSH Auth";
        let prompt = "Enter passphrase for id_ed25519:";
        let tpl = build_password_dialog_template(title, prompt);
        let mut off = 0usize;

        let dlg_style = read_u32(&tpl, &mut off);
        let dlg_ex_style = read_u32(&tpl, &mut off);
        let cdit = read_u16(&tpl, &mut off);
        off += 8; // x, y, cx, cy
        assert_ne!(dlg_style & 0x0040, 0, "DS_SETFONT must be set");
        assert_ne!(dlg_ex_style & 0x0008, 0, "WS_EX_TOPMOST must be set");
        assert_eq!(cdit, 4);
        assert_eq!(read_u16(&tpl, &mut off), 0); // menu
        assert_eq!(read_u16(&tpl, &mut off), 0); // window class
        assert_eq!(read_utf16_nul(&tpl, &mut off), title);
        assert_eq!(read_u16(&tpl, &mut off), 9); // font size
        assert_eq!(read_utf16_nul(&tpl, &mut off), "Segoe UI");

        let mut items = Vec::new();
        for _ in 0..cdit {
            while off % 4 != 0 {
                assert_eq!(tpl[off], 0, "alignment padding must be zero");
                off += 1;
            }
            assert_eq!(off % 4, 0, "DLGITEMTEMPLATE must be 4-byte aligned");
            let style = read_u32(&tpl, &mut off);
            let _ex_style = read_u32(&tpl, &mut off);
            off += 8; // x, y, cx, cy
            let id = read_u16(&tpl, &mut off);
            assert_eq!(read_u16(&tpl, &mut off), 0xFFFF);
            let class_atom = read_u16(&tpl, &mut off);
            let text = read_utf16_nul(&tpl, &mut off);
            assert_eq!(read_u16(&tpl, &mut off), 0); // extraCount
            items.push((id, class_atom, style, text));
        }
        assert_eq!(off, tpl.len());
        assert_eq!(items[0].0, IDC_PROMPT_LABEL);
        assert_eq!(items[0].1, 0x0082);
        assert_eq!(items[0].3, prompt);
        assert_eq!(items[0].2 & 0x0001_0000, 0, "static must not be WS_TABSTOP");

        // Edit box is first WS_TABSTOP and has password + autohscroll + border styles.
        assert_eq!(items[1].0, IDC_PASSWORD_EDIT);
        assert_eq!(items[1].1, 0x0081);
        assert_ne!(items[1].2 & 0x0020, 0, "ES_PASSWORD");
        assert_ne!(items[1].2 & 0x0080, 0, "ES_AUTOHSCROLL");
        assert_ne!(items[1].2 & 0x0080_0000, 0, "WS_BORDER");
        assert_ne!(items[1].2 & 0x0001_0000, 0, "WS_TABSTOP");

        assert_eq!(items[2].0, DLG_IDOK);
        assert_eq!(items[2].1, 0x0080);
        assert_eq!(items[2].3, "OK");

        assert_eq!(items[3].0, DLG_IDCANCEL);
        assert_eq!(items[3].1, 0x0080);
        assert_eq!(items[3].3, "Cancel");
    }

    #[test]
    fn plans_user_forward_recoveries_and_reconnect_auth_mode() {
        let entries = [
            ("alpha", 8080, 18080, false),
            ("alpha", 3000, 13000, true),
            ("alpha", 5432, 15432, false),
            ("beta", 9000, 19000, false),
        ];
        assert_eq!(
            plan_user_forward_recoveries(&entries, "alpha"),
            vec![(5432, 15432), (8080, 18080)]
        );
        assert_eq!(
            plan_user_forward_recoveries(&entries, "beta"),
            vec![(9000, 19000)]
        );
        assert!(plan_user_forward_recoveries(&entries, "missing").is_empty());

        assert_eq!(
            ReconnectAuthMode::for_reconnect(0, false),
            ReconnectAuthMode::AllowInteractive
        );
        assert!(ReconnectAuthMode::AllowInteractive.allows_interactive());
        assert_eq!(
            ReconnectAuthMode::for_reconnect(1, false),
            ReconnectAuthMode::BatchOnly
        );
        assert_eq!(
            ReconnectAuthMode::for_reconnect(0, true),
            ReconnectAuthMode::BatchOnly
        );
        assert!(!ReconnectAuthMode::BatchOnly.allows_interactive());
    }
}
