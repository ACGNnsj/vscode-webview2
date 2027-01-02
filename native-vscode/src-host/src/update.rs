//! Startup check for a newer published release.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The release a newer published build advertises.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Update {
    pub version: String,
    pub sha256: String,
    pub bytes: u64,
    pub url: String,
}

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PENDING_FILE: &str = "pending-update.json";
const DOWNLOAD_DIR: &str = "downloads";

/// A downloaded release waiting for manual install.
///
/// The file is trusted only while its size and SHA-256 still match; a missing
/// or tampered artifact clears the pending hint instead of pointing at it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub version: String,
    pub sha256: String,
    pub bytes: u64,
    pub url: String,
    pub file: PathBuf,
}

/// Ask the bundled Node runtime whether a newer release exists, on the
/// caller's Tokio runtime.
///
/// `Ok(None)` means the helper answered that this build is current. Failures
/// are errors: the caller decides whether to stay silent (startup) or report
/// them (a manual check). `check` is the blocking wrapper for callers that
/// are not already inside an async context.
fn host_target_platform() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "win32-arm64"
    } else {
        "win32-x64"
    }
}

pub async fn check_async(
    vendor: &Path,
    scripts: &Path,
    current: &str,
) -> Result<Option<Update>, String> {
    let node = vendor.join("vscode-server").join("node.exe");
    let script = scripts.join("update.cjs");
    if !script.is_file() {
        return Err("update helper is missing".to_owned());
    }
    let mut command = tokio::process::Command::new(&node);
    command
        .arg(&script)
        .arg("check")
        .arg("--current")
        .arg(current)
        .arg("--platform")
        .arg(host_target_platform())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|error| error.to_string())?;
    let output = tokio::time::timeout(CHECK_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "update check timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("update helper failed".to_owned());
    }
    parse(&String::from_utf8_lossy(&output.stdout))
}

/// The ambient Tokio runtime when a blocking helper may safely drive work on
/// it. Only a multi-thread runtime qualifies: its worker threads keep the IO
/// and timer drivers advancing while `Handle::block_on` waits on this thread
/// (the host runtime enables all drivers). A current-thread runtime advances
/// its drivers only while its own `Runtime::block_on` runs somewhere, so a
/// blocking call under a bare `rt.enter()` would hang on timers or IO; those
/// callers get a private current-thread runtime instead.
fn reusable_runtime() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current()
        .ok()
        .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}

/// Blocking wrapper around [`check_async`]. A blocking caller on the
/// multi-thread host runtime (such as a `spawn_blocking` task) reuses that
/// runtime through [`reusable_runtime`]; callers with no runtime context, or
/// only a current-thread runtime, get a private current-thread runtime.
/// Must not be called from an async context: use [`check_async`] there.
pub fn check(vendor: &Path, scripts: &Path, current: &str) -> Result<Option<Update>, String> {
    if !scripts.join("update.cjs").is_file() {
        return Err("update helper is missing".to_owned());
    }
    match reusable_runtime() {
        Some(handle) => handle.block_on(check_async(vendor, scripts, current)),
        None => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?
            .block_on(check_async(vendor, scripts, current)),
    }
}

/// A finished download: the verified artifact plus the release metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Updated {
    pub update: Update,
    pub file: PathBuf,
}

/// Downloads the latest release through the helper in the current directory,
/// on the caller's Tokio runtime.
///
/// The helper re-reads the latest manifest and fails closed on any size or
/// hash mismatch, so only the artifact it reports back is published.
#[must_use = "the downloaded file is published only after verification"]
pub async fn download_async(
    vendor: &Path,
    scripts: &Path,
    directory: &Path,
    current: &str,
) -> Option<Updated> {
    let node = vendor.join("vscode-server").join("node.exe");
    let script = scripts.join("update.cjs");
    if !script.is_file() {
        return None;
    }
    let mut command = tokio::process::Command::new(&node);
    command
        .arg(&script)
        .arg("download")
        .arg("--current")
        .arg(current)
        .arg("--platform")
        .arg(host_target_platform())
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = command.spawn().ok()?;
    let output = tokio::time::timeout(DOWNLOAD_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_download(&String::from_utf8_lossy(&output.stdout), directory)
}

/// Blocking wrapper around [`download_async`]; see [`check`] for how the
/// runtime is chosen. Must not be called from an async context.
#[must_use = "the downloaded file is published only after verification"]
pub fn download(vendor: &Path, scripts: &Path, directory: &Path, current: &str) -> Option<Updated> {
    if !scripts.join("update.cjs").is_file() {
        return None;
    }
    match reusable_runtime() {
        Some(handle) => handle.block_on(download_async(vendor, scripts, directory, current)),
        None => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(download_async(vendor, scripts, directory, current)),
    }
}

/// Downloads the Linux server payload of `arch` for the latest release
/// through the helper. The release must carry one; its error explains when it
/// does not.
pub async fn download_linux_server(
    vendor: &Path,
    scripts: &Path,
    directory: &Path,
    current: &str,
    upstream: &str,
    arch: crate::remote_server::LinuxArch,
) -> Result<Option<Updated>, String> {
    let node = vendor.join("vscode-server").join("node.exe");
    let script = scripts.join("update.cjs");
    if !script.is_file() {
        return Err("update helper is missing".to_owned());
    }
    let mut command = tokio::process::Command::new(&node);
    command
        .arg(&script)
        .arg("wsl-server")
        .arg("--current")
        .arg(current)
        .arg("--upstream-commit")
        .arg(upstream)
        .arg("--arch")
        .arg(arch.tag())
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|error| error.to_string())?;
    let output = tokio::time::timeout(DOWNLOAD_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "WSL server download timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            "the WSL server download failed".to_owned()
        } else {
            stderr.to_owned()
        });
    }
    Ok(parse_download(
        &String::from_utf8_lossy(&output.stdout),
        directory,
    ))
}

