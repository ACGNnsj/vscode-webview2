//! Native Windows ConPTY integrated terminal backend for local Workbench windows.
//! Exposes allowlisted local shell profiles (`pwsh`, `powershell`, `cmd`, `git-bash`),
//! spawns shells inside a Windows Pseudo Console bound to a kill-on-close JobObject,
//! and bridges terminal I/O over an authenticated loopback WebSocket (`/terminal/ws`).

use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::Semaphore;

pub const MAX_CONPTY_SESSIONS: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WS_INPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellProfile {
    pub id: String,
    pub label: String,
    pub executable: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct ConPtyManager {
    key: String,
    sessions: Arc<Semaphore>,
}

impl ConPtyManager {
    pub fn new() -> Self {
        Self {
            key: crate::docker::random_token(),
            sessions: Arc::new(Semaphore::new(MAX_CONPTY_SESSIONS)),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn verify_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.key.as_bytes(), candidate.as_bytes())
    }
}

impl Default for ConPtyManager {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_CONPTY: OnceLock<Arc<ConPtyManager>> = OnceLock::new();

pub fn global() -> &'static Arc<ConPtyManager> {
    GLOBAL_CONPTY.get_or_init(|| Arc::new(ConPtyManager::new()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Detects allowlisted Windows shells available on the host.
pub fn detect_available_shells() -> Vec<ShellProfile> {
    let mut shells = Vec::new();
    if let Some(pwsh) = find_in_path("pwsh.exe") {
        shells.push(ShellProfile {
            id: "pwsh".to_owned(),
            label: "PowerShell 7".to_owned(),
            executable: pwsh.to_string_lossy().into_owned(),
            args: vec!["-NoLogo".to_owned()],
            env: BTreeMap::new(),
        });
    }
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let win_ps = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if win_ps.is_file() || find_in_path("powershell.exe").is_some() {
        let exe = if win_ps.is_file() {
            win_ps.to_string_lossy().into_owned()
        } else {
            "powershell.exe".to_owned()
        };
        shells.push(ShellProfile {
            id: "powershell".to_owned(),
            label: "Windows PowerShell".to_owned(),
            executable: exe,
            args: vec!["-NoLogo".to_owned()],
            env: BTreeMap::new(),
        });
    }
    let cmd_exe = system_root.join("System32").join("cmd.exe");
    let cmd_str = if cmd_exe.is_file() {
        cmd_exe.to_string_lossy().into_owned()
    } else {
        "cmd.exe".to_owned()
    };
    shells.push(ShellProfile {
        id: "cmd".to_owned(),
        label: "Command Prompt".to_owned(),
        executable: cmd_str,
        args: Vec::new(),
        env: BTreeMap::new(),
    });
    let git_candidates = [
        std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"Git\bin\bash.exe")),
        std::env::var_os("LocalAppData")
            .map(|p| PathBuf::from(p).join(r"Programs\Git\bin\bash.exe")),
    ];
    if let Some(git_bash) = git_candidates.into_iter().flatten().find(|p| p.is_file()) {
        shells.push(ShellProfile {
            id: "git-bash".to_owned(),
            label: "Git Bash".to_owned(),
            executable: git_bash.to_string_lossy().into_owned(),
            args: vec!["--login".to_owned(), "-i".to_owned()],
            env: BTreeMap::new(),
        });
    }
    merge_shell_profiles(&mut shells, load_custom_profiles());
    shells
}

fn merge_shell_profiles(base: &mut Vec<ShellProfile>, custom: Vec<ShellProfile>) {
    for profile in custom {
        if let Some(existing) = base
            .iter_mut()
            .find(|item| item.id.eq_ignore_ascii_case(&profile.id))
        {
            *existing = profile;
        } else {
            base.push(profile);
        }
    }
}

pub fn resolve_shell_from(
    shells: &[ShellProfile],
    requested: Option<&str>,
) -> Result<ShellProfile, String> {
    if let Some(id) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return shells
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(id))
            .cloned()
            .ok_or_else(|| format!("unsupported or unavailable shell profile '{id}'"));
    }
    shells
        .first()
        .cloned()
        .ok_or_else(|| "no supported local shell found on this system".to_owned())
}

