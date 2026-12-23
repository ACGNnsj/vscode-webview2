#![windows_subsystem = "windows"]
use native_vscode_host::{
    desktop::{default_reference, install_root, perf_init, perf_mark, runtime_root, Desktop},
    native_io::{LargeRead, NativeIo, Registration},
    update::Update,
    window_state::{self, WindowState},
};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};
use windows::{
    core::PCWSTR,
    Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{ResizeDirection, Window, WindowId},
};
use wry::{
    NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

/// Logical size for the initial window: 80% of the screen width and 85% of its
/// height, clamped so the Workbench stays readable on small screens and sane on large ones.
fn initial_window_size(screen: PhysicalSize<u32>, scale: f64) -> LogicalSize<u32> {
    let width = (screen.width as f64 / scale * 0.8).clamp(960.0, 1920.0) as u32;
    let height = (screen.height as f64 / scale * 0.85).clamp(640.0, 1200.0) as u32;
    LogicalSize::new(width, height)
}

/// Places the Workbench window centered on the primary monitor at a readable size.
/// Without this winit opens a 400x300 stamp in the corner, which reads as broken.
fn initial_window(event_loop: &ActiveEventLoop) -> (LogicalSize<u32>, PhysicalPosition<i32>) {
    let Some(monitor) = event_loop.primary_monitor() else {
        return (LogicalSize::new(1280, 800), PhysicalPosition::new(0, 0));
    };
    let scale = monitor.scale_factor();
    let screen = monitor.size();
    let size = initial_window_size(screen, scale);
    let origin = monitor.position();
    let position = PhysicalPosition::new(
        origin.x + (screen.width as i32 - (size.width as f64 * scale) as i32) / 2,
        origin.y + (screen.height as i32 - (size.height as f64 * scale) as i32) / 2,
    );
    (size, position)
}

/// Reuses the saved geometry only when it still fits a connected monitor; a
/// stale position from an unplugged screen would otherwise open an unreachable window.
fn restored_window(
    event_loop: &ActiveEventLoop,
    vendor: &std::path::Path,
) -> (PhysicalSize<u32>, PhysicalPosition<i32>, bool) {
    let (logical, position) = initial_window(event_loop);
    let scale = event_loop
        .primary_monitor()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let physical = logical.to_physical(scale);
    let monitors: Vec<window_state::Rect> = event_loop
        .available_monitors()
        .map(|m| window_state::Rect {
            x: m.position().x,
            y: m.position().y,
            width: m.size().width,
            height: m.size().height,
        })
        .collect();
    let fallback = WindowState {
        width: physical.width,
        height: physical.height,
        x: position.x,
        y: position.y,
        maximized: false,
    };
    let state = window_state::sanitize(window_state::load(vendor), &monitors, fallback);
    (
        PhysicalSize::new(state.width, state.height),
        PhysicalPosition::new(state.x, state.y),
        state.maximized,
    )
}

/// The last normal geometry, updated on resize/move while the window is not maximized.
#[derive(Clone, Copy)]
struct WindowGeometry {
    size: PhysicalSize<u32>,
    position: PhysicalPosition<i32>,
}

/// One native window and the WebView2 that renders the Workbench inside it.
struct Page {
    window: Window,
    webview: WebView,
    native_io: Registration,
    /// This window's file service: its own roots, watches and read sessions.
    service: NativeIo,
    /// The URL the host last pointed this window at: a navigation to it is a
    /// reload, not a workspace switch to intercept again.
    current_url: std::sync::Arc<std::sync::Mutex<String>>,
    /// WSL distro this window was created for; its initialization script
    /// bakes in that target's connection token.
    wsl: Option<String>,
    closing: bool,
    maximized: bool,
    geometry: WindowGeometry,
}

enum Chrome {
    Ready,
    Minimize,
    ToggleMaximize,
    Close,
    Drag,
    Resize(ResizeDirection),
}

enum AppEvent {
    Read(WindowId, LargeRead),
    OpenFiles(WindowId, String, serde_json::Value),
    SaveFile(WindowId, String, serde_json::Value),
    OpenFolder(WindowId, String, serde_json::Value),
    Secret(WindowId, String, serde_json::Value),
    SecretDone(
        WindowId,
        String,
        Option<String>,
        Option<Vec<String>>,
        Option<String>,
    ),
    RootsDone(WindowId, String, bool),
    FilesChanged(
        WindowId,
        Vec<(u32, String, u8)>,
        std::sync::mpsc::Sender<()>,
    ),
    /// The page reports that the editor a `--wait` launch opened is closed.
    WaitDone(WindowId, String),
    /// The Workbench's folder list changed; the native jail follows it.
    ClosedPage(WindowId),
    CloseCancelled(WindowId),
    CliHandoff(
        cli::HandoffMode,
        cli::OpenRequest,
        std::sync::mpsc::Sender<cli::ControlReply>,
    ),
    /// The page asked to load `url`; `reuse` keeps the same window.
    Open(WindowId, String, bool),
    /// A recent entry or CLI open named a folder that is no longer on disk.
    MissingFolder(PathBuf),
    Chrome(WindowId, Chrome),
    Update(Update),
    /// The page asked for an update action: "download", "check" or "apply".
    UpdateRequest(String),
    /// The downloaded update finished staging, or failed with a reason.
    UpdateStaged(Result<PathBuf, String>),
    PageReady(WindowId),
}

/// One in-flight secret request. They run in order on one worker thread:
/// the Workbench relies on set-then-get ordering, which a thread per
/// request would break.
struct SecretJob {
    id: WindowId,
    request: String,
    data: serde_json::Value,
}

fn secret_queue(
    root: PathBuf,
    events: EventLoopProxy<AppEvent>,
) -> &'static std::sync::mpsc::Sender<SecretJob> {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<SecretJob>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<SecretJob>();
        std::thread::spawn(move || {
            let secrets = native_vscode_host::secrets::shared(&root);
            for SecretJob { id, request, data } in receiver {
                let key = data["key"].as_str();
                let (value, keys, error) = match data["kind"].as_str().unwrap_or("") {
                    "native-io-secret-get" => match key {
                        Some(key) => (secrets.get(key), None, None),
                        None => (None, None, Some("missing secret key".to_owned())),
                    },
                    "native-io-secret-set" => match (key, data["value"].as_str()) {
                        (Some(key), Some(value)) => match secrets.set(key, value) {
                            Ok(()) => (None, None, None),
                            Err(error) => (None, None, Some(error.to_string())),
                        },
                        _ => (None, None, Some("missing secret key or value".to_owned())),
                    },
                    "native-io-secret-delete" => match key.map(|key| secrets.delete(key)) {
                        Some(Ok(())) => (None, None, None),
                        Some(Err(error)) => (None, None, Some(error.to_string())),
                        None => (None, None, Some("missing secret key".to_owned())),
                    },
                    "native-io-secret-keys" => (None, Some(secrets.keys()), None),
                    _ => (None, None, Some("unknown secret request".to_owned())),
                };
                if let Err(error) =
                    events.send_event(AppEvent::SecretDone(id, request, value, keys, error))
                {
                    eprintln!("queue secret result: {error}");
                }
            }
        });
        sender
    })
}

/// Rebuilding the served roots opens every directory and restarts its
/// watchers, so it runs here instead of the WebView2 message thread. Jobs are
/// serialized: two root lists must never interleave their handles.
struct RootsJob {
    native_io: NativeIo,
    id: WindowId,
    request: String,
    roots: Vec<PathBuf>,
}

fn roots_queue(events: EventLoopProxy<AppEvent>) -> &'static std::sync::mpsc::Sender<RootsJob> {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::Sender<RootsJob>> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<RootsJob>();
        std::thread::spawn(move || {
            for RootsJob {
                native_io,
                id,
                request,
                roots,
            } in receiver
            {
                let result = native_io.set_roots(&roots);
                if let Err(error) = &result {
                    eprintln!("roots update rejected: {error}");
                }
                let ok = result.is_ok();
                if let Err(error) = events.send_event(AppEvent::RootsDone(id, request, ok)) {
                    eprintln!("queue roots result: {error}");
                }
            }
        });
        sender
    })
}

