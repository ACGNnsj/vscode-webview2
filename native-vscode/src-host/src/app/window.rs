//! Window creation, chrome sync, resize/move and close. `open_new` builds the
//! WebView2 page; `sync_chrome` and the geometry handlers keep the native
//! window and the Workbench's CSS state in step.

use super::workers::queue_roots_update;
use super::*;
use native_vscode_host::desktop::perf_mark;
use winit::{
    event_loop::ActiveEventLoop,
    window::{ResizeDirection, Window, WindowId},
};
use wry::{
    NewWindowResponse, PageLoadEvent, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

/// Logical-pixel diagonal offset for each cascaded new window: 28px at 100%
/// scaling, 42px at 150%, enough to expose the title bar of the window below.
const CASCADE_STEP_LOGICAL: f64 = 28.0;

/// Scale factor of the monitor that owns `(x, y)`, falling back to the
/// primary monitor and then 1.0 when no connected monitor reports that point.
fn monitor_scale_at(event_loop: &ActiveEventLoop, x: i32, y: i32) -> f64 {
    for monitor in event_loop.available_monitors() {
        let origin = monitor.position();
        let size = monitor.size();
        if x >= origin.x
            && x < origin.x.saturating_add(size.width as i32)
            && y >= origin.y
            && y < origin.y.saturating_add(size.height as i32)
        {
            return monitor.scale_factor();
        }
    }
    event_loop
        .primary_monitor()
        .map(|monitor| monitor.scale_factor())
        .unwrap_or(1.0)
}

impl App {
    pub(crate) fn sync_chrome(&mut self, id: WindowId, force: bool) {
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
                crate::host_log!("ERROR", "update native window controls: {error}");
            }
        }
    }
    pub(crate) fn refresh_monitors(&mut self, event_loop: &ActiveEventLoop) {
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
    pub(crate) fn on_chrome(&mut self, id: WindowId, command: Chrome) {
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
            crate::host_log!("ERROR", "move or resize native window: {error}");
        }
    }
    pub(crate) fn set_taskbar_progress(
        &self,
        id: WindowId,
        progress: native_vscode_host::taskbar::TaskbarProgress,
    ) {
        #[cfg(windows)]
        if let Some(page) = self.pages.get(&id) {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = page.window.window_handle() {
                if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                    native_vscode_host::taskbar::set_window_progress(win32.hwnd.get(), progress);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = (id, progress);
    }
    pub(crate) fn set_taskbar_overlay(
        &self,
        id: WindowId,
        overlay: native_vscode_host::taskbar::TaskbarOverlay,
    ) {
        #[cfg(windows)]
        if let Some(page) = self.pages.get(&id) {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = page.window.window_handle() {
                if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                    native_vscode_host::taskbar::set_overlay_icon(win32.hwnd.get(), overlay);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = (id, overlay);
    }
    pub(crate) fn sync_taskbar_progress(&self, id: WindowId) {
        let busy =
            self.update_busy || self.update_apply_busy || self.devcontainer_busy.contains(&id);
        let is_remote = self
            .pages
            .get(&id)
            .is_some_and(|page| page.remote.is_some());
        let progress = if busy {
            native_vscode_host::taskbar::TaskbarProgress::Indeterminate
        } else {
            native_vscode_host::taskbar::TaskbarProgress::None
        };
        self.set_taskbar_progress(id, progress);
        let overlay =
            native_vscode_host::taskbar::TaskbarOverlay::from_state(false, busy, is_remote);
        self.set_taskbar_overlay(id, overlay);
    }
    pub(crate) fn sync_all_taskbar_progress(&self) {
        for id in self.pages.keys().copied() {
            self.sync_taskbar_progress(id);
        }
    }
    pub(crate) fn apply_window_appearance(
        window: &Window,
        spec: native_vscode_host::dwm_appearance::DwmAppearanceSpec,
    ) {
        #[cfg(windows)]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = window.window_handle() {
                if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                    native_vscode_host::dwm_appearance::apply_window_appearance(
                        win32.hwnd.get(),
                        spec,
                    );
                }
            }
        }
        #[cfg(not(windows))]
        let _ = (window, spec);
    }
    pub(crate) fn on_scale_factor_changed(&mut self, id: WindowId, scale_factor: f64) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let inner = page.window.inner_size();
        let Some(update) = page
            .dpi_sync
            .on_scale_factor_changed(scale_factor, (inner.width, inner.height))
        else {
            return;
        };
        let bounds = wry::Rect {
            position: wry::dpi::Position::Physical(wry::dpi::PhysicalPosition::new(0, 0)),
            size: wry::dpi::Size::Physical(wry::dpi::PhysicalSize::new(
                update.physical_size.0,
                update.physical_size.1,
            )),
        };
        if let Err(error) = page.webview.set_bounds(bounds) {
            crate::host_log!("WARN", "sync WebView2 bounds on DPI change: {error}");
        }
        crate::host_log!(
            "INFO",
            "DPI changed: scale={} physical={}x{} logical={}x{}",
            update.scale_factor,
            update.physical_size.0,
            update.physical_size.1,
            update.logical_size.0,
            update.logical_size.1
        );
    }
    pub(crate) fn apply_memory_level(
        &self,
        id: WindowId,
        level: native_vscode_host::memory_policy::MemoryUsageLevel,
    ) {
        #[cfg(windows)]
        if let Some(page) = self.pages.get(&id) {
            let low = level == native_vscode_host::memory_policy::MemoryUsageLevel::Low;
            if let Err(error) =
                native_vscode_host::native_io::set_memory_usage_target_level(&page.webview, low)
            {
                crate::host_log!("WARN", "set WebView2 memory target level: {error}");
            }
        }
        #[cfg(not(windows))]
        let _ = (id, level);
    }
    pub(crate) fn poll_memory_policies(&mut self) {
        let now = std::time::Instant::now();
        let transitions: Vec<(
            WindowId,
            native_vscode_host::memory_policy::MemoryUsageLevel,
        )> = self
            .pages
            .iter_mut()
            .filter_map(|(&id, page)| page.memory_policy.poll(now).map(|level| (id, level)))
            .collect();
        for (id, level) in transitions {
            self.apply_memory_level(id, level);
        }
    }
    pub(crate) fn next_memory_poll_deadline(&self) -> Option<std::time::Instant> {
        self.pages
            .values()
            .filter_map(|page| page.memory_policy.next_transition_at())
            .min()
    }
    pub(crate) fn reveal_window_ready(&mut self, id: WindowId) {
        let revealed = self
            .pages
            .get_mut(&id)
            .is_some_and(|page| page.first_frame_reveal.mark_ready());
        if revealed {
            if let Some(page) = self.pages.get(&id) {
                page.window.set_visible(true);
            }
            self.sync_taskbar_progress(id);
        }
    }
    pub(crate) fn poll_first_frame_reveals(&mut self) {
        let now = std::time::Instant::now();
        let revealed: Vec<WindowId> = self
            .pages
            .iter_mut()
            .filter_map(|(&id, page)| {
                if page.first_frame_reveal.poll(now) {
                    page.window.set_visible(true);
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in revealed {
            self.sync_taskbar_progress(id);
        }
    }
    pub(crate) fn next_poll_deadline(&self) -> Option<std::time::Instant> {
        let reveal_deadline = self
            .pages
            .values()
            .filter_map(|page| page.first_frame_reveal.deadline())
            .min();
        match (self.next_memory_poll_deadline(), reveal_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
    pub(crate) fn on_process_failed(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        kind: native_vscode_host::crash_recovery::ProcessFailureKind,
    ) {
        use native_vscode_host::crash_recovery::RecoveryAction;
        let Some((action, closing, url, geometry)) = self.pages.get_mut(&id).map(|page| {
            let action = page
                .crash_recovery
                .record_failure(kind, std::time::Instant::now());
            let url = page
                .current_url
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let geometry = window_state::WindowState {
                width: page.geometry.size.width,
                height: page.geometry.size.height,
                x: page.geometry.position.x,
                y: page.geometry.position.y,
                maximized: page.window.is_maximized(),
                theme_background: page.theme_background,
                theme_is_dark: page.theme_is_dark,
            };
            (action, page.closing, url, geometry)
        }) else {
            return;
        };
        if closing {
            return;
        }
        match action {
            RecoveryAction::LogSilently => {
                crate::host_log!(
                    "INFO",
                    "WebView2 process event ({}): logged silently",
                    kind.label()
                );
            }
            RecoveryAction::WarnUnresponsive => {
                crate::host_log!(
                    "WARN",
                    "WebView2 process ({}) exceeded unresponsive threshold; degrading safely",
                    kind.label()
                );
            }
            RecoveryAction::CircuitOpen => {
                crate::host_log!(
                    "ERROR",
                    "WebView2 recovery circuit open ({}): skipping auto-recovery",
                    kind.label()
                );
                self.set_taskbar_progress(
                    id,
                    native_vscode_host::taskbar::TaskbarProgress::Error(1, 1),
                );
                self.set_taskbar_overlay(id, native_vscode_host::taskbar::TaskbarOverlay::Error);
            }
            RecoveryAction::ReloadWebView => {
                crate::host_log!(
                    "WARN",
                    "WebView2 process ({}): reloading webview",
                    kind.label()
                );
                if let Some(page) = self.pages.get(&id) {
                    if let Err(error) = page.webview.reload() {
                        crate::host_log!("ERROR", "reload WebView2 after crash: {error}");
                    }
                }
            }
            RecoveryAction::RecreateWebView => {
                crate::host_log!(
                    "ERROR",
                    "WebView2 process ({}): recreating window session",
                    kind.label()
                );
                let saved_active = self.active_window == Some(id);
                let Some(old_page) = self.pages.remove(&id) else {
                    return;
                };
                if self.open_new_with_geometry(event_loop, &url, Some(geometry)) {
                    if let Some(new_id) = self.last_opened_window {
                        if let Some(new_page) = self.pages.get_mut(&new_id) {
                            new_page.crash_recovery = old_page.crash_recovery;
                        }
                        for waiter_window in self.wait_windows.values_mut() {
                            if *waiter_window == id {
                                *waiter_window = new_id;
                            }
                        }
                        if saved_active {
                            self.active_window = Some(new_id);
                        }
                    }
                    self.save_session();
                } else {
                    crate::host_log!(
                        "ERROR",
                        "failed to recreate WebView2 window for {}; falling back to reload",
                        native_vscode_host::host_log::loggable_url(&url)
                    );
                    if let Err(error) = old_page.webview.reload() {
                        crate::host_log!("ERROR", "fallback reload WebView2 after crash: {error}");
                    }
                    self.pages.insert(id, old_page);
                }
            }
        }
    }
    pub(crate) fn on_closed_page(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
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
                    theme_background: page.theme_background,
                    theme_is_dark: page.theme_is_dark,
                },
            );
        }
        if self.pending_apply.is_none() {
            // A close is always an explicit user action; end the synthetic
            // focus quiet period so the resulting snapshot is persisted.
            self.restoring_session = false;
            self.restore_ready_remaining = 0;
            // Pick the successor before snapshotting when other windows
            // remain, so a saved window is marked active rather than the one
            // being closed. For the final window keep active=true in the
            // snapshot so it is focused again on the next cold start.
            if self.active_window == Some(id) && self.pages.len() > 1 {
                let next_active = self
                    .last_opened_window
                    .filter(|window| *window != id && self.pages.contains_key(window))
                    .or_else(|| self.pages.keys().copied().find(|window| *window != id));
                self.active_window = next_active;
                if self.last_opened_window == Some(id) {
                    self.last_opened_window = next_active;
                }
            }
            if self.pages.len() == 1 {
                // Keep the last window in the snapshot before removing it; an
                // empty snapshot would reopen nothing on the next cold start.
                self.save_session();
            }
        }
        self.devcontainer_busy.remove(&id);
        let closed_remote = self.pages.remove(&id).and_then(|page| page.remote);
        if let Some(cli::RemoteTarget::Container { container }) = closed_remote {
            let remaining: Vec<&str> = self
                .pages
                .values()
                .filter_map(|page| match page.remote.as_ref() {
                    Some(cli::RemoteTarget::Container { container }) => Some(container.as_str()),
                    _ => None,
                })
                .collect();
            if let Some(target) = self
                .devcontainer_shutdowns
                .release_if_unused(&container, &remaining)
            {
                if self.pages.is_empty() {
                    native_vscode_host::devcontainer::spawn_detached_shutdown(&target);
                } else {
                    let remaining_owned: Vec<String> =
                        remaining.iter().map(|s| (*s).to_owned()).collect();
                    drop(self.backend.runtime.spawn(
                        native_vscode_host::devcontainer::execute_shutdown(target, remaining_owned),
                    ));
                }
            }
        }
        if self.pending_apply.is_none() && !self.pages.is_empty() {
            // Explicitly closing one of several windows drops it from the
            // snapshot, matching the desktop VS Code behavior.
            self.save_session();
        }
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
        if self.pages.is_empty() {
            event_loop.exit();
        }
    }
    pub(crate) fn on_restore_ready(&mut self) {
        if self.restoring_session {
            self.restore_ready_remaining = self.restore_ready_remaining.saturating_sub(1);
            if self.restore_ready_remaining == 0 {
                self.restoring_session = false;
                self.save_session();
            }
        }
    }
    pub(crate) fn on_restore_settled(&mut self) {
        if !self.restoring_session && !self.session_save_failed {
            return;
        }
        // Bounded fallback for a restored page that never reports PageReady,
        // or a retry of a session save that failed before settlement.
        self.restoring_session = false;
        self.restore_ready_remaining = 0;
        self.save_session();
    }
    pub(crate) fn on_close_cancelled(&mut self, id: WindowId) {
        if let Some(page) = self.pages.get_mut(&id) {
            // The vetoed navigation is gone; a confirmed close starts over.
            page.closing = false;
        }
        // The user kept a window (unsaved files): do not update behind it.
        // If an update freeze was active, persist the remaining windows now
        // instead of leaving the closed one in the frozen snapshot.
        if self.pending_apply.take().is_some() {
            self.save_session();
        }
    }
    pub(crate) fn open(&mut self, event_loop: &ActiveEventLoop, url: &str) -> bool {
        self.open_with(event_loop, url, true)
    }
    /// Reports whether a window now shows the URL; a false return leaves every
    /// existing window untouched, so callers can bail out instead of closing them.
    pub(crate) fn open_with(
        &mut self,
        event_loop: &ActiveEventLoop,
        url: &str,
        new_window: bool,
    ) -> bool {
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
    /// Places a newly created window relative to the live ones. Restored
    /// windows keep their saved geometry (they carry `Some(geometry)` and
    /// never reach this path), as do maximized windows and the first window;
    /// any other new window is offset when it would otherwise land on an
    /// existing window's origin. A window opened by another process while a
    /// restore is still settling counts as new and cascades normally.
    /// Cascades a brand-new window diagonally away from the live ones.
    /// Monitors are refreshed first: `self.monitors` is only updated on
    /// `resumed()` and `WindowEvent::Resized`, so right after a hot-plug
    /// (or unplug) it can be stale, and a window `resolve_window_state`
    /// just placed on a newly connected monitor would find that monitor
    /// missing from the stale list and skip the cascade entirely.
    /// `monitor_scale_at` reads the event loop live, so refreshing here
    /// keeps both the scale and the cascade bounds on the same monitor set.
    fn cascade_new_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: window_state::WindowState,
    ) -> window_state::WindowState {
        if state.maximized || self.pages.is_empty() {
            return state;
        }
        self.refresh_monitors(event_loop);
        let existing: Vec<(i32, i32)> = self
            .pages
            .values()
            .filter(|page| !page.window.is_maximized() && page.window.is_minimized() != Some(true))
            .map(|page| (page.geometry.position.x, page.geometry.position.y))
            .collect();
        let scale = monitor_scale_at(event_loop, state.x, state.y);
        let step = (CASCADE_STEP_LOGICAL * scale).round() as i32;
        window_state::cascade(state, &existing, &self.monitors, step)
    }
    pub(crate) fn open_new(&mut self, event_loop: &ActiveEventLoop, url: &str) -> bool {
        self.open_new_with_geometry(event_loop, url, None)
    }
    pub(crate) fn open_new_with_geometry(
        &mut self,
        event_loop: &ActiveEventLoop,
        url: &str,
        saved_geometry: Option<window_state::WindowState>,
    ) -> bool {
        if !url.starts_with(&self.backend.url) {
            crate::host_log!(
                "WARN",
                "ignore new window request outside the Workbench: {}",
                native_vscode_host::host_log::loggable_url(url)
            );
            return false;
        }
        // ponytail: flat window cap; the Workbench itself only opens a handful.
        if self.pages.len() >= native_vscode_host::bridge::MAX_WINDOWS {
            crate::host_log!("WARN", "ignore new window request: window limit reached");
            return false;
        }
        let mut state = match saved_geometry {
            Some(geometry) => resolve_window_state(event_loop, Some(geometry)),
            None => {
                // No geometry of its own: start from the shared last-normal
                // geometry, then offset it off any window already sitting there.
                let state =
                    resolve_window_state(event_loop, window_state::load(&self.backend.data_root));
                self.cascade_new_window(event_loop, state)
            }
        };
        if state.theme_background.is_none() || state.theme_is_dark.is_none() {
            if let Some(saved) = window_state::load(&self.backend.data_root) {
                state.theme_background = state.theme_background.or(saved.theme_background);
                state.theme_is_dark = state.theme_is_dark.or(saved.theme_is_dark);
            }
        }
        let (theme_bg, theme_is_dark) = window_state::resolve_theme(Some(&state));
        let (size, position, maximized) = (
            PhysicalSize::new(state.width, state.height),
            PhysicalPosition::new(state.x, state.y),
            state.maximized,
        );
        let window = match event_loop.create_window(
            Window::default_attributes()
                .with_title("native-vscode")
                .with_decorations(false)
                .with_inner_size(size)
                .with_position(position)
                .with_visible(false),
        ) {
            Ok(window) => window,
            Err(error) => {
                crate::host_log!("ERROR", "create native window: {error}");
                return false;
            }
        };
        let id = window.id();
        // Capture the normal rectangle before maximizing; winit reports the maximized
        // rectangle through inner_size() once the state change settles.
        let geometry = WindowGeometry {
            size: window.inner_size(),
            position: window.outer_position().unwrap_or(position),
        };
        let dpi_sync = native_vscode_host::dwm_appearance::DpiSyncState::new(
            window.scale_factor(),
            (geometry.size.width, geometry.size.height),
        );
        Self::apply_window_appearance(
            &window,
            native_vscode_host::dwm_appearance::DwmAppearanceSpec::for_theme(theme_is_dark),
        );
        window.set_maximized(maximized);
        let events = self.events.clone();
        let ipc_events = self.events.clone();
        let source: wry::http::Uri = match self.backend.url.parse() {
            Ok(source) => source,
            Err(error) => {
                crate::host_log!("ERROR", "Workbench URL: {error}");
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
            crate::host_log!("ERROR", "create WebView2 profile {profile:?}: {error}");
            return false;
        }
        let mut context = wry::WebContext::new(Some(profile));
        // A remote window must sign with its Linux server's token, not this
        // host's; the page origin is the same either way.
        // Match remote_override's Docker-first, then SSH, then WSL order: a URL
        // carrying multiple remote schemes loads the highest-precedence one, so
        // its token and page record must match.
        let (native_token, remote_page) =
            if let Some((container, _)) = native_vscode_host::docker::container_target(url) {
                (
                    self.backend.docker.token_for(&container),
                    Some(cli::RemoteTarget::Container { container }),
                )
            } else if let Some((host, _)) = native_vscode_host::ssh::ssh_target(url) {
                (
                    self.backend.ssh.token_for(&host),
                    Some(cli::RemoteTarget::Ssh { host }),
                )
            } else if let Some((distro, _)) = native_vscode_host::wsl::wsl_target(url) {
                (
                    self.backend.wsl.token_for(&distro),
                    Some(cli::RemoteTarget::Wsl { distro }),
                )
            } else {
                (self.backend.connection_token.to_string(), None)
            };
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_url(url)
            .with_background_color((theme_bg[0], theme_bg[1], theme_bg[2], 255))
            .with_devtools(true)
            .with_initialization_script(format!(
                "if(location.origin==={origin:?})globalThis.__nativeConnectionToken='{native_token}';"
            ))
            .with_initialization_script(
                include_str!("../../../scripts/window-chrome.js")
                    .replace("__WORKBENCH_ORIGIN__", origin),
            )
            .with_navigation_handler(move |target| {
                // The Workbench switches folders by navigating this window to
                // `?folder=...`, which never reaches window.open; take it over
                // here and reload the window with the new target's own roots.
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
                            crate::host_log!("ERROR", "open-external rejected: {error}");
                        }
                        return false;
                    }
                    // Closing a page navigates it to about:blank. Every other
                    // foreign target (file:, data:, ...) must stay out.
                    return target == "about:blank";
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
                        Ok(()) => crate::host_log!(
                            "INFO",
                            "open-external: {}",
                            native_vscode_host::host_log::loggable_url(target)
                        ),
                        Err(error) => crate::host_log!("ERROR", "open-external rejected: {error}"),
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
                crate::host_log!("ERROR", "read window workspace: {error}");
                return false;
            }
            None => Vec::new(),
        };
        let service = match self.backend.native_io.window(roots) {
            Ok(service) => service,
            Err(error) => {
                crate::host_log!("ERROR", "native file service: {error}");
                return false;
            }
        };
        let webview = match service.register(builder).build(&window) {
            Ok(webview) => webview,
            Err(error) => {
                crate::host_log!("ERROR", "create WebView2: {error}");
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
            crate::host_log!("ERROR", "answer WebView2 permission requests: {error}");
        }
        if let Err(error) = native_vscode_host::native_io::disable_browser_accelerators(&webview)
            .and_then(|()| native_vscode_host::native_io::enable_non_client_region(&webview))
        {
            crate::host_log!("ERROR", "configure WebView2: {error}");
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
                crate::host_log!("ERROR", "watch Workbench navigation: {error}");
            }
        }
        {
            let events = self.events.clone();
            if let Err(error) =
                native_vscode_host::native_io::watch_process_failed(&webview, move |label| {
                    let kind =
                        native_vscode_host::crash_recovery::ProcessFailureKind::from_label(label);
                    let _ = events.send_event(AppEvent::ProcessFailed(id, kind));
                })
            {
                crate::host_log!("ERROR", "watch WebView2 process failures: {error}");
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
                        crate::host_log!("ERROR", "queue native file dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) =
                        events.send_event(AppEvent::OpenFolder(id, request, options))
                    {
                        crate::host_log!("ERROR", "queue native folder dialog: {error}");
                    }
                }
            },
            {
                let events = self.events.clone();
                move |request, options| {
                    if let Err(error) = events.send_event(AppEvent::Secret(id, request, options)) {
                        crate::host_log!("ERROR", "queue secret request: {error}");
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
                        crate::host_log!("ERROR", "queue native save dialog: {error}");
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
                crate::host_log!("ERROR", "attach native I/O: {error}");
                return false;
            }
        };
        self.active_window = Some(id);
        self.last_opened_window = Some(id);
        self.pages.insert(
            id,
            Page {
                window,
                webview,
                native_io,
                service,
                current_url,
                remote: remote_page,
                closing: false,
                maximized: false,
                geometry,
                memory_policy: native_vscode_host::memory_policy::WindowMemoryPolicy::default(),
                first_frame_reveal: window_state::FirstFrameReveal::new(
                    std::time::Instant::now(),
                    window_state::DEFAULT_REVEAL_TIMEOUT,
                ),
                theme_background: state.theme_background,
                theme_is_dark: state.theme_is_dark,
                dpi_sync,
                crash_recovery: native_vscode_host::crash_recovery::CrashRecoveryPolicy::default(),
            },
        );
        // A release check that finished before this window opened still counts.
        if let Some(update) = &self.update {
            self.hint_update(id, update);
        }
        self.sync_taskbar_progress(id);
        if !self.restoring_session {
            self.save_session();
        }
        true
    }
    /// What workspace this window's URL was showing, for the session snapshot.
    pub(crate) fn session_target_for_url(&self, url: &str) -> session_state::SessionTarget {
        session_target_from_url(url, &self.backend.url)
    }
    /// Persists the live window list, with the active window last so it sits on
    /// top when restored in order.
    pub(crate) fn save_session(&mut self) {
        if self.restoring_session || self.pending_apply.is_some() {
            return;
        }
        let mut windows: Vec<session_state::SessionWindow> = self
            .pages
            .iter()
            .map(|(id, page)| session_state::SessionWindow {
                target: self.session_target_for_url(
                    &page
                        .current_url
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()),
                ),
                geometry: window_state::WindowState {
                    width: page.geometry.size.width,
                    height: page.geometry.size.height,
                    x: page.geometry.position.x,
                    y: page.geometry.position.y,
                    maximized: page.window.is_maximized(),
                    theme_background: page.theme_background,
                    theme_is_dark: page.theme_is_dark,
                },
                active: self.active_window == Some(*id),
            })
            .collect();
        sort_session_windows(&mut windows);
        self.session_save_failed = !session_state::save(&self.vendor, &windows);
        self.geometry_dirty = self.session_save_failed;
    }
    /// Shows the native folder picker for one window and answers the page.
    /// The picked folder is authorized in that window's file service. The
    /// dialog only picks: the window keeps its fixed origin so the Workbench
    /// retains its localStorage profiles, and the open request that follows
    /// carries the folder.
    pub(crate) fn open_folder(&self, id: WindowId, request: &str, options: &serde_json::Value) {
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
                crate::host_log!("ERROR", "native folder dialog: {error}");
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
        // the folder, and only that open request switches the window's
        // workspace, so extension pickers and Add Folder never do.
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
    pub(crate) fn close(&mut self, id: WindowId) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        // Let WebView2 run the Workbench beforeunload handlers and honor a veto.
        // A veto cancels the navigation, so a later close request retries here.
        page.closing = true;
        if let Err(error) = page.webview.load_url("about:blank") {
            page.closing = false;
            crate::host_log!("ERROR", "close Workbench: {error}");
        }
    }
}
/// Classifies a Workbench URL into a persistable session target.
pub(crate) fn session_target_from_url(
    url: &str,
    backend_url: &str,
) -> session_state::SessionTarget {
    if let Some(query) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    {
        if let Ok(Some(target)) = native_vscode_host::docker::container_query_full(query) {
            return session_state::SessionTarget::Container {
                container: target.container,
                folder: target.folder,
                workspace: target.workspace,
            };
        }
        if let Ok(Some(target)) = native_vscode_host::ssh::ssh_query_full(query) {
            return session_state::SessionTarget::Ssh {
                host: target.host,
                folder: target.folder,
                workspace: target.workspace,
            };
        }
        if let Ok(Some(target)) = native_vscode_host::wsl::wsl_query_full(query) {
            return session_state::SessionTarget::Wsl {
                distro: target.distro,
                folder: target.folder,
                workspace: target.workspace,
            };
        }
    }
    if let Ok(Some(file)) = App::workspace_from_open_url(url, backend_url) {
        return session_state::SessionTarget::LocalWorkspace { path: file };
    }
    if let Ok(Some(folder)) = App::folder_from_open_url(url, backend_url) {
        return session_state::SessionTarget::LocalFolder { path: folder };
    }
    session_state::SessionTarget::Empty
}
/// Orders inactive windows before the active one, with deterministic ordering
/// inside each group.
pub(crate) fn sort_session_windows(windows: &mut [session_state::SessionWindow]) {
    windows.sort_by(|left, right| {
        (
            left.active,
            left.target.sort_key(),
            left.geometry.x,
            left.geometry.y,
        )
            .cmp(&(
                right.active,
                right.target.sort_key(),
                right.geometry.x,
                right.geometry.y,
            ))
    });
}
pub(crate) fn window_message(message: &str) -> Option<Chrome> {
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
pub(crate) fn allow_auxiliary_popup(url: &str) -> bool {
    url == "about:blank"
}