fn is_valid_shell_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn default_shell_pref_path() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(local)
                .join("native-vscode")
                .join("local-terminal-profile.json"),
        );
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".native-vscode")
                .join("local-terminal-profile.json")
        })
}

pub fn load_default_shell_from(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let id = val
        .get("defaultShell")
        .and_then(serde_json::Value::as_str)?
        .trim();
    is_valid_shell_id(id).then(|| id.to_owned())
}

pub fn load_default_shell() -> Option<String> {
    let path = default_shell_pref_path()?;
    load_default_shell_from(&path)
}

pub fn save_default_shell_to(path: &Path, shell_id: &str) -> Result<String, String> {
    let id = shell_id.trim();
    if !is_valid_shell_id(id) {
        return Err(format!("invalid shell profile id '{shell_id}'"));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create terminal profile dir: {e}"))?;
    }
    let body = serde_json::json!({ "defaultShell": id }).to_string();
    std::fs::write(path, body).map_err(|e| format!("write terminal profile: {e}"))?;
    Ok(id.to_owned())
}

pub fn save_default_shell(shell_id: &str) -> Result<String, String> {
    let shells = detect_available_shells();
    let matched = resolve_shell_from(&shells, Some(shell_id))?;
    let path = default_shell_pref_path()
        .ok_or_else(|| "cannot locate user profile directory for terminal settings".to_owned())?;
    save_default_shell_to(&path, &matched.id)
}

pub fn custom_profiles_path() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(local)
                .join("native-vscode")
                .join("local-terminal-profiles.json"),
        );
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".native-vscode")
                .join("local-terminal-profiles.json")
        })
}

fn is_safe_shell_string(s: &str) -> bool {
    !s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Parses custom shell profiles from JSON (`{"profiles": [...]}`).
/// When `check_exists` is true, each executable must either exist on disk or resolve via `PATH`.
pub fn parse_custom_profiles_json(raw: &str, check_exists: bool) -> Vec<ShellProfile> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(items) = val.get("profiles").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_shell_id(s))
        else {
            continue;
        };
        let Some(exe_raw) = obj
            .get("executable")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && is_safe_shell_string(s))
        else {
            continue;
        };
        let executable = if check_exists {
            let p = Path::new(exe_raw);
            if p.is_file() {
                exe_raw.to_owned()
            } else if let Some(found) = find_in_path(exe_raw) {
                found.to_string_lossy().into_owned()
            } else {
                continue;
            }
        } else {
            exe_raw.to_owned()
        };
        let label = obj
            .get("label")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && is_safe_shell_string(s))
            .unwrap_or(id)
            .to_owned();
        let args = obj
            .get("args")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|s| is_safe_shell_string(s))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut env = BTreeMap::new();
        if let Some(env_obj) = obj.get("env").and_then(serde_json::Value::as_object) {
            for (k, v) in env_obj {
                if let Some(vs) = v.as_str() {
                    if !k.is_empty()
                        && !k.contains('=')
                        && !k.contains('\0')
                        && !vs.contains('\0')
                    {
                        env.insert(k.clone(), vs.to_owned());
                    }
                }
            }
        }
        out.push(ShellProfile {
            id: id.to_owned(),
            label,
            executable,
            args,
            env,
        });
    }
    out
}

pub fn load_custom_profiles_from(path: &Path) -> Vec<ShellProfile> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_custom_profiles_json(&raw, true)
}

pub fn load_custom_profiles() -> Vec<ShellProfile> {
    let Some(path) = custom_profiles_path() else {
        return Vec::new();
    };
    load_custom_profiles_from(&path)
}