/// The cached Linux server payload for `commit` and `arch`: the tarball and
/// the sidecar that pins its size and SHA-256.
pub fn linux_server_paths(
    directory: &Path,
    commit: &str,
    arch: crate::remote_server::LinuxArch,
) -> (PathBuf, PathBuf) {
    let tag = arch.tag();
    (
        directory.join(format!("vscode-reh-{tag}-{commit}.tar.gz")),
        directory.join(format!("vscode-reh-{tag}-{commit}.json")),
    )
}

/// A previously downloaded Linux server payload for `commit` and `arch`,
/// re-verified against its sidecar: a second remote of the same architecture
/// reuses it instead of downloading.
pub fn cached_linux_server(
    directory: &Path,
    commit: &str,
    arch: crate::remote_server::LinuxArch,
) -> Option<PathBuf> {
    let (file, sidecar) = linux_server_paths(directory, commit, arch);
    let entry: serde_json::Value = serde_json::from_str(&fs::read_to_string(sidecar).ok()?).ok()?;
    let sha256 = entry["sha256"].as_str()?;
    let bytes = entry["bytes"].as_u64()?;
    if fs::metadata(&file).ok()?.len() != bytes || sha256_file(&file).as_deref() != Some(sha256) {
        return None;
    }
    Some(file)
}

/// Removes Linux server payloads for other commits, keeping both
/// architectures of the pinned commit so downloading arm64 never clears x64
/// (or vice versa).
pub fn prune_linux_server_cache(directory: &Path, commit: &str) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let linux_payload = name.starts_with("vscode-reh-linux-x64-")
            || name.starts_with("vscode-reh-linux-arm64-");
        if linux_payload && !name.contains(commit) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether `file` is strictly inside `directory`. Windows paths compare
/// case-insensitively, and the helper may spell the drive differently.
fn path_within(file: &Path, directory: &Path) -> bool {
    let mut rest = file.components();
    for expected in directory.components() {
        let Some(actual) = rest.next() else {
            return false;
        };
        let same = if cfg!(windows) {
            actual
                .as_os_str()
                .eq_ignore_ascii_case(expected.as_os_str())
        } else {
            actual == expected
        };
        if !same {
            return false;
        }
    }
    rest.next().is_some()
}

/// Reads the helper's download answer. Only a verified artifact inside the
/// download directory counts.
fn parse_download(text: &str, directory: &Path) -> Option<Updated> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    // The helper names the artifact; never trust it outside the download dir.
    let directory = std::path::absolute(directory).ok()?;
    let file = std::path::absolute(value.get("file")?.as_str()?).ok()?;
    if !path_within(&file, &directory) {
        return None;
    }
    let sha256 = value.get("sha256")?.as_str()?.to_owned();
    let bytes = value.get("bytes")?.as_u64()?;
    if sha256.len() != 64 || bytes == 0 {
        return None;
    }
    value.get("artifact")?.as_str()?;
    let version = value.get("version")?.as_str()?.to_owned();
    let url = value.get("url")?.as_str()?.to_owned();
    if version.is_empty() || url.is_empty() {
        return None;
    }
    Some(Updated {
        update: Update {
            version,
            sha256,
            bytes,
            url,
        },
        file,
    })
}

fn pending_path(state: &Path) -> PathBuf {
    state.join(PENDING_FILE)
}

pub fn download_directory(state: &Path) -> PathBuf {
    state.join(DOWNLOAD_DIR)
}

/// Persists the verified download so the hint survives a restart.
///
/// Publishing fails closed: the pending record is written only after the
/// artifact itself landed, so a hint never points at bytes that are not there.
///
/// # Errors
/// Returns the underlying I/O error when the directory or the record cannot
/// be written.
pub fn save_pending(state: &Path, pending: &Pending) -> std::io::Result<()> {
    fs::create_dir_all(state)?;
    let stage = state.join(format!(".{PENDING_FILE}.tmp"));
    let body = serde_json::to_string(pending).map_err(std::io::Error::other)?;
    fs::write(&stage, body)?;
    fs::rename(&stage, pending_path(state))?;
    Ok(())
}

/// Loads a persisted hint if the artifact still matches its published size and
/// hash. Anything else is treated as no pending update.
///
/// # Errors
/// Returns the underlying I/O error when the record exists but cannot be read.
#[must_use = "load the pending update or continue with no hint"]
fn sha256_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

pub fn load_pending(state: &Path) -> std::io::Result<Option<Pending>> {
    let path = pending_path(state);
    let Ok(body) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let Ok(pending) = serde_json::from_str::<Pending>(&body) else {
        return Ok(None);
    };
    let Ok(metadata) = fs::metadata(&pending.file) else {
        return Ok(None);
    };
    if metadata.len() != pending.bytes {
        return Ok(None);
    }
    Ok(Some(pending)
        .filter(|pending| sha256_file(&pending.file).as_deref() == Some(pending.sha256.as_str())))
}

/// One in-process update: what to replace, where the new tree waits and where
/// the old one is kept for a rollback. Written by the running host, read by the
/// detached updater copy of this executable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApplyPlan {
    pub install_root: PathBuf,
    pub staging_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub state_dir: PathBuf,
    #[serde(default)]
    pub target_version: String,
    #[serde(default)]
    pub apply_on_exit: bool,
    pub managed_entries: Vec<String>,
    pub relaunch_args: Vec<String>,
}

const UPDATE_TMP_DIR: &str = ".update-tmp";
const UPDATER_DIR: &str = "updater";
const APPLY_ON_EXIT_FILE: &str = "apply-on-exit.json";
/// Entries the updater never replaces and never accepts inside an archive.
const PRESERVED_ENTRIES: &[&str] = &[".srv-data", "native-vscode.exe.webview2", ".update-tmp"];

/// Installation channel governing self-update capability and upgrade hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallChannel {
    WinGet,
    Scoop,
    InnoSetup,
    Portable,
}

