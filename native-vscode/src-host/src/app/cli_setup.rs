//! Command-line parsing, shell/PATH registration, the vscode:// protocol
//! handler and startup target resolution. Everything that runs before the
//! event loop is set up.

use super::*;
use native_vscode_host::{
    desktop::{install_root, runtime_root},
    launch::{self as cli, ExtensionAction, LaunchArgs, ProfileAction},
};
use std::ffi::OsString;
use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
/// Parses the host command line into structured launch arguments.
pub(crate) fn parse_command(args: &[OsString]) -> Result<LaunchArgs, String> {
    cli::parse_args(args)
}
/// Grant the file service access to the files a request names. Files outside
/// the workspace are only served when they carry such a grant, so the grant
/// covers exactly the requested files and nothing else.
/// Grants the request's files to the native file service and reports whether
/// every one of them was accepted.
pub(crate) fn grant_request_files(
    native_io: &NativeIo,
    request: &cli::OpenRequest,
    authority: &str,
) -> bool {
    // A remote request names Linux paths: registering them with the Windows
    // native file service would grant a matching Windows file access it was
    // never asked for. The remote pages get their own transport, so there is
    // nothing to grant here.
    if request.remote.is_some() {
        return true;
    }
    let mut paths = request.files.clone();
    if let Some(spec) = &request.goto {
        if let Some((path, _, _)) = cli::parse_line_col(spec) {
            paths.push(std::path::PathBuf::from(path));
        }
    }
    if let Some((left, right)) = &request.diff {
        paths.push(left.clone());
        paths.push(right.clone());
    }
    // The workspace file is edited in a normal tab, outside every folder root.
    if let Some(file) = &request.workspace_file {
        paths.push(file.clone());
    }
    let mut granted = true;
    for path in &paths {
        if native_io.register_external_file(path, authority).is_err() {
            granted = false;
        }
    }
    granted
}
/// Quote one Windows command-line argument. Backslashes are literal except
/// right before the closing quote, where each must be doubled so the parser
/// does not read `\"` as an escaped quote (a data root like `D:\` ends that way).
pub(crate) fn quote_arg(value: &str) -> String {
    let trailing = value.chars().rev().take_while(|c| *c == '\\').count();
    let mut quoted = String::with_capacity(value.len() + trailing + 2);
    quoted.push('"');
    quoted.push_str(value);
    quoted.extend(std::iter::repeat_n('\\', trailing));
    quoted.push('"');
    quoted
}
/// Register this executable as the `vscode://` protocol handler under
/// HKCU (ticket #156), so editor links can wake the host. First instance
/// only: second instances hand off and exit before reaching the call.
/// Failures are silent on purpose — a broken registry must not block launch.
pub(crate) fn register_vscode_protocol(data_root: &Path) {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CLASSES_ROOT,
        HKEY_CURRENT_USER, KEY_WRITE, REG_SZ, RRF_RT_REG_SZ,
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // Protocol-activated processes inherit no VSCODE_DATA, so the command
    // passes this instance's data root explicitly; without it the new process
    // computes a different root and the handoff misses. No shell: both paths
    // are quoted arguments, so cmd metacharacters in them stay literal.
    let command = format!(
        "{} --data-root {} \"%1\"",
        quote_arg(&exe.to_string_lossy()),
        quote_arg(&data_root.to_string_lossy())
    );
    let set = |hkey: HKEY, name: &str, value: &str| {
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let data_w: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_SZ,
                data_w.as_ptr().cast(),
                (data_w.len() * 2) as u32,
            ) == 0
        }
    };
    unsafe {
        // Never take over an existing vscode:// registration (for example an
        // installed official VS Code, whose OAuth callbacks would break).
        // HKCR is the merged view: a machine-wide HKLM registration is just as
        // real as a per-user one, and HKCU would shadow it.
        let command_key: Vec<u16> = "vscode\\shell\\open\\command"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut size = 0u32;
        if RegGetValueW(
            HKEY_CLASSES_ROOT,
            command_key.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) == 0
            && size > 2
        {
            let mut data = vec![0u16; (size as usize).div_ceil(2)];
            if RegGetValueW(
                HKEY_CLASSES_ROOT,
                command_key.as_ptr(),
                std::ptr::null(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            ) == 0
            {
                let len = data.iter().position(|&c| c == 0).unwrap_or(data.len());
                let existing = String::from_utf16_lossy(&data[..len]);
                // Our own registration may name another data root; keep it
                // current. Anything else (official VS Code) is left alone.
                let ours = format!("\"{}\"", exe.display()).to_lowercase();
                if !existing.is_empty() && !existing.to_lowercase().starts_with(&ours) {
                    return;
                }
            }
        }
        let subkey_w: Vec<u16> = "Software\\Classes\\vscode"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        ) != 0
        {
            return;
        }
        let _ = set(hkey, "", "URL:vscode");
        let _ = set(hkey, "URL Protocol", "1");
        let cmd_w: Vec<u16> = "shell\\open\\command"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut cmd_key: HKEY = std::ptr::null_mut();
        if RegCreateKeyExW(
            hkey,
            cmd_w.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut cmd_key,
            std::ptr::null_mut(),
        ) == 0
        {
            let _ = set(cmd_key, "", &command);
            let _ = RegCloseKey(cmd_key);
        }
        let _ = RegCloseKey(hkey);
    }
}
pub(crate) const DATA_ROOT_ENV: &str = "VSCODE_DATA";
/// A GUI launch has no console: a startup failure must reach the user as a
/// native dialog, not only as stderr.
pub(crate) fn report_startup_error(error: &(dyn std::error::Error + Send + Sync)) {
    // Persist even a failure raised before VSCODE_DATA was set (e.g. a
    // double-clicked GUI launch failing in runtime_root/install_root),
    // but never create a cwd-relative log directory when the install root
    // itself is unknown.
    let root = std::env::var_os(DATA_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            native_vscode_host::desktop::install_root()
                .ok()
                // install_root() is the install dir, not vendor: match
                // main.rs's install.join(".srv-data") rather than passing it
                // to data_root::root(vendor), which steps one parent up.
                .map(|install| install.join(".srv-data"))
        });
    if let Some(root) = root {
        native_vscode_host::host_log::append_if_uninitialized(
            &root,
            "ERROR",
            &format!("native-vscode failed to start: {error}"),
        );
    } else {
        native_vscode_host::host_log::write(
            "ERROR",
            &format!("native-vscode failed to start: {error}"),
        );
    }
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push('\n');
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    if text.to_lowercase().contains("webview2") {
        text.push_str("\n\nInstall the Microsoft Edge WebView2 Runtime, then start native-vscode again:\nhttps://developer.microsoft.com/microsoft-edge/webview2/");
    }
    let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let title: Vec<u16> = "native-vscode"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONWARNING,
        );
    }
}
/// Runs `--register-shell` / `--unregister-shell`; true means the process is
/// done and the caller must return.
/// The CLI shim directory next to the running executable: the PATH flags must
/// not depend on the runtime payload layout.
pub(crate) fn cli_bin_dir() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe.parent().unwrap_or_else(|| Path::new(".")).join("bin"))
}
pub(crate) fn run_shell_registration(args: &mut Vec<OsString>) -> bool {
    const FLAGS: [&str; 6] = [
        "--register-shell",
        "--unregister-shell",
        "--register-path",
        "--unregister-path",
        "--register-protocol",
        "--unregister-protocol",
    ];
    let Some(index) = args
        .iter()
        .position(|arg| FLAGS.iter().any(|flag| arg == flag))
    else {
        return false;
    };
    let flag = args[index].to_string_lossy().into_owned();
    args.remove(index);
    if !args.is_empty() {
        eprintln!("{flag} takes no other arguments\n{}", cli::USAGE);
        std::process::exit(2);
    }
    // Never return Err to main(): these one-shot flags run during silent
    // installs/uninstalls, where report_startup_error's MessageBoxW would hang.
    let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = (|| match flag.as_str() {
        "--register-shell" | "--register-protocol" => {
            let runtime = runtime_root()?;
            let install = install_root()?;
            if std::env::var_os(DATA_ROOT_ENV).is_none() {
                std::env::set_var(DATA_ROOT_ENV, install.join(".srv-data"));
            }
            let vendor = std::env::var_os("VSCODE_VENDOR")
                .map_or_else(|| runtime.join("vendor"), PathBuf::from)
                .canonicalize()?;
            let data_root = native_vscode_host::data_root::root(&vendor);
            let exe = std::env::current_exe()?;
            if flag == "--register-protocol" {
                native_vscode_host::shell_integration::register_protocol(&exe, &data_root)?;
            } else {
                native_vscode_host::shell_integration::register(&exe, &data_root)?;
            }
            Ok(())
        }
        "--register-path" => {
            let added = native_vscode_host::shell_integration::register_path(&cli_bin_dir()?)?;
            if !added {
                // Already on PATH: a distinct code keeps the installer from
                // claiming an entry it did not create.
                std::process::exit(3);
            }
            Ok(())
        }
        "--unregister-path" => {
            native_vscode_host::shell_integration::unregister_path(&cli_bin_dir()?)?;
            Ok(())
        }
        "--unregister-protocol" => {
            let exe = std::env::current_exe()?;
            native_vscode_host::shell_integration::unregister_protocol(&exe)?;
            Ok(())
        }
        // Unregistration must work even when the runtime payload is gone.
        _ => {
            native_vscode_host::shell_integration::unregister()?;
            Ok(())
        }
    })();
    if let Err(error) = result {
        let message = format!("shell integration ({flag}): {error}");
        let log_root = std::env::var_os(DATA_ROOT_ENV)
            .map(PathBuf::from)
            .or_else(|| install_root().ok().map(|install| install.join(".srv-data")));
        if let Some(root) = log_root {
            native_vscode_host::host_log::append_if_uninitialized(&root, "ERROR", &message);
        } else {
            native_vscode_host::host_log::write("ERROR", &message);
        }
        eprintln!("{message}");
        std::process::exit(1);
    }
    true
}
/// Forwards the request to a running instance; true means this process is done.
pub(crate) fn handoff_to_running(data_root: &Path, vendor: &Path, req: &cli::OpenRequest) -> bool {
    let Some((port, _token, _)) = cli::read_rendezvous(data_root) else {
        return false;
    };
    if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        return false;
    }
    // The official desktop reuses an open window unless `--new-window`
    // is given (`forceNewWindow: args['new-window']` in the pinned
    // upstream), so an unqualified second instance reuses the window.
    let mode = if req.new_window {
        cli::HandoffMode::New
    } else {
        cli::HandoffMode::Reuse
    };
    match cli::try_handoff(data_root, &cli::encode_request(req), mode, req.wait) {
        cli::HandoffOutcome::Accepted => {
            // A handed-off local target still becomes the next startup's
            // workspace. Remote Linux paths must never be saved as local paths.
            if req.remote.is_none() {
                if let Some(workspace) = &req.workspace_file {
                    native_vscode_host::workspace_state::save(vendor, workspace);
                } else if let Some(folder) = req.folders.first().filter(|p| p.is_dir()) {
                    native_vscode_host::workspace_state::save(vendor, folder);
                }
            }
            true
        }
        // The live instance refused this request (for example, a
        // folder switch is already in progress). A second host
        // against the same profile cannot succeed, so report the
        // refusal instead of falling back to startup.
        cli::HandoffOutcome::Rejected => {
            eprintln!("the running native-vscode instance refused this request");
            std::process::exit(2);
        }
        cli::HandoffOutcome::Unavailable => false,
    }
}
/// The workspace the command line selects: a workspace file, the first
/// folder, or the usual fallback chain.
pub(crate) fn resolve_workspace_target(
    req: &cli::OpenRequest,
    vendor: &Path,
    install: &Path,
) -> Result<native_vscode_host::workspace::WorkspaceTarget, Box<dyn std::error::Error + Send + Sync>>
{
    if let Some(file) = &req.workspace_file {
        if !file.is_file() {
            eprintln!("workspace file does not exist: {}", file.display());
            std::process::exit(2);
        }
        return Ok(native_vscode_host::workspace::resolve(file)?);
    }
    let folder = if let Some(folder) = req.folders.first() {
        if !folder.is_dir() {
            let reason = if folder.exists() {
                "is not a folder"
            } else {
                "does not exist"
            };
            eprintln!("workspace {reason}: {}", folder.display());
            std::process::exit(2);
        }
        folder.clone()
    } else {
        // ponytail: CLI folder > VSCODE_WORKSPACE > last workspace > bundled demo.
        // A stale path is skipped instead of leaving the host with no folder.
        let mut candidates = Vec::new();
        if let Some(env) = std::env::var_os("VSCODE_WORKSPACE").map(PathBuf::from) {
            candidates.push(env);
        }
        if let Some(saved) = native_vscode_host::workspace_state::load(vendor) {
            candidates.push(saved);
        }
        let fallback = install.join("demo-workspace");
        native_vscode_host::workspace_state::resolve(&candidates).unwrap_or(fallback)
    };
    Ok(native_vscode_host::workspace::WorkspaceTarget::Folder(
        folder,
    ))
}
/// Serves second-instance requests; every handoff is answered by the UI loop.
pub(crate) fn spawn_control_listener(
    listener: std::net::TcpListener,
    control_key: std::sync::Arc<str>,
    events: EventLoopProxy<AppEvent>,
) {
    std::thread::spawn(move || {
        cli::serve_control(listener, &control_key, move |mode, text| {
            // The grant must use the current backend, so the request goes
            // through the event loop instead of a stale clone.
            let Some(request) = cli::decode_request(&text) else {
                return cli::ControlReply::Reject;
            };
            let (reply, answer) = std::sync::mpsc::channel();
            if events
                .send_event(AppEvent::CliHandoff(mode, request, reply))
                .is_err()
            {
                return cli::ControlReply::Reject;
            }
            answer.recv().unwrap_or(cli::ControlReply::Reject)
        });
    });
}
/// A recent workspace file reopens as a workspace, not as its directory, but
/// only when the command line names no target of its own. The caller runs this
/// only for a cold start: a handoff to a running window must keep that
/// window's shown workspace instead.
pub(crate) fn restore_recent_workspace(req: &mut cli::OpenRequest, vendor: &Path) {
    if req.workspace_file.is_some()
        || !req.folders.is_empty()
        || std::env::var_os("VSCODE_WORKSPACE").is_some()
    {
        return;
    }
    if let Some(saved) = native_vscode_host::workspace_state::load(vendor) {
        if native_vscode_host::workspace::is_workspace_file(&saved) && saved.is_file() {
            req.workspace_file = Some(saved);
        }
    }
}
/// Whether a cold start may restore the saved multi-window session: only an
/// unqualified launch with no explicit target and no `--new-window`.
pub(crate) fn should_restore_session(req: &cli::OpenRequest) -> bool {
    req.remote.is_none()
        && req.workspace_file.is_none()
        && req.folders.is_empty()
        && std::env::var_os("VSCODE_WORKSPACE").is_none()
        && !req.new_window
}
/// Turns a saved session snapshot into cold-start windows, skipping entries
/// whose local target disappeared or whose WSL fields are invalid. If the
/// command line carried file/goto/diff arguments without a workspace, their
/// payload attaches to the entry marked active in the snapshot, or to the
/// last valid window when that active entry was skipped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_session_windows(
    req: &cli::OpenRequest,
    backend_url: &str,
    authority: &str,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
    windows: Vec<session_state::SessionWindow>,
    register_external: impl Fn(&Path, &str),
) -> Vec<InitialWindow> {
    let mut resolved = Vec::new();
    let mut active_index = None;
    for entry in windows {
        let was_active = entry.active;
        let geometry = entry.geometry;
        let url = match entry.target {
            session_state::SessionTarget::LocalFolder { path } => {
                if !path.is_dir() || path.to_string_lossy().starts_with(r"\\") {
                    continue;
                }
                cli::folder_url(backend_url, authority, &path)
            }
            session_state::SessionTarget::LocalWorkspace { path } => {
                if !path.is_file() || native_vscode_host::workspace::folders(&path).is_err() {
                    continue;
                }
                register_external(&path, authority);
                cli::workspace_url(backend_url, authority, &path)
            }
            session_state::SessionTarget::Wsl {
                distro,
                folder,
                workspace,
            } => {
                if native_vscode_host::wsl::validate_distro(&distro).is_err() {
                    continue;
                }
                let remote = cli::RemoteTarget::Wsl { distro };
                if let Some(workspace) = workspace {
                    if native_vscode_host::wsl::validate_linux_path(&workspace).is_err() {
                        continue;
                    }
                    wsl_workbench_workspace_url(backend_url, &remote, Path::new(&workspace), wsl)
                } else if let Some(folder) = folder {
                    if native_vscode_host::wsl::validate_linux_path(&folder).is_err() {
                        continue;
                    }
                    wsl_workbench_url(backend_url, &remote, Some(Path::new(&folder)), wsl)
                } else {
                    wsl_workbench_url(backend_url, &remote, None, wsl)
                }
            }
            session_state::SessionTarget::Ssh {
                host,
                folder,
                workspace,
            } => {
                if native_vscode_host::ssh::validate_ssh_host(&host).is_err() {
                    continue;
                }
                let remote = cli::RemoteTarget::Ssh { host };
                if let Some(workspace) = workspace {
                    if native_vscode_host::wsl::validate_linux_path(&workspace).is_err() {
                        continue;
                    }
                    ssh_workbench_workspace_url(backend_url, &remote, Path::new(&workspace), ssh)
                } else if let Some(folder) = folder {
                    if native_vscode_host::wsl::validate_linux_path(&folder).is_err() {
                        continue;
                    }
                    ssh_workbench_url(backend_url, &remote, Some(Path::new(&folder)), ssh)
                } else {
                    ssh_workbench_url(backend_url, &remote, None, ssh)
                }
            }
            session_state::SessionTarget::Container {
                container,
                folder,
                workspace,
            } => {
                if native_vscode_host::docker::validate_container(&container).is_err() {
                    continue;
                }
                let remote = cli::RemoteTarget::Container { container };
                if let Some(workspace) = workspace {
                    if native_vscode_host::wsl::validate_linux_path(&workspace).is_err() {
                        continue;
                    }
                    container_workbench_workspace_url(
                        backend_url,
                        &remote,
                        Path::new(&workspace),
                        docker,
                    )
                } else if let Some(folder) = folder {
                    if native_vscode_host::wsl::validate_linux_path(&folder).is_err() {
                        continue;
                    }
                    container_workbench_url(backend_url, &remote, Some(Path::new(&folder)), docker)
                } else {
                    container_workbench_url(backend_url, &remote, None, docker)
                }
            }
            session_state::SessionTarget::Empty => backend_url.to_owned(),
        };
        if was_active {
            active_index = Some(resolved.len());
        }
        resolved.push(InitialWindow {
            url,
            geometry: Some(geometry),
        });
    }
    if let Some(payload) = cli::launch_payload(authority, req) {
        let index = active_index.or_else(|| resolved.len().checked_sub(1));
        if let Some(window) = index.and_then(|index| resolved.get_mut(index)) {
            window.url = cli::with_payload(&window.url, Some(&payload));
        }
    }
    resolved
}
/// The URL the first window opens: the resolved target plus the CLI payload.
#[allow(clippy::too_many_arguments)]
pub(crate) fn initial_workbench_url(
    authority: &str,
    backend: &str,
    req: &cli::OpenRequest,
    target: Option<&native_vscode_host::workspace::WorkspaceTarget>,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    if let Some(remote) = &req.remote {
        let url = remote_request_url(backend, remote, req, wsl, ssh, docker);
        // Only the profile can survive here: files, goto and diffs are
        // refused together with --remote.
        let payload = cli::launch_payload(authority, req);
        return cli::with_payload(&url, payload.as_deref());
    }
    let payload = cli::launch_payload(authority, req);
    let base = match target {
        Some(native_vscode_host::workspace::WorkspaceTarget::File { file, .. }) => {
            cli::workspace_url(backend, authority, file)
        }
        Some(native_vscode_host::workspace::WorkspaceTarget::Folder(folder)) => {
            cli::folder_url(backend, authority, folder)
        }
        None => backend.to_owned(),
    };
    cli::with_payload(&base, payload.as_deref())
}
/// Records an opened workspace and refreshes the taskbar jump list.
pub(crate) fn record_recent(
    vendor: &Path,
    data_root: &Path,
    entry: native_vscode_host::workspace_state::RecentEntry,
) {
    let _ = native_vscode_host::workspace_state::record_recent(vendor, entry);
    if let Ok(exe) = std::env::current_exe() {
        // The jump list re-reads the stored list under its own lock.
        native_vscode_host::jump_list::sync_async(
            exe,
            vendor.to_path_buf(),
            data_root.to_path_buf(),
        );
    }
}
/// The Workbench URL for any remote target, dispatching on its transport.
pub(crate) fn remote_workbench_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    remote_workbench_target_url(
        backend,
        remote,
        folder,
        None,
        Some(wsl),
        Some(ssh),
        Some(docker),
    )
}
pub(crate) fn remote_workbench_workspace_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    workspace: &Path,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    remote_workbench_target_url(
        backend,
        remote,
        None,
        Some(workspace),
        Some(wsl),
        Some(ssh),
        Some(docker),
    )
}
/// The Workbench URL for one remote request, dispatching on whether it
/// opens a `.code-workspace` file or a folder, so every caller builds the
/// remote URL through the same branch.
pub(crate) fn remote_request_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    request: &cli::OpenRequest,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    match request.workspace_file.as_ref() {
        Some(workspace) => {
            remote_workbench_workspace_url(backend, remote, workspace, wsl, ssh, docker)
        }
        None => remote_workbench_url(
            backend,
            remote,
            request.folders.first().map(PathBuf::as_path),
            wsl,
            ssh,
            docker,
        ),
    }
}
/// The Workbench URL for a WSL window (`?wsl=&wslKey=`).
pub(crate) fn wsl_workbench_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    wsl: &native_vscode_host::wsl::WslManager,
) -> String {
    remote_workbench_target_url(backend, remote, folder, None, Some(wsl), None, None)
}
/// The Workbench URL for a WSL `.code-workspace` file.
pub(crate) fn wsl_workbench_workspace_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    workspace: &Path,
    wsl: &native_vscode_host::wsl::WslManager,
) -> String {
    remote_workbench_target_url(
        backend,
        remote,
        None,
        Some(workspace),
        Some(wsl),
        None,
        None,
    )
}
/// The Workbench URL for an SSH window (`?ssh=&sshKey=`).
pub(crate) fn ssh_workbench_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    ssh: &native_vscode_host::ssh::SshManager,
) -> String {
    remote_workbench_target_url(backend, remote, folder, None, None, Some(ssh), None)
}
pub(crate) fn ssh_workbench_workspace_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    workspace: &Path,
    ssh: &native_vscode_host::ssh::SshManager,
) -> String {
    remote_workbench_target_url(
        backend,
        remote,
        None,
        Some(workspace),
        None,
        Some(ssh),
        None,
    )
}
/// The Workbench URL for a Docker container window (`?container=&containerKey=`).
pub(crate) fn container_workbench_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    remote_workbench_target_url(backend, remote, folder, None, None, None, Some(docker))
}
pub(crate) fn container_workbench_workspace_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    workspace: &Path,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    remote_workbench_target_url(
        backend,
        remote,
        None,
        Some(workspace),
        None,
        None,
        Some(docker),
    )
}
#[allow(clippy::too_many_arguments)]
fn remote_workbench_target_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    workspace: Option<&Path>,
    wsl: Option<&native_vscode_host::wsl::WslManager>,
    ssh: Option<&native_vscode_host::ssh::SshManager>,
    docker: Option<&native_vscode_host::docker::DockerManager>,
) -> String {
    let (param, value, key_param, key, key_name) = match remote {
        cli::RemoteTarget::Wsl { distro } => (
            "wsl",
            cli::url_encode(distro),
            "wslKey",
            cli::url_encode(wsl.expect("WSL manager required").key()),
            "WSL",
        ),
        cli::RemoteTarget::Ssh { host } => (
            "ssh",
            cli::url_encode(host),
            "sshKey",
            cli::url_encode(ssh.expect("SSH manager required").key()),
            "SSH",
        ),
        cli::RemoteTarget::Container { container } => (
            "container",
            cli::url_encode(container),
            "containerKey",
            cli::url_encode(docker.expect("Docker manager required").key()),
            "Container",
        ),
    };
    let _ = key_name;
    let mut url = format!("{backend}?{param}={value}&{key_param}={key}");
    if let Some(folder) = folder {
        url.push_str(&format!(
            "&{param}Folder={}",
            cli::url_encode(&folder.to_string_lossy())
        ));
    } else if let Some(workspace) = workspace {
        url.push_str(&format!(
            "&{param}Workspace={}",
            cli::url_encode(&workspace.to_string_lossy())
        ));
    }
    url
}
/// Formats the `-v`/`--version` banner from the host version, architecture and
/// optional upstream `vscode-server/product.json` contents.
pub(crate) fn format_version(host_version: &str, arch: &str, product_json: Option<&str>) -> String {
    let mut out = format!("native-vscode {host_version} ({arch})");
    let Some(raw) = product_json else {
        return out;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) else {
        return out;
    };
    let version = parsed
        .get("version")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let commit = parsed
        .get("commit")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(version) = version {
        out.push('\n');
        match commit {
            Some(commit) => out.push_str(&format!("VS Code {version} ({commit})")),
            None => out.push_str(&format!("VS Code {version}")),
        }
    }
    out
}

