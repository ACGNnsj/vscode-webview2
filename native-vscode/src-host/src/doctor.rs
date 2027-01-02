//! One-shot `--doctor` diagnostics report, strict bundle sanitization, and
//! zero-dependency ZIP bundle writer (`--doctor --bundle <path>`).

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use flate2::{write::DeflateEncoder, Compression};
use serde::{Deserialize, Serialize};

use crate::{host_log, remote_diagnostics, update::InstallChannel};

/// Default number of trailing `host.log` lines included in a doctor report.
pub const DEFAULT_LOG_TAIL_LINES: usize = 50;

const ZIP_LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_VERSION_DEFLATE: u16 = 20;
const ZIP_FLAG_UTF8: u16 = 0x0800;
const ZIP_METHOD_DEFLATE: u16 = 8;
const CRC32_IEEE_POLY: u32 = 0xEDB8_8320;

/// Serializable subset of [`remote_diagnostics::RemoteStatusReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorRemoteStatus {
    pub wsl_available: bool,
    pub wsl_summary: Option<String>,
    pub ssh_path: Option<String>,
    pub ssh_version: Option<String>,
    pub ssh_agent_status: String,
    pub docker_context: Option<String>,
    pub docker_daemon: String,
}

impl From<&remote_diagnostics::RemoteStatusReport> for DoctorRemoteStatus {
    fn from(report: &remote_diagnostics::RemoteStatusReport) -> Self {
        Self {
            wsl_available: report.wsl_available,
            wsl_summary: report.wsl_summary.clone(),
            ssh_path: report.ssh_path.clone(),
            ssh_version: report.ssh_version.clone(),
            ssh_agent_status: report.ssh_agent_status.clone(),
            docker_context: report.docker_context.clone(),
            docker_daemon: report.docker_daemon.clone(),
        }
    }
}

impl DoctorRemoteStatus {
    fn to_remote_status_report(&self) -> remote_diagnostics::RemoteStatusReport {
        remote_diagnostics::RemoteStatusReport {
            wsl_available: self.wsl_available,
            wsl_summary: self.wsl_summary.clone(),
            ssh_path: self.ssh_path.clone(),
            ssh_version: self.ssh_version.clone(),
            ssh_agent_status: self.ssh_agent_status.clone(),
            docker_context: self.docker_context.clone(),
            docker_daemon: self.docker_daemon.clone(),
        }
    }
}

/// Complete diagnostic snapshot emitted by `native-vscode --doctor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub host_version: String,
    pub vscode_version: Option<String>,
    pub vscode_commit: Option<String>,
    pub target_arch: String,
    pub webview2_version: String,
    pub install_channel: String,
    pub upgrade_hint: Option<String>,
    pub install_root: Option<String>,
    pub runtime_root: Option<String>,
    pub data_root: Option<String>,
    pub open_vsx_url: String,
    pub open_vsx_is_custom: bool,
    pub offline_vsix_dirs: Vec<String>,
    pub last_startup_perf: Option<String>,
    pub remote: DoctorRemoteStatus,
    pub host_log_tail: Vec<String>,
}

impl DoctorReport {
    /// Sets the channel identifier and optional package-manager upgrade hint
    /// from an [`InstallChannel`].
    pub fn with_install_channel(mut self, channel: InstallChannel) -> Self {
        self.install_channel = channel.as_str().to_owned();
        self.upgrade_hint = channel.upgrade_hint().map(str::to_owned);
        self
    }
}

/// Returns the canonical target architecture string (`win32-x64` / `win32-arm64`).
pub fn target_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "win32-arm64"
    } else {
        "win32-x64"
    }
}

/// Queries the installed Microsoft Edge WebView2 Runtime version from the
/// Windows registry, falling back to `"unknown"` when unavailable.
pub fn detect_webview2_version() -> String {
    #[cfg(windows)]
    {
        query_webview2_registry_version().unwrap_or_else(|| "unknown".to_owned())
    }
    #[cfg(not(windows))]
    {
        "unknown".to_owned()
    }
}