pub fn ensure_custom_profiles_file_at(path: &Path) -> Result<PathBuf, String> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create terminal profiles dir: {e}"))?;
        }
        let template = serde_json::json!({
            "profiles": []
        });
        let body = serde_json::to_string_pretty(&template)
            .map_err(|e| format!("serialize terminal profiles template: {e}"))?;
        std::fs::write(path, format!("{body}\n"))
            .map_err(|e| format!("write terminal profiles file: {e}"))?;
    }
    Ok(path.to_path_buf())
}

pub fn ensure_custom_profiles_file() -> Result<PathBuf, String> {
    let path = custom_profiles_path()
        .ok_or_else(|| "cannot locate user profile directory for terminal profiles".to_owned())?;
    ensure_custom_profiles_file_at(&path)
}

/// Builds a Win32 `CREATE_UNICODE_ENVIRONMENT` UTF-16 block from `(key, value)` pairs,
/// injecting `TERM=xterm-256color`, `COLORTERM=truecolor`, and `VSCODE_INJECTION=0`
/// when not already defined.
pub fn build_unicode_env_block(base_env: &[(String, String)]) -> Vec<u16> {
    build_unicode_env_block_with_overrides(base_env, &BTreeMap::new())
}

pub fn build_unicode_env_block_with_overrides(
    base_env: &[(String, String)],
    overrides: &BTreeMap<String, String>,
) -> Vec<u16> {
    let mut entries: Vec<(String, String)> = base_env
        .iter()
        .filter(|(k, v)| {
            !k.is_empty() && !k.contains('=') && !k.contains('\0') && !v.contains('\0')
        })
        .cloned()
        .collect();
    for (k, v) in overrides {
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            continue;
        }
        if let Some(existing) = entries.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            existing.1 = v.clone();
        } else {
            entries.push((k.clone(), v.clone()));
        }
    }
    for (key, default_val) in [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("VSCODE_INJECTION", "0"),
    ] {
        if !entries.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
            entries.push((key.to_owned(), default_val.to_owned()));
        }
    }
    entries.sort_by_key(|a| a.0.to_ascii_uppercase());
    let mut wide = Vec::new();
    for (k, v) in entries {
        for unit in k.encode_utf16() {
            wide.push(unit);
        }
        wide.push(b'=' as u16);
        for unit in v.encode_utf16() {
            wide.push(unit);
        }
        wide.push(0);
    }
    wide.push(0);
    wide
}

pub fn resolve_cwd(raw: Option<&str>) -> PathBuf {
    if let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        if !candidate.bytes().any(|b| b < 0x20 || b == 0x7f) {
            let p = Path::new(candidate);
            if p.is_dir() {
                return p.to_path_buf();
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from(r"C:\"))
}

pub fn clamp_dimensions(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(20, 500), rows.clamp(5, 200))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRequest {
    pub token: String,
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame {
    Input(String),
    Resize { cols: u16, rows: u16 },
}

pub fn parse_open_request(raw: &str) -> Result<OpenRequest, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| "invalid terminal open JSON".to_owned())?;
    if val.get("type").and_then(serde_json::Value::as_str) != Some("open") {
        return Err("expected terminal open handshake frame".to_owned());
    }
    let token = val
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing terminal authentication token".to_owned())?
        .to_owned();
    let shell = val
        .get("shell")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let cwd = val
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let cols = val
        .get("cols")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(100);
    let rows = val
        .get("rows")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(30);
    let (cols, rows) = clamp_dimensions(cols, rows);
    Ok(OpenRequest {
        token,
        shell,
        cwd,
        cols,
        rows,
    })
}

pub fn parse_client_frame(raw: &str) -> Option<ClientFrame> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    match val.get("type").and_then(serde_json::Value::as_str)? {
        "input" => {
            let data = val.get("data").and_then(serde_json::Value::as_str)?;
            if data.len() > MAX_WS_INPUT_BYTES {
                return None;
            }
            Some(ClientFrame::Input(data.to_owned()))
        }
        "resize" => {
            let cols = val
                .get("cols")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())?;
            let rows = val
                .get("rows")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())?;
            let (cols, rows) = clamp_dimensions(cols, rows);
            Some(ClientFrame::Resize { cols, rows })
        }
        _ => None,
    }
}