fn version_banner() -> String {
    let product = runtime_root().ok().and_then(|runtime| {
        let vendor =
            std::env::var_os("VSCODE_VENDOR").map_or_else(|| runtime.join("vendor"), PathBuf::from);
        std::fs::read_to_string(vendor.join("vscode-server/product.json")).ok()
    });
    format_version(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        product.as_deref(),
    )
}

pub(crate) struct StatusInfo {
    pub host_version: String,
    pub arch: String,
    pub vscode_version: Option<String>,
    pub install_kind: &'static str,
    pub install_root: Option<PathBuf>,
    pub runtime_root: Option<PathBuf>,
    pub data_root: Option<PathBuf>,
    pub host_log: Option<(PathBuf, bool)>,
    pub extensions_count: Option<usize>,
    pub recent_workspaces_count: Option<usize>,
    pub remote_tools: Option<(bool, bool, bool)>,
    pub last_startup_perf: Option<String>,
}

pub(crate) fn format_status(info: &StatusInfo) -> String {
    let mut lines = vec![format!(
        "Version:      native-vscode {} ({})",
        info.host_version, info.arch
    )];
    if let Some(vscode) = &info.vscode_version {
        lines.push(format!("VS Code:      {vscode}"));
    }
    lines.push(format!("Install kind: {}", info.install_kind));
    if let Some(path) = &info.install_root {
        lines.push(format!("Install root: {}", path.display()));
    }
    if let Some(path) = &info.runtime_root {
        lines.push(format!("Runtime root: {}", path.display()));
    }
    if let Some(path) = &info.data_root {
        lines.push(format!("Data root:    {}", path.display()));
    }
    if let Some((path, exists)) = &info.host_log {
        let state = if *exists { "exists" } else { "not created yet" };
        lines.push(format!("Host log:     {} ({state})", path.display()));
    }
    if let Some(count) = info.extensions_count {
        lines.push(format!("Extensions:   {count} installed"));
    }
    if let Some(count) = info.recent_workspaces_count {
        lines.push(format!("Recent:       {count} saved"));
    }
    if let Some((wsl, ssh, docker)) = info.remote_tools {
        let label = |ok: bool| if ok { "available" } else { "not found" };
        lines.push(format!(
            "Remote tools: wsl ({}), ssh ({}), docker ({})",
            label(wsl),
            label(ssh),
            label(docker)
        ));
    }
    if let Some(perf) = &info.last_startup_perf {
        lines.push(format!("Last startup: {perf}"));
    }
    lines.join("\n")
}

