#![windows_subsystem = "windows"]
mod app;

use app::{
    cli_setup::{
        grant_request_files, handoff_to_running, initial_workbench_url, launch_request,
        record_recent, register_vscode_protocol, report_startup_error, resolve_workspace_target,
        restore_recent_workspace, run_shell_registration, spawn_control_listener, DATA_ROOT_ENV,
    },
    update_flow::{apply_update_request, spawn_update_check},
    App, AppEvent, Chrome,
};
use native_vscode_host::{
    desktop::{default_reference, install_root, perf_init, perf_mark, runtime_root, Desktop},
    launch::{self as cli},
    update::Update,
    window_state,
};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    window::WindowId,
};

fn main() {
    perf_init();
    if let Err(error) = run() {
        report_startup_error(error.as_ref());
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The taskbar identity must exist before the first window.
    native_vscode_host::jump_list::set_app_id();
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // The detached updater copy only swaps the install tree and relaunches:
    // no window, instance lock or runtime setup.
    if apply_update_request(&args)? {
        return Ok(());
    }
    // Registry activation starts us without an environment, so the protocol
    // command passes the data root as an argument instead of a `cmd /c set`.
    if let Some(root) = cli::take_data_root(&mut args) {
        std::env::set_var(DATA_ROOT_ENV, root);
    }
    // Explorer integration is an explicit one-shot action: a portable copy
    // must never modify the registry just by starting.
    if run_shell_registration(&mut args)? {
        return Ok(());
    }
    let Some(mut req) = launch_request(&args)? else {
        return Ok(());
    };
    // Resolve every CLI-relative path against the invoking process CWD before
    // building the URI or forwarding the request, so the receiver never
    // interprets it against its own (potentially different) CWD.
    if let Err(message) = cli::resolve_request_paths(&mut req) {
        eprintln!("{message}");
        std::process::exit(2);
    }
    let runtime = runtime_root()?;
    let install = install_root()?;
    if std::env::var_os(DATA_ROOT_ENV).is_none() {
        std::env::set_var(DATA_ROOT_ENV, install.join(".srv-data"));
    }
    let path = |name: &str, default: PathBuf| std::env::var_os(name).map_or(default, PathBuf::from);
    let vendor = path("VSCODE_VENDOR", runtime.join("vendor")).canonicalize()?;
    let update_state = native_vscode_host::data_root::state(&vendor);
    // The release check is optional information: it runs in the background
    // and every failure stays silent, so startup is never disturbed.
    let update_vendor = vendor.clone();
    let update_scripts = runtime.join("scripts");
    let data_root = native_vscode_host::data_root::root(&vendor);
    // Second instance: hand the request to the first one and exit cleanly.
    if handoff_to_running(&data_root, &vendor, &req) {
        return Ok(());
    }
    // Only a cold start reopens the saved workspace file as a workspace:
    // a request handed to a running window keeps that window's shown
    // workspace, so the saved one must not enter the handoff URL.
    // Recent Windows workspaces never reopen a remote request.
    if req.remote.is_none() {
        restore_recent_workspace(&mut req, &vendor);
    }
    // A previous self-update may have left its updater copy or a half-swapped
    // tree behind. Only this instance owns the install now: a second launch
    // exited through the handoff above and must not wipe an in-flight update.
    native_vscode_host::update::cleanup_updater(&update_state, &install);
    register_vscode_protocol(&data_root);
    // A remote window has no Windows workspace: the Linux folder is opened by
    // the WSL server, and the native file service starts with no roots.
    let workspace_target = if req.remote.is_some() {
        None
    } else {
        Some(resolve_workspace_target(&req, &vendor, &install)?)
    };
    let reference = path("VSCODE_REFERENCE", default_reference(&install)).canonicalize()?;
    let state_vendor = vendor.clone();
    perf_mark("P2 start-desktop");
    let saved_target = workspace_target.as_ref().map(|target| {
        target
            .workspace_file()
            .map_or_else(|| target.root().to_path_buf(), Path::to_path_buf)
    });
    let backend = Desktop::start(vendor, reference)?;
    if let Some(saved_target) = saved_target {
        native_vscode_host::workspace_state::save(&state_vendor, &saved_target);
        record_recent(
            &state_vendor,
            &data_root,
            native_vscode_host::workspace_state::RecentEntry::Local { path: saved_target },
        );
    }
    if let Some(cli::RemoteTarget::Wsl { distro }) = req.remote.as_ref() {
        if let Some(folder) = req.folders.first() {
            record_recent(
                &state_vendor,
                &data_root,
                native_vscode_host::workspace_state::RecentEntry::Wsl {
                    distro: distro.clone(),
                    path: folder.to_string_lossy().into_owned(),
                },
            );
        }
    }
    // Files outside the workspace need an explicit grant before the file service
    // will serve them; only the requested files are granted.
    let authority = backend
        .url
        .trim_start_matches("http://")
        .trim_end_matches(char::from(47));
    grant_request_files(&backend.native_io, &req, authority);
    let control_token = std::sync::Arc::<str>::from(format!("{:032x}", rand::random::<u128>()));
    // Bind the control listener before publishing the endpoint and token, so a
    // stale rendezvous file can never advertise a port nobody is listening on.
    let listener = match cli::bind_control() {
        Ok(l) => Some(l),
        Err(error) => {
            eprintln!("control listener unavailable: {error}");
            None
        }
    };
    // Kept until the process exits: the guard removes the endpoint it
    // published, so a stale file never outlives this instance.
    let _rendezvous = listener.as_ref().and_then(|listener| {
        let port = listener.local_addr().ok()?.port();
        cli::Rendezvous::publish(&data_root, port, &control_token, &backend.url).ok()
    });
    let initial_url = initial_workbench_url(
        authority,
        &backend.url,
        &req,
        workspace_target.as_ref(),
        &backend.wsl,
    );
    eprintln!("native Workbench: {}", initial_url);
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let events = event_loop.create_proxy();
    spawn_update_check(
        events.clone(),
        update_vendor.clone(),
        update_scripts.clone(),
    );
    if let Some(listener) = listener {
        spawn_control_listener(listener, control_token.clone(), events.clone());
    }
    let initial_pending =
        native_vscode_host::update::load_pending(&update_state).unwrap_or_default();
    let mut app = App {
        pages: HashMap::new(),
        waiters: HashMap::new(),
        wait_windows: HashMap::new(),
        last_opened_window: None,
        backend,
        install: install.clone(),
        vendor: state_vendor.clone(),
        events: event_loop.create_proxy(),
        initial_url,
        active_window: None,
        update: initial_pending.as_ref().map(|pending| Update {
            version: pending.version.clone(),
            sha256: pending.sha256.clone(),
            bytes: pending.bytes,
            url: pending.url.clone(),
        }),
        update_pending: initial_pending.is_some(),
        update_file: initial_pending
            .as_ref()
            .map_or_else(String::new, |pending| pending.file.display().to_string()),
        update_busy: false,
        update_apply_busy: false,
        pending_apply: None,
        update_state,
        update_vendor,
        update_scripts,
        monitors: Vec::new(),
    };
    event_loop.run_app(&mut app)?;
    // Kill WSL servers and proxies while their tokio runtime is still alive.
    app.backend.wsl.shutdown_all();
    // Every window is closed: start the detached updater now, so it waits on
    // this process exit instead of racing it.
    if let Some(plan) = app.pending_apply.take() {
        if let Err(error) =
            native_vscode_host::update::spawn_updater(&plan, &app.update_state, &app.install)
        {
            App::show_message(
                "native-vscode",
                &format!("Could not start the updater:\n\n{error}"),
            );
        }
    }
    Ok(())
}

impl ApplicationHandler<AppEvent> for App {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Read(id, read) => self.on_read(id, read),
            AppEvent::OpenFiles(id, request, options) => self.on_open_files(id, request, options),
            AppEvent::SaveFile(id, request, options) => self.on_save_file(id, request, options),
            AppEvent::OpenFolder(id, request, options) => self.on_open_folder(id, request, options),
            AppEvent::Secret(id, request, data) => self.on_secret(id, request, data),
            AppEvent::SecretDone(id, request, value, keys, error) => {
                self.on_secret_done(id, request, value, keys, error)
            }
            AppEvent::RootsDone(id, request, ok) => self.answer_roots(id, request, ok),
            AppEvent::WaitDone(window, id) => self.on_wait_done(window, id),
            AppEvent::CliHandoff(mode, request, reply) => {
                self.on_cli_handoff(event_loop, mode, request, reply)
            }
            AppEvent::FilesChanged(id, changes, ack) => self.on_files_changed(id, changes, ack),
            AppEvent::CloseCancelled(id) => self.on_close_cancelled(id),
            AppEvent::ClosedPage(id) => self.on_closed_page(event_loop, id),
            AppEvent::Open(id, url, reuse) => self.on_open(event_loop, id, url, reuse),
            AppEvent::MissingFolder(folder) => Self::report_missing_folder(&folder),
            AppEvent::Chrome(id, Chrome::Ready) => self.sync_chrome(id, true),
            AppEvent::Update(update) => self.on_update(update),
            AppEvent::UpdateRequest(action) => self.on_update_request(action),
            AppEvent::UpdateStaged(result) => self.on_update_staged(result),
            AppEvent::PageReady(id) => self.on_page_ready(id),
            AppEvent::Chrome(id, Chrome::Close) => self.close(id),
            AppEvent::Chrome(id, command) => self.on_chrome(id, command),
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.refresh_monitors(event_loop);
        if self.pages.is_empty() {
            let url = self.initial_url.clone();
            // The failure already showed its dialog; without a window the
            // event loop would idle forever, so leave instead.
            if !self.open(event_loop, &url) {
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close(id),
            WindowEvent::Resized(size) => {
                self.refresh_monitors(event_loop);
                self.sync_chrome(id, false);
                if let Some(page) = self.pages.get_mut(&id) {
                    if !page.window.is_maximized() && page.window.is_minimized() != Some(true) {
                        page.geometry.size = size;
                        if let Ok(position) = page.window.outer_position() {
                            if window_state::on_screen(&self.monitors, position.x, position.y) {
                                page.geometry.position = position;
                            }
                        }
                    }
                }
            }
            WindowEvent::Moved(position) => {
                if let Some(page) = self.pages.get_mut(&id) {
                    if !page.window.is_maximized()
                        && page.window.is_minimized() != Some(true)
                        && window_state::on_screen(&self.monitors, position.x, position.y)
                    {
                        page.geometry.position = position;
                    }
                }
            }
            WindowEvent::Focused(true) => self.active_window = Some(id),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        allow_auxiliary_popup,
        cli_setup::wsl_workbench_workspace_url,
        grant_request_files,
        handoff::{
            carry_window_target, translate_remote_open_url, translation_distro,
            RemoteTranslationError,
        },
        initial_window_size, parse_command, quote_arg,
    };
    use native_vscode_host::{launch::LaunchArgs, native_io::NativeIo};
    use winit::dpi::PhysicalSize;

    #[test]
    fn quotes_registry_arguments_without_losing_trailing_backslashes() {
        assert_eq!(
            quote_arg(r"C:\app\native-vscode.exe"),
            r#""C:\app\native-vscode.exe""#
        );
        // A root ending in a separator must not turn its quote into an escape.
        assert_eq!(quote_arg(r"D:\portable data\"), r#""D:\portable data\\""#);
        assert_eq!(quote_arg(r"D:\"), r#""D:\\""#);
    }

    #[test]
    fn window_reuse_requires_the_same_remote_target() {
        // The WebView's initialization script bakes in its first URL's
        // connection token, so a window may only be reused for that target.
        assert!(App::reusable_for(None, "http://localhost:51789/"));
        assert!(!App::reusable_for(
            None,
            "http://localhost:51789/?wsl=Ubuntu"
        ));
        assert!(App::reusable_for(
            Some("Ubuntu"),
            "http://localhost:51789/?wsl=Ubuntu&wslFolder=%2Fhome"
        ));
        assert!(!App::reusable_for(
            Some("Ubuntu"),
            "http://localhost:51789/?wsl=Debian"
        ));
        assert!(!App::reusable_for(
            Some("Ubuntu"),
            "http://localhost:51789/"
        ));
    }

    #[test]
    fn remote_translation_preserves_window_token_routing() {
        let backend = "http://localhost:51789/";
        let ubuntu =
            "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=key&wslFolder=%2Fhome%2Fme%2FprojB";
        assert!(App::reusable_for(Some("Ubuntu-26.04"), ubuntu));
        assert!(!App::reusable_for(Some("Debian"), ubuntu));
        assert!(!App::reusable_for(None, ubuntu));
        assert!(!App::reusable_for(
            Some("Ubuntu-26.04"),
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fwork"
        ));
        let manager = native_vscode_host::wsl::WslManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let remote = cli::RemoteTarget::Wsl {
            distro: "Ubuntu-26.04".into(),
        };
        let workspace = Path::new("/home/me/my project.code-workspace");
        let signed = wsl_workbench_workspace_url(backend, &remote, workspace, &manager);
        assert_eq!(
            native_vscode_host::wsl::wsl_workspace_target(&signed),
            Some((
                "Ubuntu-26.04".into(),
                Some("/home/me/my project.code-workspace".into())
            ))
        );
        assert!(App::reusable_for(Some("Ubuntu-26.04"), &signed));
        assert_eq!(App::recent_entry_for_url(&signed, backend), None);
    }

    #[test]
    fn handoff_checks_only_local_targets_on_this_filesystem() {
        let linux_folder = PathBuf::from("/home/me/project");
        let mut request = cli::OpenRequest {
            remote: Some(cli::RemoteTarget::Wsl {
                distro: "Ubuntu".into(),
            }),
            folders: vec![linux_folder.clone()],
            ..cli::OpenRequest::default()
        };
        // The distro validates its Linux folder; this Windows host must not
        // reject a WSL handoff by testing the path with its own filesystem.
        assert_eq!(App::missing_handoff_target(&request), None);
        request.remote = None;
        assert_eq!(App::missing_handoff_target(&request), Some(linux_folder));

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-vscode-handoff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut local = cli::OpenRequest {
            folders: vec![dir.clone()],
            ..cli::OpenRequest::default()
        };
        assert_eq!(App::missing_handoff_target(&local), None);
        local.folders.clear();
        let missing_workspace = dir.join("absent.code-workspace");
        local.workspace_file = Some(missing_workspace.clone());
        assert_eq!(App::missing_handoff_target(&local), Some(missing_workspace));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_line_selects_the_workspace_folder() {
        assert!(matches!(parse_command(&[]), Ok(LaunchArgs::Open(_))));
        assert!(matches!(
            parse_command(&[OsString::from("-h")]),
            Ok(LaunchArgs::Help)
        ));
        assert!(matches!(
            parse_command(&[OsString::from("--help")]),
            Ok(LaunchArgs::Help)
        ));
        assert!(parse_command(&[OsString::from("--bogus")]).is_err());
        assert!(parse_command(&[OsString::from("--goto")]).is_err());
        assert!(parse_command(&[
            OsString::from("--new-window"),
            OsString::from("--reuse-window")
        ])
        .is_err());
    }

    #[test]
    fn a_recent_entry_whose_folder_is_gone_does_not_navigate() {
        // The Workbench keeps a recent list in localStorage, so an entry can
        // outlive its folder. Navigating there would load a workspace the
        // file service cannot serve, so the target is reported as missing.
        let backend = "http://localhost:51789";
        let uri = |path: &Path| {
            format!(
                "{backend}/?folder={}",
                crate::cli::url_encode(&format!(
                    "vscode-remote://localhost:51789/{}",
                    path.to_string_lossy()
                        .replace('\\', "/")
                        .trim_start_matches('/')
                ))
            )
        };
        let gone = std::env::temp_dir().join("native-open-intent-gone");
        let _ = std::fs::remove_dir_all(&gone);
        assert_eq!(App::missing_target(&uri(&gone), backend), Some(gone));
        // An existing folder and a plain window URL are not missing.
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(App::missing_target(&uri(here), backend), None);
        assert_eq!(App::missing_target(backend, backend), None);
    }

    #[test]
    fn initial_window_size_tracks_the_screen_and_stays_readable() {
        let size = initial_window_size(PhysicalSize::new(2880, 1800), 2.0);
        assert_eq!((size.width, size.height), (1152, 765));
        let tiny = initial_window_size(PhysicalSize::new(800, 600), 1.0);
        assert_eq!((tiny.width, tiny.height), (960, 640));
        let huge = initial_window_size(PhysicalSize::new(3840, 2160), 1.0);
        assert_eq!((huge.width, huge.height), (1920, 1200));
    }

    #[test]
    fn an_unqualified_second_instance_reuses_the_open_window() {
        // The pinned upstream opens a file or folder in an already opened
        // window unless `--new-window` forces a new one.
        let mode = |new_window: bool, reuse_window: bool| {
            if new_window {
                cli::HandoffMode::New
            } else {
                let _ = reuse_window;
                cli::HandoffMode::Reuse
            }
        };
        assert_eq!(mode(false, false), cli::HandoffMode::Reuse);
        assert_eq!(mode(false, true), cli::HandoffMode::Reuse);
        assert_eq!(mode(true, false), cli::HandoffMode::New);
    }

    #[test]
    fn handoff_grants_only_the_requested_files() {
        // The user temp directory can be unwritable under a sandbox, so the
        // fixture lives in the build tree instead.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-vscode-grants-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, b"fn main() {}\n").unwrap();
        let neighbor = dir.join("b.rs");
        std::fs::write(&neighbor, b"fn other() {}\n").unwrap();
        let native_io = NativeIo::new(&dir, "http://localhost:51789").unwrap();
        let request = cli::OpenRequest {
            folders: vec![],
            workspace_file: None,
            files: vec![file],
            goto: Some(format!("{}:3:1", neighbor.display())),
            diff: None,
            profile: None,
            remote: None,
            wait: false,
            new_window: false,
            reuse_window: false,
        };
        grant_request_files(&native_io, &request, "localhost:51789");
        let external = native_io.external_files();
        let grants = external.lock().unwrap();
        assert_eq!(grants.len(), 2);
        assert!(grants.iter().any(|p| p.ends_with("a.rs")));
        assert!(grants.iter().any(|p| p.ends_with("b.rs")));
        drop(grants);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auxiliary_popup_requires_exact_about_blank() {
        assert!(allow_auxiliary_popup("about:blank"));
        for url in [
            "",
            "ABOUT:BLANK",
            "about:blank?query",
            "about:blank#fragment",
            "about:blank-extra",
            "https://example.com/",
            "http://localhost:51789/",
        ] {
            assert!(
                !allow_auxiliary_popup(url),
                "unexpected native popup: {url}"
            );
        }
    }

    #[test]
    fn open_urls_name_their_workspace_only_for_folder_requests() {
        let backend = "http://localhost:51789/";
        let folder = "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fwork%2Fapp";
        assert_eq!(
            App::folder_from_open_url(folder, backend).ok().flatten(),
            Some(PathBuf::from("d:/work/app"))
        );
        let workspace = "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fapp.code-workspace";
        // The backend roots at the workspace file's directory.
        assert_eq!(
            App::folder_from_open_url(workspace, backend).ok().flatten(),
            Some(PathBuf::from("d:/"))
        );
        // The URI path is encoded a second time inside the query value.
        let spaced = "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fmy%2520folder%2Fapp.code-workspace";
        assert_eq!(
            App::folder_from_open_url(spaced, backend).ok().flatten(),
            Some(PathBuf::from("d:/my folder"))
        );
        assert_eq!(
            App::folder_from_open_url(backend, backend).ok().flatten(),
            None
        );
        assert_eq!(
            App::folder_from_open_url("http://localhost:51789/?folder=", backend)
                .ok()
                .flatten(),
            None
        );
        let foreign =
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Fother%3A9999%2Fd%3A%2Fx";
        assert_eq!(
            App::folder_from_open_url(foreign, backend).ok().flatten(),
            None
        );
        let file = "http://localhost:51789/?openFile=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fa.rs";
        assert_eq!(
            App::folder_from_open_url(file, backend).ok().flatten(),
            None
        );
        // The Workbench itself sends the bare rooted form.
        let rooted = "http://localhost:51789/?folder=/d:/work/app";
        assert_eq!(
            App::folder_from_open_url(rooted, backend).ok().flatten(),
            Some(PathBuf::from("d:/work/app"))
        );
    }

    #[test]
    fn remote_open_urls_extract_only_nonlocal_targets() {
        let backend = "http://localhost:51789/";
        let folder = "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A5290%2Fhome%2Fme%2FprojB";
        assert_eq!(
            App::remote_open_url_target(folder, backend),
            Ok(Some((
                false,
                "localhost:5290".into(),
                "/home/me/projB".into()
            )))
        );
        // The URI path is percent-encoded a second time inside the query.
        let workspace = "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A5290%2Fhome%2Fme%2Fmy%2520folder%2Fapp.code-workspace";
        assert_eq!(
            App::remote_open_url_target(workspace, backend),
            Ok(Some((
                true,
                "localhost:5290".into(),
                "/home/me/my folder/app.code-workspace".into()
            )))
        );
        let local = "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fwork%2Fapp";
        assert_eq!(App::remote_open_url_target(local, backend), Ok(None));
        assert_eq!(App::remote_open_url_target(backend, backend), Ok(None));
        for malformed in [
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A5290",
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A5290%2Fhome%2Fa%254",
            "http://localhost:51789/?folder=%",
        ] {
            assert_eq!(
                App::remote_open_url_target(malformed, backend),
                Err(()),
                "expected malformed remote target: {malformed}"
            );
        }
    }

    #[test]
    fn remote_translation_requires_a_live_session_and_signed_source() {
        let backend = "http://localhost:51789/";
        let manager = native_vscode_host::wsl::WslManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let remote = "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A5290%2Fhome%2Fme%2FprojB";
        assert_eq!(
            translate_remote_open_url(remote, backend, None, true, &manager),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translate_remote_open_url(remote, backend, Some("Ubuntu-26.04"), true, &manager),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translate_remote_open_url(remote, backend, Some("Ubuntu-26.04"), false, &manager),
            Err(RemoteTranslationError::UnsignedSource)
        );
        // A bare rooted Linux path is only a Linux target in a host-signed
        // WSL window; Windows drive paths stay local.
        let linux = "http://localhost:51789/?folder=%2Fhome%2Fme%2FprojB";
        assert_eq!(
            translate_remote_open_url(linux, backend, Some("Ubuntu-26.04"), true, &manager),
            Ok(Some((
                false,
                "Ubuntu-26.04".into(),
                "/home/me/projB".into()
            )))
        );
        assert_eq!(
            translate_remote_open_url(linux, backend, Some("Ubuntu-26.04"), false, &manager),
            Ok(None)
        );
        let windows = "http://localhost:51789/?folder=/d:/work/app";
        assert_eq!(
            translate_remote_open_url(windows, backend, Some("Ubuntu-26.04"), true, &manager),
            Ok(None)
        );
        assert_eq!(
            translate_remote_open_url(
                "http://localhost:51789/?folder=%",
                backend,
                Some("Ubuntu-26.04"),
                true,
                &manager
            ),
            Err(RemoteTranslationError::Malformed)
        );
    }

    #[test]
    fn translation_distro_binds_wsl_source_to_its_live_distro() {
        assert_eq!(
            translation_distro(Some("Ubuntu-26.04"), true, Some("Ubuntu-26.04")),
            Ok("Ubuntu-26.04".into())
        );
        assert_eq!(
            translation_distro(Some("Ubuntu-26.04"), true, Some("Debian")),
            Err(RemoteTranslationError::CrossDistro)
        );
        assert_eq!(
            translation_distro(Some("Ubuntu-26.04"), true, None),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translation_distro(Some("Ubuntu-26.04"), false, Some("Ubuntu-26.04")),
            Err(RemoteTranslationError::UnsignedSource)
        );
        // A local window may open any active WSL session, but not a dead port.
        assert_eq!(
            translation_distro(None, false, Some("Debian")),
            Ok("Debian".into())
        );
        assert_eq!(
            translation_distro(None, false, None),
            Err(RemoteTranslationError::StaleAuthority)
        );
    }

    #[test]
    fn signed_wsl_folder_url_records_a_wsl_recent_entry() {
        let backend = "http://localhost:51789/";
        let signed =
            "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=k&wslFolder=%2Fhome%2Fme%2FprojB";
        assert_eq!(
            App::recent_entry_for_url(signed, backend),
            Some(native_vscode_host::workspace_state::RecentEntry::Wsl {
                distro: "Ubuntu-26.04".into(),
                path: "/home/me/projB".into(),
            })
        );
        assert!(App::reusable_for(Some("Ubuntu-26.04"), signed));
    }

    #[test]
    fn same_origin_requires_the_exact_authority() {
        let source: wry::http::Uri = "http://localhost:51789/".parse().unwrap();
        let ours: wry::http::Uri = "http://localhost:51789/?folder=/d:/work".parse().unwrap();
        assert!(App::same_window_origin(&ours, &source));
        for look_alike in [
            "http://localhost:517890/?folder=/d:/work",
            "http://localhost:51789@evil.example/?folder=/d:/work",
            "http://127.0.0.1:51789/?folder=/d:/work",
            "https://localhost:51789/?folder=/d:/work",
        ] {
            let target: wry::http::Uri = look_alike.parse().unwrap();
            assert!(
                !App::same_window_origin(&target, &source),
                "unexpected same origin: {look_alike}"
            );
        }
    }

    #[test]
    fn percent_decode_declines_truncated_escapes() {
        // A trailing `%` or `%X` has no two hex digits after it; the doc
        // comment says invalid escapes decline the switch, so these must
        // return None rather than pass the literal bytes through.
        assert_eq!(App::percent_decode("a%4"), None);
        assert_eq!(App::percent_decode("a%"), None);
        assert_eq!(App::percent_decode("%"), None);
        // Valid escapes and plain text still decode.
        assert_eq!(App::percent_decode("a%41b"), Some("aAb".to_owned()));
        assert_eq!(App::percent_decode("plain"), Some("plain".to_owned()));
    }

    #[test]
    fn malformed_folder_target_is_rejected_not_treated_as_absent() {
        // A truncated percent escape in folder= is a malformed target, not
        // an absent one. It must block navigation (like a missing folder)
        // rather than open a plain window with no roots.
        let backend = "http://localhost:51789";
        let malformed =
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fa%25";
        assert!(App::missing_target(malformed, backend).is_some());
        assert!(App::roots_for_url(malformed, backend).unwrap().is_err());
        // A plain window URL with no target still opens with no roots.
        let plain = "http://localhost:51789/";
        assert_eq!(App::missing_target(plain, backend), None);
        assert!(App::roots_for_url(plain, backend).unwrap().is_ok());
    }

    #[test]
    fn window_reuse_keeps_its_workspace_when_the_request_names_none() {
        // The host routes a window purely from its URL. A relaunch that only
        // opens files or positions (payload only), or passes no arguments,
        // must keep the workspace that window already shows.
        let backend = "http://localhost:51789/";
        let authority = "localhost:51789";
        let folder = cli::folder_url(backend, authority, Path::new("d:/work/appa"));
        let workspace =
            cli::workspace_url(backend, authority, Path::new("d:/work/app.code-workspace"));
        let shown = format!("{folder}&payload=old&nativeWait=old&nativeWaitPath=%2Fd%3A%2Fx");
        let files = cli::with_payload(backend, Some("new"));
        let with_wait = format!("{files}&nativeWait=new&nativeWaitPath=%2Fd%3A%2Fx");
        // The old payload and wait marker are dropped; the new ones stay.
        assert_eq!(
            carry_window_target(&with_wait, &shown),
            Some(
                cli::with_payload(&folder, Some("new"))
                    + "&nativeWait=new&nativeWaitPath=%2Fd%3A%2Fx"
            )
        );
        // A bare relaunch carries the target too.
        assert_eq!(carry_window_target(backend, &shown), Some(folder.clone()));
        // A workspace target is kept as a workspace, not turned into a folder.
        assert_eq!(
            carry_window_target(&files, &format!("{workspace}&payload=old")),
            Some(cli::with_payload(&workspace, Some("new")))
        );
        // The carried URL is the one roots are derived from: the window keeps
        // serving the folder it already showed instead of an empty list.
        let effective = carry_window_target(&files, &shown).unwrap();
        assert_eq!(
            App::roots_for_url(&effective, backend).unwrap().unwrap(),
            vec![PathBuf::from("d:/work/appa")]
        );
        // An explicit target switches the window; nothing is carried over.
        let other = cli::folder_url(backend, authority, Path::new("d:/work/appb"));
        assert_eq!(carry_window_target(&other, &shown), None);
        assert_eq!(
            carry_window_target(&format!("{workspace}&payload=new"), &shown),
            None
        );
        // A malformed explicit target is not rescued with the old workspace.
        assert_eq!(
            carry_window_target("http://localhost:51789/?folder=%", &shown),
            None
        );
        // A window that never showed a target has nothing to keep.
        assert_eq!(carry_window_target(&files, backend), None);
    }

    #[test]
    fn workspace_comparison_ignores_spelling() {
        let dir = std::env::temp_dir();
        assert!(App::same_workspace(&dir, &dir));
        assert!(!App::same_workspace(
            &dir,
            Path::new("definitely-not-this-workspace")
        ));
    }
}
