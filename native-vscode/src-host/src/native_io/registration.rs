use super::*;
use super::{
    filesystem::{ReadControl, ReadSessions},
    webview::post,
};

pub struct LargeRead {
    pub(super) id: String,
    pub(super) result: io::Result<Vec<u8>>,
    pub(super) offset: u64,
    pub(super) size: u64,
    pub(super) done: bool,
    pub(super) _permit: Arc<Permit>,
    // Any abandoned or failed delivery must release the native ACK waiter.
    pub(super) cancel_on_drop: Option<Arc<ReadControl>>,
}

impl Drop for LargeRead {
    fn drop(&mut self) {
        if let Some(control) = &self.cancel_on_drop {
            control.cancel();
        }
    }
}

pub struct Registration {
    pub(super) watch_id: u64,
    pub(super) core: ICoreWebView2,
    pub(super) controller: ICoreWebView2Controller,
    pub(super) token: i64,
    pub(super) environment: ICoreWebView2Environment12,
    pub(super) state: NativeIo,
    pub(super) sessions: ReadSessions,
}

impl Registration {
    pub fn open_files(&self, id: &str, options: Value) -> windows::core::Result<()> {
        let allowed = self.allowed_source()?;
        if !allowed {
            return Ok(());
        }
        let result = self
            .state
            .select_files(&self.controller, &options)
            .and_then(|paths| {
                let authority = self.state.origin.trim_start_matches("http://");
                paths
                    .iter()
                    .map(|path| self.state.register_external_file(path, authority))
                    .collect::<io::Result<Vec<_>>>()
                    .map_err(Into::into)
            });
        let value = match result {
            Ok(resources) => {
                json!({"kind":"native-io-open-files-result","channel":self.state.channel,"id":id,"resources":resources})
            }
            Err(error) => {
                json!({"kind":"native-io-open-files-result","channel":self.state.channel,"id":id,"error":error.to_string()})
            }
        };
        post(&self.core, &value)
    }

