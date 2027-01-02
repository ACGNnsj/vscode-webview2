//! Release check, download, staging and apply. The update state lives on
//! `App`; these methods drive the background workers and post hints to the
//! windows.

use super::*;
use std::ffi::OsString;
impl App {
    /// Posts the release hint to one window, if that window still exists.
    pub(crate) fn hint_update(&self, id: WindowId, update: &Update) {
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
    pub(crate) fn hint_update_progress(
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
    /// Starts a background release check on the host runtime; the caller
    /// decides how the result is announced (startup stays silent, manual
    /// reports up-to-date/failed).
    pub(crate) fn spawn_update_check(&self) {
        let proxy = self.events.clone();
        let vendor = self.update_vendor.clone();
        let scripts = self.update_scripts.clone();
        // Dropping the JoinHandle detaches the task on the host runtime.
        drop(self.backend.runtime.spawn(async move {
            match native_vscode_host::update::check_async(
                &vendor,
                &scripts,
                env!("CARGO_PKG_VERSION"),
            )
            .await
            {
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
        }));
    }
    /// Starts a background download into the state downloads directory.
    pub(crate) fn spawn_update_download(&self) {
        let proxy = self.events.clone();
        let vendor = self.update_vendor.clone();
        let scripts = self.update_scripts.clone();
        let state = self.update_state.clone();
        let known = self.update.clone();
        // Dropping the JoinHandle detaches the task on the host runtime.
        drop(self.backend.runtime.spawn(async move {
            // A verified artifact from an earlier run is reused as-is; the
            // network is not touched again for the same release. The pending
            // record is re-verified by hashing the whole archive: blocking
            // disk work for the blocking pool, not for a runtime worker that
            // serves the windows.
            let reusable_state = state.clone();
            let reusable_known = known.clone();
            let reusable = tokio::task::spawn_blocking(move || {
                let known = reusable_known?;
                native_vscode_host::update::load_pending(&reusable_state)
                    .ok()
                    .flatten()
                    .filter(|pending| {
                        pending.version == known.version && pending.sha256 == known.sha256
                    })
            })
            .await
            .unwrap_or(None);
            if let (Some(known), Some(pending)) = (&known, reusable) {
                let _ = proxy.send_event(AppEvent::Update(known.clone()));
                let _ = proxy.send_event(AppEvent::UpdateRequest(format!(
                    "downloaded:{}",
                    pending.file.display()
                )));
                return;
            }
            let directory = native_vscode_host::update::download_directory(&state);
            if tokio::fs::create_dir_all(&directory).await.is_err() {
                let _ = proxy.send_event(AppEvent::UpdateRequest(
                    "failed:download directory unavailable".to_owned(),
                ));
                return;
            }
            match native_vscode_host::update::download_async(
                &vendor,
                &scripts,
                &directory,
                env!("CARGO_PKG_VERSION"),
            )
            .await
            {
                Some(updated) => {
                    let pending = native_vscode_host::update::Pending {
                        version: updated.update.version.clone(),
                        sha256: updated.update.sha256.clone(),
                        bytes: updated.update.bytes,
                        url: updated.update.url.clone(),
                        file: updated.file.clone(),
                    };
                    // Persisting the pending record is blocking file I/O too.
                    let save_state = state.clone();
                    let saved = tokio::task::spawn_blocking(move || {
                        native_vscode_host::update::save_pending(&save_state, &pending)
                    })
                    .await;
                    if matches!(saved, Ok(Ok(()))) {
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
        }));
    }
    pub(crate) fn on_update(&mut self, update: Update) {
        self.update_busy = false;
        self.sync_all_taskbar_progress();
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
    pub(crate) fn on_update_request(&mut self, action: String) {
        if action == "check" {
            if !self.update_busy {
                self.update_busy = true;
                self.sync_all_taskbar_progress();
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(id, "checking", "", "", "", false);
                }
                self.spawn_update_check();
            }
        } else if action == "download" {
            if self.update_busy {
                crate::host_log!("WARN", "update download already in progress");
            } else if self.update.is_none() {
                crate::host_log!("WARN", "update download requested with no available update");
            } else {
                self.update_busy = true;
                let version = self
                    .update
                    .as_ref()
                    .map(|u| u.version.clone())
                    .unwrap_or_default();
                self.sync_all_taskbar_progress();
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(id, "downloading", &version, "", "", false);
                }
                self.spawn_update_download();
            }
        } else if action == "apply" || action == "restart" {
            self.request_update_apply();
        } else if action == "apply-on-exit" {
            self.request_update_apply_on_exit();
        } else if let Some(file) = action.strip_prefix("downloaded:") {
            self.update_busy = false;
            self.sync_all_taskbar_progress();
            self.update_pending = true;
            self.update_file = file.to_owned();
            let version = self
                .update
                .as_ref()
                .map(|u| u.version.clone())
                .unwrap_or_default();
            let channel = native_vscode_host::update::detect_install_channel(&self.install);
            let can_apply = self.can_apply_update();
            let message = if can_apply {
                "Staged update can apply on exit or restart now."
            } else {
                channel.upgrade_hint().unwrap_or("")
            };
            for id in self.pages.keys().copied() {
                self.hint_update_progress(id, "downloaded", &version, file, message, can_apply);
            }
            if can_apply {
                self.request_update_apply_on_exit();
                if !version.is_empty() {
                    native_vscode_host::toast::send_toast(
                        native_vscode_host::toast::DEFAULT_AUMID,
                        &native_vscode_host::toast::ToastKind::UpdateReady { version },
                    );
                }
            }
        } else if let Some(message) = action.strip_prefix("check-failed:") {
            self.update_busy = false;
            self.sync_all_taskbar_progress();
            for id in self.pages.keys().copied() {
                self.hint_update_progress(id, "failed", "", "", message, false);
            }
        } else if let Some(message) = action.strip_prefix("failed:") {
            self.update_busy = false;
            for id in self.pages.keys().copied() {
                self.set_taskbar_progress(
                    id,
                    native_vscode_host::taskbar::TaskbarProgress::from_update_state("failed"),
                );
                self.set_taskbar_overlay(id, native_vscode_host::taskbar::TaskbarOverlay::Error);
                self.hint_update_progress(id, "failed", "", "", message, false);
            }
        }
    }
    /// A staged update closes every window; a cancelled close aborts it.
    pub(crate) fn on_update_staged(&mut self, result: Result<PathBuf, String>) {
        self.update_apply_busy = false;
        match result {
            Ok(plan) => {
                self.apply_on_exit_plan = None;
                native_vscode_host::update::clear_apply_on_exit_plan(&self.update_state);
                self.sync_all_taskbar_progress();
                // Freeze the full multi-window snapshot before closing any
                // window; on_closed_page must not erode it one window at a time.
                self.restoring_session = false;
                self.restore_ready_remaining = 0;
                self.save_session();
                self.pending_apply = Some(plan);
                let ids: Vec<WindowId> = self.pages.keys().copied().collect();
                for id in ids {
                    self.close(id);
                }
            }
            Err(error) => {
                for id in self.pages.keys().copied() {
                    self.set_taskbar_progress(
                        id,
                        native_vscode_host::taskbar::TaskbarProgress::from_update_state("failed"),
                    );
                    self.set_taskbar_overlay(
                        id,
                        native_vscode_host::taskbar::TaskbarOverlay::Error,
                    );
                    self.hint_update_progress(id, "failed", "", "", &error, false);
                }
            }
        }
    }
    /// Stores a staged update plan to run automatically when the last window closes.
    pub(crate) fn on_update_staged_on_exit(&mut self, result: Result<PathBuf, String>) {
        self.update_apply_busy = false;
        match result {
            Ok(plan) => {
                if let Err(error) =
                    native_vscode_host::update::save_apply_on_exit_plan(&self.update_state, &plan)
                {
                    crate::host_log!("WARN", "persist apply-on-exit marker failed: {error}");
                }
                self.apply_on_exit_plan = Some(plan);
                self.sync_all_taskbar_progress();
                let version = self
                    .update
                    .as_ref()
                    .map(|update| update.version.clone())
                    .unwrap_or_default();
                let can_apply = self.can_apply_update();
                for id in self.pages.keys().copied() {
                    self.hint_update_progress(
                        id,
                        "staged-on-exit",
                        &version,
                        &self.update_file,
                        "Update staged; it will apply automatically on exit, or restart now.",
                        can_apply,
                    );
                }
            }
            Err(error) => {
                for id in self.pages.keys().copied() {
                    self.set_taskbar_progress(
                        id,
                        native_vscode_host::taskbar::TaskbarProgress::from_update_state("failed"),
                    );
                    self.set_taskbar_overlay(
                        id,
                        native_vscode_host::taskbar::TaskbarOverlay::Error,
                    );
                    self.hint_update_progress(id, "failed", "", "", &error, false);
                }
            }
        }
    }
    /// Whether this install can update itself in place.
    pub(crate) fn can_apply_update(&self) -> bool {
        native_vscode_host::update::can_self_update(&self.install)
    }
    /// Stages the downloaded update, then closes every window. The updater
    /// starts only after the event loop has exited.
    pub(crate) fn request_update_apply(&mut self) {
        if self.update_apply_busy || !self.update_pending {
            return;
        }
        // Cancel any previously armed apply-on-exit plan so spawn_updater runs once.
        self.apply_on_exit_plan = None;
        native_vscode_host::update::clear_apply_on_exit_plan(&self.update_state);
        self.update_apply_busy = true;
        self.sync_all_taskbar_progress();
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
        // Staging unpacks a large archive: blocking I/O on the host runtime's
        // blocking pool instead of a one-off thread.
        drop(self.backend.runtime.spawn_blocking(move || {
            let result = native_vscode_host::update::stage_update(&state, &install, Vec::new());
            let _ = events.send_event(AppEvent::UpdateStaged(result));
        }));
    }
    /// Stages the downloaded update without closing active windows; the updater
    /// runs automatically once the last window closes.
    pub(crate) fn request_update_apply_on_exit(&mut self) {
        if self.update_apply_busy || !self.update_pending || !self.can_apply_update() {
            return;
        }
        self.update_apply_busy = true;
        self.sync_all_taskbar_progress();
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
        drop(self.backend.runtime.spawn_blocking(move || {
            let result =
                native_vscode_host::update::stage_update_on_exit(&state, &install, Vec::new());
            let _ = events.send_event(AppEvent::UpdateStagedOnExit(result));
        }));
    }
    pub(crate) fn on_page_ready(&mut self, id: WindowId) {
        // The check can finish before the Workbench exists, so the hint
        // is posted again once the page is ready.
        if let Some(update) = &self.update {
            self.hint_update(id, update);
            if self.update_pending {
                let can_apply = self.can_apply_update();
                let channel = native_vscode_host::update::detect_install_channel(&self.install);
                let (state_name, message) = if self.apply_on_exit_plan.is_some() {
                    (
                        "staged-on-exit",
                        "Update staged; it will apply automatically on exit, or restart now.",
                    )
                } else if can_apply {
                    (
                        "downloaded",
                        "Staged update can apply on exit or restart now.",
                    )
                } else {
                    ("downloaded", channel.upgrade_hint().unwrap_or(""))
                };
                self.hint_update_progress(
                    id,
                    state_name,
                    &update.version,
                    &self.update_file,
                    message,
                    can_apply,
                );
            }
        }
    }
}
/// Handles the hidden updater entry; true means the process is done.
pub(crate) fn apply_update_request(
    args: &[OsString],
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let Some(index) = args.iter().position(|arg| arg == "--apply-update") else {
        return Ok(false);
    };
    let Some(plan) = args.get(index + 1) else {
        return Err("--apply-update needs a plan path".into());
    };
    let plan = PathBuf::from(plan);
    // The updater copy runs before main() initializes host_log. state_dir is
    // `<data_root>/rust-host`, so its parent is the data root that writes to
    // `<data_root>/logs/host.log` just like the main host.
    if let Ok(body) = std::fs::read_to_string(&plan) {
        if let Ok(staged) = serde_json::from_str::<native_vscode_host::update::ApplyPlan>(&body) {
            if let Some(data_root) = staged.state_dir.parent() {
                native_vscode_host::host_log::init(data_root);
            }
        }
    }
    native_vscode_host::update::apply_update(&plan)?;
    Ok(true)
}
/// Checks for a release in the background on the host runtime; startup stays
/// silent either way.
pub(crate) fn spawn_update_check(
    runtime: &tokio::runtime::Handle,
    events: EventLoopProxy<AppEvent>,
    vendor: PathBuf,
    scripts: PathBuf,
) {
    // Dropping the JoinHandle detaches the task on the host runtime.
    drop(runtime.spawn(async move {
        // Startup stays silent: no update and a failed check are the same here.
        if let Ok(Some(update)) =
            native_vscode_host::update::check_async(&vendor, &scripts, env!("CARGO_PKG_VERSION"))
                .await
        {
            let _ = events.send_event(AppEvent::Update(update));
        }
    }));
}