#[cfg(windows)]
fn query_webview2_registry_version() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
    };

    const SUBKEYS: &[(HKEY, &str)] = &[
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
        (
            HKEY_CURRENT_USER,
            r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        ),
    ];

    let value_name: Vec<u16> = "pv".encode_utf16().chain(std::iter::once(0)).collect();
    for &(hkey, subkey) in SUBKEYS {
        let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let mut size = 0u32;
        // SAFETY: both strings are NUL-terminated and live for the duration of the call.
        let status = unsafe {
            RegGetValueW(
                hkey,
                subkey_w.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status != 0 || size <= 2 {
            continue;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: `buf` is sized for `size` bytes returned by the first query.
        let status = unsafe {
            RegGetValueW(
                hkey,
                subkey_w.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != 0 {
            continue;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let version = String::from_utf16_lossy(&buf[..len]).trim().to_owned();
        if !version.is_empty() && version != "0.0.0.0" {
            return Some(version);
        }
    }
    None
}

/// Reads up to `max_lines` trailing lines from `log_path` and sanitizes each line.
pub fn read_sanitized_log_tail(
    log_path: &Path,
    max_lines: usize,
    username: Option<&str>,
    user_home: Option<&str>,
) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(log_path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..]
        .iter()
        .map(|line| sanitize_for_bundle(line, username, user_home))
        .collect()
}

/// Renders a crisp, scannable plain-text diagnostic summary.
pub fn render_doctor_report(report: &DoctorReport) -> String {
    let mut lines = vec![
        "native-vscode doctor report".to_owned(),
        format!(
            "Host version:   native-vscode {} ({})",
            report.host_version, report.target_arch
        ),
    ];

    match (
        report.vscode_version.as_deref(),
        report.vscode_commit.as_deref(),
    ) {
        (Some(ver), Some(commit)) if !ver.is_empty() && !commit.is_empty() => {
            lines.push(format!("VS Code:        {ver} ({commit})"));
        }
        (Some(ver), _) if !ver.is_empty() => {
            lines.push(format!("VS Code:        {ver}"));
        }
        (_, Some(commit)) if !commit.is_empty() => {
            lines.push(format!("VS Code commit: {commit}"));
        }
        _ => lines.push("VS Code:        unknown".to_owned()),
    }

    lines.push(format!("WebView2:       {}", report.webview2_version));
    lines.push(format!("Install chan:   {}", report.install_channel));
    if let Some(hint) = &report.upgrade_hint {
        lines.push(format!("Upgrade hint:   {hint}"));
    }
    if let Some(path) = &report.install_root {
        lines.push(format!("Install root:   {path}"));
    }
    if let Some(path) = &report.runtime_root {
        lines.push(format!("Runtime root:   {path}"));
    }
    if let Some(path) = &report.data_root {
        lines.push(format!("Data root:      {path}"));
    }

    let gallery_tag = if report.open_vsx_is_custom {
        "custom"
    } else {
        "default"
    };
    lines.push(format!(
        "Open VSX URL:   {} ({gallery_tag})",
        report.open_vsx_url
    ));
    if report.offline_vsix_dirs.is_empty() {
        lines.push("Offline VSIX:   (none configured)".to_owned());
    } else {
        lines.push(format!(
            "Offline VSIX:   {}",
            report.offline_vsix_dirs.join("; ")
        ));
    }

    match report.last_startup_perf.as_deref() {
        Some(perf) if !perf.trim().is_empty() => {
            lines.push(format!("Last startup:   {perf}"));
        }
        _ => lines.push("Last startup:   (not recorded)".to_owned()),
    }

    lines.push(String::new());
    lines.push(remote_diagnostics::render_status_section(
        &report.remote.to_remote_status_report(),
    ));

    lines.push(String::new());
    if report.host_log_tail.is_empty() {
        lines.push("Recent host.log: (empty or not created yet)".to_owned());
    } else {
        lines.push(format!(
            "Recent host.log ({} lines):",
            report.host_log_tail.len()
        ));
        for entry in &report.host_log_tail {
            lines.push(format!("  {entry}"));
        }
    }

    lines.join("\n")
}

/// Strictly sanitizes diagnostic text before including it in a report or bundle.
///
/// Runs line-by-line through [`host_log::sanitize`] (avoiding single-line cap
/// truncation of entire log files) and [`remote_diagnostics::redact_sensitive_text`],
/// then scrubs `user_home` paths (case-insensitive, handling `\`, `/`, and JSON `\\`
/// variants) and `username` segments inside user-profile paths.
pub fn sanitize_for_bundle(text: &str, username: Option<&str>, user_home: Option<&str>) -> String {
    let mut out = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        let (line, newline) = if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };
        let sanitized_line = host_log::sanitize(line.strip_suffix('\r').unwrap_or(line));
        let redacted_line = remote_diagnostics::redact_sensitive_text(&sanitized_line);
        out.push_str(&redacted_line);
        out.push_str(newline);
    }

    if let Some(home) = user_home.map(str::trim).filter(|s| !s.is_empty()) {
        let trimmed = home.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() {
            let variants = [
                trimmed.replace('/', "\\"),
                trimmed.replace('\\', "/"),
                trimmed.replace('/', "\\").replace('\\', "\\\\"),
            ];
            for variant in variants {
                out = replace_ascii_case_insensitive(&out, &variant, "<USER_HOME>");
            }
        }
    }

    if let Some(user) = username.map(str::trim).filter(|s| !s.is_empty()) {
        let profile_patterns = [
            (format!(r"C:\Users\{user}"), r"C:\Users\<USER>"),
            (format!(r"C:\\Users\\{user}"), r"C:\\Users\\<USER>"),
            (format!("C:/Users/{user}"), "C:/Users/<USER>"),
            (format!(r"\Users\{user}"), r"\Users\<USER>"),
            (format!(r"\\Users\\{user}"), r"\\Users\\<USER>"),
            (format!("/Users/{user}"), "/Users/<USER>"),
            (format!("/home/{user}"), "/home/<USER>"),
        ];
        for (needle, replacement) in profile_patterns {
            out = replace_ascii_case_insensitive(&out, &needle, replacement);
        }
    }

    out
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_owned();
    }
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    if hay_lower.len() != haystack.len() || needle_lower.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(rel) = hay_lower[cursor..].find(&needle_lower) {
        let start = cursor + rel;
        let end = start + needle_lower.len();
        out.push_str(&haystack[cursor..start]);
        out.push_str(replacement);
        cursor = end;
    }
    out.push_str(&haystack[cursor..]);
    out
}

/// Computes the standard IEEE 802.3 CRC-32 checksum.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ CRC32_IEEE_POLY;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

struct ZipEntryMeta {
    name: String,
    crc: u32,
    compressed_len: u32,
    uncompressed_len: u32,
    local_header_offset: u32,
}

fn write_zip_entries(out: &mut Vec<u8>, entries: &[(&str, Vec<u8>)]) -> io::Result<()> {
    let mut directory: Vec<ZipEntryMeta> = Vec::with_capacity(entries.len());

    for (name, data) in entries {
        let local_header_offset = u32::try_from(out.len())
            .map_err(|_| io::Error::other("bundle exceeds 32-bit ZIP offset limit"))?;
        let crc = crc32(data);
        let uncompressed_len = u32::try_from(data.len())
            .map_err(|_| io::Error::other("bundle entry exceeds 32-bit ZIP size limit"))?;

        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        let compressed = encoder.finish()?;
        let compressed_len = u32::try_from(compressed.len())
            .map_err(|_| io::Error::other("compressed entry exceeds 32-bit ZIP size limit"))?;

        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| io::Error::other("bundle entry filename is too long"))?;

        out.extend_from_slice(&ZIP_LOCAL_FILE_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&ZIP_VERSION_DEFLATE.to_le_bytes());
        out.extend_from_slice(&ZIP_FLAG_UTF8.to_le_bytes());
        out.extend_from_slice(&ZIP_METHOD_DEFLATE.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&compressed_len.to_le_bytes());
        out.extend_from_slice(&uncompressed_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        directory.push(ZipEntryMeta {
            name: (*name).to_owned(),
            crc,
            compressed_len,
            uncompressed_len,
            local_header_offset,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| io::Error::other("central directory exceeds 32-bit ZIP offset limit"))?;

    for meta in &directory {
        let name_bytes = meta.name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| io::Error::other("bundle entry filename is too long"))?;

        out.extend_from_slice(&ZIP_CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&ZIP_VERSION_DEFLATE.to_le_bytes()); // version made by
        out.extend_from_slice(&ZIP_VERSION_DEFLATE.to_le_bytes()); // version needed
        out.extend_from_slice(&ZIP_FLAG_UTF8.to_le_bytes());
        out.extend_from_slice(&ZIP_METHOD_DEFLATE.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&meta.crc.to_le_bytes());
        out.extend_from_slice(&meta.compressed_len.to_le_bytes());
        out.extend_from_slice(&meta.uncompressed_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&meta.local_header_offset.to_le_bytes());
        out.extend_from_slice(name_bytes);
    }

    let cd_size = u32::try_from(out.len().saturating_sub(cd_offset as usize))
        .map_err(|_| io::Error::other("central directory exceeds 32-bit ZIP size limit"))?;
    let entry_count = u16::try_from(directory.len())
        .map_err(|_| io::Error::other("too many entries for standard ZIP archive"))?;

    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(())
}

fn sanitize_opt(
    value: Option<&str>,
    username: Option<&str>,
    user_home: Option<&str>,
) -> Option<String> {
    value.map(|s| sanitize_for_bundle(s, username, user_home))
}

fn sanitize_report_for_bundle(
    report: &DoctorReport,
    username: Option<&str>,
    user_home: Option<&str>,
) -> DoctorReport {
    DoctorReport {
        host_version: sanitize_for_bundle(&report.host_version, username, user_home),
        vscode_version: sanitize_opt(report.vscode_version.as_deref(), username, user_home),
        vscode_commit: sanitize_opt(report.vscode_commit.as_deref(), username, user_home),
        target_arch: sanitize_for_bundle(&report.target_arch, username, user_home),
        webview2_version: sanitize_for_bundle(&report.webview2_version, username, user_home),
        install_channel: sanitize_for_bundle(&report.install_channel, username, user_home),
        upgrade_hint: sanitize_opt(report.upgrade_hint.as_deref(), username, user_home),
        install_root: sanitize_opt(report.install_root.as_deref(), username, user_home),
        runtime_root: sanitize_opt(report.runtime_root.as_deref(), username, user_home),
        data_root: sanitize_opt(report.data_root.as_deref(), username, user_home),
        open_vsx_url: sanitize_for_bundle(&report.open_vsx_url, username, user_home),
        open_vsx_is_custom: report.open_vsx_is_custom,
        offline_vsix_dirs: report
            .offline_vsix_dirs
            .iter()
            .map(|d| sanitize_for_bundle(d, username, user_home))
            .collect(),
        last_startup_perf: sanitize_opt(report.last_startup_perf.as_deref(), username, user_home),
        remote: DoctorRemoteStatus {
            wsl_available: report.remote.wsl_available,
            wsl_summary: sanitize_opt(report.remote.wsl_summary.as_deref(), username, user_home),
            ssh_path: sanitize_opt(report.remote.ssh_path.as_deref(), username, user_home),
            ssh_version: sanitize_opt(report.remote.ssh_version.as_deref(), username, user_home),
            ssh_agent_status: sanitize_for_bundle(
                &report.remote.ssh_agent_status,
                username,
                user_home,
            ),
            docker_context: sanitize_opt(
                report.remote.docker_context.as_deref(),
                username,
                user_home,
            ),
            docker_daemon: sanitize_for_bundle(&report.remote.docker_daemon, username, user_home),
        },
        host_log_tail: report
            .host_log_tail
            .iter()
            .map(|line| sanitize_for_bundle(line, username, user_home))
            .collect(),
    }
}

/// Writes a sanitized `.zip` diagnostic bundle containing `doctor-report.txt`,
/// `doctor-report.json`, any provided `log_files` (e.g. `host.log`, `host.log.1`),
/// and `last-startup-perf.json` (when present).
///
/// Every entry is passed through [`sanitize_for_bundle`] before compression.
pub fn write_doctor_bundle(
    bundle_path: &Path,
    report: &DoctorReport,
    log_files: &[(&str, String)],
    startup_perf_json: Option<&str>,
    username: Option<&str>,
    user_home: Option<&str>,
) -> io::Result<()> {
    let sanitized_report = sanitize_report_for_bundle(report, username, user_home);
    let report_txt = sanitize_for_bundle(
        &render_doctor_report(&sanitized_report),
        username,
        user_home,
    );
    let report_json = serde_json::to_string_pretty(&sanitized_report).map_err(io::Error::other)?;

    let mut entries: Vec<(&str, Vec<u8>)> = vec![
        ("doctor-report.txt", report_txt.into_bytes()),
        ("doctor-report.json", report_json.into_bytes()),
    ];

    for (name, content) in log_files {
        let sanitized = sanitize_for_bundle(content, username, user_home);
        entries.push((name, sanitized.into_bytes()));
    }

    if let Some(perf) = startup_perf_json {
        let sanitized = sanitize_for_bundle(perf, username, user_home);
        entries.push(("last-startup-perf.json", sanitized.into_bytes()));
    }

    let mut archive = Vec::new();
    write_zip_entries(&mut archive, &entries)?;

    if let Some(parent) = bundle_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(bundle_path, archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;
    use std::io::Read;

    fn sample_report() -> DoctorReport {
        DoctorReport {
            host_version: "0.12.1".to_owned(),
            vscode_version: Some("1.99.0".to_owned()),
            vscode_commit: Some("abcdef123456".to_owned()),
            target_arch: "win32-x64".to_owned(),
            webview2_version: "132.0.2957.140".to_owned(),
            install_channel: "winget".to_owned(),
            upgrade_hint: Some("winget upgrade ACGNnsj.NativeVSCode".to_owned()),
            install_root: Some(r"C:\Users\Alice\AppData\Local\native-vscode".to_owned()),
            runtime_root: Some(r"C:\Users\Alice\AppData\Local\native-vscode".to_owned()),
            data_root: Some(r"C:\Users\Alice\AppData\Local\native-vscode\.srv-data".to_owned()),
            open_vsx_url: "https://open-vsx.org".to_owned(),
            open_vsx_is_custom: false,
            offline_vsix_dirs: vec![r"C:\Users\Alice\vsix".to_owned()],
            last_startup_perf: Some("P2 start-desktop 10ms -> P6 window-ready 250ms".to_owned()),
            remote: DoctorRemoteStatus {
                wsl_available: true,
                wsl_summary: Some("default: Ubuntu-24.04".to_owned()),
                ssh_path: Some(r"C:\Windows\System32\OpenSSH\ssh.exe".to_owned()),
                ssh_version: Some("OpenSSH_for_Windows_9.5p1".to_owned()),
                ssh_agent_status: "running (1 key)".to_owned(),
                docker_context: Some("desktop-linux".to_owned()),
                docker_daemon: "reachable (Server 27.5.1)".to_owned(),
            },
            host_log_tail: vec!["INFO startup complete".to_owned()],
        }
    }

    fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
    }

    fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    }

    fn parse_zip(bytes: &[u8]) -> Vec<(String, String)> {
        assert!(bytes.len() >= 22);
        let eocd = bytes.len() - 22;
        assert_eq!(read_u32_le(bytes, eocd), ZIP_EOCD_SIG);
        let entry_count = read_u16_le(bytes, eocd + 10) as usize;
        let cd_offset = read_u32_le(bytes, eocd + 16) as usize;

        let mut results = Vec::with_capacity(entry_count);
        let mut cd_pos = cd_offset;
        for _ in 0..entry_count {
            assert_eq!(read_u32_le(bytes, cd_pos), ZIP_CENTRAL_DIR_HEADER_SIG);
            let method = read_u16_le(bytes, cd_pos + 10);
            assert_eq!(method, ZIP_METHOD_DEFLATE);
            let expected_crc = read_u32_le(bytes, cd_pos + 16);
            let comp_len = read_u32_le(bytes, cd_pos + 20) as usize;
            let uncomp_len = read_u32_le(bytes, cd_pos + 24) as usize;
            let name_len = read_u16_le(bytes, cd_pos + 28) as usize;
            let extra_len = read_u16_le(bytes, cd_pos + 30) as usize;
            let comment_len = read_u16_le(bytes, cd_pos + 32) as usize;
            let local_off = read_u32_le(bytes, cd_pos + 42) as usize;
            let name =
                String::from_utf8(bytes[cd_pos + 46..cd_pos + 46 + name_len].to_vec()).unwrap();
            cd_pos += 46 + name_len + extra_len + comment_len;

            assert_eq!(read_u32_le(bytes, local_off), ZIP_LOCAL_FILE_HEADER_SIG);
            let l_name_len = read_u16_le(bytes, local_off + 26) as usize;
            let l_extra_len = read_u16_le(bytes, local_off + 28) as usize;
            let data_start = local_off + 30 + l_name_len + l_extra_len;
            let compressed = &bytes[data_start..data_start + comp_len];

            let mut decoder = DeflateDecoder::new(compressed);
            let mut decompressed = Vec::new();
            decoder.read_to_end(&mut decompressed).unwrap();
            assert_eq!(decompressed.len(), uncomp_len);
            assert_eq!(crc32(&decompressed), expected_crc);
            results.push((name, String::from_utf8(decompressed).unwrap()));
        }
        results
    }

    #[test]
    fn crc32_matches_ieee_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn render_doctor_report_includes_all_sections() {
        let rendered = render_doctor_report(&sample_report());
        for expected in [
            "native-vscode 0.12.1 (win32-x64)",
            "VS Code:        1.99.0 (abcdef123456)",
            "WebView2:       132.0.2957.140",
            "Install chan:   winget",
            "Upgrade hint:   winget upgrade ACGNnsj.NativeVSCode",
            "Open VSX URL:   https://open-vsx.org (default)",
            r"Offline VSIX:   C:\Users\Alice\vsix",
            "Last startup:   P2 start-desktop 10ms -> P6 window-ready 250ms",
            "Remote diagnostics:",
            "WSL:          available (default: Ubuntu-24.04)",
            "Recent host.log (1 lines):",
            "INFO startup complete",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
    }

    #[test]
    fn sanitize_for_bundle_redacts_secrets_and_user_paths() {
        let raw = concat!(
            "GET /?wsl=Ubuntu&wslKey=wsl_secret_1&token=tok_secret_2\n",
            "Authorization: Bearer bearer_secret_3\n",
            "Authorization: Basic basic_secret_4\n",
            "password=pw_secret_5 api_key:key_secret_6\n",
            "url=https://bob:url_pw_7@example.com/api\n",
            "path=c:\\users\\alice\\Documents\\secret.txt\n",
            "json=\"C:\\\\Users\\\\Alice\\\\AppData\"\n",
            "posix=C:/Users/Alice/project\n",
        );
        let out = sanitize_for_bundle(raw, Some("Alice"), Some(r"C:\Users\Alice"));
        for secret in [
            "wsl_secret_1",
            "tok_secret_2",
            "bearer_secret_3",
            "basic_secret_4",
            "pw_secret_5",
            "key_secret_6",
            "url_pw_7",
            "alice",
            "Alice",
        ] {
            assert!(!out.contains(secret), "leaked {secret:?} in:\n{out}");
        }
        assert!(out.contains("<USER_HOME>"), "{out}");
        assert!(out.contains("https://***@example.com/api"), "{out}");
    }

    #[test]
    fn write_doctor_bundle_produces_valid_sanitized_zip() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("doctor-bundle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bundle = dir.join("diag.zip");

        let report = sample_report();
        let logs = vec![
            (
                "host.log",
                "INFO start C:\\Users\\Alice\\repo\n\
                 WARN Authorization: Bearer leak_token_999\n\
                 ERROR https://alice:leak_pw_888@example.com/?tkn=leak_tkn_777\n"
                    .to_owned(),
            ),
            (
                "host.log.1",
                "INFO older log password=old_pw_666\n".to_owned(),
            ),
        ];
        let perf = r#"{"marks":[["P2 start-desktop",10],["P6 window-ready",250]]}"#;

        write_doctor_bundle(
            &bundle,
            &report,
            &logs,
            Some(perf),
            Some("Alice"),
            Some(r"C:\Users\Alice"),
        )
        .unwrap();

        let bytes = fs::read(&bundle).unwrap();
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        let entries = parse_zip(&bytes);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "doctor-report.txt",
                "doctor-report.json",
                "host.log",
                "host.log.1",
                "last-startup-perf.json",
            ]
        );

        for (name, content) in &entries {
            for leaked in [
                "leak_token_999",
                "leak_pw_888",
                "leak_tkn_777",
                "old_pw_666",
                "Alice",
                "alice",
            ] {
                assert!(
                    !content.contains(leaked),
                    "entry {name} leaked {leaked:?}:\n{content}"
                );
            }
        }

        let json_entry = entries
            .iter()
            .find(|(n, _)| n == "doctor-report.json")
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_entry.1).unwrap();
        assert_eq!(parsed["install_channel"], "winget");
        assert_eq!(parsed["target_arch"], "win32-x64");

        let _ = fs::remove_dir_all(&dir);
    }
}
