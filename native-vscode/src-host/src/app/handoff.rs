//! CLI handoff, URL-to-workspace routing and window reuse. Decide which
//! target a URL names, authorize its roots, and decide whether an existing
//! window can show it or a new one is needed.

use super::cli_setup::{
    record_recent, remote_request_url, remote_workbench_url, remote_workbench_workspace_url,
};
use super::workers::queue_roots_update;
use super::*;
use native_vscode_host::launch::{self as cli};
use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
impl App {
    /// Opens a Workbench window at `url` and wires its chrome, native I/O and watch.
    /// The marker a `--wait` launch carries into the opened URL.
    pub(crate) fn wait_marker(request: &cli::OpenRequest) -> Option<String> {
        request
            .wait
            .then(|| format!("{:032x}", rand::random::<u128>()))
    }
    /// Register a `--wait` launcher; the reply keeps its connection open.
    pub(crate) fn register_wait(&mut self, id: &str) -> cli::ControlReply {
        let (done, waiting) = std::sync::mpsc::channel();
        self.waiters.insert(id.to_owned(), done);
        cli::ControlReply::Wait(waiting)
    }
    pub(crate) fn finish_wait(&mut self, id: &str) {
        self.release_wait(id, true);
    }
    /// Ends a wait that can no longer succeed (the open failed or was
    /// superseded); the launcher gets a failure answer.
    pub(crate) fn abandon_wait(&mut self, id: &str) {
        self.release_wait(id, false);
    }
    pub(crate) fn release_wait(&mut self, id: &str, success: bool) {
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
    /// Tie a wait marker to the window that carries it.
    pub(crate) fn map_wait_window(&mut self, id: &str) {
        if let Some(window) = self.last_opened_window {
            self.wait_windows.insert(id.to_owned(), window);
        }
    }

    pub(crate) fn on_wait_done(&mut self, window: WindowId, id: String) {
        // BroadcastChannel spans every window of this origin: only
        // the window the wait belongs to may release it.
        if self.wait_windows.get(&id) == Some(&window) {
            self.finish_wait(&id);
        }
    }
    /// First target of a local handoff that is missing on this Windows
    /// filesystem. A WSL request names a Linux folder, which only the distro
    /// can check; testing it here with `is_dir` always rejects it.
    pub(crate) fn missing_handoff_target(request: &cli::OpenRequest) -> Option<PathBuf> {
        if request.remote.is_some() {
            return None;
        }
        // A cold start rejects a missing workspace file with status 2;
        // the handoff must not acknowledge it and open anyway.
        if let Some(file) = &request.workspace_file {
            if !file.is_file() {
                return Some(file.clone());
            }
            if let Some(folder) = file.parent().filter(|folder| !folder.is_dir()) {
                return Some(folder.to_path_buf());
            }
        }
        if request.add {
            return request
                .folders
                .iter()
                .find(|folder| !folder.is_dir())
                .cloned();
        }
        request
            .folders
            .first()
            .filter(|folder| !folder.is_dir())
            .cloned()
    }
    pub(crate) fn on_cli_handoff(
        &mut self,
        event_loop: &ActiveEventLoop,
        mode: cli::HandoffMode,
        mut request: cli::OpenRequest,
        reply: std::sync::mpsc::Sender<cli::ControlReply>,
    ) {
        if let Some(action) = request.action.as_deref() {
            if let Some(page) = self
                .active_window
                .or_else(|| self.pages.keys().next().copied())
                .and_then(|id| self.pages.get(&id))
            {
                page.window.set_visible(true);
                page.window.set_minimized(false);
                page.window.focus_window();
            }
            if action == "apply-update" {
                self.request_update_apply(event_loop);
            }
            let _ = reply.send(cli::ControlReply::Accept);
            return;
        }
        if let Some(missing) = Self::missing_handoff_target(&request) {
            crate::host_log!("WARN", "workspace does not exist: {}", missing.display());
            let _ = reply.send(cli::ControlReply::Reject);
            return;
        }
        if request.add && request.remote.is_none() && !request.folders.is_empty() {
            let mut combined: Vec<PathBuf> = self
                .active_window
                .or_else(|| self.pages.keys().next().copied())
                .and_then(|id| self.pages.get(&id))
                .filter(|page| page.remote.is_none())
                .and_then(|page| {
                    let current = page
                        .current_url
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    Self::roots_for_url(&current, &self.backend.url)
                })
                .and_then(Result::ok)
                .unwrap_or_default();
            combined.extend(request.folders.iter().cloned());
            if combined.len() >= 2 {
                match native_vscode_host::workspace::write_untitled_workspace(
                    &self.backend.data_root,
                    &combined,
                ) {
                    Ok(ws) => {
                        request.workspace_file = Some(ws);
                        request.folders.clear();
                    }
                    Err(error) => {
                        crate::host_log!("WARN", "failed to write untitled workspace: {error}");
                        let _ = reply.send(cli::ControlReply::Reject);
                        return;
                    }
                }
            } else {
                request.folders = combined;
            }
        }
        if request.folders.len() > 1 {
            crate::host_log!(
                "WARN",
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
        let url = request_url(
            &base,
            authority,
            &request,
            &self.backend.wsl,
            &self.backend.ssh,
            &self.backend.docker,
        );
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
    pub(crate) fn on_open(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        url: String,
        reuse: bool,
    ) {
        // VS Code Web drops `wsl=`/`ssh=` and their keys when the Workbench
        // opens a folder or workspace from a remote window: it navigates to
        // `?folder=vscode-remote://localhost:<proxy_port>/<linux_path>` using
        // the remote authority this host put in the page configuration.
        // Translate a host-signed window's proxy authority back into a signed
        // remote URL before routing. A signed remote source may only switch
        // within its own live target; a local source may open any live session.
        let source = self.pages.get(&id);
        let source_remote = source.and_then(|page| page.remote.clone());
        let source_signed = source
            .and_then(|page| {
                let current = page
                    .current_url
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let query = current.split_once('?')?.1.split('#').next()?;
                match &source_remote {
                    Some(cli::RemoteTarget::Container { .. }) => {
                        native_vscode_host::docker::query_param(query, "containerKey")
                    }
                    Some(cli::RemoteTarget::Ssh { .. }) => {
                        native_vscode_host::ssh::query_param(query, "sshKey")
                    }
                    _ => native_vscode_host::wsl::query_param(query, "wslKey"),
                }
            })
            .as_deref()
            == Some(match &source_remote {
                Some(cli::RemoteTarget::Container { .. }) => self.backend.docker.key(),
                Some(cli::RemoteTarget::Ssh { .. }) => self.backend.ssh.key(),
                _ => self.backend.wsl.key(),
            });
        let url = match translate_remote_open_url(
            &url,
            &self.backend.url,
            source_remote.as_ref(),
            source_signed,
            &self.backend.wsl,
            &self.backend.ssh,
            &self.backend.docker,
        ) {
            Ok(Some((is_workspace, remote, linux_path))) => {
                let path = Path::new(&linux_path);
                if is_workspace {
                    remote_workbench_workspace_url(
                        &self.backend.url,
                        &remote,
                        path,
                        &self.backend.wsl,
                        &self.backend.ssh,
                        &self.backend.docker,
                    )
                } else {
                    remote_workbench_url(
                        &self.backend.url,
                        &remote,
                        Some(path),
                        &self.backend.wsl,
                        &self.backend.ssh,
                        &self.backend.docker,
                    )
                }
            }
            Ok(None) => url,
            Err(RemoteTranslationError::Malformed) => {
                Self::report_missing_folder(Path::new(""));
                return;
            }
            Err(RemoteTranslationError::StaleAuthority) => {
                Self::show_message(
                    "Open Folder",
                    "This remote workspace belongs to an earlier session. Reopen it from Open Folder in WSL or SSH, the taskbar Jump List, or the command line.",
                );
                return;
            }
            Err(RemoteTranslationError::CrossDistro) => {
                Self::show_message(
                    "Open Folder",
                    "Open folders in another remote from the taskbar Jump List or the command line.",
                );
                return;
            }
            Err(RemoteTranslationError::UnsignedSource) => {
                Self::report_missing_folder(Path::new(""));
                return;
            }
        };
        if let Some(folder) = Self::missing_target(&url, &self.backend.url) {
            Self::report_missing_folder(&folder);
            return;
        }
        // The workspace file is edited in a tab outside every folder root.
        if let Ok(Some(file)) = Self::workspace_from_open_url(&url, &self.backend.url) {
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
    /// Loads `url` into an existing window, pointing its file service at the
    /// URL's target first. A URL that names no workspace keeps the one the
    /// window already shows. False when that window cannot show the URL: its
    /// initialization script bakes in another target's connection token.
    pub(crate) fn reuse_window(&mut self, id: WindowId, url: &str) -> bool {
        let events = self.events.clone();
        let backend_url = self.backend.url.clone();
        let Some(page) = self.pages.get(&id) else {
            return false;
        };
        if !Self::reusable_for(page.remote.as_ref(), url) {
            return false;
        }
        let previous = page
            .current_url
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // A relaunch that names no workspace of its own (files, goto, diff,
        // profile, or no arguments) opens them in the workspace this window
        // shows instead of reloading it empty.
        let carried = carry_window_target(url, &previous);
        let url = carried.as_deref().unwrap_or(url);
        let roots = match Self::roots_for_url(url, &backend_url) {
            Some(Ok(roots)) => Some(roots),
            Some(Err(error)) => {
                crate::host_log!("ERROR", "read window workspace: {error}");
                return false;
            }
            None => None,
        };
        // Authorize before loading, so a refusal leaves the window unchanged.
        if let Some(roots) = &roots {
            if let Err(error) = page.service.allow_roots(roots) {
                crate::host_log!("ERROR", "allow window roots: {error}");
                return false;
            }
        }
        // The navigation this load starts must read as a reload, or the
        // handler would intercept it as another switch forever.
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
            crate::host_log!("WARN", "reuse window: {error}");
            return false;
        }
        // Swap the roots only after the load started: a failed load must
        // leave the old workspace served.
        if let Some(roots) = roots {
            queue_roots_update(page.service.clone(), events, id, String::new(), roots);
        }
        self.last_opened_window = Some(id);
        self.save_session();
        true
    }
    /// Whether a navigation target belongs to the Workbench window at `source`:
    /// the scheme and authority must match exactly, so a look-alike host is not
    /// mistaken for the local Workbench.
    pub(crate) fn same_window_origin(target: &wry::http::Uri, source: &wry::http::Uri) -> bool {
        target.scheme() == source.scheme() && target.authority() == source.authority()
    }
    /// Whether a window created for `page_wsl` can show `url`. The WebView's
    /// initialization script is fixed at creation and carries the connection
    /// token of that first target, so only the same remote target may reuse it.
    pub(crate) fn reusable_for(page_remote: Option<&cli::RemoteTarget>, url: &str) -> bool {
        let target_remote = native_vscode_host::docker::container_target(url)
            .map(|(container, _)| cli::RemoteTarget::Container { container })
            .or_else(|| {
                native_vscode_host::ssh::ssh_target(url)
                    .map(|(host, _)| cli::RemoteTarget::Ssh { host })
            })
            .or_else(|| {
                native_vscode_host::wsl::wsl_target(url)
                    .map(|(distro, _)| cli::RemoteTarget::Wsl { distro })
            });
        page_remote == target_remote.as_ref()
    }
    /// Whether a Workbench URL asks to switch the opened folder or workspace.
    pub(crate) fn switches_workspace(url: &str) -> bool {
        let Some((_, query)) = url.split_once('?') else {
            return false;
        };
        let query = query.split('#').next().unwrap_or(query);
        query
            .split('&')
            .any(|pair| matches!(pair.split('=').next(), Some("folder" | "workspace")))
    }
    /// A workspace URL whose folder is gone or whose target is malformed:
    /// navigating there would load a workspace the file service cannot serve.
    /// A malformed target returns a sentinel empty path so callers block
    /// navigation the same way a missing folder does.
    pub(crate) fn missing_target(url: &str, backend_url: &str) -> Option<PathBuf> {
        match Self::folder_from_open_url(url, backend_url) {
            Ok(Some(folder)) if folder.is_dir() => None,
            Ok(Some(folder)) => Some(folder),
            Ok(None) => None,
            Err(()) => Some(PathBuf::new()),
        }
    }
    /// Blocking dialog on the UI thread; every caller is a user gesture,
    /// so nothing else needs that thread until it is dismissed.
    pub(crate) fn show_message(title: &str, message: &str) {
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
    /// An empty path is the sentinel for a malformed target, not a real
    /// folder, so it gets its own message.
    pub(crate) fn report_missing_folder(folder: &Path) {
        let message = if folder.as_os_str().is_empty() {
            "The folder target is malformed, so this window kept its current workspace.".to_owned()
        } else {
            format!(
                "{}\n\nThe folder is no longer available, so this window kept its current workspace.",
                folder.display()
            )
        };
        Self::show_message("Open Folder", &message);
    }
    /// Extracts a remote `vscode-remote://<host>/<path>` target from `?folder=`
    /// or `?workspace=` when `<host>` is not this local host's authority.
    /// Returns `Err(())` for malformed percent-encoding or a missing URI path.
    /// `Ok(None)` means the URL is local or names no folder/workspace.
    pub(crate) fn remote_open_url_target(
        url: &str,
        backend_url: &str,
    ) -> Result<Option<(bool, String, String)>, ()> {
        let local_authority = backend_url
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let Some(query) = url
            .split_once('?')
            .map(|(_, q)| q.split('#').next().unwrap_or(q))
        else {
            return Ok(None);
        };
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key != "folder" && key != "workspace" {
                continue;
            }
            let decoded = Self::percent_decode(value).ok_or(())?;
            let Some(("vscode-remote", rest)) = decoded.split_once("://") else {
                continue;
            };
            let (host, raw_path) = rest.split_once('/').ok_or(())?;
            if host == local_authority {
                continue;
            }
            let decoded_path = Self::percent_decode(raw_path).ok_or(())?;
            let linux_path = if decoded_path.starts_with('/') {
                decoded_path
            } else {
                format!("/{decoded_path}")
            };
            return Ok(Some((key == "workspace", host.to_owned(), linux_path)));
        }
        Ok(None)
    }
    /// The target a window URL opens: `(is_workspace, path)`. Folder and
    /// workspace URLs carry it percent-encoded in the query, plain window
    /// URLs carry none. `Err(())` means a `folder=`/`workspace=` key is
    /// present but its value is malformed (undecodable), which must be
    /// rejected rather than treated as an absent target; `Ok(None)` means
    /// the URL names no target at all.
    pub(crate) fn open_url_target(
        url: &str,
        backend_url: &str,
    ) -> Result<Option<(bool, PathBuf)>, ()> {
        let authority = backend_url
            .trim_start_matches("http://")
            .trim_end_matches(char::from(47));
        let Some(query) = url
            .split_once('?')
            .map(|(_, q)| q.split('#').next().unwrap_or(q))
        else {
            return Ok(None);
        };
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key != "folder" && key != "workspace" {
                continue;
            }
            let Some(decoded) = Self::percent_decode(value) else {
                return Err(());
            };
            // Open URLs carry a full vscode-remote URI on this backend; a
            // bare path is accepted as-is, anything else is not servable here.
            let path = match decoded.split_once("://") {
                Some(("vscode-remote", rest)) => {
                    let Some((host, path)) = rest.split_once('/') else {
                        return Err(());
                    };
                    if host != authority {
                        continue;
                    }
                    // The URI path is percent-encoded a second time.
                    match Self::percent_decode(path) {
                        Some(decoded) => decoded,
                        None => return Err(()),
                    }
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
                return Ok(Some((key == "workspace", path)));
            }
        }
        Ok(None)
    }
    /// The directory a window URL opens: a workspace file roots the window
    /// at its directory.
    pub(crate) fn folder_from_open_url(
        url: &str,
        backend_url: &str,
    ) -> Result<Option<PathBuf>, ()> {
        let Some((workspace, path)) = Self::open_url_target(url, backend_url)? else {
            return Ok(None);
        };
        if !workspace {
            return Ok(Some(path));
        }
        let parent = path.parent().map(Path::to_path_buf);
        Ok(parent.or(Some(path)))
    }
    /// The `.code-workspace` file a window URL opens, if any.
    pub(crate) fn workspace_from_open_url(
        url: &str,
        backend_url: &str,
    ) -> Result<Option<PathBuf>, ()> {
        let Some((workspace, path)) = Self::open_url_target(url, backend_url)? else {
            return Ok(None);
        };
        Ok(workspace.then_some(path))
    }
    /// The Windows roots a window URL serves, when it names a target: none for
    /// a remote window, the workspace file's folders, or the one folder. A
    /// workspace file that cannot be read is an error, not an empty jail. A
    /// malformed target is an error so the window is not opened at all.
    pub(crate) fn roots_for_url(
        url: &str,
        backend_url: &str,
    ) -> Option<std::io::Result<Vec<PathBuf>>> {
        if native_vscode_host::wsl::wsl_target(url).is_some()
            || native_vscode_host::ssh::ssh_target(url).is_some()
            || native_vscode_host::docker::container_target(url).is_some()
        {
            return Some(Ok(Vec::new()));
        }
        match Self::workspace_from_open_url(url, backend_url) {
            Ok(Some(file)) => return Some(native_vscode_host::workspace::folders(&file)),
            Ok(None) => {}
            Err(()) => {
                return Some(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "malformed workspace target",
                )));
            }
        }
        match Self::folder_from_open_url(url, backend_url) {
            Ok(Some(folder)) => Some(Ok(vec![folder])),
            Ok(None) => Some(Ok(Vec::new())),
            Err(()) => Some(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "malformed folder target",
            ))),
        }
    }
    /// The history entry a window URL opens, once it opened.
    pub(crate) fn recent_entry_for_url(
        url: &str,
        backend_url: &str,
    ) -> Option<native_vscode_host::workspace_state::RecentEntry> {
        if let Some((container, folder)) = native_vscode_host::docker::container_target(url) {
            let workspace = native_vscode_host::docker::container_workspace_target(url)
                .and_then(|(_, workspace)| workspace);
            return workspace.or(folder).map(|path| {
                native_vscode_host::workspace_state::RecentEntry::Container { container, path }
            });
        }
        if let Some((host, folder)) = native_vscode_host::ssh::ssh_target(url) {
            let workspace = native_vscode_host::ssh::ssh_workspace_target(url)
                .and_then(|(_, workspace)| workspace);
            return workspace
                .or(folder)
                .map(|path| native_vscode_host::workspace_state::RecentEntry::Ssh { host, path });
        }
        if let Some((distro, folder)) = native_vscode_host::wsl::wsl_target(url) {
            let workspace = native_vscode_host::wsl::wsl_workspace_target(url)
                .and_then(|(_, workspace)| workspace);
            return workspace.or(folder).map(|path| {
                native_vscode_host::workspace_state::RecentEntry::Wsl { distro, path }
            });
        }
        let path = match Self::workspace_from_open_url(url, backend_url) {
            Ok(Some(path)) => Some(path),
            Ok(None) => Self::folder_from_open_url(url, backend_url).ok().flatten(),
            Err(()) => None,
        }?;
        Some(native_vscode_host::workspace_state::RecentEntry::Local { path })
    }
    /// Percent-decodes one query value; invalid escapes decline the switch.
    pub(crate) fn percent_decode(value: &str) -> Option<String> {
        let bytes = value.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let high = (*bytes.get(index + 1)? as char).to_digit(16)?;
                let low = (*bytes.get(index + 2)? as char).to_digit(16)?;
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
    pub(crate) fn normalize_path(path: &Path) -> String {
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
    pub(crate) fn same_workspace(left: &Path, right: &Path) -> bool {
        match (left.canonicalize(), right.canonicalize()) {
            (Ok(left), Ok(right)) => left == right,
            // A deleted folder cannot canonicalize; fall back to a normalized
            // spelling so the folder that is already open still counts as itself.
            _ => Self::normalize_path(left) == Self::normalize_path(right),
        }
    }
}
/// Why a Workbench folder/workspace URL could not be translated to a signed
/// WSL target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteTranslationError {
    Malformed,
    UnsignedSource,
    StaleAuthority,
    CrossDistro,
}

/// Folder/workspace URLs in a WSL window sometimes carry a bare rooted Linux
/// path instead of a full `vscode-remote://` URI. Only a host-signed WSL
/// window may interpret those as Linux paths; Windows drive paths are left to
/// the local handler.
fn bare_linux_open_url_target(url: &str) -> Result<Option<(bool, String)>, ()> {
    let Some(query) = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
    else {
        return Ok(None);
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != "folder" && key != "workspace" {
            continue;
        }
        let decoded = App::percent_decode(value).ok_or(())?;
        let bytes = decoded.as_bytes();
        if !decoded.starts_with('/')
            || decoded.starts_with("//")
            || (bytes.get(1).is_some_and(u8::is_ascii_alphabetic) && bytes.get(2) == Some(&b':'))
        {
            continue;
        }
        return Ok(Some((key == "workspace", decoded)));
    }
    Ok(None)
}

/// Resolves which remote target may open a proxy URL. A signed remote source
/// may only switch within its own live target; a local source may open any
/// active session. An unknown authority is stale, and a different active
/// target is a refused cross-remote switch (the proxy port may have been reused).
pub(crate) fn translation_distro(
    source_remote: Option<&cli::RemoteTarget>,
    source_signed: bool,
    active_remote: Option<&cli::RemoteTarget>,
) -> Result<cli::RemoteTarget, RemoteTranslationError> {
    if let Some(source) = source_remote {
        if !source_signed {
            return Err(RemoteTranslationError::UnsignedSource);
        }
        match active_remote {
            Some(active) if active == source => Ok(source.clone()),
            Some(_) => Err(RemoteTranslationError::CrossDistro),
            None => Err(RemoteTranslationError::StaleAuthority),
        }
    } else {
        active_remote
            .cloned()
            .ok_or(RemoteTranslationError::StaleAuthority)
    }
}

/// Translates a Workbench `?folder=`/`?workspace=` navigation to a host-signed
/// remote URL when the target belongs to the source window's signed remote
/// session or to an active local-session proxy. Returns `(is_workspace, remote,
/// linux_path)`. A signed source may only switch within its own live remote:
/// an ephemeral proxy port can be reused by another backend after restart, so
/// binding the target to the source's remote prevents opening one backend's
/// Linux path in another.
#[allow(clippy::too_many_arguments)]
pub(crate) fn translate_remote_open_url(
    url: &str,
    backend_url: &str,
    source_remote: Option<&cli::RemoteTarget>,
    source_signed: bool,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> Result<Option<(bool, cli::RemoteTarget, String)>, RemoteTranslationError> {
    let remote = App::remote_open_url_target(url, backend_url)
        .map_err(|_| RemoteTranslationError::Malformed)?;
    if let Some((is_workspace, authority, linux_path)) = remote {
        let active = wsl
            .distro_for_authority(&authority)
            .map(|distro| cli::RemoteTarget::Wsl { distro })
            .or_else(|| {
                ssh.host_for_authority(&authority)
                    .map(|host| cli::RemoteTarget::Ssh { host })
            })
            .or_else(|| {
                docker
                    .host_for_authority(&authority)
                    .map(|container| cli::RemoteTarget::Container { container })
            });
        let target = translation_distro(source_remote, source_signed, active.as_ref())?;
        if native_vscode_host::wsl::validate_linux_path(&linux_path).is_err() {
            return Err(RemoteTranslationError::Malformed);
        }
        return Ok(Some((is_workspace, target, linux_path)));
    }
    if source_signed {
        if let Some(source) = source_remote {
            if let Some((is_workspace, linux_path)) =
                bare_linux_open_url_target(url).map_err(|_| RemoteTranslationError::Malformed)?
            {
                if native_vscode_host::wsl::validate_linux_path(&linux_path).is_err() {
                    return Err(RemoteTranslationError::Malformed);
                }
                return Ok(Some((is_workspace, source.clone(), linux_path)));
            }
        }
    }
    Ok(None)
}

/// The value of one query pair, when the pair carries that key.
fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        pair.split_once('=')
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v)
    })
}

