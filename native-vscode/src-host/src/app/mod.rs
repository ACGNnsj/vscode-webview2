//! Native Workbench host: application state, window types and event
//! plumbing. `App` owns the pages; its methods are split across the sibling
//! submodules (window, handoff, update_flow, workers, cli_setup), each in its
//! own `impl App` block.

use native_vscode_host::{
    desktop::Desktop,
    launch::{self as cli},
    native_io::{LargeRead, NativeIo, Registration},
    session_state,
    update::Update,
    window_state::{self, WindowState},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use winit::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event_loop::{ActiveEventLoop, EventLoopProxy},
    window::{ResizeDirection, Window, WindowId},
};
use wry::WebView;

pub(crate) mod cli_setup;
pub(crate) mod handoff;
pub(crate) mod update_flow;
pub(crate) mod window;
pub(crate) mod workers;

#[allow(unused_imports)]
pub(crate) use handoff::request_url;
#[allow(unused_imports)]
pub(crate) use window::{
    allow_auxiliary_popup, session_target_from_url, sort_session_windows, window_message,
};
// Re-exports the test module reaches through `crate::app::*`.
#[allow(unused_imports)]
pub(crate) use cli_setup::{grant_request_files, parse_command, quote_arg};
#[allow(unused_imports)]
pub(crate) use handoff::recent_entry;
/// Logical size for the initial window: 80% of the screen width and 85% of its
/// height, clamped so the Workbench stays readable on small screens and sane on large ones.
pub(crate) fn initial_window_size(screen: PhysicalSize<u32>, scale: f64) -> LogicalSize<u32> {
    let width = (screen.width as f64 / scale * 0.8).clamp(960.0, 1920.0) as u32;
    let height = (screen.height as f64 / scale * 0.85).clamp(640.0, 1200.0) as u32;
    LogicalSize::new(width, height)
}
/// Places the Workbench window centered on the primary monitor at a readable size.
/// Without this winit opens a 400x300 stamp in the corner, which reads as broken.
pub(crate) fn initial_window(
    event_loop: &ActiveEventLoop,
) -> (LogicalSize<u32>, PhysicalPosition<i32>) {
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
/// Sanitizes one saved (or absent) window geometry against the connected
/// monitors, so session restore and single-window startup share the same
/// clamp, and returns the full state so a new window can still cascade it
/// before winit geometry is derived. A stale position from an unplugged
/// screen is recentered instead of opening an unreachable window.
pub(crate) fn resolve_window_state(
    event_loop: &ActiveEventLoop,
    saved: Option<WindowState>,
) -> WindowState {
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
        theme_background: None,
        theme_is_dark: None,
    };
    window_state::sanitize(saved, &monitors, fallback)
}
/// One window to open on cold start, with its restored geometry when known.
#[derive(Clone, Debug)]
pub(crate) struct InitialWindow {
    pub(crate) url: String,
    pub(crate) geometry: Option<WindowState>,
}
/// The last normal geometry, updated on resize/move while the window is not maximized.
#[derive(Clone, Copy)]
pub(crate) struct WindowGeometry {
    pub(crate) size: PhysicalSize<u32>,
    pub(crate) position: PhysicalPosition<i32>,
}
/// One native window and the WebView2 that renders the Workbench inside it.
pub(crate) struct Page {
    pub(crate) window: Window,
    pub(crate) webview: WebView,
    pub(crate) native_io: Registration,
    /// This window's file service: its own roots, watches and read sessions.
    pub(crate) service: NativeIo,
    /// The URL the host last pointed this window at: a navigation to it is a
    /// reload, not a workspace switch to intercept again.
    pub(crate) current_url: std::sync::Arc<std::sync::Mutex<String>>,
    /// Remote target this window was created for; its initialization script
    /// bakes in that target's connection token.
    pub(crate) remote: Option<cli::RemoteTarget>,
    pub(crate) closing: bool,
    pub(crate) maximized: bool,
    pub(crate) geometry: WindowGeometry,
    pub(crate) memory_policy: native_vscode_host::memory_policy::WindowMemoryPolicy,
    pub(crate) first_frame_reveal: window_state::FirstFrameReveal,
    pub(crate) theme_background: Option<[u8; 3]>,
    pub(crate) theme_is_dark: Option<bool>,
    pub(crate) dpi_sync: native_vscode_host::dwm_appearance::DpiSyncState,
    pub(crate) crash_recovery: native_vscode_host::crash_recovery::CrashRecoveryPolicy,
}
pub(crate) enum Chrome {
    Ready,
    Minimize,
    ToggleMaximize,
    Close,
    Drag,
    Resize(ResizeDirection),
}
pub(crate) enum AppEvent {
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
    /// A Dev Container build/start/hook stage update for the window.
    DevContainerProgress(WindowId, String),
    /// A live stdout/stderr log line from Dev Container build/startup/hooks.
    DevContainerLog(WindowId, String),
    /// Registers a Dev Container's `shutdownAction` target once ready.
    RegisterDevContainerShutdown(
        String,
        Option<native_vscode_host::devcontainer::ShutdownTarget>,
    ),
    /// A recent entry or CLI open named a folder that is no longer on disk.
    MissingFolder(PathBuf),
    Chrome(WindowId, Chrome),
    Update(Update),
    /// The page asked for an update action: "download", "check", "apply",
    /// "restart" or "apply-on-exit".
    UpdateRequest(String),
    /// The downloaded update finished staging, or failed with a reason.
    UpdateStaged(Result<PathBuf, String>),
    /// The downloaded update finished staging for silent apply on exit.
    UpdateStagedOnExit(Result<PathBuf, String>),
    PageReady(WindowId),
    /// A WebView2 child or browser process failed for this window.
    ProcessFailed(
        WindowId,
        native_vscode_host::crash_recovery::ProcessFailureKind,
    ),
    /// Bounded fallback that ends the restore quiet period if a page stalls.
    RestoreSettled,
}
pub(crate) struct App {
    pub(crate) pages: HashMap<WindowId, Page>,
    pub(crate) backend: Desktop,
    pub(crate) vendor: PathBuf,
    pub(crate) install: PathBuf,
    /// Blocked `--wait` launchers, keyed by the marker in the opened URL.
    /// Each carries the success flag and the acknowledgement of its answer.
    pub(crate) waiters:
        HashMap<String, std::sync::mpsc::Sender<(bool, std::sync::mpsc::Sender<()>)>>,
    /// Which window carries each wait marker, so closing it releases them.
    pub(crate) wait_windows: HashMap<String, WindowId>,
    /// The window the last `open`/`open_with` used.
    pub(crate) last_opened_window: Option<WindowId>,
    pub(crate) events: EventLoopProxy<AppEvent>,
    pub(crate) initial_windows: Vec<InitialWindow>,
    /// Suppresses per-window snapshot writes during the synchronous restore loop.
    pub(crate) restoring_session: bool,
    /// Number of restored pages still awaiting PageReady before focus is trusted.
    pub(crate) restore_ready_remaining: usize,
    /// Geometry changed since the last session snapshot; saved on blur.
    pub(crate) geometry_dirty: bool,
    /// Last session snapshot write failed; retried at restore settlement.
    pub(crate) session_save_failed: bool,
    pub(crate) active_window: Option<WindowId>,
    pub(crate) update: Option<Update>,
    pub(crate) update_pending: bool,
    pub(crate) update_file: String,
    pub(crate) update_busy: bool,
    pub(crate) update_apply_busy: bool,
    /// A staged update whose windows are closing; the updater starts on exit.
    pub(crate) pending_apply: Option<PathBuf>,
    /// A staged update scheduled to run silently when the last window exits.
    pub(crate) apply_on_exit_plan: Option<PathBuf>,
    pub(crate) update_state: PathBuf,
    pub(crate) update_vendor: PathBuf,
    pub(crate) update_scripts: PathBuf,
    pub(crate) monitors: Vec<window_state::Rect>,
    /// Tracks `shutdownAction` targets for active Dev Container windows.
    pub(crate) devcontainer_shutdowns: native_vscode_host::devcontainer::ShutdownRegistry,
    /// Windows currently running a Dev Container build/startup operation.
    pub(crate) devcontainer_busy: HashSet<WindowId>,
}