fn find_tool_path(binary: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    std::env::split_paths(&path_env)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

fn tool_on_path(binary: &str) -> bool {
    find_tool_path(binary).is_some()
}

struct ProbeOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn decode_probe_output(bytes: &[u8]) -> String {
    // wsl.exe emits UTF-16LE on Windows; detect embedded NUL bytes to avoid
    // garbled output when probing WSL status/version.
    let text = if bytes.len() >= 2 && bytes.len().is_multiple_of(2) && bytes.contains(&0) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.trim_start_matches('\u{feff}').replace('\0', "")
}

fn run_probe(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<ProbeOutput, String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let err_handle = std::thread::spawn(move || {
            let mut err_buf = Vec::new();
            if let Some(ref mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut err_buf);
            }
            err_buf
        });
        let mut out_buf = Vec::new();
        if let Some(ref mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut out_buf);
        }
        let err_buf = err_handle.join().unwrap_or_default();
        let _ = tx.send((out_buf, err_buf));
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timed out".to_owned());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let (out_buf, err_buf) = rx
        .recv_timeout(remaining.max(std::time::Duration::from_millis(100)))
        .unwrap_or_default();
    Ok(ProbeOutput {
        success: status.success(),
        stdout: decode_probe_output(&out_buf),
        stderr: decode_probe_output(&err_buf),
    })
}