impl InstallChannel {
    /// Canonical lowercase identifier for this installation channel.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WinGet => "winget",
            Self::Scoop => "scoop",
            Self::InnoSetup => "inno",
            Self::Portable => "portable",
        }
    }

    /// Whether in-place self-update is permitted for this channel.
    pub fn allows_self_update(&self) -> bool {
        matches!(self, Self::InnoSetup | Self::Portable)
    }

    /// Package-manager upgrade command when self-update is disabled.
    pub fn upgrade_hint(&self) -> Option<&'static str> {
        match self {
            Self::WinGet => Some("winget upgrade ACGNnsj.NativeVSCode"),
            Self::Scoop => Some("scoop update native-vscode"),
            Self::InnoSetup | Self::Portable => None,
        }
    }
}

/// Detects a Scoop-managed install (`<scoop>/apps/<app>/<version|current>`
/// containing Scoop's `manifest.json` and `install.json`) so in-place self-update
/// does not fight `scoop update`.
pub fn is_scoop_managed(install_root: &Path) -> bool {
    if !install_root.join("manifest.json").is_file() || !install_root.join("install.json").is_file()
    {
        return false;
    }
    install_root
        .parent()
        .and_then(|app_dir| app_dir.parent())
        .and_then(|apps_dir| apps_dir.file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("apps"))
}

fn has_winget_path_layout(install_root: &Path) -> bool {
    let normalized = install_root
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    normalized.contains("/microsoft/winget/packages/acgnnsj.nativevscode")
}

fn has_winget_marker_file(install_root: &Path) -> bool {
    has_winget_path_layout(install_root)
        || install_root.join(".winget").is_file()
        || install_root.join("winget").is_file()
}

fn has_inno_uninstaller_file(install_root: &Path) -> bool {
    install_root.join("unins000.exe").is_file() || install_root.join("unins000.dat").is_file()
}

/// Pure channel classifier used by [`detect_install_channel`] and unit tests.
pub fn detect_install_channel_with(
    install_root: &Path,
    is_winget_marker: bool,
    has_inno_uninstaller: bool,
) -> InstallChannel {
    if is_scoop_managed(install_root) {
        InstallChannel::Scoop
    } else if is_winget_marker || has_winget_path_layout(install_root) {
        InstallChannel::WinGet
    } else if has_inno_uninstaller {
        InstallChannel::InnoSetup
    } else {
        InstallChannel::Portable
    }
}

/// Detects the installation channel for `install_root`.
///
/// Honors `NATIVE_VSCODE_INSTALL_CHANNEL=winget` as an explicit override.
pub fn detect_install_channel(install_root: &Path) -> InstallChannel {
    let env_winget = std::env::var("NATIVE_VSCODE_INSTALL_CHANNEL")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("winget"));
    let is_winget_marker = env_winget || has_winget_marker_file(install_root);
    let has_inno_uninstaller = has_inno_uninstaller_file(install_root);
    detect_install_channel_with(install_root, is_winget_marker, has_inno_uninstaller)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ApplyOnExitMarker {
    plan_path: PathBuf,
}

fn apply_on_exit_path(state: &Path) -> PathBuf {
    state.join(APPLY_ON_EXIT_FILE)
}

/// Persists a staged plan path to be spawned automatically when the last
/// window closes.
pub fn save_apply_on_exit_plan(state: &Path, plan_path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(state)?;
    let stage = state.join(format!(".{APPLY_ON_EXIT_FILE}.tmp"));
    let marker = ApplyOnExitMarker {
        plan_path: plan_path.to_owned(),
    };
    let body = serde_json::to_string(&marker).map_err(std::io::Error::other)?;
    fs::write(&stage, body)?;
    fs::rename(&stage, apply_on_exit_path(state))?;
    Ok(())
}

/// Reads and removes the persisted apply-on-exit plan path (one-shot).
pub fn take_apply_on_exit_plan(state: &Path) -> Option<PathBuf> {
    let path = apply_on_exit_path(state);
    let body = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let marker: ApplyOnExitMarker = serde_json::from_str(&body).ok()?;
    Some(marker.plan_path)
}

/// Clears any persisted apply-on-exit marker without deleting the plan file.
pub fn clear_apply_on_exit_plan(state: &Path) {
    let _ = fs::remove_file(apply_on_exit_path(state));
}

