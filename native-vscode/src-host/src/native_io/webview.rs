use super::*;
use super::{
    filesystem::{ReadControl, ReadSessions},
    registration::{LargeRead, Registration},
};

impl NativeIo {
    pub fn register<'a>(&self, builder: WebViewBuilder<'a>) -> WebViewBuilder<'a> {
        let state = self.clone();
        builder
            .with_asynchronous_custom_protocol("nativeio".into(), move |_, request, responder| {
                let state = state.clone();
                // The Workbench opens dozens of transfers at once on startup;
                // queue past the limit instead of failing the request.
                protocol_pool().spawn(move || {
                    let _permit = state.transfers.acquire();
                    responder.respond(state.protocol(request));
                });
            })
            .with_initialization_script_for_main_only(self.script.clone(), false)
    }

    #[allow(clippy::too_many_arguments)] // ponytail: callbacks one per host feature; a struct when a ninth arrives
    pub fn attach(
        &self,
        webview: &WebView,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        open_files: impl Fn(String, Value) + Send + 'static,
        open_folder: impl Fn(String, Value) + Send + 'static,
        secret: impl Fn(String, Value) + Send + 'static,
        wait: impl Fn(String) + Send + 'static,
        roots_request: impl Fn(String, Vec<PathBuf>) + Send + 'static,
        save_request: impl Fn(String, Value) + Send + 'static,
        changes: impl Fn(Vec<(u32, String, u8)>, std::sync::mpsc::Sender<()>) -> bool
            + Send
            + Sync
            + 'static,
        update_request: impl Fn(String) + Send + 'static,
    ) -> windows::core::Result<Registration> {
        let state = self.clone();
        let sessions = ReadSessions::default();
        let session_events = sessions.clone();
        let environment: ICoreWebView2Environment12 = webview.environment().cast()?;
        // SAFETY: Wry created the controller on this UI apartment; this method and
        // its callback remain on that apartment and retain all COM owners.
        let core = unsafe { webview.controller().CoreWebView2()? };
        let controller = webview.controller().clone();
        let mut token = 0;
        let handler = WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
            let (Some(sender), Some(args)) = (sender, args) else {
                return Ok(());
            };
            let mut source = PWSTR::null();
            // SAFETY: output is initialized, WebView2 owns the returned COM allocation.
            unsafe {
                args.Source(&mut source)?;
            }
            let source = take_pwstr(source);
            if !state.allowed_source(&source) {
                return Ok(());
            }
            let mut text = PWSTR::null();
            // SAFETY: same output allocation contract as Source.
            unsafe {
                args.WebMessageAsJson(&mut text)?;
            }
            let text = take_pwstr(text);
            let Some(data) = parse_web_message(&text) else {
                return Ok(());
            };
            if data["channel"].as_str() != Some(&state.channel) {
                return Ok(());
            }
            Self::dispatch_message(
                &HostCallbacks {
                    open_files: &open_files,
                    save_request: &save_request,
                    open_folder: &open_folder,
                    secret: &secret,
                    wait: &wait,
                    roots_request: &roots_request,
                    update_request: &update_request,
                },
                state.clone(),
                sender,
                args,
                session_events.clone(),
                deliver.clone(),
                data,
            )?;
            Ok(())
        }));
        // SAFETY: callback ownership retained by WebView2 until removal in Drop.
        unsafe {
            core.add_WebMessageReceived(&handler, &mut token)?;
        }
        let watch_id = self
            .watch_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let _update = self
                .update
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.watch_changes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((watch_id, Arc::new(changes)));
            self.restart_watches();
        }
        Ok(Registration {
            watch_id,
            core,
            controller,
            token,
            environment,
            state: self.clone(),
            sessions,
        })
    }

    /// Routes one web message from the Workbench page to its handler.
    pub(super) fn dispatch_message(
        callbacks: &HostCallbacks<'_>,
        state: NativeIo,
        sender: ICoreWebView2,
        args: ICoreWebView2WebMessageReceivedEventArgs,
        session_events: ReadSessions,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        data: Value,
    ) -> windows::core::Result<()> {
        let kind = data["kind"].as_str().unwrap_or("").to_owned();
        match kind.as_str() {
            "native-io-open-files" => Self::open_files_message(callbacks.open_files, data),
            "native-io-save-file" => Self::save_file_message(callbacks.save_request, data),
            "native-io-open-folder" => Self::open_folder_message(callbacks.open_folder, data),
            "native-io-open-local" => Self::open_local_message(callbacks.open_folder, data),
            "native-io-open-wsl" => Self::open_wsl_message(callbacks.open_folder, data),
            "native-io-open-ssh" => Self::open_ssh_message(callbacks.open_folder, data),
            "native-io-open-container" => Self::open_container_message(callbacks.open_folder, data),
            "native-io-reopen-devcontainer" => {
                Self::reopen_devcontainer_message(callbacks.open_folder, false)
            }
            "native-io-rebuild-devcontainer" => {
                Self::reopen_devcontainer_message(callbacks.open_folder, true)
            }
            "native-io-reopen-locally" => Self::reopen_locally_message(callbacks.open_folder),
            _ if kind.starts_with("native-io-secret-") => {
                Self::secret_message(callbacks.secret, data)
            }
            "native-io-wait-done" => Self::wait_done_message(callbacks.wait, data),
            "native-io-roots" => Self::roots_message(callbacks.roots_request, data),
            "native-io-update-download" | "native-io-update-check" | "native-io-update-apply" => {
                Self::update_message(callbacks.update_request, &kind)
            }
            "native-io-reveal" => Self::reveal_message(state, data),
            "native-io-open-host-log" => {
                if let Err(error) = Self::open_host_log() {
                    crate::host_log!("WARN", "open host log: {error}");
                }
                Ok(())
            }
            "native-io-open-logs-folder" => {
                if let Err(error) = Self::open_logs_folder() {
                    crate::host_log!("WARN", "open logs folder: {error}");
                }
                Ok(())
            }
            "native-io-open-ssh-config" => {
                if let Err(error) = Self::open_ssh_config() {
                    crate::host_log!("WARN", "open ssh config: {error}");
                }
                Ok(())
            }
            "native-io-drop" => Self::drop_message(state, sender, args),
            "native-io-drop-uri" => Self::drop_uri_message(state, sender, data),
            "native-io-read-next" => Self::read_next_message(session_events, data),
            "native-io-read-cancel" => Self::read_cancel_message(session_events, data),
            "native-io-read" => Self::read_message(state, session_events, deliver.clone(), data),
            _ => Ok(()),
        }
    }

    pub(super) fn open_files_message(
        open_files: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived:
        // WebView2 waits for this callback before continuing its UI work.
        open_files(id.to_owned(), data.clone());

        Ok(())
    }

    pub(super) fn save_file_message(
        save_request: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived.
        save_request(id.to_owned(), data.clone());

        Ok(())
    }

    pub(super) fn open_folder_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived.
        open_folder(id.to_owned(), data.clone());

        Ok(())
    }

    /// A WSL open already chose its distro and Linux folder in the Workbench,
    /// so no Windows picker runs: the request only names the remote target.
    /// The app's open-folder handler reads the `wslDistro`/`wslFolder` keys.
    pub(super) fn open_local_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "localPath": data["path"],
                "newWindow": data["newWindow"],
            }),
        );
        Ok(())
    }

    pub(super) fn open_wsl_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "wslDistro": data["distro"],
                "wslFolder": data["folder"],
                "newWindow": data["newWindow"],
            }),
        );
        Ok(())
    }

    pub(super) fn open_ssh_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "sshHost": data["host"],
                "sshFolder": data["folder"],
                "newWindow": data["newWindow"],
            }),
        );
        Ok(())
    }

    pub(super) fn open_container_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "containerName": data["container"],
                "containerFolder": data["folder"],
                "newWindow": data["newWindow"],
            }),
        );
        Ok(())
    }

    pub(super) fn reopen_devcontainer_message(
        open_folder: &dyn Fn(String, Value),
        rebuild: bool,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "reopenDevContainer": true,
                "rebuildDevContainer": rebuild,
            }),
        );
        Ok(())
    }

    pub(super) fn reopen_locally_message(
        open_folder: &dyn Fn(String, Value),
    ) -> windows::core::Result<()> {
        open_folder(String::new(), serde_json::json!({ "reopenLocally": true }));
        Ok(())
    }

    pub(super) fn secret_message(
        secret: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // DPAPI and the secrets file run on the app thread, not here.
        secret(id.to_owned(), data.clone());

        Ok(())
    }

    pub(super) fn wait_done_message(
        wait: &dyn Fn(String),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        wait(id.to_owned());

        Ok(())
    }

    pub(super) fn roots_message(
        roots_request: &dyn Fn(String, Vec<PathBuf>),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let roots: Vec<PathBuf> = data["roots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|root| root["path"].as_str())
            .map(PathBuf::from)
            .collect();
        // Opening the roots and restarting their watchers is slow disk
        // work; the roots worker answers with native-io-roots-result.
        roots_request(id.to_owned(), roots);

        Ok(())
    }

    pub(super) fn update_message(
        update_request: &dyn Fn(String),
        kind: &str,
    ) -> windows::core::Result<()> {
        match kind {
            "native-io-update-download" => {
                update_request("download".to_owned());
            }
            "native-io-update-check" => {
                update_request("check".to_owned());
            }
            "native-io-update-apply" => {
                update_request("apply".to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn reveal_message(state: NativeIo, data: Value) -> windows::core::Result<()> {
        let Some(path) = data["path"].as_str() else {
            return Ok(());
        };
        if let Err(error) = state.reveal(path) {
            crate::host_log!("WARN", "reveal in explorer: {error}");
        }

        Ok(())
    }

    pub(super) fn drop_message(
        state: NativeIo,
        sender: ICoreWebView2,
        args: ICoreWebView2WebMessageReceivedEventArgs,
    ) -> windows::core::Result<()> {
        let result = state.drop_paths(&args).map(|(paths, resources)| json!({"kind": "native-io-drop", "channel": state.channel, "paths": paths, "resources": resources}));
        match result {
            Ok(value) => post(&sender, &value)?,
            Err(e) => crate::host_log!("WARN", "native drop: {e}"),
        }

        Ok(())
    }

    pub(super) fn drop_uri_message(
        state: NativeIo,
        sender: ICoreWebView2,
        data: Value,
    ) -> windows::core::Result<()> {
        let (paths, resources, error) = match state.drop_uris(&data["uris"]) {
            Ok((paths, resources)) => (paths, resources, None),
            Err(error) => (Vec::new(), Vec::new(), Some(error)),
        };
        let mut value = json!({
            "kind": "native-io-drop",
            "channel": state.channel,
            "paths": paths,
            "resources": resources
        });
        if let Some(error) = error {
            value["error"] = error.into();
        }
        post(&sender, &value)?;

        Ok(())
    }

    pub(super) fn read_next_message(
        session_events: ReadSessions,
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let Some(offset) = data["offset"].as_u64() else {
            return Ok(());
        };
        let control = session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned();
        if let Some(control) = control {
            control.acknowledge(offset);
        }

        Ok(())
    }

    pub(super) fn read_cancel_message(
        session_events: ReadSessions,
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let control = session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        if let Some(control) = control {
            control.cancel();
        }

        Ok(())
    }

    pub(super) fn read_message(
        state: NativeIo,
        session_events: ReadSessions,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let Some(path) = data["path"].as_str() else {
            return Ok(());
        };
        let root_index = data["rootIndex"].as_u64().unwrap_or(0) as usize;
        let (id, path) = (id.to_owned(), path.to_owned());
        let control = Arc::new(ReadControl::default());
        {
            let mut active = session_events.lock().unwrap_or_else(|e| e.into_inner());
            if active.contains_key(&id) {
                return Ok(());
            }
            active.insert(id.clone(), control.clone());
        }
        let sessions = session_events.clone();
        let state = state.clone();
        let deliver = deliver.clone();
        large_read_pool().spawn(move || {
            let permit = Arc::new(state.transfers.acquire());
            if !control.is_cancelled() {
                match state.read_session_at(root_index, &path) {
                    Ok(mut session) => loop {
                        if control.is_cancelled() {
                            break;
                        }
                        match session.read_chunk() {
                            Ok(chunk) => {
                                if control.is_cancelled() {
                                    break;
                                }
                                let done = chunk.done;
                                let next =
                                    (!done).then_some(chunk.offset + chunk.bytes.len() as u64);
                                control.delivered(next);
                                deliver(LargeRead {
                                    id: id.clone(),
                                    result: Ok(chunk.bytes),
                                    offset: chunk.offset,
                                    size: chunk.size,
                                    done,
                                    _permit: permit.clone(),
                                    cancel_on_drop: Some(control.clone()),
                                });
                                if done || !control.wait_for_next() {
                                    break;
                                }
                            }
                            Err(error) => {
                                deliver(LargeRead {
                                    id: id.clone(),
                                    result: Err(error),
                                    offset: session.offset,
                                    size: session.size,
                                    done: true,
                                    _permit: permit.clone(),
                                    cancel_on_drop: Some(control.clone()),
                                });
                                break;
                            }
                        }
                    },
                    Err(error) => deliver(LargeRead {
                        id: id.clone(),
                        result: Err(error),
                        offset: 0,
                        size: 0,
                        done: true,
                        _permit: permit.clone(),
                        cancel_on_drop: Some(control.clone()),
                    }),
                }
            }
            sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        });

        Ok(())
    }
}

/// The host callbacks one web message may use.
pub(super) struct HostCallbacks<'a> {
    open_files: &'a dyn Fn(String, Value),
    save_request: &'a dyn Fn(String, Value),
    open_folder: &'a dyn Fn(String, Value),
    secret: &'a dyn Fn(String, Value),
    wait: &'a dyn Fn(String),
    roots_request: &'a dyn Fn(String, Vec<PathBuf>),
    update_request: &'a dyn Fn(String),
}

pub(super) fn parse_web_message(raw: &str) -> Option<Value> {
    match serde_json::from_str(raw).ok()? {
        Value::String(text) => serde_json::from_str(&text).ok(),
        value => Some(value),
    }
}

/// Let the Workbench own Ctrl+P, Ctrl+N, F5 and the other browser shortcuts
/// instead of Edge's built-in behavior.
pub fn disable_browser_accelerators(webview: &WebView) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let settings: ICoreWebView2Settings3 = unsafe { core.Settings()? }.cast()?;
    // SAFETY: the settings object is owned by the live core webview.
    unsafe { settings.SetAreBrowserAcceleratorKeysEnabled(false) }
}

/// Lets the page's `app-region: drag` regions act as the native window caption
/// (drag, snap layouts, double-click maximize). Older WebView2 runtimes lack
/// the setting, so a failed cast is not an error.
pub fn enable_non_client_region(webview: &WebView) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let settings = unsafe { core.Settings()? };
    if let Ok(settings) = settings.cast::<ICoreWebView2Settings9>() {
        // SAFETY: the settings object is owned by the live core webview.
        unsafe { settings.SetIsNonClientRegionSupportEnabled(true) }?;
    }
    Ok(())
}

/// Switches WebView2 between normal and low memory usage target levels.
/// Older WebView2 runtimes lack `ICoreWebView2_19`, so a failed cast degrades
/// silently without disturbing the window.
pub fn set_memory_usage_target_level(
    webview: &WebView,
    low_memory: bool,
) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment.
    let core = unsafe { webview.controller().CoreWebView2()? };
    if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
        let level = if low_memory {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        // SAFETY: the core webview is live on the UI apartment.
        unsafe { core19.SetMemoryUsageTargetLevel(level) }?;
    }
    Ok(())
}

