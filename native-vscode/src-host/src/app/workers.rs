//! Background workers for secrets and root-list rebuilds, plus the IPC
//! message handlers that feed them. Jobs run on dedicated threads so the
//! WebView2 message thread stays free.

use super::cli_setup::{
    container_workbench_url, remote_workbench_workspace_url, ssh_workbench_url, wsl_workbench_url,
};
use super::*;
use native_vscode_host::launch::{self as cli};
impl App {
    pub(crate) fn on_read(&mut self, id: WindowId, read: LargeRead) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.deliver(read) {
                native_vscode_host::host_log!("WARN", "native I/O delivery: {error}");
            }
        }
    }
    pub(crate) fn on_open_files(
        &mut self,
        id: WindowId,
        request: String,
        options: serde_json::Value,
    ) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.open_files(&request, options) {
                native_vscode_host::host_log!("WARN", "native file dialog: {error}");
            }
        }
    }
    pub(crate) fn on_save_file(
        &mut self,
        id: WindowId,
        request: String,
        options: serde_json::Value,
    ) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.save_file(&request, &options) {
                native_vscode_host::host_log!("WARN", "native save dialog: {error}");
            }
        }
    }
    pub(crate) fn on_open_folder(
        &mut self,
        id: WindowId,
        request: String,
        options: serde_json::Value,
    ) {
        let reuse = options["newWindow"].as_bool() != Some(true);
        if let Some(requested) = options["localPath"].as_str() {
            let requested_path = Path::new(requested);
            let allowed = native_vscode_host::workspace_state::load_recent(&self.vendor)
                .into_iter()
                .find_map(|entry| match entry {
                    native_vscode_host::workspace_state::RecentEntry::Local { path }
                        if path == requested_path =>
                    {
                        Some(path)
                    }
                    _ => None,
                });
            let Some(local_path) = allowed else {
                native_vscode_host::host_log!(
                    "WARN",
                    "open recent local workspace rejected: not in recent list"
                );
                return;
            };
            let authority = self
                .backend
                .url
                .trim_start_matches("http://")
                .trim_end_matches('/');
            let url = if local_path.is_dir() {
                cli::folder_url(&self.backend.url, authority, &local_path)
            } else if local_path.is_file() {
                cli::workspace_url(&self.backend.url, authority, &local_path)
            } else {
                App::show_message(
                    "Open Recent Workspace",
                    "Selected recent workspace no longer exists on disk.",
                );
                return;
            };
            if let Err(error) = self.events.send_event(AppEvent::Open(id, url, reuse)) {
                native_vscode_host::host_log!("WARN", "queue recent local window: {error}");
            }
            return;
        }
        // `Open Folder in WSL` already picked the distro and the Linux folder
        // in the Workbench, so no Windows dialog runs: the signed URL reuses
        // the window when it belongs to the same distro and opens a new one
        // when switching distro or leaving a local window.
        if let Some(distro) = options["wslDistro"].as_str() {
            let folder = options["wslFolder"]
                .as_str()
                .map(str::trim)
                .filter(|f| !f.is_empty());
            let remote = match cli::RemoteTarget::parse(&format!("wsl+{distro}")) {
                Ok(remote) => remote,
                Err(error) => {
                    native_vscode_host::host_log!("WARN", "open WSL folder: {error}");
                    return;
                }
            };
            if let Some(folder) = folder {
                if let Err(error) = native_vscode_host::wsl::validate_linux_path(folder) {
                    native_vscode_host::host_log!("WARN", "open WSL folder: {error}");
                    return;
                }
            }
            let url = if let Some(ws) = folder.filter(|f| f.ends_with(".code-workspace")) {
                remote_workbench_workspace_url(
                    &self.backend.url,
                    &remote,
                    Path::new(ws),
                    &self.backend.wsl,
                    &self.backend.ssh,
                    &self.backend.docker,
                )
            } else {
                wsl_workbench_url(
                    &self.backend.url,
                    &remote,
                    folder.map(Path::new),
                    &self.backend.wsl,
                )
            };
            if let Err(error) = self.events.send_event(AppEvent::Open(id, url, reuse)) {
                native_vscode_host::host_log!("WARN", "queue WSL window: {error}");
            }
            return;
        }
        // `Open Folder in SSH` picked the host and Linux folder in the
        // Workbench; reuse the window when it belongs to the same host.
        if let Some(host) = options["sshHost"].as_str() {
            let folder = options["sshFolder"]
                .as_str()
                .map(str::trim)
                .filter(|f| !f.is_empty());
            let remote = match cli::RemoteTarget::parse(&format!("ssh-remote+{host}")) {
                Ok(remote) => remote,
                Err(error) => {
                    native_vscode_host::host_log!("WARN", "open SSH folder: {error}");
                    App::show_message("Open Folder in SSH", &error);
                    return;
                }
            };
            if let Some(folder) = folder {
                if let Err(error) = native_vscode_host::wsl::validate_linux_path(folder) {
                    native_vscode_host::host_log!("WARN", "open SSH folder: {error}");
                    App::show_message("Open Folder in SSH", &error);
                    return;
                }
            }
            let url = if let Some(ws) = folder.filter(|f| f.ends_with(".code-workspace")) {
                remote_workbench_workspace_url(
                    &self.backend.url,
                    &remote,
                    Path::new(ws),
                    &self.backend.wsl,
                    &self.backend.ssh,
                    &self.backend.docker,
                )
            } else {
                ssh_workbench_url(
                    &self.backend.url,
                    &remote,
                    folder.map(Path::new),
                    &self.backend.ssh,
                )
            };
            if let Err(error) = self.events.send_event(AppEvent::Open(id, url, reuse)) {
                native_vscode_host::host_log!("WARN", "queue SSH window: {error}");
            }
            return;
        }
        if let (Some(container), Some(folder)) = (
            options["containerName"].as_str(),
            options["containerFolder"].as_str(),
        ) {
            let remote = match cli::RemoteTarget::parse(&format!("attached-container+{container}"))
            {
                Ok(remote) => remote,
                Err(error) => {
                    native_vscode_host::host_log!("WARN", "attach container: {error}");
                    App::show_message("Attach to Running Container", &error);
                    return;
                }
            };
            if native_vscode_host::wsl::validate_linux_path(folder).is_err() {
                let message = format!("invalid container path: {folder}");
                native_vscode_host::host_log!("WARN", "attach container: {message}");
                App::show_message("Attach to Running Container", &message);
                return;
            }
            let url = if folder.ends_with(".code-workspace") {
                remote_workbench_workspace_url(
                    &self.backend.url,
                    &remote,
                    Path::new(folder),
                    &self.backend.wsl,
                    &self.backend.ssh,
                    &self.backend.docker,
                )
            } else {
                container_workbench_url(
                    &self.backend.url,
                    &remote,
                    Some(Path::new(folder)),
                    &self.backend.docker,
                )
            };
            if let Err(error) = self.events.send_event(AppEvent::Open(id, url, reuse)) {
                native_vscode_host::host_log!("WARN", "queue container window: {error}");
            }
            return;
        }
        if options["reopenDevContainer"].as_bool() == Some(true) {
            let workspace_root = self.pages.get(&id).and_then(|page| {
                if page.remote.is_some() {
                    None
                } else {
                    page.service.primary_root()
                }
            });
            let Some(workspace_root) = workspace_root else {
                App::show_message(
                    "Reopen in Container",
                    "Open a local folder with .devcontainer/devcontainer.json first.",
                );
                return;
            };
            let backend_url = self.backend.url.clone();
            let docker = self.backend.docker.clone();
            let events = self.events.clone();
            let rebuild = options["rebuildDevContainer"].as_bool() == Some(true);
            let runtime = self.backend.runtime.clone();
            drop(self.backend.runtime.spawn(async move {
                let progress_events = events.clone();
                let log_events = events.clone();
                let ready =
                    match native_vscode_host::devcontainer::reopen_in_container_with_callbacks(
                        &workspace_root,
                        rebuild,
                        |stage| {
                            let _ = progress_events
                                .send_event(AppEvent::DevContainerProgress(id, stage.to_owned()));
                        },
                        move |line| {
                            let _ = log_events
                                .send_event(AppEvent::DevContainerLog(id, line.to_owned()));
                        },
                    )
                    .await
                    {
                        Ok(ready) => ready,
                        Err(error) => {
                            let _ = events
                                .send_event(AppEvent::DevContainerProgress(id, String::new()));
                            let _ = events.send_event(AppEvent::DevContainerLog(
                                id,
                                format!("[error] {error}"),
                            ));
                            native_vscode_host::host_log!("WARN", "reopen in container: {error}");
                            App::show_message("Reopen in Container", &error);
                            return;
                        }
                    };
                let remote = match cli::RemoteTarget::parse(&format!(
                    "attached-container+{}",
                    ready.container
                )) {
                    Ok(remote) => remote,
                    Err(error) => {
                        native_vscode_host::host_log!("WARN", "reopen in container: {error}");
                        App::show_message("Reopen in Container", &error);
                        return;
                    }
                };
                docker.set_container_user(&ready.container, ready.remote_user.as_deref());
                docker.set_container_env(&ready.container, &ready.remote_env);
                docker.set_ports_attributes(&ready.container, &ready.ports_attributes);
                docker.set_other_ports_attributes(
                    &ready.container,
                    ready.other_ports_attributes.as_ref(),
                );
                let _ = events.send_event(AppEvent::DevContainerProgress(id, String::new()));
                let _ = events.send_event(AppEvent::RegisterDevContainerShutdown(
                    ready.container.clone(),
                    ready.shutdown_target,
                ));
                let url = container_workbench_url(
                    &backend_url,
                    &remote,
                    Some(Path::new(&ready.workspace_folder)),
                    &docker,
                );
                if let Err(error) = events.send_event(AppEvent::Open(id, url, true)) {
                    native_vscode_host::host_log!("WARN", "queue devcontainer window: {error}");
                    return;
                }
                let extensions = if ready.reused {
                    Vec::new()
                } else {
                    ready.extensions
                };
                let settings = ready.settings;
                let ports: Vec<u16> = ready
                    .forward_ports
                    .into_iter()
                    .filter(|port| {
                        ready
                            .ports_attributes
                            .get(port)
                            .and_then(|attr| attr.on_auto_forward.as_deref())
                            != Some("ignore")
                    })
                    .collect();
                let container = ready.container.clone();
                let remote_user = ready.remote_user;
                drop(runtime.spawn(async move {
                    native_vscode_host::devcontainer::sync_gitconfig(
                        &container,
                        remote_user.as_deref(),
                    )
                    .await;
                    if ports.is_empty() && extensions.is_empty() && settings.is_empty() {
                        return;
                    }
                    if let Err(error) = docker.ensure_session(&container).await {
                        native_vscode_host::host_log!(
                            "WARN",
                            "devcontainer post-attach setup ({container}): {error}"
                        );
                        return;
                    }
                    if !settings.is_empty() {
                        native_vscode_host::devcontainer::apply_machine_settings(
                            &container,
                            remote_user.as_deref(),
                            &settings,
                        )
                        .await;
                    }
                    for port in ports {
                        if let Err(error) = docker.forward_port(&container, port, None).await {
                            native_vscode_host::host_log!(
                                "WARN",
                                "devcontainer auto-forward {container}:{port}: {error}"
                            );
                        }
                    }
                    if !extensions.is_empty() {
                        native_vscode_host::devcontainer::install_extensions(
                            &container,
                            remote_user.as_deref(),
                            &extensions,
                        )
                        .await;
                    }
                }));
            }));
            return;
        }
        if options["reopenLocally"].as_bool() == Some(true) {
            self.reopen_locally(id);
            return;
        }
        self.open_folder(id, &request, &options);
    }
    fn reopen_locally(&self, id: WindowId) {
        let remote = self.pages.get(&id).and_then(|page| page.remote.clone());
        match remote {
            Some(cli::RemoteTarget::Container { container }) => {
                let backend_url = self.backend.url.clone();
                let events = self.events.clone();
                drop(self.backend.runtime.spawn(async move {
                    let folder =
                        match native_vscode_host::devcontainer::local_workspace_for_container(
                            &container,
                        )
                        .await
                        {
                            Ok(folder) => folder,
                            Err(error) => {
                                native_vscode_host::host_log!("WARN", "reopen locally: {error}");
                                App::show_message("Reopen Folder Locally", &error);
                                return;
                            }
                        };
                    let authority = backend_url
                        .trim_start_matches("http://")
                        .trim_end_matches('/');
                    let url = cli::folder_url(&backend_url, authority, &folder);
                    if let Err(error) = events.send_event(AppEvent::Open(id, url, true)) {
                        native_vscode_host::host_log!("WARN", "queue local window: {error}");
                    }
                }));
            }
            Some(cli::RemoteTarget::Wsl { .. }) => {
                let current_url = self
                    .pages
                    .get(&id)
                    .and_then(|page| page.current_url.lock().ok().map(|u| u.clone()))
                    .unwrap_or_default();
                let local_folder = native_vscode_host::wsl::wsl_target(&current_url)
                    .and_then(|(_, folder)| folder)
                    .and_then(|linux_path| {
                        native_vscode_host::wsl::wsl_mnt_path_to_windows(&linux_path)
                    });
                let Some(folder) = local_folder else {
                    App::show_message(
                        "Reopen Folder Locally",
                        "Current WSL folder is not under /mnt/<drive> and cannot be reopened locally.",
                    );
                    return;
                };
                let authority = self
                    .backend
                    .url
                    .trim_start_matches("http://")
                    .trim_end_matches('/');
                let url = cli::folder_url(&self.backend.url, authority, Path::new(&folder));
                if let Err(error) = self.events.send_event(AppEvent::Open(id, url, true)) {
                    native_vscode_host::host_log!("WARN", "queue local window: {error}");
                }
            }
            _ => {
                App::show_message(
                    "Reopen Folder Locally",
                    "Current window is not connected to a Dev Container or WSL.",
                );
            }
        }
    }
    pub(crate) fn on_secret(&mut self, id: WindowId, request: String, data: serde_json::Value) {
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
                native_vscode_host::host_log!("WARN", "queue secret result: {error}");
            }
        }
    }
    pub(crate) fn on_secret_done(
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
                native_vscode_host::host_log!("WARN", "answer secret request: {error}");
            }
        }
    }
    pub(crate) fn on_files_changed(
        &mut self,
        id: WindowId,
        changes: Vec<(u32, String, u8)>,
        ack: std::sync::mpsc::Sender<()>,
    ) {
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.deliver_changes(changes) {
                native_vscode_host::host_log!("WARN", "workspace watch delivery: {error}");
            }
        }
        let _ = ack.send(());
    }
    /// Answers a root list the roots worker finished with.
    pub(crate) fn answer_roots(&mut self, id: WindowId, request: String, ok: bool) {
        if request.is_empty() {
            // A host-initiated root swap: no page request waits on it.
            return;
        }
        if let Some(page) = self.pages.get(&id) {
            if let Err(error) = page.native_io.answer_roots(&request, ok) {
                native_vscode_host::host_log!("WARN", "answer roots request: {error}");
            }
        }
    }
}
/// One in-flight secret request. They run in order on one worker thread:
/// the Workbench relies on set-then-get ordering, which a thread per
/// request would break.
pub(crate) struct SecretJob {
    id: WindowId,
    request: String,
    data: serde_json::Value,
}
pub(crate) fn secret_queue(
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
                    native_vscode_host::host_log!("WARN", "queue secret result: {error}");
                }
            }
        });
        sender
    })
}
/// Rebuilding the served roots opens every directory and restarts its
/// watchers, so it runs here instead of the WebView2 message thread. Jobs are
/// serialized: two root lists must never interleave their handles.
pub(crate) struct RootsJob {
    native_io: NativeIo,
    id: WindowId,
    request: String,
    roots: Vec<PathBuf>,
}
pub(crate) fn roots_queue(
    events: EventLoopProxy<AppEvent>,
) -> &'static std::sync::mpsc::Sender<RootsJob> {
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
                    native_vscode_host::host_log!("WARN", "roots update rejected: {error}");
                }
                let ok = result.is_ok();
                if let Err(error) = events.send_event(AppEvent::RootsDone(id, request, ok)) {
                    native_vscode_host::host_log!("WARN", "queue roots result: {error}");
                }
            }
        });
        sender
    })
}
/// Queues one root list for the worker; a missing worker still answers.
pub(crate) fn queue_roots_update(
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