/// In-place updates need the standard portable or Inno Setup layout: a
/// development override, a package-manager-managed directory (WinGet / Scoop)
/// or a read-only install directory falls back to the manual hint.
pub fn can_self_update(install_root: &Path) -> bool {
    if std::env::var_os("VSCODE_VENDOR").is_some()
        || std::env::var_os("VSCODE_RUNTIME").is_some()
        || !detect_install_channel(install_root).allows_self_update()
    {
        return false;
    }
    let probe = install_root.join(format!(".update-probe-{}", std::process::id()));
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Reads `tar -tf` output: every entry must stay relative, may not traverse
/// and may not touch a preserved entry. Returns the top-level names.
fn archive_top_entries(listing: &str) -> Result<Vec<String>, String> {
    let mut top = BTreeSet::new();
    for raw in listing.lines() {
        let line = raw.trim().replace('\\', "/");
        let trimmed = line.strip_prefix("./").unwrap_or(&line);
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        // A drive letter or leading slash means the archive names an absolute path.
        if trimmed.starts_with('/') || trimmed.contains(':') {
            return Err(format!("unsafe archive entry: {raw}"));
        }
        let mut parts = trimmed.split('/').filter(|part| !part.is_empty());
        let Some(first) = parts.next() else {
            continue;
        };
        if first == ".." || parts.any(|part| part == "..") {
            return Err(format!("path traversal in archive: {raw}"));
        }
        // Win32 strips trailing dots and spaces, so ".srv-data." would address
        // the live ".srv-data" directory.
        if first.trim_end_matches(['.', ' ']) != first {
            return Err(format!("ambiguous archive entry: {raw}"));
        }
        if PRESERVED_ENTRIES.contains(&first.to_ascii_lowercase().as_str()) {
            return Err(format!("archive touches preserved entry: {first}"));
        }
        top.insert(first.to_owned());
    }
    if top.is_empty() {
        return Err("archive has no entries".to_owned());
    }
    Ok(top.into_iter().collect())
}

fn inspect_zip_top_entries(zip: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("tar.exe")
        .arg("-tf")
        .arg(zip)
        .output()
        .map_err(|error| format!("run tar.exe -tf: {error}"))?;
    if !output.status.success() {
        return Err("downloaded archive is not readable".to_owned());
    }
    archive_top_entries(&String::from_utf8_lossy(&output.stdout))
}

/// Stages a verified download inside `install_root` (same volume, so the later
/// renames stay atomic) and writes the plan the updater executes.
pub fn stage_update(
    state: &Path,
    install_root: &Path,
    relaunch_args: Vec<String>,
) -> Result<PathBuf, String> {
    stage_update_inner(state, install_root, relaunch_args, false)
}

/// Stages a verified download to be applied silently when the last window exits.
pub fn stage_update_on_exit(
    state: &Path,
    install_root: &Path,
    relaunch_args: Vec<String>,
) -> Result<PathBuf, String> {
    stage_update_inner(state, install_root, relaunch_args, true)
}

fn stage_update_inner(
    state: &Path,
    install_root: &Path,
    relaunch_args: Vec<String>,
    apply_on_exit: bool,
) -> Result<PathBuf, String> {
    if !can_self_update(install_root) {
        return Err("the install directory is not writable for an in-place update".to_owned());
    }
    let pending = load_pending(state)
        .map_err(|error| format!("read pending update: {error}"))?
        .ok_or_else(|| "no verified pending update found".to_owned())?;
    let managed_entries = inspect_zip_top_entries(&pending.file)?;
    let stamp = format!("{}-{}", pending.version, std::process::id());
    let tmp_root = install_root.join(UPDATE_TMP_DIR);
    let staging_dir = tmp_root.join(format!("staging-{stamp}"));
    let backup_dir = tmp_root.join(format!("backup-{stamp}"));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(&staging_dir).map_err(|error| format!("create staging: {error}"))?;
    let status = Command::new("tar.exe")
        .arg("-xf")
        .arg(&pending.file)
        .arg("-C")
        .arg(&staging_dir)
        .status()
        .map_err(|error| format!("extract archive: {error}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err("failed to extract the update archive".to_owned());
    }
    // A partial archive must never replace a working install.
    if !staging_dir.join("native-vscode.exe").is_file()
        || !staging_dir.join("vendor").is_dir()
        || !staging_dir.join("scripts").is_dir()
    {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err("the extracted update is missing required runtime files".to_owned());
    }
    let plan = ApplyPlan {
        install_root: install_root.to_owned(),
        staging_dir,
        backup_dir,
        state_dir: state.to_owned(),
        target_version: pending.version,
        apply_on_exit,
        managed_entries,
        relaunch_args,
    };
    let plan_path = tmp_root.join(format!("plan-{}.json", std::process::id()));
    let body = serde_json::to_string_pretty(&plan).map_err(|error| error.to_string())?;
    fs::write(&plan_path, body).map_err(|error| format!("write apply plan: {error}"))?;
    Ok(plan_path)
}

/// Starts the detached updater copy. It must not run from the install tree:
/// the copy's running image would otherwise keep the old executable locked.
pub fn spawn_updater(plan_path: &Path, state: &Path, install_root: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};

    let host = install_root.join("native-vscode.exe");
    let directory = state.join(UPDATER_DIR);
    fs::create_dir_all(&directory).map_err(|error| format!("create updater dir: {error}"))?;
    let helper = directory.join(format!("updater-{}.exe", std::process::id()));
    fs::copy(&host, &helper).map_err(|error| format!("copy updater: {error}"))?;
    Command::new(&helper)
        .arg("--apply-update")
        .arg(plan_path)
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("start updater: {error}"))?;
    Ok(())
}

/// Runs in the updater copy: waits for the host to exit, swaps the managed
/// entries, cleans up and relaunches. A failed swap is rolled back and the old
/// build is relaunched too, so closed windows are never a dead end.
pub fn apply_update(plan_path: &Path) -> Result<(), String> {
    let body = fs::read_to_string(plan_path).map_err(|error| format!("read plan: {error}"))?;
    let plan: ApplyPlan =
        serde_json::from_str(&body).map_err(|error| format!("parse plan: {error}"))?;
    // The running host keeps its own image locked, so a writable executable
    // also proves it exited; WebView2 and helper children release their locks
    // a moment later, so retry instead of racing them.
    let result = wait_until_unlocked(
        &plan.install_root.join("native-vscode.exe"),
        Duration::from_secs(30),
    )
    .and_then(|()| {
        wait_until_unlocked(
            &plan
                .install_root
                .join("vendor")
                .join("vscode-server")
                .join("node.exe"),
            Duration::from_secs(10),
        )
    })
    .and_then(|()| swap_entries(&plan));
    // A failed attempt keeps the plan and the pending record so the user can
    // retry after the relaunched build reports the error.
    if result.is_ok() {
        // Best effort: portable copies have no HKCU uninstall key, and a
        // metadata failure must never undo a successful swap.
        if let Err(error) =
            crate::uninstall_metadata::sync(&plan.install_root, &plan.target_version)
        {
            crate::host_log!("WARN", "sync uninstall metadata failed: {error}");
        }
        let _ = fs::remove_file(pending_path(&plan.state_dir));
        clear_apply_on_exit_plan(&plan.state_dir);
        let _ = fs::remove_dir_all(&plan.staging_dir);
        let _ = fs::remove_dir_all(&plan.backup_dir);
        let _ = fs::remove_file(plan_path);
    }
    if plan.apply_on_exit {
        return result;
    }
    let exe = plan.install_root.join("native-vscode.exe");
    if let Err(error) = Command::new(&exe)
        .args(&plan.relaunch_args)
        .current_dir(&plan.install_root)
        .spawn()
    {
        return Err(match &result {
            Ok(()) => format!("relaunch {}: {error}", exe.display()),
            Err(apply) => format!("{apply}; relaunch {}: {error}", exe.display()),
        });
    }
    result
}