fn compact_lines(text: &str, max_lines: usize) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(max_lines)
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(", "))
    }
}

fn probe_wsl(timeout: std::time::Duration) -> (bool, Option<String>) {
    let Some(path) = find_tool_path("wsl.exe") else {
        return (false, None);
    };
    let program = path.to_string_lossy();
    match run_probe(&program, &["--status"], timeout) {
        Ok(out) if out.success => {
            let summary = compact_lines(&out.stdout, 2).or_else(|| {
                run_probe(&program, &["--version"], timeout)
                    .ok()
                    .filter(|v| v.success)
                    .and_then(|v| compact_lines(&v.stdout, 1))
            });
            (true, summary)
        }
        Ok(out) => {
            let detail = compact_lines(&out.stderr, 1).or_else(|| compact_lines(&out.stdout, 1));
            (true, detail)
        }
        Err(err) => (true, Some(err)),
    }
}

fn probe_openssh(timeout: std::time::Duration) -> (Option<String>, Option<String>) {
    let Some(path) = find_tool_path("ssh.exe") else {
        return (None, None);
    };
    let path_str = path.to_string_lossy().into_owned();
    let version = run_probe(&path_str, &["-V"], timeout)
        .ok()
        .and_then(|out| compact_lines(&out.stderr, 1).or_else(|| compact_lines(&out.stdout, 1)));
    (Some(path_str), version)
}