/// Carries the folder/workspace of an open window onto a remote request
/// that names neither (a bare `--goto`/`--diff` position). The incoming URL
/// already carries the transport and its key; the current window's
/// `wslFolder`/`wslWorkspace` or `sshFolder`/`sshWorkspace` pairs are appended
/// when the incoming URL lacks them. Returns `None` when the current window
/// is not the same remote or carries no target of its own.
fn carry_remote_target(incoming: &str, current: &str) -> Option<String> {
    let (transport_param, folder_param, workspace_param) =
        if native_vscode_host::wsl::wsl_target(incoming).is_some() {
            ("wsl", "wslFolder", "wslWorkspace")
        } else if native_vscode_host::ssh::ssh_target(incoming).is_some() {
            ("ssh", "sshFolder", "sshWorkspace")
        } else if native_vscode_host::docker::container_target(incoming).is_some() {
            ("container", "containerFolder", "containerWorkspace")
        } else {
            return None;
        };
    let (head, tail) = match incoming.split_once('?') {
        Some((head, tail)) => (head, tail),
        None => return None,
    };
    let query_tail = tail.split('#').next().unwrap_or(tail);
    // A remote request that names its own folder OR workspace is switching
    // targets, not inheriting one. Both kinds may appear on a URL and the
    // renderer prefers workspace over folder, so carrying the opposite kind
    // from the old window would silently reload the old target.
    if query_tail.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(key, _)| key == folder_param || key == workspace_param)
    }) {
        return None;
    }
    // The current window must be the very same remote: another transport,
    // another distro or host, or a local window never receives the remote
    // payload.
    let incoming_value = query_value(query_tail, transport_param)?;
    let current_query = current.split_once('?')?.1.split('#').next()?;
    if query_value(current_query, transport_param) != Some(incoming_value) {
        return None;
    }
    let kept: Vec<&str> = current_query
        .split('&')
        .filter(|pair| {
            matches!(pair.split_once('='), Some((key, _)) if key == folder_param || key == workspace_param)
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    let present: Vec<&str> = tail.split('&').collect();
    let extra: Vec<String> = kept
        .into_iter()
        .filter(|pair| {
            let (key, _) = pair.split_once('=').unwrap_or((pair, ""));
            !present
                .iter()
                .any(|candidate| candidate.split_once('=').is_some_and(|(k, _)| k == key))
        })
        .map(str::to_owned)
        .collect();
    if extra.is_empty() {
        return None;
    }
    let merged = if tail.is_empty() {
        extra.join("&")
    } else {
        format!("{tail}&{}", extra.join("&"))
    };
    Some(format!("{head}?{merged}"))
}

/// Keeps the workspace a window already shows when `incoming` names none:
/// a relaunch that only carries files, a goto/diff position, a profile or no
/// arguments opens them inside that workspace instead of reloading the window
/// empty. Returns the URL to load instead of `incoming`, or `None` when
/// `incoming` names a target of its own or `current` has none to keep.
pub(crate) fn carry_window_target(incoming: &str, current: &str) -> Option<String> {
    if App::switches_workspace(incoming) {
        return None;
    }
    // A remote request that names no folder/workspace (a bare --goto/--diff
    // position) reuses the folder/workspace of an already-open window on
    // the same remote and keeps the new payload. A window on another remote
    // or a local window is never stuffed with a remote payload.
    if let Some(carried) = carry_remote_target(incoming, current) {
        return Some(carried);
    }
    if native_vscode_host::wsl::wsl_target(incoming).is_some()
        || native_vscode_host::ssh::ssh_target(incoming).is_some()
        || native_vscode_host::docker::container_target(incoming).is_some()
    {
        return None;
    }
    // Only the target-bearing pairs survive: the old payload and wait marker
    // belong to the previous launch.
    let (_, query) = current.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| matches!(pair.split_once('='), Some(("folder" | "workspace", _))))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let carried = kept.join("&");
    let (head, tail) = match incoming.split_once('?') {
        Some((head, tail)) => (head, tail),
        None => (incoming, ""),
    };
    Some(if tail.is_empty() {
        format!("{head}?{carried}")
    } else {
        format!("{head}?{carried}&{tail}")
    })
}
/// The URL one handoff request opens: its target plus the CLI payload.
pub(crate) fn request_url(
    base: &str,
    authority: &str,
    request: &cli::OpenRequest,
    wsl: &native_vscode_host::wsl::WslManager,
    ssh: &native_vscode_host::ssh::SshManager,
    docker: &native_vscode_host::docker::DockerManager,
) -> String {
    if let Some(remote) = &request.remote {
        let url = remote_request_url(base, remote, request, wsl, ssh, docker);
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
pub(crate) fn recent_entry(
    request: &cli::OpenRequest,
) -> Option<native_vscode_host::workspace_state::RecentEntry> {
    if let Some(remote) = &request.remote {
        let target = request
            .workspace_file
            .as_ref()
            .or_else(|| request.folders.first())?;
        let path = target.to_string_lossy().into_owned();
        return match remote {
            cli::RemoteTarget::Wsl { distro } => {
                Some(native_vscode_host::workspace_state::RecentEntry::Wsl {
                    distro: distro.clone(),
                    path,
                })
            }
            cli::RemoteTarget::Ssh { host } => {
                Some(native_vscode_host::workspace_state::RecentEntry::Ssh {
                    host: host.clone(),
                    path,
                })
            }
            cli::RemoteTarget::Container { container } => Some(
                native_vscode_host::workspace_state::RecentEntry::Container {
                    container: container.clone(),
                    path,
                },
            ),
        };
    }
    request
        .workspace_file
        .clone()
        .or_else(|| request.folders.first().cloned())
        .map(|path| native_vscode_host::workspace_state::RecentEntry::Local { path })
}