/// Same-volume two-phase swap: move the old managed entries aside, then the
/// staged ones in. Any failure rolls the tree back to the old entries.
fn swap_entries(plan: &ApplyPlan) -> Result<(), String> {
    let _ = fs::remove_dir_all(&plan.backup_dir);
    fs::create_dir_all(&plan.backup_dir).map_err(|error| format!("create backup: {error}"))?;
    let mut backed_up: Vec<String> = Vec::new();
    let mut installed: Vec<String> = Vec::new();
    for name in &plan.managed_entries {
        let current = plan.install_root.join(name);
        if !current.exists() {
            continue;
        }
        let backup = plan.backup_dir.join(name);
        if let Err(error) = rename_with_retry(&current, &backup) {
            rollback(plan, &backed_up, &installed);
            return Err(format!("backup {name} failed: {error}"));
        }
        backed_up.push(name.clone());
    }
    for name in &plan.managed_entries {
        let staged = plan.staging_dir.join(name);
        let target = plan.install_root.join(name);
        if let Err(error) = rename_with_retry(&staged, &target) {
            rollback(plan, &backed_up, &installed);
            return Err(format!("install {name} failed: {error}"));
        }
        installed.push(name.clone());
    }
    Ok(())
}

fn rollback(plan: &ApplyPlan, backed_up: &[String], installed: &[String]) {
    for name in installed.iter().rev() {
        let target = plan.install_root.join(name);
        let staged = plan.staging_dir.join(name);
        if fs::rename(&target, &staged).is_err() {
            let _ = remove_any(&target);
        }
    }
    for name in backed_up.iter().rev() {
        let backup = plan.backup_dir.join(name);
        let target = plan.install_root.join(name);
        let _ = fs::rename(&backup, &target);
    }
}

/// Access denied (5) and sharing violations (32) are transient while a scanner
/// or a just-exited child still holds the entry; the latter maps to
/// `Uncategorized`, not `PermissionDenied`.
fn transient_lock(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::PermissionDenied)
        || matches!(error.raw_os_error(), Some(5) | Some(32))
}

/// Retries a rename briefly before treating a lock as a real failure.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..10 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if transient_lock(&error) => {
                last = Some(error);
                thread::sleep(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("rename retries exhausted")))
}

fn remove_any(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn wait_until_unlocked(path: &Path, timeout: Duration) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if fs::OpenOptions::new().write(true).open(path).is_ok() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("file is still locked: {}", path.display()));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Removes the previous updater copy and any half-finished swap directory.
/// Best effort: a still-running updater image is cleaned on the next start.
pub fn cleanup_updater(state: &Path, install_root: &Path) {
    let _ = fs::remove_dir_all(state.join(UPDATER_DIR));
    let _ = fs::remove_dir_all(install_root.join(UPDATE_TMP_DIR));
}