fn probe_ssh_agent(timeout: std::time::Duration) -> String {
    let Some(path) = find_tool_path("ssh-add.exe") else {
        return "not found".to_owned();
    };
    let program = path.to_string_lossy();
    match run_probe(&program, &["-l"], timeout) {
        Ok(out) if out.success => {
            let count = out
                .stdout
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            if count == 1 {
                "running (1 key)".to_owned()
            } else {
                format!("running ({count} keys)")
            }
        }
        Ok(out) => {
            let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
            if combined.contains("no identities") {
                "running (no keys)".to_owned()
            } else {
                "unavailable".to_owned()
            }
        }
        Err(err) => format!("unavailable ({err})"),
    }
}

fn probe_docker(timeout: std::time::Duration) -> (Option<String>, String) {
    let Some(path) = find_tool_path("docker.exe") else {
        return (None, "not installed".to_owned());
    };
    let program = path.to_string_lossy();
    let context = run_probe(&program, &["context", "show"], timeout)
        .ok()
        .filter(|out| out.success)
        .and_then(|out| compact_lines(&out.stdout, 1));
    let version_args = ["version", "--format", "{{.Server.Version}}"];
    let daemon = match run_probe(&program, &version_args, timeout) {
        Ok(out) if out.success => match compact_lines(&out.stdout, 1) {
            Some(ver) => format!("reachable (Server {ver})"),
            None => "reachable".to_owned(),
        },
        Ok(out) => {
            let reason = compact_lines(&out.stderr, 1)
                .or_else(|| compact_lines(&out.stdout, 1))
                .unwrap_or_else(|| "unreachable".to_owned());
            format!("unreachable ({reason})")
        }
        Err(err) => format!("unreachable ({err})"),
    };
    (context, daemon)
}