/// Reports a cancelled navigation (for example a beforeunload veto), so the
/// caller can undo the closing state it set before navigating to about:blank.
pub fn watch_navigation_completed(
    webview: &WebView,
    cancelled: impl Fn() + 'static,
) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment; the handler runs
    // on the same apartment and only owns the callback.
    let core = unsafe { webview.controller().CoreWebView2()? };
    // A close aborts whatever navigation was in flight, and that older
    // navigation completes as cancelled after the about:blank one started.
    // Only the latest started navigation can be the close itself.
    let started = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let latest = started.clone();
    let starting = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let mut id = 0u64;
        if let Some(args) = args {
            // SAFETY: WebView2 hands a live arguments object to its callback.
            unsafe { args.NavigationId(&mut id)? };
        }
        latest.store(id, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the webview.
    unsafe { core.add_NavigationStarting(&starting, &mut token)? };
    let handler = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
        let mut success = BOOL(0);
        let mut id = 0u64;
        if let Some(args) = args {
            // SAFETY: WebView2 hands a live arguments object to its callback.
            unsafe { args.IsSuccess(&mut success)? };
            unsafe { args.NavigationId(&mut id)? };
        }
        if !success.as_bool() && id == started.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled();
        }
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the webview.
    unsafe { core.add_NavigationCompleted(&handler, &mut token) }
}