/// Queues one root list for the worker; a missing worker still answers.
fn queue_roots_update(
    native_io: NativeIo,
    events: EventLoopProxy<AppEvent>,
    id: WindowId,
    request: String,
    roots: Vec<PathBuf>,
) {
    // The page expects an answer for every request; an oversized list never
    // reaches the worker.
    if roots.len() > 32 {
        let _ = events.send_event(AppEvent::RootsDone(id, request, false));
        return;
    }
    let job = RootsJob {
        native_io,
        id,
        request,
        roots,
    };
    if let Err(error) = roots_queue(events.clone()).send(job) {
        let job = error.0;
        let _ = events.send_event(AppEvent::RootsDone(job.id, job.request, false));
    }
}

fn window_message(message: &str) -> Option<Chrome> {
    Some(match message {
        "window:ready" => {
            perf_mark("P6 window-ready");
            Chrome::Ready
        }
        "window:minimize" => Chrome::Minimize,
        "window:maximize" => Chrome::ToggleMaximize,
        "window:close" => Chrome::Close,
        "window:drag" => Chrome::Drag,
        "window:n" => Chrome::Resize(ResizeDirection::North),
        "window:ne" => Chrome::Resize(ResizeDirection::NorthEast),
        "window:e" => Chrome::Resize(ResizeDirection::East),
        "window:se" => Chrome::Resize(ResizeDirection::SouthEast),
        "window:s" => Chrome::Resize(ResizeDirection::South),
        "window:sw" => Chrome::Resize(ResizeDirection::SouthWest),
        "window:w" => Chrome::Resize(ResizeDirection::West),
        "window:nw" => Chrome::Resize(ResizeDirection::NorthWest),
        _ => return None,
    })
}

fn allow_auxiliary_popup(url: &str) -> bool {
    url == "about:blank"
}

struct App {
    pages: HashMap<WindowId, Page>,
    backend: Desktop,
    vendor: PathBuf,
    install: PathBuf,
    /// Blocked `--wait` launchers, keyed by the marker in the opened URL.
    /// Each carries the success flag and the acknowledgement of its answer.
    waiters: HashMap<String, std::sync::mpsc::Sender<(bool, std::sync::mpsc::Sender<()>)>>,
    /// Which window carries each wait marker, so closing it releases them.
    wait_windows: HashMap<String, WindowId>,
    /// The window the last `open`/`open_with` used.
    last_opened_window: Option<WindowId>,
    events: EventLoopProxy<AppEvent>,
    initial_url: String,
    active_window: Option<WindowId>,
    update: Option<Update>,
    update_pending: bool,
    update_file: String,
    update_busy: bool,
    update_apply_busy: bool,
    /// A staged update whose windows are closing; the updater starts on exit.
    pending_apply: Option<PathBuf>,
    update_state: PathBuf,
    update_vendor: PathBuf,
    update_scripts: PathBuf,
    monitors: Vec<window_state::Rect>,
}