    pub fn save_file(&self, id: &str, options: &Value) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let authority = self.state.origin.trim_start_matches("http://").to_owned();
        let result = self
            .state
            .save_file(&self.controller, options)
            .and_then(|path| match path {
                Some(path) => Ok(Some(
                    self.state.register_external_target(&path, &authority)?,
                )),
                None => Ok(None),
            });
        let value = match result {
            Ok(Some(resource)) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id,"resource":resource})
            }
            Ok(None) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id})
            }
            Err(error) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id,"error":error.to_string()})
            }
        };
        post(&self.core, &value)
    }

    /// Shows the native folder picker on the UI thread (called from App::user_event).
    pub fn pick_folder(&self, options: &Value) -> windows::core::Result<Option<PathBuf>> {
        if !self.allowed_source()? {
            return Ok(None);
        }
        self.state
            .select_folder(&self.controller, options)
            .map_err(|error| io::Error::other(error.to_string()))
            .map_err(Into::into)
    }

    /// Answers a `native-io-open-folder` request; `path` is None on cancel.
    pub fn answer_folder(
        &self,
        id: &str,
        path: Option<&str>,
        error: Option<&str>,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let mut value =
            json!({"kind":"native-io-open-folder-result","channel":self.state.channel,"id":id});
        if let Some(path) = path {
            value["path"] = path.into();
        }
        if let Some(error) = error {
            value["error"] = error.into();
        }
        post(&self.core, &value)
    }

    /// Answers a `native-io-secret-*` request with a value, a key list or an error.
    pub fn answer_secret(
        &self,
        id: &str,
        value: Option<&str>,
        keys: Option<&[String]>,
        error: Option<&str>,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let mut reply =
            json!({"kind":"native-io-secret-result","channel":self.state.channel,"id":id});
        if let Some(value) = value {
            reply["value"] = value.into();
        }
        if let Some(keys) = keys {
            reply["keys"] = json!(keys);
        }
        if let Some(error) = error {
            reply["error"] = error.into();
        }
        post(&self.core, &reply)
    }

    /// Answers a `native-io-roots` request from the roots worker.
    pub fn answer_roots(&self, id: &str, ok: bool) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({"kind":"native-io-roots-result","channel":self.state.channel,"id":id,"ok":ok}),
        )
    }

    pub fn deliver_changes(&self, changes: Vec<(u32, String, u8)>) -> windows::core::Result<()> {
        if self.allowed_source()? {
            // Each entry names its root: a multi-root window must not resolve
            // a change against the wrong folder.
            let changes: Vec<Value> = changes
                .into_iter()
                .map(|(root, path, kind)| json!([root, path, kind]))
                .collect();
            post(
                &self.core,
                &json!({"kind": "native-io-changes", "channel": self.state.channel, "changes": changes}),
            )?;
        }
        Ok(())
    }

    /// Tells the page that a newer release exists. The hint is optional, so a
    /// refused post is not worth reporting.
    pub fn notify_update(
        &self,
        version: &str,
        sha256: &str,
        bytes: u64,
        url: &str,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-update",
                "channel": self.state.channel,
                "version": version,
                "sha256": sha256,
                "bytes": bytes,
                "url": url
            }),
        )
    }

    /// Reports an update check/download outcome. `state` is one of
    /// checking/downloading/up-to-date/downloaded/failed; the message is the
    /// human-readable detail for the last two.
    pub fn notify_update_progress(
        &self,
        state: &str,
        version: &str,
        file: &str,
        message: &str,
        can_apply: bool,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-update-progress",
                "channel": self.state.channel,
                "state": state,
                "version": version,
                "file": file,
                "message": message,
                "canApply": can_apply
            }),
        )
    }

    /// Reports a Dev Container lifecycle stage (building, starting, hooks) to
    /// the Workbench status bar so long-running container operations show live
    /// feedback.
    pub fn notify_devcontainer_progress(&self, stage: &str) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-devcontainer-progress",
                "channel": self.state.channel,
                "stage": stage
            }),
        )
    }

    /// Streams a Dev Container build/startup/hook log line into the Workbench
    /// `Dev Containers` OutputChannel.
    pub fn notify_devcontainer_log(&self, line: &str) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-devcontainer-log",
                "channel": self.state.channel,
                "line": line
            }),
        )
    }

    pub(super) fn allowed_source(&self) -> windows::core::Result<bool> {
        let mut source = PWSTR::null();
        // SAFETY: the live view is owned by this UI apartment.
        unsafe {
            self.core.Source(&mut source)?;
        }
        Ok(self.state.allowed_source(&take_pwstr(source)))
    }

    pub fn deliver(&self, mut read: LargeRead) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let id = &read.id;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let bytes = read
                .result
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
            if bytes.is_empty() {
                post(
                    &self.core,
                    &json!({"kind": "native-io-empty", "channel": self.state.channel, "id": id, "offset": read.offset, "size": read.size, "done": read.done}),
                )?;
                return Ok(());
            }
            // SAFETY: allocation size is exact, pointer checked before copy, no
            // script can see or mutate this mapping until the copy finishes.
            let buffer = unsafe { self.environment.CreateSharedBuffer(bytes.len() as u64)? };
            let result = (|| -> windows::core::Result<()> {
                let mut target = std::ptr::null_mut();
                // SAFETY: buffer remains live through the copy and post.
                unsafe {
                    buffer.Buffer(&mut target)?;
                }
                if target.is_null() {
                    return Err(windows::core::Error::new(
                        windows::core::HRESULT(0x80004003u32 as i32),
                        "null shared buffer",
                    ));
                }
                // SAFETY: distinct live allocations, target has bytes.len() bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
                }
                let metadata = HSTRING::from(
                            json!({"kind": "native-io-read", "channel": self.state.channel, "id": id, "bytes": bytes.len(), "offset": read.offset, "size": read.size, "done": read.done})
                                .to_string(),
                        );
                let view: ICoreWebView2_17 = self.core.cast()?;
                // SAFETY: read-only script access, well-formed JSON, UI apartment.
                unsafe {
                    view.PostSharedBufferToScript(
                        &buffer,
                        COREWEBVIEW2_SHARED_BUFFER_ACCESS_READ_ONLY,
                        &metadata,
                    )
                }
            })();
            // WebView2 keeps the script mapping alive until releaseBuffer.
            // SAFETY: host copy and post finished; no host pointer escapes.
            let closed = unsafe { buffer.Close() };
            result?;
            closed?;
            Ok(())
        })();

        if let Err(error) = result {
            post(
                &self.core,
                &json!({"kind": "native-io-error", "channel": self.state.channel, "id": id, "error": error.to_string(), "offset": read.offset, "size": read.size, "done": read.done}),
            )?;
        } else {
            read.cancel_on_drop = None;
        }
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // This window is gone; its watcher callbacks must not keep posting.
        {
            let _update = self
                .state
                .update
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.state
                .watch_changes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(id, _)| *id != self.watch_id);
            self.state.restart_watches();
        }
        for (_, control) in self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            control.cancel();
        }
        // SAFETY: registration removed on its owning UI thread before WebView drop.
        if let Err(error) = unsafe { self.core.remove_WebMessageReceived(self.token) } {
            crate::host_log!("WARN", "native I/O detach: {error}");
        }
    }
}