fn probe_remote_status() -> native_vscode_host::remote_diagnostics::RemoteStatusReport {
    let timeout = std::time::Duration::from_millis(1800);
    let (wsl_available, wsl_summary) = probe_wsl(timeout);
    let (ssh_path, ssh_version) = probe_openssh(timeout);
    let ssh_agent_status = probe_ssh_agent(timeout);
    let (docker_context, docker_daemon) = probe_docker(timeout);
    native_vscode_host::remote_diagnostics::RemoteStatusReport {
        wsl_available,
        wsl_summary,
        ssh_path,
        ssh_version,
        ssh_agent_status,
        docker_context,
        docker_daemon,
    }
}

fn count_recent_workspaces(data_root: &Path) -> Option<usize> {
    let raw = std::fs::read_to_string(
        native_vscode_host::data_root::state_of(data_root).join("workspace-state.json"),
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("recent")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
}

fn detect_install_kind(install: Option<&Path>) -> &'static str {
    if std::env::var_os("VSCODE_VENDOR").is_some() || std::env::var_os("VSCODE_RUNTIME").is_some() {
        return "Development";
    }
    let Some(install) = install else {
        return "Portable";
    };
    match native_vscode_host::update::detect_install_channel(install) {
        native_vscode_host::update::InstallChannel::WinGet => "WinGet",
        native_vscode_host::update::InstallChannel::Scoop => "Scoop",
        native_vscode_host::update::InstallChannel::InnoSetup => "Installer",
        native_vscode_host::update::InstallChannel::Portable => "Portable",
    }
}

fn count_installed_extensions(data_root: &Path) -> Option<usize> {
    let index = native_vscode_host::data_root::extensions_dir(&data_root.join("rust-host"))
        .join("extensions.json");
    let raw = std::fs::read_to_string(index).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value.as_array().map(Vec::len)
}

fn status_report() -> String {
    let install = install_root().ok();
    let runtime = runtime_root().ok();
    let vendor = runtime.as_ref().map(|root| {
        std::env::var_os("VSCODE_VENDOR").map_or_else(|| root.join("vendor"), PathBuf::from)
    });
    let product = vendor
        .as_ref()
        .and_then(|v| std::fs::read_to_string(v.join("vscode-server/product.json")).ok());
    let vscode_version = product.as_deref().and_then(|raw| {
        let parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
        let version = parsed
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        let commit = parsed
            .get("commit")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty());
        Some(match commit {
            Some(commit) => format!("{version} ({commit})"),
            None => version.to_string(),
        })
    });
    let data_root = std::env::var_os(DATA_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| install.as_ref().map(|root| root.join(".srv-data")));
    let host_log = data_root.as_ref().map(|root| {
        let path = root.join("logs/host.log");
        let exists = path.is_file();
        (path, exists)
    });
    let extensions_count = data_root.as_deref().and_then(count_installed_extensions);
    let recent_workspaces_count = data_root.as_deref().and_then(count_recent_workspaces);
    let remote_tools = Some((
        tool_on_path("wsl.exe"),
        tool_on_path("ssh.exe"),
        tool_on_path("docker.exe"),
    ));
    let last_startup_perf = data_root
        .as_deref()
        .and_then(native_vscode_host::desktop::read_last_startup_perf)
        .map(|marks| native_vscode_host::desktop::format_startup_perf(&marks));
    let info = StatusInfo {
        host_version: env!("CARGO_PKG_VERSION").to_string(),
        arch: std::env::consts::ARCH.to_string(),
        vscode_version,
        install_kind: detect_install_kind(install.as_deref()),
        install_root: install,
        runtime_root: runtime,
        data_root,
        host_log,
        extensions_count,
        recent_workspaces_count,
        remote_tools,
        last_startup_perf,
    };
    let base = format_status(&info);
    let remote =
        native_vscode_host::remote_diagnostics::render_status_section(&probe_remote_status());
    format!("{base}\n{remote}")
}