#[cfg(windows)]
mod win_pty {
    use super::ShellProfile;
    use std::{
        ffi::OsStr,
        io,
        mem::{size_of, zeroed},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::{
            Console::{ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON},
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Pipes::CreatePipe,
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
                InitializeProcThreadAttributeList, ResumeThread, UpdateProcThreadAttribute,
                WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
                EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW,
            },
        },
    };

    pub struct PseudoConsole {
        handle: HPCON,
    }

    // SAFETY: Windows HPCON handles are process-global kernel objects safe to move across threads
    // when accessed exclusively by the owning ConPTY writer loop.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe impl Send for PseudoConsole {}

    impl PseudoConsole {
        pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let size = COORD {
                X: cols as i16,
                Y: rows as i16,
            };
            // SAFETY: `self.handle` is a live HPCON owned by `self`.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let hr = unsafe { ResizePseudoConsole(self.handle, size) };
            if hr != 0 {
                return Err(io::Error::from_raw_os_error(hr));
            }
            Ok(())
        }
    }

    impl Drop for PseudoConsole {
        fn drop(&mut self) {
            // SAFETY: `self.handle` is closed exactly once on drop.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            unsafe {
                ClosePseudoConsole(self.handle);
            }
        }
    }

    pub struct SpawnedPty {
        pub pty: PseudoConsole,
        pub input_write: OwnedHandle,
        pub output_read: OwnedHandle,
        pub process: OwnedHandle,
        pub _job: OwnedHandle,
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn quote_win_arg(arg: &str) -> String {
        if arg.is_empty() || arg.contains([' ', '\t', '"']) {
            format!("\"{}\"", arg.replace('"', "\\\""))
        } else {
            arg.to_owned()
        }
    }

    pub fn build_command_line(profile: &ShellProfile) -> String {
        let mut parts = vec![quote_win_arg(&profile.executable)];
        for a in &profile.args {
            parts.push(quote_win_arg(a));
        }
        parts.join(" ")
    }

    pub fn spawn(
        profile: &ShellProfile,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> io::Result<SpawnedPty> {
        // SAFETY: All Win32 handles and attribute lists are initialized, checked for failure,
        // and wrapped in RAII types (`OwnedHandle` / `PseudoConsole`) before returning.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            let mut in_read: HANDLE = null_mut();
            let mut in_write: HANDLE = null_mut();
            if CreatePipe(&mut in_read, &mut in_write, null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            let in_read = OwnedHandle::from_raw_handle(in_read);
            let in_write = OwnedHandle::from_raw_handle(in_write);

            let mut out_read: HANDLE = null_mut();
            let mut out_write: HANDLE = null_mut();
            if CreatePipe(&mut out_read, &mut out_write, null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            let out_read = OwnedHandle::from_raw_handle(out_read);
            let out_write = OwnedHandle::from_raw_handle(out_write);

            let size = COORD {
                X: cols as i16,
                Y: rows as i16,
            };
            let mut hpc: HPCON = zeroed();
            let hr = CreatePseudoConsole(
                size,
                in_read.as_raw_handle(),
                out_write.as_raw_handle(),
                0,
                &mut hpc,
            );
            if hr != 0 {
                return Err(io::Error::from_raw_os_error(hr));
            }
            let pty = PseudoConsole { handle: hpc };
            // ConPTY duplicated its ends; close the parent's copies immediately so EOF works.
            drop(in_read);
            drop(out_write);

            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }

            let mut attr_size: usize = 0;
            let _ = InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut attr_size);
            if attr_size == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut attr_buf = vec![0u8; attr_size];
            let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
                return Err(io::Error::last_os_error());
            }
            struct AttrGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
            impl Drop for AttrGuard {
                fn drop(&mut self) {
                    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                    unsafe {
                        DeleteProcThreadAttributeList(self.0);
                    }
                }
            }
            let _attr_guard = AttrGuard(attr_list);

            if UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const _,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }

            let mut si: STARTUPINFOEXW = zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.lpAttributeList = attr_list;
            let mut pi: PROCESS_INFORMATION = zeroed();

            let mut cmd_wide = to_wide_null(OsStr::new(&build_command_line(profile)));
            let cwd_wide = to_wide_null(cwd.as_os_str());
            let base_env: Vec<(String, String)> = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect();
            let env_block =
                super::build_unicode_env_block_with_overrides(&base_env, &profile.env);
            let created = CreateProcessW(
                null(),
                cmd_wide.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                env_block.as_ptr() as *const _,
                cwd_wide.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            );
            if created == 0 {
                return Err(io::Error::last_os_error());
            }
            let process = OwnedHandle::from_raw_handle(pi.hProcess);
            let thread = OwnedHandle::from_raw_handle(pi.hThread);
            if AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) == 0 {
                return Err(io::Error::last_os_error());
            }
            if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            drop(thread);

            Ok(SpawnedPty {
                pty,
                input_write: in_write,
                output_read: out_read,
                process,
                _job: job,
            })
        }
    }

    pub fn read_pipe(file: &mut std::fs::File, buf: &mut [u8]) -> io::Result<usize> {
        use std::io::Read as _;
        match file.read(buf) {
            Ok(n) => Ok(n),
            Err(err) if err.raw_os_error() == Some(109) => Ok(0),
            Err(err) => Err(err),
        }
    }

    pub fn write_pipe(file: &mut std::fs::File, data: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        file.write_all(data)
    }

    pub fn wait_exit_code(process: &OwnedHandle) -> i32 {
        // SAFETY: `process` is a live process handle owned by the session.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            let _ = WaitForSingleObject(process.as_raw_handle(), INFINITE);
            let mut code: u32 = 0;
            if GetExitCodeProcess(process.as_raw_handle(), &mut code) != 0 {
                code as i32
            } else {
                0
            }
        }
    }
}

