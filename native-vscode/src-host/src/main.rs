#![windows_subsystem = "windows"]
mod app;

use app::{
    cli_setup::{
        grant_request_files, handoff_to_running, initial_workbench_url, launch_request,
        record_recent, register_vscode_protocol, report_startup_error, resolve_session_windows,
        resolve_workspace_target, restore_recent_workspace, run_shell_registration,
        should_restore_session, spawn_control_listener, DATA_ROOT_ENV,
    },
    update_flow::{apply_update_request, spawn_update_check},
    App, AppEvent, Chrome, InitialWindow,
};
use native_vscode_host::{
    desktop::{default_reference, install_root, perf_init, perf_mark, runtime_root, Desktop},
    host_log,
    launch::{self as cli},
    session_state,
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
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if std::env::var_os(native_vscode_host::ssh::ASKPASS_MODE_ENV).is_some() {
        return native_vscode_host::ssh::run_askpass_helper(&args);
    }
    // The taskbar identity must exist before the first window.
    native_vscode_host::jump_list::set_app_id();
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
    if let Some(exts) = cli::take_extensions_dir(&mut args) {
        std::env::set_var(native_vscode_host::data_root::EXTENSIONS_DIR_ENV, exts);
    }
    if cli::take_disable_extensions(&mut args) {
        std::env::set_var(native_vscode_host::data_root::DISABLE_EXTENSIONS_ENV, "1");
    }
    let disabled_ids = cli::take_disable_extension_ids(&mut args);
    if !disabled_ids.is_empty() {
        let mut merged = std::env::var(native_vscode_host::data_root::DISABLED_EXTENSION_IDS_ENV)
            .unwrap_or_default();
        for id in disabled_ids {
            if !merged.is_empty() {
                merged.push(',');
            }
            merged.push_str(&id);
        }
        std::env::set_var(
            native_vscode_host::data_root::DISABLED_EXTENSION_IDS_ENV,
            merged,
        );
    }
    // Explorer integration is an explicit one-shot action: a portable copy
    // must never modify the registry just by starting.
    if run_shell_registration(&mut args) {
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
    native_vscode_host::desktop::perf_set_data_root(&data_root);
    if req.read_stdin {
        let mut stdin = std::io::stdin().lock();
        let path = cli::materialize_stdin(&data_root, &mut stdin)?;
        req.files.push(path);
        req.read_stdin = false;
    }
    // Second instance: hand the request to the first one and exit cleanly.
    if handoff_to_running(&data_root, &vendor, &req) {
        return Ok(());
    }
    if req.add && req.folders.len() >= 2 && req.workspace_file.is_none() {
        let ws = native_vscode_host::workspace::write_untitled_workspace(&data_root, &req.folders)?;
        req.workspace_file = Some(ws);
        req.folders.clear();
    }
    native_vscode_host::host_log::init(&data_root);
    native_vscode_host::host_log::install_panic_hook();
    native_vscode_host::host_log!(
        "INFO",
        "native-vscode {} starting (data_root={})",
        env!("CARGO_PKG_VERSION"),
        data_root.display()
    );
    // Only a cold start with no explicit target restores the multi-window
    // session (or the single saved workspace file as fallback). A request
    // handed to a running window keeps that window's shown workspace.
    let restore_session = should_restore_session(&req);
    if !restore_session && req.remote.is_none() {
        restore_recent_workspace(&mut req, &vendor);
    }
    // A previous self-update may have left its updater copy or a half-swapped
    // tree behind. Only this instance owns the install now: a second launch
    // exited through the handoff above and must not wipe an in-flight update.
    native_vscode_host::update::cleanup_updater(&update_state, &install);
    register_vscode_protocol(&data_root);
    // A remote window has no Windows workspace: the Linux folder is opened by
    // the WSL server, and the native file service starts with no roots.
    let workspace_target = if restore_session || req.remote.is_some() {
        None
    } else {
        Some(resolve_workspace_target(&req, &vendor, &install)?)
    };
    let reference = path("VSCODE_REFERENCE", default_reference(&install)).canonicalize()?;
    let state_vendor = vendor.clone();
    perf_mark("P2 start-desktop");
    let backend = Desktop::start(vendor, reference)?;
    let authority = backend
        .url
        .trim_start_matches("http://")
        .trim_end_matches(char::from(47));
    let mut workspace_target = workspace_target;
    let initial_windows = if restore_session {
        let saved = session_state::load(&state_vendor);
        let resolved = resolve_session_windows(
            &req,
            &backend.url,
            authority,
            &backend.wsl,
            &backend.ssh,
            &backend.docker,
            saved,
            |file, authority| {
                let _ = backend.native_io.register_external_file(file, authority);
            },
        );
        if resolved.is_empty() {
            // First launch, corrupt snapshot or every saved folder gone:
            // fall back to the existing single-window workspace chain.
            restore_recent_workspace(&mut req, &state_vendor);
            workspace_target = Some(resolve_workspace_target(&req, &state_vendor, &install)?);
            vec![InitialWindow {
                url: initial_workbench_url(
                    authority,
                    &backend.url,
                    &req,
                    workspace_target.as_ref(),
                    &backend.wsl,
                    &backend.ssh,
                    &backend.docker,
                ),
                geometry: None,
            }]
        } else {
            resolved
        }
    } else {
        vec![InitialWindow {
            url: initial_workbench_url(
                authority,
                &backend.url,
                &req,
                workspace_target.as_ref(),
                &backend.wsl,
                &backend.ssh,
                &backend.docker,
            ),
            geometry: None,
        }]
    };
    let saved_target = workspace_target.as_ref().map(|target| {
        target
            .workspace_file()
            .map_or_else(|| target.root().to_path_buf(), Path::to_path_buf)
    });
    if let Some(saved_target) = saved_target {
        native_vscode_host::workspace_state::save(&state_vendor, &saved_target);
        record_recent(
            &state_vendor,
            &data_root,
            native_vscode_host::workspace_state::RecentEntry::Local { path: saved_target },
        );
    }
    if let Some(remote) = req.remote.as_ref() {
        if let Some(target) = req.workspace_file.as_ref().or_else(|| req.folders.first()) {
            let path = target.to_string_lossy().into_owned();
            let entry = match remote {
                cli::RemoteTarget::Wsl { distro } => {
                    native_vscode_host::workspace_state::RecentEntry::Wsl {
                        distro: distro.clone(),
                        path,
                    }
                }
                cli::RemoteTarget::Ssh { host } => {
                    native_vscode_host::workspace_state::RecentEntry::Ssh {
                        host: host.clone(),
                        path,
                    }
                }
                cli::RemoteTarget::Container { container } => {
                    native_vscode_host::workspace_state::RecentEntry::Container {
                        container: container.clone(),
                        path,
                    }
                }
            };
            record_recent(&state_vendor, &data_root, entry);
        }
    }
    // Files outside the workspace need an explicit grant before the file service
    // will serve them; only the requested files are granted.
    grant_request_files(&backend.native_io, &req, authority);
    let control_token = std::sync::Arc::<str>::from(format!("{:032x}", rand::random::<u128>()));
    // Bind the control listener before publishing the endpoint and token, so a
    // stale rendezvous file can never advertise a port nobody is listening on.
    let listener = match cli::bind_control() {
        Ok(l) => Some(l),
        Err(error) => {
            native_vscode_host::host_log!("WARN", "control listener unavailable: {error}");
            None
        }
    };
    // Kept until the process exits: the guard removes the endpoint it
    // published, so a stale file never outlives this instance.
    let _rendezvous = listener.as_ref().and_then(|listener| {
        let port = listener.local_addr().ok()?.port();
        cli::Rendezvous::publish(&data_root, port, &control_token, &backend.url).ok()
    });
    eprintln!("native Workbench: {}", initial_windows[0].url);
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let events = event_loop.create_proxy();
    spawn_update_check(
        &backend.runtime,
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
        initial_windows,
        restoring_session: false,
        restore_ready_remaining: 0,
        geometry_dirty: false,
        session_save_failed: false,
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
        apply_on_exit_plan: None,
        update_state,
        update_vendor,
        update_scripts,
        monitors: Vec::new(),
        devcontainer_shutdowns: native_vscode_host::devcontainer::ShutdownRegistry::default(),
        devcontainer_busy: std::collections::HashSet::new(),
    };
    event_loop.run_app(&mut app)?;
    // Kill WSL servers and proxies while their tokio runtime is still alive.
    app.backend.wsl.shutdown_all();
    app.backend.ssh.shutdown_all();
    // Every window is closed: start the detached updater now, so it waits on
    // this process exit instead of racing it. Immediate apply takes priority
    // and clears any apply-on-exit marker so spawn_updater is never run twice.
    let apply_plan = if let Some(plan) = app.pending_apply.take() {
        app.apply_on_exit_plan = None;
        native_vscode_host::update::clear_apply_on_exit_plan(&app.update_state);
        Some(plan)
    } else {
        app.apply_on_exit_plan
            .take()
            .or_else(|| native_vscode_host::update::take_apply_on_exit_plan(&app.update_state))
    };
    if let Some(plan) = apply_plan {
        native_vscode_host::update::clear_apply_on_exit_plan(&app.update_state);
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

/// Extracts the already percent-encoded `payload=` value from a Workbench URL.
fn payload_from_url(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("payload="))
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Appends an already encoded payload without encoding it a second time.
fn append_encoded_payload(url: &str, encoded: &str) -> String {
    let (head, fragment) = match url.split_once('#') {
        Some((head, fragment)) => (head, format!("#{fragment}")),
        None => (url, String::new()),
    };
    if head.contains('?') {
        format!("{head}&payload={encoded}{fragment}")
    } else {
        format!("{head}?payload={encoded}{fragment}")
    }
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
            AppEvent::DevContainerProgress(id, stage) => {
                if stage.trim().is_empty() {
                    self.devcontainer_busy.remove(&id);
                } else {
                    self.devcontainer_busy.insert(id);
                }
                self.sync_taskbar_progress(id);
                if !stage.trim().is_empty() {
                    if let Some(page) = self.pages.get(&id) {
                        let _ = page.native_io.notify_devcontainer_progress(&stage);
                    }
                }
            }
            AppEvent::DevContainerLog(id, line) => {
                if let Some(page) = self.pages.get(&id) {
                    let _ = page.native_io.notify_devcontainer_log(&line);
                }
            }
            AppEvent::RegisterDevContainerShutdown(container, target) => {
                self.devcontainer_shutdowns.set_policy(container, target);
            }
            AppEvent::MissingFolder(folder) => Self::report_missing_folder(&folder),
            AppEvent::Chrome(id, Chrome::Ready) => self.sync_chrome(id, true),
            AppEvent::Update(update) => self.on_update(update),
            AppEvent::UpdateRequest(action) => self.on_update_request(action),
            AppEvent::UpdateStaged(result) => self.on_update_staged(result),
            AppEvent::UpdateStagedOnExit(result) => self.on_update_staged_on_exit(result),
            AppEvent::PageReady(id) => {
                self.reveal_window_ready(id);
                self.on_page_ready(id);
                self.on_restore_ready();
            }
            AppEvent::ProcessFailed(id, kind) => self.on_process_failed(event_loop, id, kind),
            AppEvent::RestoreSettled => self.on_restore_settled(),
            AppEvent::Chrome(id, Chrome::Close) => self.close(id),
            AppEvent::Chrome(id, command) => self.on_chrome(id, command),
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.refresh_monitors(event_loop);
        if self.pages.is_empty() {
            let windows = std::mem::take(&mut self.initial_windows);
            let restoring = windows.iter().any(|window| window.geometry.is_some());
            if restoring {
                // Open in snapshot order (active last so it lands on top).
                // A single broken entry must not stop the other windows.
                self.restoring_session = true;
                let mut failed_payload = None;
                for window in &windows {
                    if !self.open_new_with_geometry(event_loop, &window.url, window.geometry) {
                        native_vscode_host::host_log!(
                            "WARN",
                            "restore window failed: {}",
                            host_log::loggable_url(&window.url)
                        );
                        if let Some(payload) = payload_from_url(&window.url) {
                            failed_payload = Some(payload);
                        }
                    }
                }
                if self.pages.is_empty() {
                    let authority = self
                        .backend
                        .url
                        .trim_start_matches("http://")
                        .trim_end_matches('/');
                    let demo = cli::folder_url(
                        &self.backend.url,
                        authority,
                        &self.install.join("demo-workspace"),
                    );
                    if !self.open(event_loop, &demo) {
                        // The failure already showed its dialog; without a
                        // window the event loop would idle forever.
                        event_loop.exit();
                        return;
                    }
                }
                let mut reattached = false;
                let target = self
                    .active_window
                    .filter(|id| self.pages.contains_key(id))
                    .or_else(|| {
                        self.last_opened_window
                            .filter(|id| self.pages.contains_key(id))
                    })
                    .or_else(|| self.pages.keys().copied().next());
                if let (Some(payload), Some(id)) = (failed_payload, target) {
                    if let Some(page) = self.pages.get_mut(&id) {
                        let current = page
                            .current_url
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone();
                        if !current.contains("payload=") {
                            let url = append_encoded_payload(&current, &payload);
                            *page
                                .current_url
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = url.clone();
                            if let Err(error) = page.webview.load_url(&url) {
                                native_vscode_host::host_log!(
                                    "WARN",
                                    "reattach launch payload: {error}"
                                );
                            } else {
                                reattached = true;
                            }
                        }
                    }
                }
                // Synthetic WebView2 focus events from window creation are
                // ignored until every restored page reports PageReady, or until
                // real user input, a close, or an update restart ends the quiet
                // period early. A 30s fallback prevents a stalled page from
                // holding the gate forever.
                self.restore_ready_remaining = self.pages.len() + usize::from(reattached);
                let events = self.events.clone();
                // This fallback stays on its own thread rather than the
                // backend runtime: the UI can outlive a bridge that exits
                // early, and the quiet period must still end after 30s even
                // when that runtime (and its timers) are already gone.
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    let _ = events.send_event(AppEvent::RestoreSettled);
                });
            } else {
                let url = windows
                    .into_iter()
                    .next()
                    .map(|window| window.url)
                    .unwrap_or_else(|| self.backend.url.clone());
                // The failure already showed its dialog; without a window the
                // event loop would idle forever, so leave instead.
                if !self.open(event_loop, &url) {
                    event_loop.exit();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        // A real click or key press means the user has chosen a window, so end
        // the synthetic-focus quiet period immediately and record that choice.
        if self.restoring_session
            && matches!(
                event,
                WindowEvent::MouseInput {
                    state: winit::event::ElementState::Pressed,
                    ..
                } | WindowEvent::KeyboardInput { .. }
            )
        {
            self.restoring_session = false;
            self.restore_ready_remaining = 0;
            self.active_window = Some(id);
            self.save_session();
        }
        match event {
            WindowEvent::CloseRequested => self.close(id),
            WindowEvent::Resized(size) => {
                self.refresh_monitors(event_loop);
                self.sync_chrome(id, false);
                let mut memory_transition = None;
                if let Some(page) = self.pages.get_mut(&id) {
                    self.geometry_dirty = true;
                    let minimized = page.window.is_minimized() == Some(true);
                    memory_transition = page
                        .memory_policy
                        .set_minimized(minimized, std::time::Instant::now());
                    if !page.window.is_maximized() && !minimized {
                        page.geometry.size = size;
                        if let Ok(position) = page.window.outer_position() {
                            if window_state::on_screen(&self.monitors, position.x, position.y) {
                                page.geometry.position = position;
                            }
                        }
                    }
                }
                if let Some(level) = memory_transition {
                    self.apply_memory_level(id, level);
                }
            }
            WindowEvent::Moved(position) => {
                if let Some(page) = self.pages.get_mut(&id) {
                    if !page.window.is_maximized()
                        && page.window.is_minimized() != Some(true)
                        && window_state::on_screen(&self.monitors, position.x, position.y)
                    {
                        page.geometry.position = position;
                        self.geometry_dirty = true;
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.on_scale_factor_changed(id, scale_factor);
            }
            WindowEvent::Focused(_) if self.restoring_session => (),
            WindowEvent::Focused(true) => {
                let transition = self.pages.get_mut(&id).and_then(|page| {
                    page.memory_policy
                        .set_focused(true, std::time::Instant::now())
                });
                if let Some(level) = transition {
                    self.apply_memory_level(id, level);
                }
                if self.active_window != Some(id) {
                    self.active_window = Some(id);
                    self.save_session();
                }
            }
            WindowEvent::Focused(false) => {
                let transition = self.pages.get_mut(&id).and_then(|page| {
                    page.memory_policy
                        .set_focused(false, std::time::Instant::now())
                });
                if let Some(level) = transition {
                    self.apply_memory_level(id, level);
                }
                if self.geometry_dirty {
                    self.save_session();
                }
            }
            _ => (),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_first_frame_reveals();
        self.poll_memory_policies();
        match self.next_poll_deadline() {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        allow_auxiliary_popup,
        cli_setup::{resolve_session_windows, should_restore_session, wsl_workbench_workspace_url},
        grant_request_files,
        handoff::{
            carry_window_target, translate_remote_open_url, translation_distro,
            RemoteTranslationError,
        },
        initial_window_size, parse_command, quote_arg, session_target_from_url,
        sort_session_windows,
    };
    use native_vscode_host::{
        launch::LaunchArgs,
        native_io::NativeIo,
        session_state::{SessionTarget, SessionWindow},
        window_state::WindowState,
    };
    use winit::dpi::PhysicalSize;

    fn wsl(distro: &str) -> cli::RemoteTarget {
        cli::RemoteTarget::Wsl {
            distro: distro.into(),
        }
    }

    fn test_ssh_manager() -> native_vscode_host::ssh::SshManager {
        native_vscode_host::ssh::SshManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        )
    }

    fn test_docker_manager() -> native_vscode_host::docker::DockerManager {
        native_vscode_host::docker::DockerManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        )
    }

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
            Some(&wsl("Ubuntu")),
            "http://localhost:51789/?wsl=Ubuntu&wslFolder=%2Fhome"
        ));
        assert!(!App::reusable_for(
            Some(&wsl("Ubuntu")),
            "http://localhost:51789/?wsl=Debian"
        ));
        assert!(!App::reusable_for(
            Some(&wsl("Ubuntu")),
            "http://localhost:51789/"
        ));
    }

    #[test]
    fn remote_translation_preserves_window_token_routing() {
        let backend = "http://localhost:51789/";
        let ubuntu =
            "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=key&wslFolder=%2Fhome%2Fme%2FprojB";
        assert!(App::reusable_for(Some(&wsl("Ubuntu-26.04")), ubuntu));
        assert!(!App::reusable_for(Some(&wsl("Debian")), ubuntu));
        assert!(!App::reusable_for(None, ubuntu));
        assert!(!App::reusable_for(
            Some(&wsl("Ubuntu-26.04")),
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
        assert!(App::reusable_for(Some(&wsl("Ubuntu-26.04")), &signed));
        // The workspace URL records the workspace, not nothing: remote
        // `.code-workspace` windows belong in the Recent list.
        assert_eq!(
            App::recent_entry_for_url(&signed, backend),
            Some(native_vscode_host::workspace_state::RecentEntry::Wsl {
                distro: "Ubuntu-26.04".into(),
                path: "/home/me/my project.code-workspace".into(),
            })
        );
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
        assert!(matches!(
            parse_command(&[OsString::from("-v")]),
            Ok(LaunchArgs::Version)
        ));
        assert!(matches!(
            parse_command(&[OsString::from("--version")]),
            Ok(LaunchArgs::Version)
        ));
        assert!(matches!(
            parse_command(&[OsString::from("--status")]),
            Ok(LaunchArgs::Status)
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
    fn format_version_includes_upstream_metadata_when_present() {
        assert_eq!(
            app::cli_setup::format_version("0.4.3", "x86_64", None),
            "native-vscode 0.4.3 (x86_64)"
        );
        assert_eq!(
            app::cli_setup::format_version(
                "0.4.3",
                "x86_64",
                Some(r#"{"version":"1.151.1","commit":"5333c1dd"}"#),
            ),
            "native-vscode 0.4.3 (x86_64)\nVS Code 1.151.1 (5333c1dd)"
        );
        assert_eq!(
            app::cli_setup::format_version("0.4.3", "x86_64", Some(r#"{"version":"1.151.1"}"#)),
            "native-vscode 0.4.3 (x86_64)\nVS Code 1.151.1"
        );
        assert_eq!(
            app::cli_setup::format_version("0.4.3", "x86_64", Some("not json")),
            "native-vscode 0.4.3 (x86_64)"
        );
    }

    #[test]
    fn format_status_renders_diagnostic_fields() {
        let info = app::cli_setup::StatusInfo {
            host_version: "0.4.3".into(),
            arch: "x86_64".into(),
            vscode_version: Some("1.151.1 (5333c1dd)".into()),
            install_kind: "Scoop",
            install_root: Some(PathBuf::from(r"C:\scoop\apps\native-vscode\0.4.3")),
            runtime_root: Some(PathBuf::from(r"C:\scoop\apps\native-vscode\0.4.3")),
            data_root: Some(PathBuf::from(r"C:\scoop\persist\native-vscode\.srv-data")),
            host_log: Some((
                PathBuf::from(r"C:\scoop\persist\native-vscode\.srv-data\logs\host.log"),
                true,
            )),
            extensions_count: Some(4),
            recent_workspaces_count: Some(3),
            remote_tools: Some((true, true, false)),
            last_startup_perf: Some(
                "total 420ms (P2 start-desktop 120ms, P6 window-ready 420ms)".into(),
            ),
        };
        let rendered = app::cli_setup::format_status(&info);
        assert!(rendered.contains("Version:      native-vscode 0.4.3 (x86_64)"));
        assert!(rendered.contains("VS Code:      1.151.1 (5333c1dd)"));
        assert!(rendered.contains("Install kind: Scoop"));
        assert!(rendered.contains("host.log (exists)"));
        assert!(rendered.contains("Extensions:   4 installed"));
        assert!(rendered.contains("Recent:       3 saved"));
        assert!(
            rendered.contains("Remote tools: wsl (available), ssh (available), docker (not found)")
        );
        assert!(rendered.contains("Last startup: total 420ms"));
    }

    #[test]
    fn format_extension_list_sorts_dedupes_and_handles_versions() {
        let raw = r#"[
            {"identifier":{"id":"ms-python.python"},"version":"2026.10.0"},
            {"identifier":{"id":"esbenp.prettier-vscode"},"version":"12.3.0"},
            {"identifier":{"id":"ESBENP.prettier-vscode"},"version":"12.3.0"}
        ]"#;
        assert_eq!(
            app::cli_setup::format_extension_list(raw, false).unwrap(),
            vec!["esbenp.prettier-vscode", "ms-python.python"]
        );
        assert_eq!(
            app::cli_setup::format_extension_list(raw, true).unwrap(),
            vec![
                "esbenp.prettier-vscode@12.3.0",
                "ms-python.python@2026.10.0"
            ]
        );
        assert!(app::cli_setup::format_extension_list("not json", true).is_err());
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
            add: false,
            read_stdin: false,
            wait: false,
            new_window: false,
            reuse_window: false,
            action: None,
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
    fn remote_requests_skip_the_windows_file_grant() {
        // Remote requests name Linux paths. Registering them (or a matching
        // Windows path) with the native file service would grant local file
        // access nobody asked for, so the grant is skipped entirely.
        // The user temp directory can be unwritable under a sandbox, so the
        // fixture lives in the build tree instead.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-vscode-remote-grant-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, b"fn main() {}\n").unwrap();
        let native_io = NativeIo::new(&dir, "http://localhost:51789").unwrap();
        let request = cli::OpenRequest {
            folders: vec![PathBuf::from("/home/me/app")],
            workspace_file: None,
            files: vec![file],
            goto: Some("/home/me/a.rs:3:1".into()),
            diff: Some((
                PathBuf::from("/home/me/a.rs"),
                PathBuf::from("/home/me/b.rs"),
            )),
            profile: None,
            remote: Some(cli::RemoteTarget::Wsl {
                distro: "Ubuntu-26.04".into(),
            }),
            add: false,
            read_stdin: false,
            wait: false,
            new_window: false,
            reuse_window: false,
            action: None,
        };
        assert!(grant_request_files(&native_io, &request, "localhost:51789"));
        assert!(native_io.external_files().lock().unwrap().is_empty());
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
            translate_remote_open_url(
                remote,
                backend,
                None,
                true,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translate_remote_open_url(
                remote,
                backend,
                Some(&wsl("Ubuntu-26.04")),
                true,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translate_remote_open_url(
                remote,
                backend,
                Some(&wsl("Ubuntu-26.04")),
                false,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Err(RemoteTranslationError::UnsignedSource)
        );
        // A bare rooted Linux path is only a Linux target in a host-signed
        // WSL window; Windows drive paths stay local.
        let linux = "http://localhost:51789/?folder=%2Fhome%2Fme%2FprojB";
        assert_eq!(
            translate_remote_open_url(
                linux,
                backend,
                Some(&wsl("Ubuntu-26.04")),
                true,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Ok(Some((false, wsl("Ubuntu-26.04"), "/home/me/projB".into())))
        );
        assert_eq!(
            translate_remote_open_url(
                linux,
                backend,
                Some(&wsl("Ubuntu-26.04")),
                false,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Ok(None)
        );
        let windows = "http://localhost:51789/?folder=/d:/work/app";
        assert_eq!(
            translate_remote_open_url(
                windows,
                backend,
                Some(&wsl("Ubuntu-26.04")),
                true,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager()
            ),
            Ok(None)
        );
        assert_eq!(
            translate_remote_open_url(
                "http://localhost:51789/?folder=%",
                backend,
                Some(&wsl("Ubuntu-26.04")),
                true,
                &manager,
                &test_ssh_manager(),
                &test_docker_manager(),
            ),
            Err(RemoteTranslationError::Malformed)
        );
    }

    #[test]
    fn translation_distro_binds_wsl_source_to_its_live_distro() {
        assert_eq!(
            translation_distro(Some(&wsl("Ubuntu-26.04")), true, Some(&wsl("Ubuntu-26.04"))),
            Ok(wsl("Ubuntu-26.04"))
        );
        assert_eq!(
            translation_distro(Some(&wsl("Ubuntu-26.04")), true, Some(&wsl("Debian"))),
            Err(RemoteTranslationError::CrossDistro)
        );
        assert_eq!(
            translation_distro(Some(&wsl("Ubuntu-26.04")), true, None),
            Err(RemoteTranslationError::StaleAuthority)
        );
        assert_eq!(
            translation_distro(
                Some(&wsl("Ubuntu-26.04")),
                false,
                Some(&wsl("Ubuntu-26.04"))
            ),
            Err(RemoteTranslationError::UnsignedSource)
        );
        // A local window may open any active WSL session, but not a dead port.
        assert_eq!(
            translation_distro(None, false, Some(&wsl("Debian"))),
            Ok(wsl("Debian"))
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
        assert!(App::reusable_for(Some(&wsl("Ubuntu-26.04")), signed));
    }

    #[test]
    fn signed_remote_workspace_url_records_a_remote_recent_entry() {
        let backend = "http://localhost:51789/";
        // A remote `.code-workspace` URL records the workspace, not a folder
        // and not nothing: the early decline for workspace targets is gone.
        let wsl_signed = "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=k&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace";
        assert_eq!(
            App::recent_entry_for_url(wsl_signed, backend),
            Some(native_vscode_host::workspace_state::RecentEntry::Wsl {
                distro: "Ubuntu-26.04".into(),
                path: "/home/me/app.code-workspace".into(),
            })
        );
        let ssh_signed = "http://localhost:51789/?ssh=dev&sshKey=k&sshWorkspace=%2Fhome%2Fme%2Fapp.code-workspace";
        assert_eq!(
            App::recent_entry_for_url(ssh_signed, backend),
            Some(native_vscode_host::workspace_state::RecentEntry::Ssh {
                host: "dev".into(),
                path: "/home/me/app.code-workspace".into(),
            })
        );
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
    fn remote_goto_requests_carry_the_open_window_target() {
        let backend = "http://localhost:51789/";
        let remote_base = "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=k";
        // A bare remote --goto names no folder: the already-open window's
        // wslFolder is carried onto the incoming URL, payload included.
        let goto = cli::with_payload(remote_base, Some("new"));
        let shown = format!("{remote_base}&wslFolder=%2Fhome%2Fme%2Fapp&payload=old");
        assert_eq!(
            carry_window_target(&goto, &shown),
            Some(format!("{goto}&wslFolder=%2Fhome%2Fme%2Fapp"))
        );
        // A workspace target is carried the same way.
        let shown_workspace =
            format!("{remote_base}&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace&payload=old");
        assert_eq!(
            carry_window_target(&goto, &shown_workspace),
            Some(format!(
                "{goto}&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace"
            ))
        );
        // SSH mirrors WSL.
        let ssh_base = "http://localhost:51789/?ssh=dev&sshKey=k";
        let ssh_goto = cli::with_payload(ssh_base, Some("new"));
        let ssh_shown = format!("{ssh_base}&sshFolder=%2Fhome%2Fme%2Fapp&payload=old");
        assert_eq!(
            carry_window_target(&ssh_goto, &ssh_shown),
            Some(format!("{ssh_goto}&sshFolder=%2Fhome%2Fme%2Fapp"))
        );
        // A remote request that names its own target switches, nothing carries.
        let own = format!("{remote_base}&wslFolder=%2Fother&payload=new");
        assert_eq!(carry_window_target(&own, &shown), None);
        // Switching between folder and workspace must never carry the old
        // target of the other kind: the renderer prefers workspace over
        // folder, so a leftover wslWorkspace would silently reload the old
        // .code-workspace instead of opening the new folder (and vice versa).
        assert_eq!(carry_window_target(&own, &shown_workspace), None);
        let switch_to_workspace =
            format!("{remote_base}&wslWorkspace=%2Fother.code-workspace&payload=new");
        assert_eq!(carry_window_target(&switch_to_workspace, &shown), None);
        // SSH mirrors WSL in both directions.
        let ssh_shown_workspace =
            format!("{ssh_base}&sshWorkspace=%2Fhome%2Fme%2Fapp.code-workspace&payload=old");
        let ssh_switch_to_folder = format!("{ssh_base}&sshFolder=%2Fother&payload=new");
        assert_eq!(
            carry_window_target(&ssh_switch_to_folder, &ssh_shown_workspace),
            None
        );
        let ssh_switch_to_workspace =
            format!("{ssh_base}&sshWorkspace=%2Fother.code-workspace&payload=new");
        assert_eq!(
            carry_window_target(&ssh_switch_to_workspace, &ssh_shown),
            None
        );
        // A window on another remote or a local window never receives the
        // remote payload: the request opens its own remote window.
        let other_remote = "http://localhost:51789/?wsl=Debian&wslKey=k&wslFolder=%2Fx&payload=old";
        assert_eq!(carry_window_target(&goto, other_remote), None);
        let local_shown = format!(
            "{backend}?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fwork&payload=old"
        );
        assert_eq!(carry_window_target(&goto, &local_shown), None);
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

    fn snapshot_window(target: SessionTarget, x: i32, active: bool) -> SessionWindow {
        SessionWindow {
            target,
            geometry: WindowState {
                width: 960,
                height: 640,
                x,
                y: 40,
                maximized: false,
                theme_background: None,
                theme_is_dark: None,
            },
            active,
        }
    }

    #[test]
    fn resolve_session_windows_skips_bad_targets_and_payload_lands_on_last() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("nv-session-resolve-{}", std::process::id()));
        let existing = dir.join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        let workspace = dir.join("test.code-workspace");
        std::fs::write(&workspace, r#"{"folders":[{"path":"."}]}"#).unwrap();
        let gone = dir.join("gone");
        let manager = native_vscode_host::wsl::WslManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let windows = vec![
            snapshot_window(SessionTarget::LocalFolder { path: gone.clone() }, 0, false),
            snapshot_window(
                SessionTarget::LocalFolder {
                    path: existing.clone(),
                },
                100,
                false,
            ),
            snapshot_window(
                SessionTarget::LocalWorkspace {
                    path: workspace.clone(),
                },
                200,
                false,
            ),
            snapshot_window(
                SessionTarget::Wsl {
                    distro: "Ubuntu-26.04".into(),
                    folder: Some("/home/me/app".into()),
                    workspace: None,
                },
                300,
                true,
            ),
        ];
        let req = cli::OpenRequest {
            goto: Some("d:/work/a.rs:12".into()),
            ..cli::OpenRequest::default()
        };
        let backend = "http://localhost:51789/";
        let authority = "localhost:51789";
        let registered = std::cell::RefCell::new(Vec::new());
        let resolved = resolve_session_windows(
            &req,
            backend,
            authority,
            &manager,
            &test_ssh_manager(),
            &test_docker_manager(),
            windows,
            |path, _| registered.borrow_mut().push(path.to_path_buf()),
        );
        assert_eq!(resolved.len(), 3);
        assert!(resolved[0].url.contains("folder="));
        assert!(resolved[0].url.contains("existing"));
        assert!(resolved[1].url.contains("workspace="));
        assert!(resolved[2].url.contains("wsl=Ubuntu-26.04"));
        assert!(resolved[2].url.contains("wslFolder=%2Fhome%2Fme%2Fapp"));
        assert_eq!(registered.into_inner(), vec![workspace.clone()]);
        assert_eq!(resolved[1].geometry.unwrap().x, 200);
        assert!(resolved[2].url.contains("payload="));
        assert!(!resolved[0].url.contains("payload="));
        assert!(!resolved[1].url.contains("payload="));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_session_windows_returns_empty_when_every_target_is_gone() {
        let manager = native_vscode_host::wsl::WslManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let windows = vec![
            snapshot_window(
                SessionTarget::LocalFolder {
                    path: PathBuf::from("D:\\definitely-not-here-nv"),
                },
                0,
                false,
            ),
            snapshot_window(
                SessionTarget::Wsl {
                    distro: "bad distro".into(),
                    folder: Some("/home/me/app".into()),
                    workspace: None,
                },
                100,
                true,
            ),
            snapshot_window(
                SessionTarget::Wsl {
                    distro: "Ubuntu".into(),
                    folder: Some("relative/path".into()),
                    workspace: None,
                },
                200,
                false,
            ),
        ];
        let resolved = resolve_session_windows(
            &cli::OpenRequest::default(),
            "http://localhost:51789/",
            "localhost:51789",
            &manager,
            &test_ssh_manager(),
            &test_docker_manager(),
            windows,
            |_, _| panic!("no external file should be registered"),
        );
        assert!(resolved.is_empty());
    }

    #[test]
    fn sort_session_windows_places_active_last() {
        let mut windows = vec![
            snapshot_window(SessionTarget::Empty, 0, true),
            snapshot_window(
                SessionTarget::LocalFolder {
                    path: PathBuf::from("d:/b"),
                },
                100,
                false,
            ),
            snapshot_window(
                SessionTarget::LocalFolder {
                    path: PathBuf::from("d:/a"),
                },
                200,
                false,
            ),
        ];
        sort_session_windows(&mut windows);
        assert!(!windows[0].active);
        assert!(!windows[1].active);
        assert!(windows[2].active);
        assert_eq!(windows[0].target.sort_key(), "d:/a".to_owned());
    }

    #[test]
    fn session_target_classifies_every_window_url() {
        let backend = "http://localhost:51789/";
        let authority = "localhost:51789";
        assert_eq!(
            session_target_from_url(
                &cli::folder_url(backend, authority, Path::new("d:/work/app")),
                backend
            ),
            SessionTarget::LocalFolder {
                path: PathBuf::from("d:/work/app")
            }
        );
        assert_eq!(
            session_target_from_url(
                &cli::workspace_url(backend, authority, Path::new("d:/work/app.code-workspace")),
                backend
            ),
            SessionTarget::LocalWorkspace {
                path: PathBuf::from("d:/work/app.code-workspace")
            }
        );
        assert_eq!(
            session_target_from_url(
                "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=k&wslFolder=%2Fhome%2Fme%2Fapp",
                backend
            ),
            SessionTarget::Wsl {
                distro: "Ubuntu-26.04".into(),
                folder: Some("/home/me/app".into()),
                workspace: None,
            }
        );
        assert_eq!(
            session_target_from_url(
                "http://localhost:51789/?wsl=Ubuntu-26.04&wslKey=k&wslWorkspace=%2Fhome%2Fme%2Fapp.code-workspace",
                backend
            ),
            SessionTarget::Wsl {
                distro: "Ubuntu-26.04".into(),
                folder: None,
                workspace: Some("/home/me/app.code-workspace".into()),
            }
        );
        assert_eq!(
            session_target_from_url(backend, backend),
            SessionTarget::Empty
        );
    }

    #[test]
    fn explicit_launch_bypasses_session_restore() {
        std::env::remove_var("VSCODE_WORKSPACE");
        assert!(should_restore_session(&cli::OpenRequest::default()));
        let explicit = |req: cli::OpenRequest| {
            assert!(!should_restore_session(&req));
        };
        explicit(cli::OpenRequest {
            folders: vec![PathBuf::from("d:/other")],
            ..cli::OpenRequest::default()
        });
        explicit(cli::OpenRequest {
            workspace_file: Some(PathBuf::from("d:/other.code-workspace")),
            ..cli::OpenRequest::default()
        });
        explicit(cli::OpenRequest {
            remote: Some(cli::RemoteTarget::Wsl {
                distro: "Ubuntu-26.04".into(),
            }),
            ..cli::OpenRequest::default()
        });
        explicit(cli::OpenRequest {
            new_window: true,
            ..cli::OpenRequest::default()
        });
        std::env::set_var("VSCODE_WORKSPACE", "d:/from-env");
        assert!(!should_restore_session(&cli::OpenRequest::default()));
        std::env::remove_var("VSCODE_WORKSPACE");
    }

    #[test]
    fn session_payload_targets_active_entry_and_falls_back_when_active_is_stale() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("nv-session-payload-{}", std::process::id()));
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let gone = dir.join("gone");
        let manager = native_vscode_host::wsl::WslManager::new(
            String::new(),
            String::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
        );
        let req = cli::OpenRequest {
            goto: Some("d:/work/a.rs:12".into()),
            ..cli::OpenRequest::default()
        };
        let backend = "http://localhost:51789/";
        let authority = "localhost:51789";
        let entry =
            |path: PathBuf, active| snapshot_window(SessionTarget::LocalFolder { path }, 0, active);
        // Active entry in the middle must receive the payload, not the last one.
        let resolved = resolve_session_windows(
            &req,
            backend,
            authority,
            &manager,
            &test_ssh_manager(),
            &test_docker_manager(),
            vec![
                entry(a.clone(), false),
                entry(b.clone(), true),
                entry(gone.clone(), false),
            ],
            |_, _| {},
        );
        assert_eq!(resolved.len(), 2);
        assert!(!resolved[0].url.contains("payload="));
        assert!(resolved[1].url.contains("payload="));
        // If the active entry was dropped, fall back to the last valid window.
        let resolved = resolve_session_windows(
            &req,
            backend,
            authority,
            &manager,
            &test_ssh_manager(),
            &test_docker_manager(),
            vec![
                entry(a.clone(), false),
                entry(b.clone(), false),
                entry(gone, true),
            ],
            |_, _| {},
        );
        assert_eq!(resolved.len(), 2);
        assert!(!resolved[0].url.contains("payload="));
        assert!(resolved[1].url.contains("payload="));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reattached_payload_preserves_existing_encoding() {
        let encoded = "%5B%5B%22openFile%22%2C%22vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fa%20b.txt%22%5D%5D";
        let failed = format!(
            "http://localhost:51789/?wsl=Ubuntu&wslKey=k&wslFolder=%2Fhome&payload={encoded}#frag"
        );
        let payload = payload_from_url(&failed).unwrap();
        assert_eq!(payload, encoded);
        let target =
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fapp";
        let reattached = append_encoded_payload(target, &payload);
        assert_eq!(reattached, format!("{target}&payload={encoded}"));
        assert!(!reattached.contains("%255B"));
    }
}