pub(crate) fn format_extension_list(raw: &str, show_versions: bool) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("invalid extensions.json: {error}"))?;
    let Some(entries) = value.as_array() else {
        return Err("invalid extensions.json: expected a JSON array".into());
    };
    let mut rows: Vec<(String, String)> = entries
        .iter()
        .filter_map(|entry| {
            let id = entry
                .get("identifier")
                .and_then(|ident| ident.get("id"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_string();
            let version = entry
                .get("version")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            Some((id, version))
        })
        .collect();
    rows.sort_by_key(|a| a.0.to_ascii_lowercase());
    rows.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    Ok(rows
        .into_iter()
        .map(|(id, version)| {
            if show_versions && !version.is_empty() {
                format!("{id}@{version}")
            } else {
                id
            }
        })
        .collect())
}

fn run_extension_action(
    action: ExtensionAction,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let install = install_root()?;
    let data_root = std::env::var_os(DATA_ROOT_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| install.join(".srv-data"));
    let state = data_root.join("rust-host");
    let extensions = native_vscode_host::data_root::extensions_dir(&state);

    match action {
        ExtensionAction::List { show_versions } => {
            let index = extensions.join("extensions.json");
            match std::fs::read_to_string(&index) {
                Ok(raw) => match format_extension_list(&raw, show_versions) {
                    Ok(lines) => {
                        for line in lines {
                            println!("{line}");
                        }
                    }
                    Err(error) => {
                        eprintln!("list extensions ({}): {error}", index.display());
                        std::process::exit(1);
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => {
                    eprintln!("list extensions ({}): {error}", index.display());
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        ExtensionAction::Install {
            target,
            pre_release,
        } => {
            let runtime = runtime_root()?;
            let vendor = std::env::var_os("VSCODE_VENDOR")
                .map_or_else(|| runtime.join("vendor"), PathBuf::from)
                .canonicalize()?;
            std::fs::create_dir_all(&extensions)?;
            let (_tx, stop) = tokio::sync::watch::channel(false);
            let is_vsix = target
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vsix"));
            let outcome = if is_vsix {
                let mut vsix = PathBuf::from(&target);
                if vsix.is_relative() {
                    if let Ok(cwd) = std::env::current_dir() {
                        vsix = cwd.join(vsix);
                    }
                }
                let host_version = native_vscode_host::vsix::read_host_vscode_version(&vendor);
                let host_platform = native_vscode_host::vsix::current_host_platform();
                if let Err(error) = native_vscode_host::vsix::check_compatibility(
                    &vsix,
                    host_version.as_deref(),
                    host_platform,
                ) {
                    eprintln!("install extension: {error}");
                    std::process::exit(1);
                }
                native_vscode_host::extension_cli::install_vsix(
                    &vendor,
                    &state,
                    &extensions,
                    &vsix,
                    stop,
                )
            } else {
                let (id, version) = match target.split_once('@') {
                    Some((id, version)) => (id, Some(version)),
                    None => (target.as_str(), None),
                };
                if let Some(vsix) = native_vscode_host::gallery::Gallery::load(&vendor, &state)
                    .local_vsix(id, version)
                {
                    let host_version = native_vscode_host::vsix::read_host_vscode_version(&vendor);
                    let host_platform = native_vscode_host::vsix::current_host_platform();
                    if let Err(error) = native_vscode_host::vsix::check_compatibility(
                        &vsix,
                        host_version.as_deref(),
                        host_platform,
                    ) {
                        eprintln!("install extension: {error}");
                        std::process::exit(1);
                    }
                    native_vscode_host::extension_cli::install_vsix(
                        &vendor,
                        &state,
                        &extensions,
                        &vsix,
                        stop,
                    )
                } else {
                    native_vscode_host::extension_cli::run(
                        &vendor,
                        &state,
                        &extensions,
                        "install",
                        id,
                        version,
                        pre_release,
                        stop,
                    )
                }
            };
            if let Err(error) = outcome {
                eprintln!("install extension: {error}");
                std::process::exit(1);
            }
            println!("Installed {target}");
            Ok(())
        }
        ExtensionAction::Uninstall { id } => {
            let runtime = runtime_root()?;
            let vendor = std::env::var_os("VSCODE_VENDOR")
                .map_or_else(|| runtime.join("vendor"), PathBuf::from)
                .canonicalize()?;
            let (_tx, stop) = tokio::sync::watch::channel(false);
            if let Err(error) = native_vscode_host::extension_cli::run(
                &vendor,
                &state,
                &extensions,
                "uninstall",
                &id,
                None,
                false,
                stop,
            ) {
                eprintln!("uninstall extension: {error}");
                std::process::exit(1);
            }
            println!("Uninstalled {id}");
            Ok(())
        }
    }
}

fn install_extension_entry(
    vendor: &Path,
    state: &Path,
    extensions: &Path,
    gallery: &native_vscode_host::gallery::Gallery,
    host_version: Option<&str>,
    entry: &native_vscode_host::profile_snapshot::ExtensionEntry,
) -> Result<(), String> {
    let (_tx, stop) = tokio::sync::watch::channel(false);
    let version = (!entry.version.is_empty()).then_some(entry.version.as_str());
    let outcome = if let Some(vsix) = gallery.local_vsix(&entry.id, version) {
        let host_platform = native_vscode_host::vsix::current_host_platform();
        native_vscode_host::vsix::check_compatibility(&vsix, host_version, host_platform)
            .map_err(|error| error.to_string())?;
        native_vscode_host::extension_cli::install_vsix(vendor, state, extensions, &vsix, stop)
    } else {
        native_vscode_host::extension_cli::run(
            vendor, state, extensions, "install", &entry.id, version, false, stop,
        )
    };
    outcome.map_err(|error| {
        native_vscode_host::profile_snapshot::format_concise_install_error(&error.to_string())
    })
}

fn install_profile_extensions(
    data_root: &Path,
    already_present: &[native_vscode_host::profile_snapshot::ExtensionEntry],
    missing: &[native_vscode_host::profile_snapshot::ExtensionEntry],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if missing.is_empty() && already_present.is_empty() {
        return Ok(());
    }
    let runtime = runtime_root()?;
    let vendor = std::env::var_os("VSCODE_VENDOR")
        .map_or_else(|| runtime.join("vendor"), PathBuf::from)
        .canonicalize()?;
    let state = native_vscode_host::data_root::state_of(data_root);
    let extensions = native_vscode_host::data_root::extensions_dir(&state);
    std::fs::create_dir_all(&extensions)?;
    let gallery = native_vscode_host::gallery::Gallery::load(&vendor, &state);
    let host_version = native_vscode_host::vsix::read_host_vscode_version(&vendor);
    let report = native_vscode_host::profile_snapshot::install_missing_extensions(
        already_present,
        missing,
        |entry| {
            install_extension_entry(
                &vendor,
                &state,
                &extensions,
                &gallery,
                host_version.as_deref(),
                entry,
            )
        },
    );
    println!(
        "{}",
        native_vscode_host::profile_snapshot::format_extension_install_report(&report)
    );
    Ok(())
}

fn run_profile_action(
    action: ProfileAction,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let install = install_root()?;
    let data_root = std::env::var_os(DATA_ROOT_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| install.join(".srv-data"));
    match action {
        ProfileAction::Export(path) => {
            let summary =
                match native_vscode_host::profile_snapshot::export_to_file(&data_root, &path) {
                    Ok(summary) => summary,
                    Err(error) => {
                        eprintln!("export profile: {error}");
                        std::process::exit(1);
                    }
                };
            println!(
                "Exported profile snapshot to {} (settings: {}, keybindings: {}, snippets: {}, extensions: {})",
                path.display(),
                if summary.has_settings { "yes" } else { "no" },
                if summary.has_keybindings { "yes" } else { "no" },
                summary.snippets_count,
                summary.extensions_count
            );
        }
        ProfileAction::Import {
            path,
            install_extensions,
        } => {
            let summary =
                match native_vscode_host::profile_snapshot::import_from_file(&data_root, &path) {
                    Ok(summary) => summary,
                    Err(error) => {
                        eprintln!("import profile: {error}");
                        std::process::exit(1);
                    }
                };
            println!(
                "Imported profile snapshot from {} (settings: {}, keybindings: {}, snippets: {})",
                path.display(),
                if summary.restored_settings {
                    "restored"
                } else {
                    "skipped"
                },
                if summary.restored_keybindings {
                    "restored"
                } else {
                    "skipped"
                },
                summary.restored_snippets
            );
            if install_extensions {
                install_profile_extensions(
                    &data_root,
                    &summary.already_present_extensions,
                    &summary.missing_extensions,
                )?;
            } else if !summary.missing_extensions.is_empty() {
                println!("Missing extensions ({}):", summary.missing_extensions.len());
                for ext in &summary.missing_extensions {
                    if ext.version.is_empty() {
                        println!("  native-vscode --install-extension {}", ext.id);
                    } else {
                        println!(
                            "  native-vscode --install-extension {}@{}",
                            ext.id, ext.version
                        );
                    }
                }
            }
        }
        ProfileAction::MigrateVscode {
            dry_run,
            install_extensions,
            vscode_user_dir,
            vscode_extensions_dir,
        } => {
            let source = match native_vscode_host::profile_snapshot::default_vscode_dirs(
                vscode_user_dir,
                vscode_extensions_dir,
            ) {
                Ok(dirs) => dirs,
                Err(error) => {
                    eprintln!("migrate vscode: {error}");
                    std::process::exit(1);
                }
            };
            let summary = match native_vscode_host::profile_snapshot::migrate_vscode_profile(
                &source, &data_root, dry_run,
            ) {
                Ok(summary) => summary,
                Err(error) => {
                    eprintln!("migrate vscode: {error}");
                    std::process::exit(1);
                }
            };
            println!(
                "{}",
                native_vscode_host::profile_snapshot::format_migration_summary(&summary)
            );
            if !dry_run && install_extensions {
                install_profile_extensions(
                    &data_root,
                    &summary.already_present_extensions,
                    &summary.missing_extensions,
                )?;
            }
        }
    }
    Ok(())
}

fn run_doctor(bundle: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use native_vscode_host::{doctor, gallery, update, workbench_html};

    let install = install_root().ok();
    let runtime = runtime_root().ok();
    let vendor = runtime.as_ref().map(|root| {
        std::env::var_os("VSCODE_VENDOR").map_or_else(|| root.join("vendor"), PathBuf::from)
    });
    let product = vendor
        .as_ref()
        .and_then(|v| std::fs::read_to_string(v.join("vscode-server/product.json")).ok())
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    let vscode_version = product
        .as_ref()
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let vscode_commit = product
        .as_ref()
        .and_then(|p| p.get("commit"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);

    let data_root = std::env::var_os(DATA_ROOT_ENV)
        .map(PathBuf::from)
        .or_else(|| install.as_ref().map(|root| root.join(".srv-data")));

    let channel = install.as_deref().map_or(
        update::InstallChannel::Portable,
        update::detect_install_channel,
    );
    let open_vsx = workbench_html::OpenVsxConfig::resolve(data_root.as_deref());
    let offline_env = std::env::var(gallery::OFFLINE_VSIX_DIR_ENV).ok();
    let offline_vsix_dirs =
        gallery::resolve_offline_vsix_dirs(offline_env.as_deref(), data_root.as_deref())
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();

    let last_startup_perf = data_root
        .as_deref()
        .and_then(native_vscode_host::desktop::read_last_startup_perf)
        .map(|marks| native_vscode_host::desktop::format_startup_perf(&marks));
    let startup_perf_json = data_root.as_deref().and_then(|root| {
        let path = native_vscode_host::data_root::state_of(root).join("last-startup-perf.json");
        std::fs::read_to_string(path).ok()
    });

    let username = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok();
    let user_home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok();

    let mut log_files: Vec<(&str, String)> = Vec::new();
    let mut host_log_tail = Vec::new();
    if let Some(root) = data_root.as_deref() {
        let log_dir = native_vscode_host::data_root::host_logs(root);
        let active_log = log_dir.join("host.log");
        host_log_tail = doctor::read_sanitized_log_tail(
            &active_log,
            doctor::DEFAULT_LOG_TAIL_LINES,
            username.as_deref(),
            user_home.as_deref(),
        );
        if let Ok(content) = std::fs::read_to_string(&active_log) {
            log_files.push(("host.log", content));
        }
        if let Ok(content) = std::fs::read_to_string(log_dir.join("host.log.1")) {
            log_files.push(("host.log.1", content));
        }
    }

    let remote = doctor::DoctorRemoteStatus::from(&probe_remote_status());
    let report = doctor::DoctorReport {
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
        vscode_version,
        vscode_commit,
        target_arch: doctor::target_arch().to_owned(),
        webview2_version: doctor::detect_webview2_version(),
        install_channel: channel.as_str().to_owned(),
        upgrade_hint: channel.upgrade_hint().map(str::to_owned),
        install_root: install.map(|p| p.display().to_string()),
        runtime_root: runtime.map(|p| p.display().to_string()),
        data_root: data_root.map(|p| p.display().to_string()),
        open_vsx_url: open_vsx.base_url,
        open_vsx_is_custom: open_vsx.is_custom,
        offline_vsix_dirs,
        last_startup_perf,
        remote,
        host_log_tail,
    };

    println!("{}", doctor::render_doctor_report(&report));

    if let Some(path) = bundle {
        doctor::write_doctor_bundle(
            &path,
            &report,
            &log_files,
            startup_perf_json.as_deref(),
            username.as_deref(),
            user_home.as_deref(),
        )?;
        println!("\nDiagnostic bundle written to {}", path.display());
    }
    Ok(())
}

/// Parses the command line; None means a one-shot CLI action completed.
pub(crate) fn launch_request(
    args: &[OsString],
) -> Result<Option<cli::OpenRequest>, Box<dyn std::error::Error + Send + Sync>> {
    let command = match parse_command(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    match command {
        LaunchArgs::Help => {
            println!("{}", cli::USAGE);
            Ok(None)
        }
        LaunchArgs::Version => {
            println!("{}", version_banner());
            Ok(None)
        }
        LaunchArgs::Status => {
            println!("{}", status_report());
            Ok(None)
        }
        LaunchArgs::Doctor { bundle } => {
            run_doctor(bundle)?;
            Ok(None)
        }
        LaunchArgs::Extension(action) => {
            run_extension_action(action)?;
            Ok(None)
        }
        LaunchArgs::Profile(action) => {
            run_profile_action(action)?;
            Ok(None)
        }
        LaunchArgs::Open(req) => Ok(Some(*req)),
    }
}