#[cfg(windows)]
pub async fn serve_terminal_ws<S>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    manager: &Arc<ConPtyManager>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let Ok(_permit) = manager.sessions.clone().try_acquire_owned() else {
        let _ = socket
            .send(Message::Text(
                serde_json::json!({ "type": "error", "error": "terminal session limit reached" })
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    };

    let first_msg = match tokio::time::timeout(HANDSHAKE_TIMEOUT, socket.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text,
        _ => return,
    };
    let open = match parse_open_request(first_msg.as_str()) {
        Ok(req) => req,
        Err(err) => {
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({ "type": "error", "error": err })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };
    if !manager.verify_token(&open.token) {
        let _ = socket
            .send(Message::Text(
                serde_json::json!({ "type": "error", "error": "unauthorized terminal request" })
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    }

    let shells = detect_available_shells();
    let saved_default = if open.shell.is_none() {
        load_default_shell()
    } else {
        None
    };
    let requested_shell = open.shell.as_deref().or(saved_default.as_deref());
    let profile = match resolve_shell_from(&shells, requested_shell)
        .or_else(|_| resolve_shell_from(&shells, None))
    {
        Ok(p) => p,
        Err(err) => {
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({ "type": "error", "error": err })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };
    let cwd = resolve_cwd(open.cwd.as_deref());
    let profile_for_spawn = profile.clone();
    let cwd_for_spawn = cwd.clone();
    let cols = open.cols;
    let rows = open.rows;
    let spawned = match tokio::task::spawn_blocking(move || {
        win_pty::spawn(&profile_for_spawn, &cwd_for_spawn, cols, rows)
    })
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({
                        "type": "error",
                        "error": format!("failed to start {}: {err}", profile.label),
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            return;
        }
        Err(err) => {
            let _ = socket
                .send(Message::Text(
                    serde_json::json!({ "type": "error", "error": format!("spawn task: {err}") })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    let _ = socket
        .send(Message::Text(
            serde_json::json!({
                "type": "ready",
                "shell": profile.id,
                "label": profile.label,
            })
            .to_string()
            .into(),
        ))
        .await;

    let (mut ws_sink, mut ws_stream) = socket.split();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(128);
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<ClientFrame>(128);

    let win_pty::SpawnedPty {
        pty,
        input_write,
        output_read,
        process,
        _job,
    } = spawned;

    let reader_out = out_tx.clone();
    let reader_task = tokio::task::spawn_blocking(move || {
        let mut output_file = std::fs::File::from(output_read);
        let mut buf = [0u8; 4096];
        loop {
            match win_pty::read_pipe(&mut output_file, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let frame = serde_json::json!({ "type": "data", "data": text }).to_string();
                    if reader_out.blocking_send(frame).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let code = win_pty::wait_exit_code(&process);
        let _ = reader_out
            .blocking_send(serde_json::json!({ "type": "exit", "code": code }).to_string());
    });

    let writer_task = tokio::task::spawn_blocking(move || {
        let _keep_job = _job;
        let mut input_file = std::fs::File::from(input_write);
        while let Some(frame) = in_rx.blocking_recv() {
            match frame {
                ClientFrame::Input(data) => {
                    if win_pty::write_pipe(&mut input_file, data.as_bytes()).is_err() {
                        break;
                    }
                }
                ClientFrame::Resize { cols, rows } => {
                    let _ = pty.resize(cols, rows);
                }
            }
        }
        drop(pty);
    });

    let send_loop = async {
        while let Some(payload) = out_rx.recv().await {
            if ws_sink.send(Message::Text(payload.into())).await.is_err() {
                break;
            }
        }
    };

    let recv_loop = async {
        while let Some(msg) = ws_stream.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    if let Some(frame) = parse_client_frame(text.as_str()) {
                        if in_tx.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => {}
            }
        }
    };

    tokio::select! {
        _ = send_loop => {}
        _ = recv_loop => {}
    }

    drop(in_tx);
    drop(out_tx);
    let _ = writer_task.await;
    reader_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_shell_from_selects_requested_or_default_and_rejects_unknown() {
        let shells = vec![
            ShellProfile {
                id: "pwsh".to_owned(),
                label: "PowerShell 7".to_owned(),
                executable: r"C:\Program Files\PowerShell\7\pwsh.exe".to_owned(),
                args: vec!["-NoLogo".to_owned()],
                env: BTreeMap::new(),
            },
            ShellProfile {
                id: "cmd".to_owned(),
                label: "Command Prompt".to_owned(),
                executable: r"C:\Windows\System32\cmd.exe".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
        ];
        assert_eq!(resolve_shell_from(&shells, None).unwrap().id, "pwsh");
        assert_eq!(resolve_shell_from(&shells, Some("CMD")).unwrap().id, "cmd");
        assert!(resolve_shell_from(&shells, Some("evil.exe")).is_err());
    }

    #[test]
    fn parse_open_request_and_client_frames_validate_and_clamp() {
        let open = parse_open_request(
            r#"{"type":"open","token":"abc123","shell":"pwsh","cols":9999,"rows":2}"#,
        )
        .expect("valid open");
        assert_eq!(open.token, "abc123");
        assert_eq!(open.shell.as_deref(), Some("pwsh"));
        assert_eq!(open.cols, 500);
        assert_eq!(open.rows, 5);
        assert!(parse_open_request(r#"{"type":"open","token":""}"#).is_err());

        assert_eq!(
            parse_client_frame(r#"{"type":"input","data":"dir\r"}"#),
            Some(ClientFrame::Input("dir\r".to_owned()))
        );
        assert_eq!(
            parse_client_frame(r#"{"type":"resize","cols":120,"rows":40}"#),
            Some(ClientFrame::Resize {
                cols: 120,
                rows: 40
            })
        );
        assert_eq!(parse_client_frame(r#"{"type":"unknown"}"#), None);
    }

    #[test]
    fn conpty_manager_verifies_token_in_constant_time() {
        let mgr = ConPtyManager::new();
        assert!(mgr.verify_token(mgr.key()));
        assert!(!mgr.verify_token("wrong-token"));
        assert!(!mgr.verify_token(""));
    }

    #[test]
    fn default_shell_pref_roundtrips_and_rejects_invalid_ids() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!(
                "nvsc-conpty-pref-{}",
                crate::docker::random_token()
            ));
        let file = dir.join("local-terminal-profile.json");
        assert_eq!(load_default_shell_from(&file), None);
        assert_eq!(
            save_default_shell_to(&file, "git-bash").expect("save pref"),
            "git-bash"
        );
        assert_eq!(load_default_shell_from(&file).as_deref(), Some("git-bash"));
        assert!(save_default_shell_to(&file, "bad shell;rm").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_unicode_env_block_injects_term_and_preserves_existing() {
        let block = build_unicode_env_block(&[
            ("Path".to_owned(), r"C:\Windows".to_owned()),
            ("TERM".to_owned(), "xterm".to_owned()),
        ]);
        assert!(block.ends_with(&[0, 0]));
        let decoded = String::from_utf16_lossy(&block);
        assert!(decoded.contains("TERM=xterm\0"));
        assert!(decoded.contains("COLORTERM=truecolor\0"));
        assert!(decoded.contains("VSCODE_INJECTION=0\0"));
        assert!(decoded.contains(r"Path=C:\Windows"));
    }

    #[test]
    fn custom_profiles_parse_merge_and_override_env() {
        let raw = r#"{
            "profiles": [
                {
                    "id": "nushell",
                    "label": "Nushell",
                    "executable": "C:\\Program Files\\nu\\bin\\nu.exe",
                    "args": ["-l"],
                    "env": { "NU_LOG_LEVEL": "info", "TERM": "xterm-direct" }
                },
                {
                    "id": "bad id!",
                    "executable": "cmd.exe"
                },
                {
                    "id": "pwsh",
                    "label": "PowerShell Custom",
                    "executable": "pwsh.exe",
                    "args": ["-NoProfile"]
                }
            ]
        }"#;
        let parsed = parse_custom_profiles_json(raw, false);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "nushell");
        assert_eq!(parsed[0].args, vec!["-l"]);
        let nu_level = parsed[0].env.get("NU_LOG_LEVEL");
        assert_eq!(nu_level.map(String::as_str), Some("info"));

        let mut base = vec![ShellProfile {
            id: "pwsh".to_owned(),
            label: "PowerShell 7".to_owned(),
            executable: "pwsh.exe".to_owned(),
            args: vec!["-NoLogo".to_owned()],
            env: BTreeMap::new(),
        }];
        merge_shell_profiles(&mut base, parsed.clone());
        assert_eq!(base.len(), 2);
        assert_eq!(base[0].label, "PowerShell Custom");
        assert_eq!(base[1].id, "nushell");

        let base_env = vec![("PATH".to_owned(), r"C:\Windows".to_owned())];
        let block = build_unicode_env_block_with_overrides(&base_env, &parsed[0].env);
        let decoded = String::from_utf16(&block).expect("valid utf16");
        let entries: Vec<&str> = decoded.split('\0').filter(|s| !s.is_empty()).collect();
        assert!(entries.contains(&"NU_LOG_LEVEL=info"));
        assert!(entries.contains(&"TERM=xterm-direct"));
        assert!(entries.contains(&"COLORTERM=truecolor"));
    }

    #[test]
    fn ensure_custom_profiles_file_creates_template_once() {
        let dir = std::env::temp_dir().join(format!(
            "nvsc-conpty-profiles-{}",
            crate::docker::random_token()
        ));
        let path = dir.join("local-terminal-profiles.json");
        let created = ensure_custom_profiles_file_at(&path).expect("create template");
        assert_eq!(created, path);
        let content = std::fs::read_to_string(&path).expect("read template");
        assert!(content.contains("\"profiles\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