pub(super) fn map_process_failed_kind(
    kind: COREWEBVIEW2_PROCESS_FAILED_KIND,
) -> crate::crash_recovery::ProcessFailureKind {
    use crate::crash_recovery::ProcessFailureKind;
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
            ProcessFailureKind::BrowserProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
            ProcessFailureKind::RenderProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
            ProcessFailureKind::RenderProcessUnresponsive
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED
        | COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED => {
            ProcessFailureKind::GpuOrUtilityProcessExited
        }
        _ => ProcessFailureKind::Other,
    }
}

/// Reports WebView2 process failures (browser exit, renderer exit, hang, GPU or
/// utility exit) back to the host event loop for graded recovery.
pub fn watch_process_failed(
    webview: &WebView,
    on_failed: impl Fn(crate::crash_recovery::ProcessFailureKind) + 'static,
) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment; the handler runs
    // on the same apartment and only owns the callback.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else {
            on_failed(crate::crash_recovery::ProcessFailureKind::Other);
            return Ok(());
        };
        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
        // SAFETY: WebView2 hands a live arguments object to its callback.
        unsafe { args.ProcessFailedKind(&mut kind)? };
        on_failed(map_process_failed_kind(kind));
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the webview.
    unsafe { core.add_ProcessFailed(&handler, &mut token) }
}

pub(super) fn post(core: &ICoreWebView2, value: &Value) -> windows::core::Result<()> {
    // SAFETY: serialized JSON and live apartment-bound WebView2 instance.
    unsafe { core.PostWebMessageAsJson(&HSTRING::from(value.to_string())) }
}