/// Reads the helper's answer. `Ok(None)` is an up-to-date answer; a broken or
/// incomplete answer is an error.
fn parse(text: &str) -> Result<Option<Update>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "invalid update answer".to_owned())?;
    match value.get("update").and_then(serde_json::Value::as_bool) {
        Some(true) => {}
        Some(false) => return Ok(None),
        None => return Err("invalid update answer".to_owned()),
    }
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let sha256 = value
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let bytes = value
        .get("bytes")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if version.is_empty() || url.is_empty() || bytes == 0 || sha256.len() != 64 {
        return Err("incomplete update answer".to_owned());
    }
    Ok(Some(Update {
        version,
        sha256,
        bytes,
        url,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEWER: &str = r#"{"update":true,"version":"0.4.0","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":12,"url":"https://example.invalid/x.zip"}"#;
    const CURRENT: &str = r#"{"update":false,"version":"0.3.0","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","bytes":12,"url":"https://example.invalid/x.zip"}"#;

    #[test]
    fn reads_a_newer_release() {
        let update = parse(NEWER).expect("answer").expect("update");
        assert_eq!(update.version, "0.4.0");
        assert_eq!(update.bytes, 12);
        assert_eq!(update.sha256.len(), 64);
    }

    #[test]
    fn distinguishes_current_from_broken_answers() {
        assert!(parse(CURRENT).expect("answer").is_none());
        assert!(parse("not json").is_err());
        assert!(parse("{}").is_err());
    }

    #[test]
    fn apply_plan_deserializes_with_and_without_target_version() {
        let base = serde_json::json!({
            "install_root": r"C:\Apps\native-vscode",
            "staging_dir": r"C:\Apps\native-vscode\.update-tmp\staging",
            "backup_dir": r"C:\Apps\native-vscode\.update-tmp\backup",
            "state_dir": r"C:\Apps\native-vscode\.srv-data",
            "managed_entries": ["native-vscode.exe"],
            "relaunch_args": [],
        });
        let old: ApplyPlan = serde_json::from_value(base.clone()).expect("old plan");
        assert_eq!(old.target_version, "");
        let mut current = base;
        current["target_version"] = serde_json::json!("0.4.3");
        let plan: ApplyPlan = serde_json::from_value(current).expect("current plan");
        assert_eq!(plan.target_version, "0.4.3");
    }

    #[test]
    fn cached_linux_server_trusts_only_a_verified_sidecar() {
        use crate::remote_server::LinuxArch;
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-wsl-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let commit = "5333c1dd678257d8b3d71cbd683e0923ad2d3d0d";
        let (file, sidecar) = linux_server_paths(&directory, commit, LinuxArch::X64);
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::X64),
            None
        );
        fs::write(&file, b"payload").unwrap();
        let sha256 = sha256_file(&file).unwrap();
        fs::write(
            &sidecar,
            serde_json::json!({ "bytes": 7, "sha256": sha256 }).to_string(),
        )
        .unwrap();
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::X64),
            Some(file)
        );
        // Same length, different bytes: only the SHA-256 check can refuse it.
        fs::write(
            linux_server_paths(&directory, commit, LinuxArch::X64)
                .0
                .as_path(),
            b"PAYLOAD",
        )
        .unwrap();
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::X64),
            None
        );
        // A newer commit prunes older payloads but keeps its own.
        let (other, other_sidecar) =
            linux_server_paths(&directory, "f".repeat(40).as_str(), LinuxArch::X64);
        fs::write(&other, b"old").unwrap();
        fs::write(&other_sidecar, b"{}").unwrap();
        prune_linux_server_cache(&directory, commit);
        assert!(!other.exists());
        assert!(linux_server_paths(&directory, commit, LinuxArch::X64)
            .0
            .exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn linux_server_caches_are_per_arch_and_pruning_keeps_both() {
        use crate::remote_server::LinuxArch;
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-linux-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let commit = "5333c1dd678257d8b3d71cbd683e0923ad2d3d0d";
        let (x64, x64_sidecar) = linux_server_paths(&directory, commit, LinuxArch::X64);
        let (arm64, arm64_sidecar) = linux_server_paths(&directory, commit, LinuxArch::Arm64);
        assert_eq!(
            x64.file_name(),
            Some(std::ffi::OsStr::new(
                "vscode-reh-linux-x64-5333c1dd678257d8b3d71cbd683e0923ad2d3d0d.tar.gz"
            ))
        );
        assert_eq!(
            arm64.file_name(),
            Some(std::ffi::OsStr::new(
                "vscode-reh-linux-arm64-5333c1dd678257d8b3d71cbd683e0923ad2d3d0d.tar.gz"
            ))
        );
        fs::write(&x64, b"x64payload").unwrap();
        fs::write(
            &x64_sidecar,
            serde_json::json!({ "bytes": 10, "sha256": sha256_file(&x64).unwrap(), "arch": "linux-x64" }).to_string(),
        )
        .unwrap();
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::X64),
            Some(x64.clone())
        );
        // An unverified arm64 cache never borrows the x64 payload.
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::Arm64),
            None
        );
        fs::write(&arm64, b"arm64payload!").unwrap();
        fs::write(
            &arm64_sidecar,
            serde_json::json!({ "bytes": 13, "sha256": sha256_file(&arm64).unwrap(), "arch": "linux-arm64" }).to_string(),
        )
        .unwrap();
        assert_eq!(
            cached_linux_server(&directory, commit, LinuxArch::Arm64),
            Some(arm64.clone())
        );
        // Pruning both old architectures while keeping this commit's pair.
        let old = "a".repeat(40);
        let (old_x64, _) = linux_server_paths(&directory, &old, LinuxArch::X64);
        let (old_arm64, _) = linux_server_paths(&directory, &old, LinuxArch::Arm64);
        fs::write(&old_x64, b"old").unwrap();
        fs::write(&old_arm64, b"old").unwrap();
        prune_linux_server_cache(&directory, commit);
        assert!(!old_x64.exists() && !old_arm64.exists());
        assert!(x64.exists() && arm64.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn reads_a_verified_download_answer() {
        let text = r#"{"file":"C:\\dl\\native-vscode-9.9.9-win32-x64.zip","bytes":12,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","artifact":"native-vscode-9.9.9-win32-x64.zip","version":"9.9.9","url":"https://example.invalid/x.zip"}"#;
        let updated = parse_download(text, Path::new(r"C:\dl")).expect("updated");
        assert_eq!(updated.update.version, "9.9.9");
        assert_eq!(updated.update.bytes, 12);
    }

    #[test]
    fn ignores_an_unverified_download_answer() {
        assert!(parse_download("{}", Path::new(r"C:\dl")).is_none());
        assert!(parse_download(
            r#"{"file":"C:\\elsewhere\\x.zip","bytes":12,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","artifact":"x.zip","version":"1","url":"u"}"#,
            Path::new(r"C:\dl")
        )
        .is_none());
        assert!(parse_download(
            r#"{"file":"x","bytes":0,"sha256":"aaaa","artifact":"a","version":"1","url":"u"}"#,
            Path::new(r"C:\dl")
        )
        .is_none());
    }

    #[test]
    fn download_paths_compare_like_windows() {
        #[cfg(windows)]
        assert!(path_within(Path::new(r"C:\DL\x.zip"), Path::new(r"c:\dl")));
        assert!(!path_within(Path::new(r"C:\dl"), Path::new(r"C:\dl")));
        assert!(!path_within(
            Path::new(r"C:\dl2\x.zip"),
            Path::new(r"C:\dl")
        ));
    }

    #[test]
    fn a_pending_hint_survives_only_while_the_file_matches() {
        let state = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("native-vscode-pending-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        let file = state.join("artifact.zip");
        fs::create_dir_all(&state).expect("dir");
        fs::write(&file, b"payload").expect("artifact");
        let pending = Pending {
            version: "9.9.9".to_owned(),
            sha256: sha256_file(&file).expect("hash"),
            bytes: 7,
            url: "https://example.invalid/x.zip".to_owned(),
            file: file.clone(),
        };
        save_pending(&state, &pending).expect("save");
        assert_eq!(load_pending(&state).expect("load"), Some(pending.clone()));
        fs::write(&file, b"payloaD").expect("tamper");
        assert_eq!(load_pending(&state).expect("load"), None);
        fs::write(&file, b"payload!").expect("tamper");
        assert_eq!(load_pending(&state).expect("load"), None);
        let _ = fs::remove_dir_all(&state);
    }

    fn scratch(name: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-vscode-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch");
        root
    }

    fn fake_plan(root: &Path, entries: &[&str]) -> ApplyPlan {
        let install_root = root.join("install");
        fs::create_dir_all(&install_root).expect("install");
        ApplyPlan {
            install_root,
            staging_dir: root.join("staging"),
            backup_dir: root.join("backup"),
            state_dir: root.join("state"),
            target_version: "9.9.9".to_owned(),
            apply_on_exit: false,
            managed_entries: entries.iter().map(|entry| (*entry).to_owned()).collect(),
            relaunch_args: Vec::new(),
        }
    }

    #[test]
    fn archive_entries_must_stay_relative_and_managed() {
        let top =
            archive_top_entries("./native-vscode.exe\n./vendor/x\n./scripts/y\n").expect("entries");
        assert_eq!(top, vec!["native-vscode.exe", "scripts", "vendor"]);
        for bad in [
            "../x",
            "vendor/../x",
            "/absolute",
            "c:/windows",
            ".srv-data/settings.json",
            ".srv-data./x",
            ".srv-data /x",
            "native-vscode.exe.WebView2/x",
            "",
        ] {
            assert!(archive_top_entries(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn swap_replaces_managed_entries_and_preserves_user_state() {
        let root = scratch("swap-ok");
        let plan = fake_plan(&root, &["native-vscode.exe", "vendor"]);
        fs::create_dir_all(plan.install_root.join(".srv-data")).expect("data");
        fs::write(plan.install_root.join(".srv-data/keep.txt"), b"keep").expect("keep");
        fs::write(plan.install_root.join("native-vscode.exe"), b"old").expect("old");
        fs::create_dir_all(plan.install_root.join("vendor")).expect("vendor");
        fs::write(plan.install_root.join("vendor/old.txt"), b"old").expect("old vendor");
        fs::create_dir_all(plan.staging_dir.join("vendor")).expect("staging");
        fs::write(plan.staging_dir.join("native-vscode.exe"), b"new").expect("new");
        fs::write(plan.staging_dir.join("vendor/new.txt"), b"new").expect("new vendor");
        swap_entries(&plan).expect("swap");
        assert_eq!(
            fs::read(plan.install_root.join("native-vscode.exe")).expect("exe"),
            b"new"
        );
        assert_eq!(
            fs::read(plan.install_root.join("vendor/new.txt")).expect("vendor"),
            b"new"
        );
        assert!(!plan.install_root.join("vendor/old.txt").exists());
        assert_eq!(
            fs::read(plan.install_root.join(".srv-data/keep.txt")).expect("keep"),
            b"keep"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn swap_rolls_back_when_a_staged_entry_is_missing() {
        let root = scratch("swap-rollback");
        // "missing" is managed but absent from staging, so phase B fails
        // after native-vscode.exe was already installed.
        let plan = fake_plan(&root, &["native-vscode.exe", "missing"]);
        fs::write(plan.install_root.join("native-vscode.exe"), b"old").expect("old");
        fs::create_dir_all(&plan.staging_dir).expect("staging");
        fs::write(plan.staging_dir.join("native-vscode.exe"), b"new").expect("new");
        assert!(swap_entries(&plan).is_err());
        assert_eq!(
            fs::read(plan.install_root.join("native-vscode.exe")).expect("exe"),
            b"old"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn async_update_calls_report_a_missing_helper() {
        let root = scratch("update-missing-async");
        let vendor = root.join("vendor");
        let scripts = root.join("scripts");
        fs::create_dir_all(&vendor).expect("vendor");
        fs::create_dir_all(&scripts).expect("scripts");
        assert_eq!(
            check_async(&vendor, &scripts, "0.4.1").await,
            Err("update helper is missing".to_owned())
        );
        assert_eq!(
            download_async(&vendor, &scripts, &root, "0.4.1").await,
            None
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn blocking_wrappers_report_a_missing_helper_without_a_runtime() {
        let root = scratch("update-missing-blocking");
        let vendor = root.join("vendor");
        let scripts = root.join("scripts");
        fs::create_dir_all(&vendor).expect("vendor");
        fs::create_dir_all(&scripts).expect("scripts");
        assert_eq!(
            check(&vendor, &scripts, "0.4.1"),
            Err("update helper is missing".to_owned())
        );
        assert_eq!(download(&vendor, &scripts, &root, "0.4.1"), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reusable_runtime_ignores_a_current_thread_runtime_entered_without_driving() {
        assert!(reusable_runtime().is_none());
        let current = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let _entered = current.enter();
        // try_current() does resolve to this runtime, but its drivers only
        // advance while its own block_on runs: a blocking helper must not
        // reuse it, or timers and IO would stall.
        assert!(tokio::runtime::Handle::try_current().is_ok());
        assert!(reusable_runtime().is_none());
        // The wrappers fall back to a private enable_all() runtime and return
        // instead of hanging on the undriven ambient one. The helper exists
        // so they get past the missing-script exit; node.exe is absent, so
        // the spawn itself fails without starting any process.
        let root = scratch("update-current-thread-fallback");
        let vendor = root.join("vendor");
        let scripts = root.join("scripts");
        fs::create_dir_all(&vendor).expect("vendor");
        fs::create_dir_all(&scripts).expect("scripts");
        fs::write(scripts.join("update.cjs"), b"// not executed").expect("helper");
        let message = check(&vendor, &scripts, "0.4.1").expect_err("missing node.exe must fail");
        assert_ne!(message, "update helper is missing");
        assert!(download(&vendor, &scripts, &root, "0.4.1").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_wrappers_reuse_the_host_runtime_from_its_blocking_pool() {
        // Mirrors how the app calls blocking helpers: from the blocking pool
        // of the long-lived multi-thread runtime; the selection must be that
        // exact runtime, not a private one.
        let host = tokio::runtime::Handle::current().id();
        let picked = tokio::task::spawn_blocking(|| reusable_runtime().map(|handle| handle.id()))
            .await
            .expect("blocking task");
        assert_eq!(picked, Some(host));
        // The wrappers then run to completion on that reused handle.
        let root = scratch("update-blocking-on-runtime");
        let vendor = root.join("vendor");
        let scripts = root.join("scripts");
        fs::create_dir_all(&vendor).expect("vendor");
        fs::create_dir_all(&scripts).expect("scripts");
        fs::write(scripts.join("update.cjs"), b"// not executed").expect("helper");
        let task_root = root.clone();
        let (checked, downloaded) = tokio::task::spawn_blocking(move || {
            (
                check(&vendor, &scripts, "0.4.1"),
                download(&vendor, &scripts, &task_root, "0.4.1"),
            )
        })
        .await
        .expect("blocking task");
        let message = checked.expect_err("missing node.exe must fail the check");
        assert_ne!(message, "update helper is missing");
        assert!(downloaded.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scoop_managed_install_disables_in_place_self_update() {
        let root = scratch("update-scoop-managed");
        let scoop_app = root.join("apps").join("native-vscode").join("0.4.2");
        fs::create_dir_all(&scoop_app).expect("scoop dir");
        assert!(!is_scoop_managed(&scoop_app));
        fs::write(scoop_app.join("manifest.json"), b"{}").expect("manifest");
        fs::write(scoop_app.join("install.json"), b"{}").expect("install");
        assert!(is_scoop_managed(&scoop_app));
        assert!(!can_self_update(&scoop_app));

        let plain = root.join("portable").join("native-vscode");
        fs::create_dir_all(&plain).expect("plain dir");
        fs::write(plain.join("manifest.json"), b"{}").expect("manifest");
        fs::write(plain.join("install.json"), b"{}").expect("install");
        assert!(!is_scoop_managed(&plain));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_channel_detects_all_four_channels() {
        let root = scratch("install-channel-detect");

        // Scoop: <root>/apps/<app>/<ver> with manifest.json + install.json
        let scoop_app = root.join("apps").join("native-vscode").join("0.4.2");
        fs::create_dir_all(&scoop_app).expect("scoop dir");
        fs::write(scoop_app.join("manifest.json"), b"{}").expect("manifest");
        fs::write(scoop_app.join("install.json"), b"{}").expect("install");
        assert_eq!(detect_install_channel(&scoop_app), InstallChannel::Scoop);
        assert_eq!(
            detect_install_channel_with(&scoop_app, true, true),
            InstallChannel::Scoop
        );

        // WinGet: marker helper and path layout heuristic
        let winget_dir = root.join("winget-marker");
        fs::create_dir_all(&winget_dir).expect("winget dir");
        assert_eq!(
            detect_install_channel_with(&winget_dir, true, false),
            InstallChannel::WinGet
        );
        fs::write(winget_dir.join(".winget"), b"").expect("winget marker");
        assert_eq!(detect_install_channel(&winget_dir), InstallChannel::WinGet);
        let winget_path = Path::new(
            r"C:\Users\dev\AppData\Local\Microsoft\WinGet\Packages\ACGNnsj.NativeVSCode_abc",
        );
        assert_eq!(
            detect_install_channel_with(winget_path, false, false),
            InstallChannel::WinGet
        );

        // Inno Setup: unins000.exe or unins000.dat
        let inno_dir = root.join("inno");
        fs::create_dir_all(&inno_dir).expect("inno dir");
        assert_eq!(
            detect_install_channel_with(&inno_dir, false, true),
            InstallChannel::InnoSetup
        );
        fs::write(inno_dir.join("unins000.exe"), b"").expect("unins exe");
        assert_eq!(detect_install_channel(&inno_dir), InstallChannel::InnoSetup);

        // Portable: fallback when no markers exist
        let portable_dir = root.join("portable");
        fs::create_dir_all(&portable_dir).expect("portable dir");
        assert_eq!(
            detect_install_channel(&portable_dir),
            InstallChannel::Portable
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_channel_policy_and_upgrade_hints() {
        assert_eq!(InstallChannel::WinGet.as_str(), "winget");
        assert_eq!(InstallChannel::Scoop.as_str(), "scoop");
        assert_eq!(InstallChannel::InnoSetup.as_str(), "inno");
        assert_eq!(InstallChannel::Portable.as_str(), "portable");

        assert!(!InstallChannel::WinGet.allows_self_update());
        assert!(!InstallChannel::Scoop.allows_self_update());
        assert!(InstallChannel::InnoSetup.allows_self_update());
        assert!(InstallChannel::Portable.allows_self_update());

        assert_eq!(
            InstallChannel::WinGet.upgrade_hint(),
            Some("winget upgrade ACGNnsj.NativeVSCode")
        );
        assert_eq!(
            InstallChannel::Scoop.upgrade_hint(),
            Some("scoop update native-vscode")
        );
        assert_eq!(InstallChannel::InnoSetup.upgrade_hint(), None);
        assert_eq!(InstallChannel::Portable.upgrade_hint(), None);

        let root = scratch("channel-self-update");
        let winget_dir = root.join("winget");
        fs::create_dir_all(&winget_dir).expect("winget dir");
        fs::write(winget_dir.join(".winget"), b"").expect("winget marker");
        assert!(!can_self_update(&winget_dir));

        let inno_dir = root.join("inno");
        fs::create_dir_all(&inno_dir).expect("inno dir");
        fs::write(inno_dir.join("unins000.dat"), b"").expect("unins dat");
        assert!(can_self_update(&inno_dir));

        let portable_dir = root.join("portable");
        fs::create_dir_all(&portable_dir).expect("portable dir");
        assert!(can_self_update(&portable_dir));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_on_exit_plan_round_trips_once_and_can_be_cleared() {
        let state = scratch("apply-on-exit-state");
        let plan = state.join(".update-tmp").join("plan-123.json");
        assert_eq!(take_apply_on_exit_plan(&state), None);

        save_apply_on_exit_plan(&state, &plan).expect("save marker");
        assert_eq!(take_apply_on_exit_plan(&state), Some(plan.clone()));
        assert_eq!(take_apply_on_exit_plan(&state), None);

        save_apply_on_exit_plan(&state, &plan).expect("save again");
        clear_apply_on_exit_plan(&state);
        assert_eq!(take_apply_on_exit_plan(&state), None);
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn apply_plan_defaults_apply_on_exit_to_false_for_old_json() {
        let old_json = serde_json::json!({
            "install_root": r"C:\Apps\native-vscode",
            "staging_dir": r"C:\Apps\native-vscode\.update-tmp\staging",
            "backup_dir": r"C:\Apps\native-vscode\.update-tmp\backup",
            "state_dir": r"C:\Apps\native-vscode\.srv-data",
            "managed_entries": ["native-vscode.exe"],
            "relaunch_args": [],
        });
        let old: ApplyPlan = serde_json::from_value(old_json.clone()).expect("old plan");
        assert!(!old.apply_on_exit);

        let mut new_json = old_json;
        new_json["apply_on_exit"] = serde_json::json!(true);
        let new: ApplyPlan = serde_json::from_value(new_json).expect("new plan");
        assert!(new.apply_on_exit);
    }
}