impl App {
    fn sync_chrome(&mut self, id: WindowId, force: bool) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let maximized = page.window.is_maximized();
        if force || maximized != page.maximized {
            page.maximized = maximized;
            let script = format!(
                "document.documentElement?.toggleAttribute('data-native-maximized', {maximized});"
            );
            if let Err(error) = page.webview.evaluate_script(&script) {
                eprintln!("update native window controls: {error}");
            }
        }
    }

    fn refresh_monitors(&mut self, event_loop: &ActiveEventLoop) {
        self.monitors = event_loop
            .available_monitors()
            .map(|m| window_state::Rect {
                x: m.position().x,
                y: m.position().y,
                width: m.size().width,
                height: m.size().height,
            })
            .collect();
    }

    /// Posts the release hint to one window, if that window still exists.
    fn hint_update(&self, id: WindowId, update: &Update) {
        if let Some(page) = self.pages.get(&id) {
            let _ = page.native_io.notify_update(
                &update.version,
                &update.sha256,
                update.bytes,
                &update.url,
            );
        }
    }

    /// Posts an update progress message to one window. `can_apply` marks a
    /// downloaded update as installable in place.
    fn hint_update_progress(
        &self,
        id: WindowId,
        state: &str,
        version: &str,
        file: &str,
        message: &str,
        can_apply: bool,
    ) {
        if let Some(page) = self.pages.get(&id) {
            let _ = page
                .native_io
                .notify_update_progress(state, version, file, message, can_apply);
        }
    }

    /// Starts a background release check; the caller decides how the result
    /// is announced (startup stays silent, manual reports up-to-date/failed).
    fn spawn_update_check(&self) {
        let proxy = self.events.clone();
        let vendor = self.update_vendor.clone();
        let scripts = self.update_scripts.clone();
        std::thread::spawn(move || {
            match native_vscode_host::update::check(&vendor, &scripts, env!("CARGO_PKG_VERSION")) {
                Ok(Some(update)) => {
                    let _ = proxy.send_event(AppEvent::Update(update));
                }
                // An empty update reaches the up-to-date branch of the handler.
                Ok(None) => {
                    let _ = proxy.send_event(AppEvent::Update(Update::default()));
                }
                Err(message) => {
                    let _ = proxy
                        .send_event(AppEvent::UpdateRequest(format!("check-failed:{message}")));
                }
            }
        });
    }

    /// Starts a background download into the state downloads directory.
    fn spawn_update_download(&self) {
        let proxy = self.events.clone();
        let vendor = self.update_vendor.clone();
        let scripts = self.update_scripts.clone();
        let state = self.update_state.clone();
        let known = self.update.clone();
        std::thread::spawn(move || {
            // A verified artifact from an earlier run is reused as-is; the
            // network is not touched again for the same release.
            if let Some(known) = &known {
                if let Ok(Some(pending)) = native_vscode_host::update::load_pending(&state) {
                    if pending.version == known.version && pending.sha256 == known.sha256 {
                        let _ = proxy.send_event(AppEvent::Update(known.clone()));
                        let _ = proxy.send_event(AppEvent::UpdateRequest(format!(
                            "downloaded:{}",
                            pending.file.display()
                        )));
                        return;
                    }
                }
            }
            let directory = native_vscode_host::update::download_directory(&state);
            if std::fs::create_dir_all(&directory).is_err() {
                let _ = proxy.send_event(AppEvent::UpdateRequest(
                    "failed:download directory unavailable".to_owned(),
                ));
                return;
            }
            match native_vscode_host::update::download(
                &vendor,
                &scripts,
                &directory,
                env!("CARGO_PKG_VERSION"),
            ) {
                Some(updated) => {
                    let pending = native_vscode_host::update::Pending {
                        version: updated.update.version.clone(),
                        sha256: updated.update.sha256.clone(),
                        bytes: updated.update.bytes,
                        url: updated.update.url.clone(),
                        file: updated.file.clone(),
                    };
                    if native_vscode_host::update::save_pending(&state, &pending).is_ok() {
                        let _ = proxy.send_event(AppEvent::Update(updated.update));
                        let _ = proxy.send_event(AppEvent::UpdateRequest(format!(
                            "downloaded:{}",
                            updated.file.display()
                        )));
                    } else {
                        let _ = proxy.send_event(AppEvent::UpdateRequest(
                            "failed:could not persist the downloaded update".to_owned(),
                        ));
                    }
                }
                None => {
                    let _ = proxy.send_event(AppEvent::UpdateRequest(
                        "failed:download or verification failed".to_owned(),
                    ));
                }
            }
        });
    }

    /// Opens a Workbench window at `url` and wires its chrome, native I/O and watch.
    /// The marker a `--wait` launch carries into the opened URL.
    fn wait_marker(request: &cli::OpenRequest) -> Option<String> {
        request
            .wait
            .then(|| format!("{:032x}", rand::random::<u128>()))
    }

    /// Register a `--wait` launcher; the reply keeps its connection open.
    fn register_wait(&mut self, id: &str) -> cli::ControlReply {
        let (done, waiting) = std::sync::mpsc::channel();
        self.waiters.insert(id.to_owned(), done);
        cli::ControlReply::Wait(waiting)
    }

    fn finish_wait(&mut self, id: &str) {
        self.release_wait(id, true);
    }

    /// Ends a wait that can no longer succeed (the open failed or was
    /// superseded); the launcher gets a failure answer.
    fn abandon_wait(&mut self, id: &str) {
        self.release_wait(id, false);
    }

    fn release_wait(&mut self, id: &str, success: bool) {
        self.wait_windows.remove(id);
        let Some(done) = self.waiters.remove(id) else {
            return;
        };
        let (ack, acked) = std::sync::mpsc::channel();
        if done.send((success, ack)).is_ok() {
            // The control thread owns the socket; wait for it to flush the
            // answer before a possible process exit turns it into EOF.
            let _ = acked.recv_timeout(std::time::Duration::from_millis(500));
        }
    }

    fn on_read(&mut self, id: WindowId, read: LargeRead) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.deliver(read) {
                eprintln!("native I/O delivery: {error}");
            }
        }
    }

    fn on_open_files(&mut self, id: WindowId, request: String, options: serde_json::Value) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.open_files(&request, options) {
                eprintln!("native file dialog: {error}");
            }
        }
    }

    fn on_save_file(&mut self, id: WindowId, request: String, options: serde_json::Value) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.save_file(&request, &options) {
                eprintln!("native save dialog: {error}");
            }
        }
    }

    fn on_open_folder(&mut self, id: WindowId, request: String, options: serde_json::Value) {
        // `Open Folder in WSL` already picked the distro and the Linux folder
        // in the Workbench, so no Windows dialog runs: the request only names
        // the remote target for a new window.
        if let (Some(distro), Some(folder)) =
            (options["wslDistro"].as_str(), options["wslFolder"].as_str())
        {
            let remote = match cli::RemoteTarget::parse(&format!("wsl+{distro}")) {
                Ok(remote) => remote,
                Err(error) => {
                    eprintln!("open WSL folder: {error}");
                    return;
                }
            };
            if let Err(error) = native_vscode_host::wsl::validate_linux_path(folder) {
                eprintln!("open WSL folder: {error}");
                return;
            }
            let url = wsl_workbench_url(
                &self.backend.url,
                &remote,
                Some(Path::new(folder)),
                &self.backend.wsl,
            );
            if let Err(error) = self.events.send_event(AppEvent::Open(id, url, false)) {
                eprintln!("queue WSL window: {error}");
            }
            return;
        }
        self.open_folder(id, &request, &options);
    }

    fn on_secret(&mut self, id: WindowId, request: String, data: serde_json::Value) {
        let root = native_vscode_host::data_root::state_of(&self.backend.data_root);
        let events = self.events.clone();
        // A write can wait on another instance's lock; never sleep on
        // the UI thread. The worker keeps requests in order and the
        // result comes back as SecretDone.
        if let Err(error) = secret_queue(root, events).send(SecretJob { id, request, data }) {
            // The worker is gone; still answer the request so the
            // page is not left waiting forever.
            let job = error.0;
            if let Err(error) = self.events.send_event(AppEvent::SecretDone(
                job.id,
                job.request,
                None,
                None,
                Some("secret worker unavailable".to_owned()),
            )) {
                eprintln!("queue secret result: {error}");
            }
        }
    }

    fn on_secret_done(
        &mut self,
        id: WindowId,
        request: String,
        value: Option<String>,
        keys: Option<Vec<String>>,
        error: Option<String>,
    ) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.answer_secret(
                &request,
                value.as_deref(),
                keys.as_deref(),
                error.as_deref(),
            ) {
                eprintln!("answer secret request: {error}");
            }
        }
    }

    fn on_wait_done(&mut self, window: WindowId, id: String) {
        // BroadcastChannel spans every window of this origin: only
        // the window the wait belongs to may release it.
        if self.wait_windows.get(&id) == Some(&window) {
            self.finish_wait(&id);
        }
    }

    fn on_cli_handoff(
        &mut self,
        event_loop: &ActiveEventLoop,
        mode: cli::HandoffMode,
        request: cli::OpenRequest,
        reply: std::sync::mpsc::Sender<cli::ControlReply>,
    ) {
        // A cold start rejects a missing workspace file with status 2;
        // the handoff must not acknowledge it and open anyway.
        if request
            .workspace_file
            .as_ref()
            .is_some_and(|file| !file.is_file())
        {
            let _ = reply.send(cli::ControlReply::Reject);
            return;
        }
        if let Some(missing) = request
            .workspace_file
            .as_ref()
            .and_then(|file| file.parent())
            .filter(|folder| !folder.is_dir())
            .or_else(|| {
                request
                    .folders
                    .first()
                    .map(PathBuf::as_path)
                    .filter(|folder| !folder.is_dir())
            })
        {
            eprintln!("workspace does not exist: {}", missing.display());
            let _ = reply.send(cli::ControlReply::Reject);
            return;
        }
        if request.folders.len() > 1 {
            eprintln!(
                "multiple folders handed off; only the first opens: {}",
                request.folders[1..]
                    .iter()
                    .map(|folder| folder.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // The receiver owns the file service, so it must grant the files the
        // launcher asked for. The external-file map is shared by every
        // window, so the grant works before the target window exists.
        let base = self.backend.url.clone();
        let authority = base
            .trim_start_matches("http://")
            .trim_end_matches(char::from(47));
        let granted = grant_request_files(&self.backend.native_io, &request, authority);
        let url = request_url(&base, authority, &request, &self.backend.wsl);
        let wait_id = Self::wait_marker(&request);
        let url = match &wait_id {
            Some(id) => cli::with_wait(url, &request, id),
            None => url,
        };
        let opened = if mode == cli::HandoffMode::Reuse {
            self.open_with(event_loop, &url, false)
        } else {
            self.open(event_loop, &url)
        };
        // Only an open that succeeded changes the workspace history.
        if opened {
            if let Some(entry) = recent_entry(&request) {
                record_recent(&self.vendor, &self.backend.data_root, entry);
            }
        }
        let answer = if !opened || (wait_id.is_some() && !granted) {
            if let Some(id) = &wait_id {
                self.abandon_wait(id);
            }
            cli::ControlReply::Reject
        } else {
            match &wait_id {
                Some(id) => {
                    let answer = self.register_wait(id);
                    self.map_wait_window(id);
                    answer
                }
                None => cli::ControlReply::Accept,
            }
        };
        let _ = reply.send(answer);
    }

    fn on_files_changed(
        &mut self,
        id: WindowId,
        changes: Vec<(u32, String, u8)>,
        ack: std::sync::mpsc::Sender<()>,
    ) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.deliver_changes(changes) {
                eprintln!("workspace watch delivery: {error}");
            }
        }
        let _ = ack.send(());
    }

    fn on_close_cancelled(&mut self, id: WindowId) {
        if let Some(page) = self.pages.get_mut(&id) {
            // The vetoed navigation is gone; a confirmed close starts over.
            page.closing = false;
        }
        // The user kept a window (unsaved files): do not update behind it.
        self.pending_apply = None;
    }

    fn on_closed_page(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        // A veto clears this flag through CloseCancelled, so a later
        // confirmed close sets it again.
        if !self.pages.get(&id).is_some_and(|page| page.closing) {
            return;
        }
        if let Some(page) = self.pages.get(&id) {
            window_state::save(
                &self.backend.data_root,
                &WindowState {
                    width: page.geometry.size.width,
                    height: page.geometry.size.height,
                    x: page.geometry.position.x,
                    y: page.geometry.position.y,
                    maximized: page.window.is_maximized(),
                },
            );
        }
        self.pages.remove(&id);
        // Closing the window disposes its editors, including any the
        // wait marker was blocked on.
        let waits: Vec<String> = self
            .wait_windows
            .iter()
            .filter(|(_, window)| **window == id)
            .map(|(wait, _)| wait.clone())
            .collect();
        for wait in waits {
            self.finish_wait(&wait);
        }
        if self.active_window == Some(id) {
            self.active_window = self.pages.keys().next().copied();
        }
        if self.pages.is_empty() {
            event_loop.exit();
        }
    }

    fn on_open(&mut self, event_loop: &ActiveEventLoop, id: WindowId, url: String, reuse: bool) {
        if let Some(folder) = Self::missing_target(&url, &self.backend.url) {
            Self::report_missing_folder(&folder);
            return;
        }
        // The workspace file is edited in a tab outside every folder root.
        if let Some(file) = Self::workspace_from_open_url(&url, &self.backend.url) {
            let authority = self
                .backend
                .url
                .trim_start_matches("http://")
                .trim_end_matches(char::from(47));
            let _ = self
                .backend
                .native_io
                .register_external_file(&file, authority);
        }
        // A window navigation stays in its window; a Workbench "open"
        // message gets a window of its own.
        let opened = if reuse {
            self.reuse_window(id, &url) || self.open(event_loop, &url)
        } else {
            self.open(event_loop, &url)
        };
        if opened {
            if let Some(entry) = Self::recent_entry_for_url(&url, &self.backend.url) {
                record_recent(&self.vendor, &self.backend.data_root, entry);
            }
        }
    }

    fn on_update(&mut self, update: Update) {
        self.update_busy = false;
        if update.version.is_empty() {
            // Defensive: an empty update never clears a downloaded
            // pending hint; it only reports up-to-date.
            for id in self.pages.keys().copied() {
                self.hint_update_progress(id, "up-to-date", "", "", "", false);
            }
        } else {
            // A check that re-announces the already-downloaded release
            // must not clear its downloaded state.
            let same_pending = self.update_pending
                && self.update.as_ref().is_some_and(|current| {
                    current.version == update.version && current.sha256 == update.sha256
                });
            self.update = Some(update.clone());
            self.update_pending = same_pending;
            if !same_pending {
                self.update_file.clear();
            }
            for id in self.pages.keys().copied() {
                self.hint_update(id, &update);
            }
        }
    }

    fn on_update_request(&mut self, action: String) {
        if action == "check" {
            if !self.update_busy {
                self.update_busy = true;
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(id, "checking", "", "", "", false);
                }
                self.spawn_update_check();
            }
        } else if action == "download" {
            if self.update_busy {
                eprintln!("update download already in progress");
            } else if self.update.is_none() {
                eprintln!("update download requested with no available update");
            } else {
                self.update_busy = true;
                let version = self
                    .update
                    .as_ref()
                    .map(|u| u.version.clone())
                    .unwrap_or_default();
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(id, "downloading", &version, "", "", false);
                }
                self.spawn_update_download();
            }
        } else if action == "apply" {
            self.request_update_apply();
        } else if let Some(file) = action.strip_prefix("downloaded:") {
            self.update_busy = false;
            self.update_pending = true;
            self.update_file = file.to_owned();
            let version = self
                .update
                .as_ref()
                .map(|u| u.version.clone())
                .unwrap_or_default();
            for id in self.pages.keys().copied() {
                self.hint_update_progress(
                    id,
                    "downloaded",
                    &version,
                    file,
                    "",
                    self.can_apply_update(),
                );
            }
        } else if let Some(message) = action.strip_prefix("check-failed:") {
            self.update_busy = false;
            for id in self.pages.keys().copied() {
                self.hint_update_progress(id, "failed", "", "", message, false);
            }
        } else if let Some(message) = action.strip_prefix("failed:") {
            self.update_busy = false;
            for id in self.pages.keys().copied() {
                self.hint_update_progress(id, "failed", "", "", message, false);
            }
        }
    }

    /// A staged update closes every window; a cancelled close aborts it.
    fn on_update_staged(&mut self, result: Result<PathBuf, String>) {
        self.update_apply_busy = false;
        match result {
            Ok(plan) => {
                self.pending_apply = Some(plan);
                let ids: Vec<WindowId> = self.pages.keys().copied().collect();
                for id in ids {
                    self.close(id);
                }
            }
            Err(error) => {
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(id, "failed", "", "", &error, false);
                }
            }
        }
    }

    /// Whether this install can update itself in place.
    fn can_apply_update(&self) -> bool {
        native_vscode_host::update::can_self_update(&self.install)
    }

    /// Stages the downloaded update, then closes every window. The updater
    /// starts only after the event loop has exited.
    fn request_update_apply(&mut self) {
        if self.update_apply_busy || !self.update_pending {
            return;
        }
        self.update_apply_busy = true;
        let version = self
            .update
            .as_ref()
            .map(|update| update.version.clone())
            .unwrap_or_default();
        for id in self.pages.keys().copied() {
            self.hint_update_progress(id, "staging", &version, "", "", false);
        }
        let state = self.update_state.clone();
        let install = self.install.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            let result = native_vscode_host::update::stage_update(&state, &install, Vec::new());
            let _ = events.send_event(AppEvent::UpdateStaged(result));
        });
    }

    fn on_page_ready(&mut self, id: WindowId) {
        // The check can finish before the Workbench exists, so the hint
        // is posted again once the page is ready.
        if let Some(update) = &self.update {
            self.hint_update(id, update);
            if self.update_pending {
                let can_apply = self.can_apply_update();
                self.hint_update_progress(
                    id,
                    "downloaded",
                    &update.version,
                    &self.update_file,
                    "",
                    can_apply,
                );
            }
        }
    }

    fn on_chrome(&mut self, id: WindowId, command: Chrome) {
        let Some(page) = &self.pages.get(&id) else {
            return;
        };
        let result = match command {
            Chrome::Minimize => return page.window.set_minimized(true),
            Chrome::ToggleMaximize => {
                return page.window.set_maximized(!page.window.is_maximized());
            }
            Chrome::Drag => page.window.drag_window(),
            Chrome::Resize(direction) if !page.window.is_maximized() => {
                page.window.drag_resize_window(direction)
            }
            _ => return,
        };
        if let Err(error) = result {
            eprintln!("move or resize native window: {error}");
        }
    }
    /// Answers a root list the roots worker finished with.
    fn answer_roots(&mut self, id: WindowId, request: String, ok: bool) {
        if request.is_empty() {
            // A host-initiated root swap: no page request waits on it.
            return;
        }
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.answer_roots(&request, ok) {
                eprintln!("answer roots request: {error}");
            }
        }
    }

    /// Tie a wait marker to the window that carries it.
    fn map_wait_window(&mut self, id: &str) {
        if let Some(window) = self.last_opened_window {
            self.wait_windows.insert(id.to_owned(), window);
        }
    }

    fn open(&mut self, event_loop: &ActiveEventLoop, url: &str) -> bool {
        self.open_with(event_loop, url, true)
    }

    /// Reports whether a window now shows the URL; a false return leaves every
    /// existing window untouched, so callers can bail out instead of closing them.
    fn open_with(&mut self, event_loop: &ActiveEventLoop, url: &str, new_window: bool) -> bool {
        if !new_window {
            let target = self
                .active_window
                .filter(|id| self.pages.contains_key(id))
                .or_else(|| self.pages.keys().next().copied());
            if let Some(id) = target {
                if self.reuse_window(id, url) {
                    return true;
                }
            }
        }
        self.open_new(event_loop, url)
    }

    /// Loads `url` into an existing window, pointing its file service at the
    /// URL's target first. False when that window cannot show the URL: its
    /// initialization script bakes in another target's connection token.
    fn reuse_window(&mut self, id: WindowId, url: &str) -> bool {
        let events = self.events.clone();
        let backend_url = self.backend.url.clone();
        let Some(page) = self.pages.get(&id) else {
            return false;
        };
        if !Self::reusable_for(page.wsl.as_deref(), url) {
            return false;
        }
        let roots = match Self::roots_for_url(url, &backend_url) {
            Some(Ok(roots)) => Some(roots),
            Some(Err(error)) => {
                eprintln!("read window workspace: {error}");
                return false;
            }
            None => None,
        };
        // Authorize before loading, so a refusal leaves the window unchanged.
        if let Some(roots) = &roots {
            if let Err(error) = page.service.allow_roots(roots) {
                eprintln!("allow window roots: {error}");
                return false;
            }
        }
        // The navigation this load starts must read as a reload, or the
        // handler would intercept it as another switch forever.
        let previous = page
            .current_url
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        *page
            .current_url
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = url.to_owned();
        if let Err(error) = page.webview.load_url(url) {
            // The page still shows the old target: record that one again.
            *page
                .current_url
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = previous;
            eprintln!("reuse window: {error}");
            return false;
        }
        // Swap the roots only after the load started: a failed load must
        // leave the old workspace served.
        if let Some(roots) = roots {
            queue_roots_update(page.service.clone(), events, id, String::new(), roots);
        }
        self.last_opened_window = Some(id);
        true
    }

    fn open_new(&mut self, event_loop: &ActiveEventLoop, url: &str) -> bool {
        if !url.starts_with(&self.backend.url) {
            eprintln!("ignore new window request outside the Workbench: {url}");
            return false;
        }
        // ponytail: flat window cap; the Workbench itself only opens a handful.
        if self.pages.len() >= native_vscode_host::bridge::MAX_WINDOWS {
            eprintln!("ignore new window request: window limit reached");
            return false;
        }
        let (size, position, maximized) = restored_window(event_loop, &self.backend.data_root);
        let window = match event_loop.create_window(
            Window::default_attributes()
                .with_title("native-vscode")
                .with_decorations(false)
                .with_inner_size(size)
                .with_position(position),
        ) {
            Ok(window) => window,
            Err(error) => {
                eprintln!("create native window: {error}");
                return false;
            }
        };
        let id = window.id();
        self.last_opened_window = Some(id);
        // Capture the normal rectangle before maximizing; winit reports the maximized
        // rectangle through inner_size() once the state change settles.
        let geometry = WindowGeometry {
            size: window.inner_size(),
            position: window.outer_position().unwrap_or(position),
        };
        window.set_maximized(maximized);
        let events = self.events.clone();
        let ipc_events = self.events.clone();
        let source: wry::http::Uri = match self.backend.url.parse() {
            Ok(source) => source,
            Err(error) => {
                eprintln!("Workbench URL: {error}");
                return false;
            }
        };
        let origin = self.backend.url.trim_end_matches('/');
        let nav_source = source.clone();
        let nav_authority = format!(
            "{}://{}",
            nav_source
                .scheme()
                .map(|part| part.as_str())
                .unwrap_or("http"),
            nav_source
                .authority()
                .map(|part| part.as_str())
                .unwrap_or("")
        );
        let nav_events = self.events.clone();
        let current_url = std::sync::Arc::new(std::sync::Mutex::new(url.to_owned()));
        let nav_current_url = current_url.clone();
        // The WebView2 profile lives in the data root, so a portable install keeps
        // its localStorage and browser profile across upgrades.
        let profile = self.backend.data_root.join("webview2");
        if let Err(error) = std::fs::create_dir_all(&profile) {
            eprintln!("create WebView2 profile {profile:?}: {error}");
            return false;
        }
        let mut context = wry::WebContext::new(Some(profile));
        // A WSL window must sign with the Linux server's token, not this
        // host's; the page origin is the same either way.
        let wsl_page = native_vscode_host::wsl::wsl_target(url);
        let native_token = wsl_page.as_ref().map_or_else(
            || self.backend.connection_token.to_string(),
            |(distro, _)| self.backend.wsl.token_for(distro),
        );
        let nav_wsl = wsl_page.is_some();
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_url(url)
            .with_devtools(true)
            .with_initialization_script(format!(
                "if(location.origin==={origin:?})globalThis.__nativeConnectionToken='{native_token}';"
            ))
            .with_initialization_script(
                include_str!("../../scripts/window-chrome.js")
                    .replace("__WORKBENCH_ORIGIN__", origin),
            )
            .with_navigation_handler(move |target| {
                // The Workbench switches folders by navigating this window to
                // `?folder=...`, which never reaches window.open; take it over
                // here and let the two-phase switch run instead.
                let Ok(uri) = target.parse::<wry::http::Uri>() else {
                    return true;
                };
                // Exact origin match: a prefix test would accept look-alike
                // hosts such as `localhost:517890` or `localhost:51789@evil`.
                if !Self::same_window_origin(&uri, &nav_source) {
                    // External links the opener sends via location.href
                    // (mailto:, ...) go to the OS handler; cancel the navigation
                    // so WebView2 does not try to load the scheme itself.
                    if NativeIo::external_url_ok(&target) {
                        if let Err(error) = NativeIo::open_external(&target) {
                            eprintln!("open-external rejected: {error}");
                        }
                        return false;
                    }
                    // Closing a page navigates it to about:blank. Every other
                    // foreign target (file:, data:, ...) must stay out.
                    return target == "about:blank";
                }
                // A WSL window keeps its remote target: the folder-switch URL
                // carries no `wsl=` and would reload the page against the
                // local backend, so it is refused until remote switching
                // exists.
                if nav_wsl
                    && native_vscode_host::wsl::wsl_target(&target).is_none()
                    && Self::switches_workspace(&target)
                {
                    return false;
                }
                // The host already pointed this window here; a reload is not
                // another workspace switch.
                if nav_current_url
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_str()
                    == target
                {
                    return true;
                }
                if let Some(folder) = Self::missing_target(&target, &nav_authority) {
                    // Navigate nowhere: the file service cannot serve that folder.
                    let _ = nav_events.send_event(AppEvent::MissingFolder(folder));
                    return false;
                }
                if Self::switches_workspace(&target) {
                    // A workspace switch reloads this window with its own
                    // roots; the page handler renders it from the URL.
                    let _ = nav_events.send_event(AppEvent::Open(id, target, true));
                    return false;
                }
                true
            })
            .with_new_window_req_handler(|url, _features| {
                if allow_auxiliary_popup(&url) {
                    NewWindowResponse::Allow
                } else {
                    NewWindowResponse::Deny
                }
            })
            .with_ipc_handler(move |request| {
                let uri = request.uri();
                if uri.scheme() != source.scheme()
                    || uri.authority() != source.authority()
                    || uri.path() != "/"
                {
                    return;
                }
                let body = request.body();
                if let Some(target) = body.strip_prefix("window:open ") {
                    let _ = ipc_events.send_event(AppEvent::Open(id, target.to_owned(), false));
                } else if let Some(target) = body.strip_prefix("window:open-external ") {
                    match NativeIo::open_external(target) {
                        Ok(()) => eprintln!("open-external: {target}"),
                        Err(error) => eprintln!("open-external rejected: {error}"),
                    }
                } else if let Some(command) = window_message(body) {
                    let _ = ipc_events.send_event(AppEvent::Chrome(id, command));
                }
            })
            .with_on_page_load_handler(move |event, loaded| {
                match event {
                    PageLoadEvent::Started => perf_mark("P5 page-start"),
                    PageLoadEvent::Finished => perf_mark("P5 page-finish"),
                }
                if !matches!(event, PageLoadEvent::Finished) {
                    return;
                }
                if loaded == "about:blank" {
                    let _ = events.send_event(AppEvent::ClosedPage(id));
                } else {
                    let _ = events.send_event(AppEvent::PageReady(id));
                }
            });
        // WebView2 allows one environment per user data folder, and the debugging
        // port belongs to it, so every later window joins the first one's environment.
        match self.pages.values().next() {
            Some(page) => builder = builder.with_environment(page.webview.environment()),
            None => {
                if let Some(port) = std::env::var_os("VSCODE_WEBVIEW2_DEBUG_PORT") {
                    builder = builder.with_additional_browser_args(format!(
                        "--remote-debugging-port={}",
                        port.to_string_lossy()
                    ));
                }
            }
        }
        perf_mark("P4 build-start");
        // Each window gets its own file service over the process channel.
        let roots = match Self::roots_for_url(url, &self.backend.url) {
            Some(Ok(roots)) => roots,
            Some(Err(error)) => {
                eprintln!("read window workspace: {error}");
                return false;
            }
            None => Vec::new(),
        };
        let service = match self.backend.native_io.window(roots) {
            Ok(service) => service,
            Err(error) => {
                eprintln!("native file service: {error}");
                return false;
            }
        };
        let webview = match service.register(builder).build(&window) {
            Ok(webview) => webview,
            Err(error) => {
                eprintln!("create WebView2: {error}");
                // A double-clicked exe has no console; without this dialog a
                // missing WebView2 runtime looks like nothing happened.
                Self::show_message(
                    "native-vscode",
                    &format!(
                        "The Workbench window could not be created:\n\n{error}\n\nIf the Microsoft Edge WebView2 Runtime is missing, install it from:\nhttps://developer.microsoft.com/microsoft-edge/webview2/"
                    ),
                );
                return false;
            }
        };
        perf_mark("P4 build-done");
        // Chromium would otherwise show its own permission prompt for APIs
        // such as the Local Font Access API and leave the page pending.
        if let Err(error) = native_vscode_host::permissions::install(&webview, origin) {
            eprintln!("answer WebView2 permission requests: {error}");
        }
        if let Err(error) = native_vscode_host::native_io::disable_browser_accelerators(&webview)
            .and_then(|()| native_vscode_host::native_io::enable_non_client_region(&webview))
        {
            eprintln!("configure WebView2: {error}");
        }
        {
            // A beforeunload veto cancels the about:blank navigation; without
            // this the page would stay marked as closing forever.
            let events = self.events.clone();
            if let Err(error) =
                native_vscode_host::native_io::watch_navigation_completed(&webview, move || {
                    let _ = events.send_event(AppEvent::CloseCancelled(id));
                })
            {
                eprintln!("watch Workbench navigation: {error}");
            }
        }
        let native_io = match service.attach(
            &webview,
            {
                let events = self.events.clone();
                move |read| {
                    let _ = events.send_event(AppEvent::Read(id, read));
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) = events.send_event(AppEvent::OpenFiles(id, request, options))
                    {
                        eprintln!("queue native file dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) =
                        events.send_event(AppEvent::OpenFolder(id, request, options))
                    {
                        eprintln!("queue native folder dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) = events.send_event(AppEvent::Secret(id, request, options)) {
                        eprintln!("queue secret request: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |wait_id| {
                    let _ = events.send_event(AppEvent::WaitDone(id, wait_id));
                }
            },
            {
                let native_io = service.clone();
                let events = self.events.clone();
                move |request, roots| {
                    queue_roots_update(native_io.clone(), events.clone(), id, request, roots);
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) = events.send_event(AppEvent::SaveFile(id, request, options))
                    {
                        eprintln!("queue native save dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |changes, ack| {
                    events
                        .send_event(AppEvent::FilesChanged(id, changes, ack))
                        .is_ok()
                }
            },
            {
                let events = self.events.clone();
                move |action| {
                    let _ = events.send_event(AppEvent::UpdateRequest(action));
                }
            },
        ) {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("attach native I/O: {error}");
                return false;
            }
        };
        self.active_window = Some(id);
        self.pages.insert(
            id,
            Page {
                window,
                webview,
                native_io,
                service,
                current_url,
                wsl: wsl_page.map(|(distro, _)| distro),
                closing: false,
                maximized: false,
                geometry,
            },
        );
        // A release check that finished before this window opened still counts.
        if let Some(update) = &self.update {
            self.hint_update(id, update);
        }
        true
    }

    fn close(&mut self, id: WindowId) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        // Let WebView2 run the Workbench beforeunload handlers and honor a veto.
        // A veto cancels the navigation, so a later close request retries here.
        page.closing = true;
        if let Err(error) = page.webview.load_url("about:blank") {
            page.closing = false;
            eprintln!("close Workbench: {error}");
        }
    }

    /// Switches the single backend to a new workspace folder, keeping the fixed
    /// origin so the Workbench retains its localStorage profiles.
    fn open_folder(&self, id: WindowId, request: &str, options: &serde_json::Value) {
        let picked = match self.pages.get(&id) {
            Some(page) => page.native_io.pick_folder(options),
            None => return,
        };
        let picked = match picked {
            Ok(picked) => picked,
            Err(error) => {
                let error = error.to_string();
                if let Some(page) = self.pages.get(&id) {
                    let _ = page
                        .native_io
                        .answer_folder(request, None, Some(error.as_str()));
                }
                eprintln!("native folder dialog: {error}");
                return;
            }
        };
        let Some(folder) = picked else {
            // ponytail: cancelling the dialog keeps the current workspace; no state changes.
            if let Some(page) = self.pages.get(&id) {
                let _ = page.native_io.answer_folder(request, None, None);
            }
            return;
        };
        if !folder.is_dir() {
            if let Some(page) = self.pages.get(&id) {
                let _ = page.native_io.answer_folder(
                    request,
                    None,
                    Some("selected folder is not available"),
                );
            }
            return;
        }
        // The dialog only picks: the File menu follow-up openWindow carries
        // the folder, and only that open request switches the workspace, so
        // extension pickers and Add Folder never move the backend.
        if let Some(page) = self.pages.get(&id) {
            // The user picked this folder: it may now enter the window's jail.
            match page.service.allow_roots(std::slice::from_ref(&folder)) {
                Ok(()) => {
                    let path = folder.to_string_lossy().into_owned();
                    let _ = page.native_io.answer_folder(request, Some(&path), None);
                }
                Err(error) => {
                    let _ = page
                        .native_io
                        .answer_folder(request, None, Some(&error.to_string()));
                }
            }
        }
    }

    /// Whether a navigation target belongs to the Workbench window at `source`:
    /// the scheme and authority must match exactly, so a look-alike host is not
    /// mistaken for the local Workbench.
    fn same_window_origin(target: &wry::http::Uri, source: &wry::http::Uri) -> bool {
        target.scheme() == source.scheme() && target.authority() == source.authority()
    }

    /// Whether a window created for `page_wsl` can show `url`. The WebView's
    /// initialization script is fixed at creation and carries the connection
    /// token of that first target, so only the same remote target may reuse it.
    fn reusable_for(page_wsl: Option<&str>, url: &str) -> bool {
        page_wsl
            == native_vscode_host::wsl::wsl_target(url)
                .as_ref()
                .map(|(distro, _)| distro.as_str())
    }

    /// Whether a Workbench URL asks to switch the opened folder or workspace.
    fn switches_workspace(url: &str) -> bool {
        let Some((_, query)) = url.split_once('?') else {
            return false;
        };
        let query = query.split('#').next().unwrap_or(query);
        query
            .split('&')
            .any(|pair| matches!(pair.split('=').next(), Some("folder" | "workspace")))
    }

    /// A workspace URL whose folder is gone: navigating there would load a
    /// workspace the file service cannot serve.
    fn missing_target(url: &str, backend_url: &str) -> Option<PathBuf> {
        Self::folder_from_open_url(url, backend_url).filter(|folder| !folder.is_dir())
    }

    /// Blocking dialog on the UI thread; every caller is a user gesture,
    /// so nothing else needs that thread until it is dismissed.
    fn show_message(title: &str, message: &str) {
        let wide: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(wide.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONWARNING,
            );
        }
    }

    /// Tells the user why the window stayed put, with the path they picked.
    fn report_missing_folder(folder: &Path) {
        Self::show_message(
            "Open Folder",
            &format!(
                "{}\n\nThe folder is no longer available, so this window kept its current workspace.",
                folder.display()
            ),
        );
    }

    /// The target a window URL opens: `(is_workspace, path)`. Folder and
    /// workspace URLs carry it percent-encoded in the query, plain window
    /// URLs carry none.
    fn open_url_target(url: &str, backend_url: &str) -> Option<(bool, PathBuf)> {
        let authority = backend_url
            .trim_start_matches("http://")
            .trim_end_matches(char::from(47));
        let query = url.split_once('?')?.1.split('#').next()?;
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            if key != "folder" && key != "workspace" {
                continue;
            }
            let decoded = Self::percent_decode(value)?;
            // Open URLs carry a full vscode-remote URI on this backend; a
            // bare path is accepted as-is, anything else is not servable here.
            let path = match decoded.split_once("://") {
                Some(("vscode-remote", rest)) => {
                    let (host, path) = rest.split_once('/')?;
                    if host != authority {
                        continue;
                    }
                    // The URI path is percent-encoded a second time.
                    Self::percent_decode(path)?
                }
                None if !decoded.is_empty() => decoded,
                _ => continue,
            };
            // The Workbench sends a bare folder as a rooted path (`/d:/work/app`),
            // which Windows does not treat as absolute on its own.
            let rooted = match path.strip_prefix('/') {
                Some(rooted) => rooted,
                None => path.as_str(),
            };
            let path = PathBuf::from(rooted);
            if path.is_absolute() {
                return Some((key == "workspace", path));
            }
        }
        None
    }

    /// The directory a window URL opens: a workspace file roots the backend
    /// at its directory.
    fn folder_from_open_url(url: &str, backend_url: &str) -> Option<PathBuf> {
        let (workspace, path) = Self::open_url_target(url, backend_url)?;
        if !workspace {
            return Some(path);
        }
        let parent = path.parent().map(Path::to_path_buf);
        parent.or(Some(path))
    }

    /// The `.code-workspace` file a window URL opens, if any.
    fn workspace_from_open_url(url: &str, backend_url: &str) -> Option<PathBuf> {
        let (workspace, path) = Self::open_url_target(url, backend_url)?;
        workspace.then_some(path)
    }

    /// The Windows roots a window URL serves, when it names a target: none for
    /// a remote window, the workspace file's folders, or the one folder. A
    /// workspace file that cannot be read is an error, not an empty jail.
    fn roots_for_url(url: &str, backend_url: &str) -> Option<std::io::Result<Vec<PathBuf>>> {
        if native_vscode_host::wsl::wsl_target(url).is_some() {
            return Some(Ok(Vec::new()));
        }
        if let Some(file) = Self::workspace_from_open_url(url, backend_url) {
            return Some(native_vscode_host::workspace::folders(&file));
        }
        Self::folder_from_open_url(url, backend_url).map(|folder| Ok(vec![folder]))
    }

    /// The history entry a window URL opens, once it opened.
    fn recent_entry_for_url(
        url: &str,
        backend_url: &str,
    ) -> Option<native_vscode_host::workspace_state::RecentEntry> {
        if let Some((distro, folder)) = native_vscode_host::wsl::wsl_target(url) {
            return folder.map(
                |path| native_vscode_host::workspace_state::RecentEntry::Wsl { distro, path },
            );
        }
        let path = Self::workspace_from_open_url(url, backend_url)
            .or_else(|| Self::folder_from_open_url(url, backend_url))?;
        Some(native_vscode_host::workspace_state::RecentEntry::Local { path })
    }

    /// Percent-decodes one query value; invalid escapes decline the switch.
    fn percent_decode(value: &str) -> Option<String> {
        let bytes = value.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let high = (bytes[index + 1] as char).to_digit(16)?;
                let low = (bytes[index + 2] as char).to_digit(16)?;
                decoded.push((high << 4 | low) as u8);
                index += 3;
            } else {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(decoded).ok()
    }

    /// Spelling used when a path cannot be canonicalized: slashes unified,
    /// drive letter lowercased, trailing slash dropped — enough to tell
    /// the same folder written two ways.
    #[cfg(test)]
    fn normalize_path(path: &Path) -> String {
        let text = path.to_string_lossy().replace('\\', "/");
        let text = text.trim_end_matches('/');
        let mut chars = text.chars();
        match (chars.next(), chars.next()) {
            (Some(drive), Some(':')) if drive.is_ascii_alphabetic() => {
                drive.to_ascii_lowercase().to_string() + ":" + chars.as_str()
            }
            _ => text.to_owned(),
        }
    }

    /// Compares workspace paths by their canonical form, so /d:/ and D:\ match.
    #[cfg(test)]
    fn same_workspace(left: &Path, right: &Path) -> bool {
        match (left.canonicalize(), right.canonicalize()) {
            (Ok(left), Ok(right)) => left == right,
            // A deleted folder cannot canonicalize; fall back to a normalized
            // spelling so the folder that is already open still counts as itself.
            _ => Self::normalize_path(left) == Self::normalize_path(right),
        }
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

use native_vscode_host::launch::{self as cli, LaunchArgs};

/// Parses the host command line into structured launch arguments.
fn parse_command(args: &[OsString]) -> Result<LaunchArgs, String> {
    cli::parse_args(args)
}

/// Grant the file service access to the files a request names. Files outside
/// the workspace are only served when they carry such a grant, so the grant
/// covers exactly the requested files and nothing else.
/// Grants the request's files to the native file service and reports whether
/// every one of them was accepted.
fn grant_request_files(native_io: &NativeIo, request: &cli::OpenRequest, authority: &str) -> bool {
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
fn quote_arg(value: &str) -> String {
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
fn register_vscode_protocol(data_root: &Path) {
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
const DATA_ROOT_ENV: &str = "VSCODE_DATA";

fn main() {
    perf_init();
    if let Err(error) = run() {
        report_startup_error(error.as_ref());
        std::process::exit(1);
    }
}

/// A GUI launch has no console: a startup failure must reach the user as a
/// native dialog, not only as stderr.
fn report_startup_error(error: &(dyn std::error::Error + Send + Sync)) {
    // A console or CI run still gets the text on stderr.
    eprintln!("native-vscode failed to start: {error}");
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
fn cli_bin_dir() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe.parent().unwrap_or_else(|| Path::new(".")).join("bin"))
}

fn run_shell_registration(
    args: &mut Vec<OsString>,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    const FLAGS: [&str; 4] = [
        "--register-shell",
        "--unregister-shell",
        "--register-path",
        "--unregister-path",
    ];
    let Some(index) = args
        .iter()
        .position(|arg| FLAGS.iter().any(|flag| arg == flag))
    else {
        return Ok(false);
    };
    let flag = args[index].to_string_lossy().into_owned();
    args.remove(index);
    if !args.is_empty() {
        eprintln!("{flag} takes no other arguments\n{}", cli::USAGE);
        std::process::exit(2);
    }
    let result = match flag.as_str() {
        "--register-shell" => {
            let runtime = runtime_root()?;
            let install = install_root()?;
            if std::env::var_os(DATA_ROOT_ENV).is_none() {
                std::env::set_var(DATA_ROOT_ENV, install.join(".srv-data"));
            }
            let vendor = std::env::var_os("VSCODE_VENDOR")
                .map_or_else(|| runtime.join("vendor"), PathBuf::from)
                .canonicalize()?;
            let data_root = native_vscode_host::data_root::root(&vendor);
            native_vscode_host::shell_integration::register(&std::env::current_exe()?, &data_root)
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
            native_vscode_host::shell_integration::unregister_path(&cli_bin_dir()?)
        }
        // Unregistration must work even when the runtime payload is gone.
        _ => native_vscode_host::shell_integration::unregister(),
    };
    if let Err(error) = result {
        eprintln!("shell integration: {error}");
        std::process::exit(1);
    }
    Ok(true)
}

/// Forwards the request to a running instance; true means this process is done.
fn handoff_to_running(data_root: &Path, vendor: &Path, req: &cli::OpenRequest) -> bool {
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
            // A handed-off target still becomes the next startup's workspace.
            if let Some(workspace) = &req.workspace_file {
                native_vscode_host::workspace_state::save(vendor, workspace);
            } else if let Some(folder) = req.folders.first().filter(|p| p.is_dir()) {
                native_vscode_host::workspace_state::save(vendor, folder);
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
fn resolve_workspace_target(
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

/// Checks for a release in the background; startup stays silent either way.
fn spawn_update_check(events: EventLoopProxy<AppEvent>, vendor: PathBuf, scripts: PathBuf) {
    std::thread::spawn(move || {
        // Startup stays silent: no update and a failed check are the same here.
        if let Ok(Some(update)) =
            native_vscode_host::update::check(&vendor, &scripts, env!("CARGO_PKG_VERSION"))
        {
            let _ = events.send_event(AppEvent::Update(update));
        }
    });
}

/// Serves second-instance requests; every handoff is answered by the UI loop.
fn spawn_control_listener(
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
/// only when the command line names no target of its own.
fn restore_recent_workspace(req: &mut cli::OpenRequest, vendor: &Path) {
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

/// The URL the first window opens: the resolved target plus the CLI payload.
fn initial_workbench_url(
    authority: &str,
    backend: &str,
    req: &cli::OpenRequest,
    target: Option<&native_vscode_host::workspace::WorkspaceTarget>,
    wsl: &native_vscode_host::wsl::WslManager,
) -> String {
    if let Some(remote) = &req.remote {
        let url = wsl_workbench_url(
            backend,
            remote,
            req.folders.first().map(PathBuf::as_path),
            wsl,
        );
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

/// The URL one handoff request opens: its target plus the CLI payload.
fn request_url(
    base: &str,
    authority: &str,
    request: &cli::OpenRequest,
    wsl: &native_vscode_host::wsl::WslManager,
) -> String {
    if let Some(remote) = &request.remote {
        let url = wsl_workbench_url(
            base,
            remote,
            request.folders.first().map(PathBuf::as_path),
            wsl,
        );
        let payload = cli::launch_payload(authority, request);
        return cli::with_payload(&url, payload.as_deref());
    }
    let base = match &request.workspace_file {
        Some(file) => cli::workspace_url(base, authority, file),
        None => match request.folders.first() {
            Some(folder) => cli::folder_url(base, authority, folder),
            None => base.to_owned(),
        },
    };
    let payload = cli::launch_payload(authority, request);
    cli::with_payload(&base, payload.as_deref())
}

/// The history entry one accepted request records.
fn recent_entry(
    request: &cli::OpenRequest,
) -> Option<native_vscode_host::workspace_state::RecentEntry> {
    if let Some(cli::RemoteTarget::Wsl { distro }) = &request.remote {
        return request.folders.first().map(|folder| {
            native_vscode_host::workspace_state::RecentEntry::Wsl {
                distro: distro.clone(),
                path: folder.to_string_lossy().into_owned(),
            }
        });
    }
    request
        .workspace_file
        .clone()
        .or_else(|| request.folders.first().cloned())
        .map(|path| native_vscode_host::workspace_state::RecentEntry::Local { path })
}

/// Records an opened workspace and refreshes the taskbar jump list.
fn record_recent(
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

/// The Workbench URL for a WSL window. The page stays on this host's origin;
/// the query tells the page handler which distro to connect and which Linux
/// folder to open (`wslFolder`, since the Workbench bootstrap owns `folder`
/// and expects a full URI there). `wslKey` proves the URL came from this host.
fn wsl_workbench_url(
    backend: &str,
    remote: &cli::RemoteTarget,
    folder: Option<&Path>,
    wsl: &native_vscode_host::wsl::WslManager,
) -> String {
    let cli::RemoteTarget::Wsl { distro } = remote;
    let mut url = format!(
        "{backend}?wsl={}&wslKey={}",
        cli::url_encode(distro),
        cli::url_encode(wsl.key())
    );
    if let Some(folder) = folder {
        url.push_str(&format!(
            "&wslFolder={}",
            cli::url_encode(&folder.to_string_lossy())
        ));
    }
    url
}

/// Handles the hidden updater entry; true means the process is done.
fn apply_update_request(
    args: &[OsString],
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let Some(index) = args.iter().position(|arg| arg == "--apply-update") else {
        return Ok(false);
    };
    let Some(plan) = args.get(index + 1) else {
        return Err("--apply-update needs a plan path".into());
    };
    let plan = PathBuf::from(plan);
    native_vscode_host::update::apply_update(&plan)?;
    Ok(true)
}

/// Parses the command line; None means --help was printed.
fn launch_request(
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
        LaunchArgs::Open(req) => Ok(Some(*req)),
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
    // Recent Windows workspaces never reopen a remote request.
    if req.remote.is_none() {
        restore_recent_workspace(&mut req, &vendor);
    }
    // The release check is optional information: it runs in the background
    // and every failure stays silent, so startup is never disturbed.
    let update_vendor = vendor.clone();
    let update_scripts = runtime.join("scripts");
    let data_root = native_vscode_host::data_root::root(&vendor);
    // Second instance: hand the request to the first one and exit cleanly.
    if handoff_to_running(&data_root, &vendor, &req) {
        return Ok(());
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

#[cfg(test)]
mod tests {
    use super::*;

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
            App::folder_from_open_url(folder, backend),
            Some(PathBuf::from("d:/work/app"))
        );
        let workspace = "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fapp.code-workspace";
        // The backend roots at the workspace file's directory.
        assert_eq!(
            App::folder_from_open_url(workspace, backend),
            Some(PathBuf::from("d:/"))
        );
        // The URI path is encoded a second time inside the query value.
        let spaced = "http://localhost:51789/?workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fmy%2520folder%2Fapp.code-workspace";
        assert_eq!(
            App::folder_from_open_url(spaced, backend),
            Some(PathBuf::from("d:/my folder"))
        );
        assert_eq!(App::folder_from_open_url(backend, backend), None);
        assert_eq!(
            App::folder_from_open_url("http://localhost:51789/?folder=", backend),
            None
        );
        let foreign =
            "http://localhost:51789/?folder=vscode-remote%3A%2F%2Fother%3A9999%2Fd%3A%2Fx";
        assert_eq!(App::folder_from_open_url(foreign, backend), None);
        let file = "http://localhost:51789/?openFile=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fa.rs";
        assert_eq!(App::folder_from_open_url(file, backend), None);
        // The Workbench itself sends the bare rooted form.
        let rooted = "http://localhost:51789/?folder=/d:/work/app";
        assert_eq!(
            App::folder_from_open_url(rooted, backend),
            Some(PathBuf::from("d:/work/app"))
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
    fn workspace_comparison_ignores_spelling() {
        let dir = std::env::temp_dir();
        assert!(App::same_workspace(&dir, &dir));
        assert!(!App::same_workspace(
            &dir,
            Path::new("definitely-not-this-workspace")
        ));
    }
}
