use crate::{
    management::{Event, Value as WireValue},
    native_io::{
        decode_percent, delete_locked, leaf_metadata, open_for_change, open_no_follow,
        rename_handle, trash_locked, uri, validate_name, ExternalFiles, LockedPath, NativeIo,
    },
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::Read,
    sync::{Arc, Mutex},
};
use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

/// Returns the Node.js / VS Code architecture tag for the compiled host.
pub fn host_node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Returns the VS Code gallery target platform for this Windows host build.
pub fn host_target_platform() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "win32-arm64"
    } else {
        "win32-x64"
    }
}

pub struct Data {
    environment: Value,
    extensions: crate::extensions::Extensions,
    gallery: crate::gallery::Gallery,
    operations: Mutex<()>,
    profiles: Mutex<()>,
    watches: Mutex<HashMap<String, crate::native_io::Watch>>,
    next_stream: Mutex<u32>,
    streams: Arc<Mutex<u32>>,
    handles: Mutex<HashMap<u32, File>>,
    handle_count: Mutex<u32>,
    known_loggers: Arc<Mutex<HashSet<PathBuf>>>,
    events: tokio::sync::broadcast::Sender<crate::management::Event>,
    stopped: tokio::sync::watch::Receiver<bool>,
    state: PathBuf,
    _state_dirs: Vec<File>,
    vendor: PathBuf,
    authority: String,
    external: ExternalFiles,
}

/// Upstream sends a webview sub-resource as path "/vscode-resource" plus the
/// JSON query {"requestResourcePath": "..."}; this decodes the real path back.
fn request_resource_path(query: &str) -> Option<String> {
    serde_json::from_str::<Value>(query)
        .ok()?
        .get("requestResourcePath")?
        .as_str()
        .map(str::to_owned)
}

fn scan_logger_paths(state: &Path) -> Vec<PathBuf> {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>, depth: u8) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if path.extension().is_some_and(|ext| ext == "log") {
                    out.push(path);
                }
            } else if path.is_dir() {
                collect(&path, out, depth + 1);
            }
        }
    }
    let root = state.join("logs").join("exthost");
    let mut files = Vec::new();
    collect(&root, &mut files, 0);
    files.sort();
    files
}

fn logger_item(path: &Path, root: &Path, authority: &str) -> Value {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let file = parts.last().cloned().unwrap_or_default();
    let name = file.strip_suffix(".log").unwrap_or(&file).to_owned();
    let mut id_parts = parts[..parts.len().saturating_sub(1)].to_vec();
    id_parts.push(name.clone());
    json!({
        "resource": uri(path, authority),
        "id": id_parts.join("/"),
        "name": name,
    })
}

fn spawn_logger_watcher(
    state: PathBuf,
    authority: String,
    events: tokio::sync::broadcast::Sender<crate::management::Event>,
    known: Arc<Mutex<HashSet<PathBuf>>>,
    stopped: tokio::sync::watch::Receiver<bool>,
) {
    let _ = std::thread::Builder::new()
        .name("logger-watcher".into())
        .spawn(move || {
            let root = state.join("logs").join("exthost");
            loop {
                if *stopped.borrow() {
                    break;
                }
                let current: HashSet<PathBuf> = scan_logger_paths(&state).into_iter().collect();
                let added: Vec<Value> = {
                    let mut known = known.lock().unwrap();
                    let added: Vec<PathBuf> = current.difference(&*known).cloned().collect();
                    if !added.is_empty() {
                        known.extend(current.iter().cloned());
                    }
                    let mut sorted = added;
                    sorted.sort();
                    sorted
                        .iter()
                        .map(|path| logger_item(path, &root, &authority))
                        .collect::<Vec<_>>()
                };
                if !added.is_empty() {
                    let _ = events.send(crate::management::Event {
                        channel: "logger".into(),
                        name: "onDidChangeLoggers".into(),
                        destination: None,
                        session: None,
                        body: WireValue::Json(json!({ "added": added, "removed": [] })),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
}

impl Data {
    pub fn load(vendor: &Path, authority: &str) -> Result<Self> {
        let (_, stopped) = tokio::sync::watch::channel(false);
        Self::load_with_shutdown(vendor, authority, stopped)
    }

    pub fn load_with_shutdown(
        vendor: &Path,
        authority: &str,
        stopped: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        let vendor = vendor.canonicalize()?;
        let state = crate::data_root::state(&vendor);
        let state_dirs = LockedPath::directory(&state, true)?;
        for directory in [
            "profiles/default/globalStorage",
            "profiles/default/snippets",
            "profiles/default/prompts",
            "profiles/default/agentPlugins",
            "extensions",
            "cache",
            "tmp",
            "User",
            "logs/exthost",
            "globalStorage",
            "workspaceStorage",
            "localHistory",
            "user",
        ] {
            LockedPath::directory(&state.join(directory), true)?;
        }
        let r = |p: &str| uri(&state.join(p), authority);
        let mut environment = json!({"pid":std::process::id(),"execPath":vendor.join("vscode-server/node.exe"),"os":1,"arch":host_node_arch(),"marks":[],"useHostProxy":false,"profiles":{"home":r("profiles"),"all":[]},"isUnsupportedGlibc":false});
        environment["profiles"]["all"] = Value::Array(profile_list(&state, authority)?);
        environment["appRoot"] = uri(&vendor.join("vscode-server"), authority);
        for (key, file) in [
            ("tmpDir", "tmp"),
            ("settingsPath", "User/machine-settings.json"),
            ("mcpResource", "mcp.json"),
            ("logsPath", "logs"),
            ("extensionHostLogsPath", "logs/exthost"),
            ("globalStorageHome", "globalStorage"),
            ("workspaceStorageHome", "workspaceStorage"),
            ("localHistoryHome", "localHistory"),
            ("userHome", "user"),
        ] {
            environment[key] = r(file);
        }
        let (events_sender, _) = tokio::sync::broadcast::channel(128);
        let known_loggers = Arc::new(Mutex::new(
            scan_logger_paths(&state)
                .into_iter()
                .collect::<HashSet<PathBuf>>(),
        ));
        spawn_logger_watcher(
            state.clone(),
            authority.to_owned(),
            events_sender.clone(),
            known_loggers.clone(),
            stopped.clone(),
        );
        Ok(Self {
            environment,
            extensions: crate::extensions::Extensions::new(&vendor, &state, authority)?,
            gallery: crate::gallery::Gallery::load(&vendor, &state),
            operations: Mutex::new(()),
            profiles: Mutex::new(()),
            watches: Mutex::new(HashMap::new()),
            next_stream: Mutex::new(0),
            streams: Arc::new(Mutex::new(0)),
            handles: Mutex::new(HashMap::new()),
            handle_count: Mutex::new(0),
            events: events_sender,
            known_loggers,
            stopped,
            state,
            _state_dirs: state_dirs,
            vendor,
            authority: authority.to_owned(),
            external: ExternalFiles::default(),
        })
    }

    pub fn set_external_files(&mut self, external: ExternalFiles) {
        self.external = external;
    }

    pub fn route(
        &self,
        channel: &str,
        method: &str,
        args: &WireValue,
    ) -> Result<Option<WireValue>> {
        if channel == "remoteFilesystem" {
            return self.filesystem(method, args);
        }
        if channel == "extensions" {
            return self.extension_call(method, args);
        }
        if channel == "userDataProfiles" {
            return self.profile_call(method, args);
        }
        let value = match (channel, method) {
            ("remoteextensionsenvironment", "getEnvironmentData") => {
                // Profiles change while the window runs; rebuild them per request.
                let mut environment = self.environment.clone();
                environment["profiles"]["all"] = Value::Array(self.all_profiles()?);
                environment
            }
            ("remoteExtensionsScanner", "scanExtensions") => {
                let directory = match args {
                    WireValue::Array(args) => self.extension_directory(args, 1)?,
                    _ => None,
                };
                match directory {
                    Some(directory) => self.extensions.scanned_in(&directory)?,
                    None => self.extensions.scanned()?,
                }
            }
            ("NativeMcpDiscoveryHelper", "load") => return Ok(None),
            ("logger", "getRegisteredLoggers") => self.registered_loggers(),
            (_, "getInstalled") => json!([]),
            (_, "getExtensionsControlManifest") => {
                json!({"malicious":[],"deprecated":{},"search":[]})
            }
            (_, "load") | (_, "ping") => json!({}),
            (_, "whenExtensionsReady") => json!({"failed":[]}),
            // Upstream sets these once per session; a null reply is the
            // documented "nothing to restore" answer and keeps the console clean.
            (_, "setMcpGalleryManifest")
            | (_, "setExtensionGalleryManifest")
            | (_, "setLogLevel") => return Ok(None),
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("unsupported management call {channel}.{method}"),
                ))
            }
        };
        Ok(Some(value.into()))
    }

    /// Remote extension host log files below `logs/exthost` become Output
    /// channels through the logger service; mirror the files that exist.
    fn registered_loggers(&self) -> Value {
        let root = self.state.join("logs").join("exthost");
        let files = scan_logger_paths(&self.state);
        let mut known = self.known_loggers.lock().unwrap();
        known.clear();
        known.extend(files.iter().cloned());
        drop(known);
        json!(files
            .iter()
            .map(|path| logger_item(path, &root, &self.authority))
            .collect::<Vec<_>>())
    }

    pub fn events(&self) -> tokio::sync::broadcast::Receiver<crate::management::Event> {
        self.events.subscribe()
    }

    /// Client `channel.listen('readFileStream', [resource, opts])`: stream the
    /// slice as one Buffer event per 256 KiB chunk, then an "end" event. The
    /// returned destination id routes every event to this subscription only.
    pub fn start_listen(
        &self,
        channel: &str,
        name: &str,
        args: &WireValue,
    ) -> Result<Option<WireValue>> {
        if channel != "remoteFilesystem" || name != "readFileStream" {
            return Ok(None);
        }
        let invalid = || Error::new(ErrorKind::InvalidInput, "invalid readFileStream arguments");
        let WireValue::Array(args) = args else {
            return Err(invalid());
        };
        if args.len() != 2 {
            return Err(invalid());
        }
        let path = self.path(&args[0], false, false)?;
        let options = args[1].clone();
        let id = {
            let mut next = self.next_stream.lock().unwrap();
            *next += 1;
            *next
        };
        {
            let mut active = self.streams.lock().unwrap();
            if *active >= MAX_STREAMS {
                return Err(Error::other("readFileStream concurrency limit exceeded"));
            }
            *active += 1;
        }
        let sender = self.events.clone();
        let streams = self.streams.clone();
        let stopped = self.stopped.clone();
        std::thread::spawn(move || {
            let send = |body: WireValue| {
                sender
                    .send(crate::management::Event {
                        channel: "remoteFilesystem".into(),
                        name: "readFileStream".into(),
                        destination: Some(id),
                        session: None,
                        body,
                    })
                    .is_ok()
            };
            match stream_range(&path, &options, &stopped, |chunk| {
                send(WireValue::Buffer(chunk))
            }) {
                Ok(()) => {
                    send(WireValue::Json(json!("end")));
                }
                Err(error) => {
                    send(WireValue::Json(stream_error(&error)));
                }
            }
            *streams.lock().unwrap() -= 1;
        });
        Ok(Some(json!(id).into()))
    }

    fn emit(&self, name: &str, body: Value) {
        self.emit_on("extensions", name, WireValue::Json(body));
    }

    fn emit_on(&self, channel: &str, name: &str, body: WireValue) {
        let _ = self.events.send(crate::management::Event {
            channel: channel.into(),
            name: name.into(),
            destination: None,
            session: None,
            body,
        });
    }

    fn all_profiles(&self) -> Result<Vec<Value>> {
        profile_list(&self.state, &self.authority)
    }

    /// The userDataProfiles channel the web Workbench expects on a remote
    /// connection. The argument shapes are the ones
    /// platform/userDataProfile/common/userDataProfileIpc.ts sends: a named
    /// profile carries only its name, so the id is minted here.
    fn profile_call(&self, method: &str, args: &WireValue) -> Result<Option<WireValue>> {
        let invalid = || {
            Error::new(
                ErrorKind::InvalidInput,
                "invalid userDataProfiles arguments",
            )
        };
        let WireValue::Array(args) = args else {
            return Err(invalid());
        };
        let dto = |index: usize| -> Option<Value> {
            args.get(index)
                .and_then(|value| value.json().ok())
                .filter(|value| value.is_object())
                .cloned()
        };
        let text = |index: usize| -> Option<String> {
            args.get(index)
                .and_then(|value| value.json().ok())
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        let _guard = self.profiles.lock().unwrap();
        match method {
            "createProfile" => {
                let id = text(0).ok_or_else(invalid)?;
                let name = text(1).ok_or_else(invalid)?;
                self.add_profile(&id, &name)
            }
            "createNamedProfile" => {
                let name = text(0).ok_or_else(invalid)?;
                self.add_profile(&profile_id(), &name)
            }
            // ponytail: transient profiles are stored like any other; they only
            // matter for the extension index, which the host serves once.
            "createTransientProfile" => self.add_profile(&profile_id(), "Temp"),
            "updateProfile" => {
                let id = dto(0).ok_or_else(invalid)?["id"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .to_owned();
                let name = dto(1).and_then(|options| options["name"].as_str().map(str::to_owned));
                let profile = update_profile(&self.state, &self.authority, &id, name)?;
                self.emit_on(
                    "userDataProfiles",
                    "onDidChangeProfiles",
                    WireValue::Json(json!({"added":[], "removed":[], "updated":[profile], "all":self.all_profiles()?})),
                );
                Ok(Some(profile.into()))
            }
            "removeProfile" => {
                let id = dto(0).ok_or_else(invalid)?["id"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .to_owned();
                validate_profile_id(&id)?;
                let profile = remove_profile(&self.state, &self.authority, &id)?;
                self.emit_on(
                    "userDataProfiles",
                    "onDidChangeProfiles",
                    WireValue::Json(json!({"added":[], "removed":[profile], "updated":[], "all":self.all_profiles()?})),
                );
                Ok(None)
            }
            // ponytail: the web window keeps its own workspace association in
            // localStorage; this side only needs the profile to exist.
            "setProfileForWorkspace"
            | "resetWorkspaces"
            | "cleanUp"
            | "cleanUpTransientProfiles" => Ok(None),
            _ => Err(Error::new(
                ErrorKind::Unsupported,
                format!("unsupported userDataProfiles operation: {method}"),
            )),
        }
    }

    fn extension_directory(&self, args: &[WireValue], index: usize) -> Result<Option<PathBuf>> {
        args.get(index)
            .and_then(|value| value.json().ok())
            .filter(|value| !value.is_null())
            .map(|resource| self.extension_index(resource))
            .transpose()
    }

    fn extension_index(&self, resource: &Value) -> Result<PathBuf> {
        // path() enforces the scheme, authority and storage roots.
        let path = self.path(&resource.clone().into(), false, false)?;
        let directory = self.state.join("extensions");
        if path == directory.join("extensions.json") {
            return Ok(directory);
        }
        for (id, _) in stored_profiles(&self.state)? {
            let directory = self.state.join("profiles").join(id).join("extensions");
            if path == directory.join("extensions.json") {
                return Ok(directory);
            }
        }
        Err(Error::new(
            ErrorKind::Unsupported,
            "Only a known profile extension index is supported",
        ))
    }

    /// Resolves an optional profileLocation wire argument to its extension
    /// directory plus the resource echoed back in events. A present but
    /// unknown profile is Unsupported, like the gallery install flow.
    fn profile_target(&self, args: &[WireValue], index: usize) -> Result<Option<(PathBuf, Value)>> {
        let resource: Option<Value> = args
            .get(index)
            .and_then(|value| value.json().ok())
            .filter(|value| !value.is_null())
            .cloned();
        resource
            .map(|resource| {
                let directory = self.extension_index(&resource).map_err(|_| {
                    Error::new(
                        ErrorKind::Unsupported,
                        "Only a known profile extension index is supported",
                    )
                })?;
                Ok((directory, resource))
            })
            .transpose()
    }

    fn profile_target_or_default(
        &self,
        args: &[WireValue],
        index: usize,
    ) -> Result<(PathBuf, Value)> {
        Ok(match self.profile_target(args, index)? {
            Some(target) => target,
            None => (
                self.state.join("extensions"),
                uri(
                    &self.state.join("extensions/extensions.json"),
                    &self.authority,
                ),
            ),
        })
    }

    fn add_profile(&self, id: &str, name: &str) -> Result<Option<WireValue>> {
        validate_profile_id(id)?;
        let profile = create_profile(&self.state, &self.authority, id, name)?;
        self.emit_on(
            "userDataProfiles",
            "onDidChangeProfiles",
            WireValue::Json(
                json!({"added":[profile], "removed":[], "updated":[], "all":self.all_profiles()?}),
            ),
        );
        Ok(Some(profile.into()))
    }

    fn extension_call(&self, method: &str, args: &WireValue) -> Result<Option<WireValue>> {
        let invalid = || {
            Error::new(
                ErrorKind::InvalidInput,
                "invalid extension management arguments",
            )
        };
        match method {
            "getInstalled" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let directory = self.extension_directory(args, 1)?;
                let kind = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .filter(|v| !v.is_null());
                return match kind.and_then(Value::as_u64) {
                    // ExtensionType::System. Built-in extensions live in the
                    // payload, not the profile index, so they are served
                    // from the payload inventory.
                    Some(0) => Ok(Some(self.extensions.system()?.into())),
                    Some(1) if kind == Some(&json!(1)) => Ok(Some(
                        match directory {
                            Some(directory) => self.extensions.installed_in(&directory)?,
                            None => self.extensions.installed()?,
                        }
                        .into(),
                    )),
                    // Untyped getInstalled means every installed extension:
                    // user extensions plus the built-in system ones.
                    None if kind.is_none() => Ok(Some(
                        match directory {
                            Some(directory) => self.extensions.installed_all_in(&directory)?,
                            None => self
                                .extensions
                                .installed_all_in(&self.state.join("extensions"))?,
                        }
                        .into(),
                    )),
                    _ => Err(invalid()),
                };
            }
            "getTargetPlatform" => return Ok(Some(json!(host_target_platform()).into())),
            "getExtensionsControlManifest" => {
                return Ok(Some(
                    json!({"malicious":[],"deprecated":{},"search":[]}).into(),
                ))
            }
            // The web Workbench has no VSIX path of its own: these two calls are
            // the whole install-from-VSIX flow.
            "getManifest" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let vsix = self.path(args.first().ok_or_else(invalid)?, false, false)?;
                return Ok(Some(crate::vsix::manifest(&vsix)?.into()));
            }
            "install" => return self.install_vsix(args),
            "updateMetadata" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let local = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .ok_or_else(invalid)?;
                let new_metadata = args
                    .get(1)
                    .and_then(|v| v.json().ok())
                    .filter(|v| v.is_object())
                    .ok_or_else(invalid)?;
                let id = local["identifier"]["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(invalid)?
                    .to_owned();
                let version = local["version"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let (directory, profile) =
                    if let Some(directory) = self.extension_directory(args, 2)? {
                        let profile = args[2].json().map_err(|_| invalid())?.clone();
                        (directory, profile)
                    } else {
                        (
                            self.state.join("extensions"),
                            uri(
                                &self.state.join("extensions/extensions.json"),
                                &self.authority,
                            ),
                        )
                    };
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                let updated = self.extensions.update_metadata_in(
                    &directory,
                    &id,
                    version.as_deref(),
                    new_metadata,
                )?;
                self.emit(
                    "onDidUpdateExtensionMetadata",
                    json!({"local": updated, "profileLocation": profile}),
                );
                return Ok(Some(updated.into()));
            }
            "installFromLocation" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let location = self.path(args.first().ok_or_else(invalid)?, false, false)?;
                let (directory, profile) = self.profile_target_or_default(args, 1)?;
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                let local = self
                    .extensions
                    .install_from_location_in(&directory, &location)?;
                self.emit(
                    "onDidInstallExtensions",
                    json!([{
                        "identifier": local["identifier"],
                        "source": args[0].json()?,
                        "operation": 2,
                        "local": local,
                        "profileLocation": profile,
                    }]),
                );
                return Ok(Some(local.into()));
            }
            "installExtensionsFromProfile" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let identifiers: Vec<Value> = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .and_then(|v| match v {
                        Value::Array(items) => Some(items),
                        _ => None,
                    })
                    .ok_or_else(invalid)?
                    .to_vec();
                let (from_directory, _) = self.profile_target_or_default(args, 1)?;
                let (directory, profile) = self.profile_target_or_default(args, 2)?;
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                let installed = self.extensions.installed_in(&from_directory)?;
                let mut results = Vec::new();
                let mut notifications = Vec::new();
                for identifier in &identifiers {
                    let id = identifier["id"].as_str().ok_or_else(invalid)?;
                    let present = installed.as_array().ok_or_else(invalid)?.iter().any(|e| {
                        e["identifier"]["id"]
                            .as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case(id))
                    });
                    if !present {
                        continue;
                    }
                    let local =
                        self.extensions
                            .copy_to_profile(&from_directory, &directory, id, None)?;
                    notifications.push(json!({"identifier": local["identifier"], "source": local["location"], "operation": 4, "local": local, "profileLocation": profile}));
                    results.push(local);
                }
                if !notifications.is_empty() {
                    self.emit("onDidInstallExtensions", json!(notifications));
                }
                return Ok(Some(json!(results).into()));
            }
            "copyExtensions" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let (from_directory, _) = self.profile_target_or_default(args, 0)?;
                let (directory, profile) = self.profile_target_or_default(args, 1)?;
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                let installed = self.extensions.installed_in(&from_directory)?;
                let mut notifications = Vec::new();
                for local in installed.as_array().ok_or_else(invalid)? {
                    if local["isApplicationScoped"] == true {
                        continue;
                    }
                    let id = local["identifier"]["id"].as_str().ok_or_else(invalid)?;
                    let copied =
                        self.extensions
                            .copy_to_profile(&from_directory, &directory, id, None)?;
                    notifications.push(json!({"identifier": copied["identifier"], "source": copied["location"], "operation": 4, "local": copied, "profileLocation": profile}));
                }
                if !notifications.is_empty() {
                    self.emit("onDidInstallExtensions", json!(notifications));
                }
                return Ok(None);
            }
            "toggleApplicationScope" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let local = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .ok_or_else(invalid)?;
                let id = local["identifier"]["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(invalid)?
                    .to_owned();
                let version = local["version"].as_str().map(str::to_owned);
                let scoped = local["isApplicationScoped"] == true;
                let language_pack = local["manifest"]["contributes"]["localizations"]
                    .as_array()
                    .is_some_and(|values| !values.is_empty());
                if language_pack || local["isBuiltin"] == true {
                    return Ok(Some(local.clone().into()));
                }
                let default_directory = self.state.join("extensions");
                let default_profile =
                    uri(&default_directory.join("extensions.json"), &self.authority);
                let from_directory = match self.profile_target(args, 1)? {
                    Some((directory, _)) => directory,
                    None => default_directory.clone(),
                };
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                if !scoped {
                    if from_directory == default_directory {
                        let updated = self.extensions.update_metadata_in(
                            &default_directory,
                            &id,
                            version.as_deref(),
                            &json!({"isApplicationScoped": true}),
                        )?;
                        self.emit(
                            "onDidUpdateExtensionMetadata",
                            json!({"local": updated, "profileLocation": default_profile}),
                        );
                        return Ok(Some(updated.into()));
                    }
                    let copied = self.extensions.copy_to_profile(
                        &from_directory,
                        &default_directory,
                        &id,
                        Some(&json!({"isApplicationScoped": true})),
                    )?;
                    self.emit(
                        "onDidInstallExtensions",
                        json!([{"identifier": copied["identifier"], "operation": 2, "local": copied, "profileLocation": default_profile, "applicationScoped": true}]),
                    );
                    return Ok(Some(copied.into()));
                }
                let updated = self.extensions.update_metadata_in(
                    &default_directory,
                    &id,
                    version.as_deref(),
                    &json!({"isApplicationScoped": false}),
                )?;
                self.emit(
                    "onDidUpdateExtensionMetadata",
                    json!({"local": updated, "profileLocation": default_profile.clone()}),
                );
                if from_directory != default_directory {
                    match self.extensions.copy_to_profile(
                        &default_directory,
                        &from_directory,
                        &id,
                        None,
                    ) {
                        Ok(copied) => self.emit(
                            "onDidUpdateExtensionMetadata",
                            json!({"local": copied, "profileLocation": uri(&from_directory.join("extensions.json"), &self.authority)}),
                        ),
                        Err(_) => {
                            if let Ok(refreshed) = self.extensions.update_metadata_in(
                                &from_directory,
                                &id,
                                version.as_deref(),
                                &json!({"isApplicationScoped": false}),
                            ) {
                                self.emit(
                                    "onDidUpdateExtensionMetadata",
                                    json!({"local": refreshed, "profileLocation": uri(&from_directory.join("extensions.json"), &self.authority)}),
                                );
                            }
                        }
                    }
                }
                for (profile_id, _) in stored_profiles(&self.state)? {
                    let directory = self
                        .state
                        .join("profiles")
                        .join(&profile_id)
                        .join("extensions");
                    if directory == default_directory || directory == from_directory {
                        continue;
                    }
                    let profile = uri(&directory.join("extensions.json"), &self.authority);
                    let present = self
                        .extensions
                        .installed_in(&directory)
                        .ok()
                        .and_then(|installed| {
                            installed.as_array().cloned().map(|rows| {
                                rows.iter().any(|e| {
                                    e["identifier"]["id"]
                                        .as_str()
                                        .is_some_and(|v| v.eq_ignore_ascii_case(&id))
                                })
                            })
                        })
                        .unwrap_or(false);
                    if present {
                        if let Ok(refreshed) = self.extensions.update_metadata_in(
                            &directory,
                            &id,
                            version.as_deref(),
                            &json!({"isApplicationScoped": false}),
                        ) {
                            self.emit(
                                "onDidUpdateExtensionMetadata",
                                json!({"local": refreshed, "profileLocation": profile}),
                            );
                        }
                    } else {
                        self.emit(
                            "onDidUninstallExtension",
                            json!({"identifier": local["identifier"], "profileLocation": profile}),
                        );
                    }
                }
                return Ok(Some(updated.into()));
            }
            "resetPinnedStateForAllUserExtensions" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let pinned = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .and_then(|v| v.as_bool())
                    .ok_or_else(invalid)?;
                let _operation = self.operations.try_lock().map_err(|_| {
                    Error::new(
                        ErrorKind::WouldBlock,
                        "Another extension operation is running; retry when it completes",
                    )
                })?;
                let mut directories = vec![self.state.join("extensions")];
                for (profile_id, _) in stored_profiles(&self.state)? {
                    directories.push(
                        self.state
                            .join("profiles")
                            .join(profile_id)
                            .join("extensions"),
                    );
                }
                let mut failure: Option<Error> = None;
                for directory in &directories {
                    let installed = match self.extensions.installed_in(directory) {
                        Ok(installed) => installed,
                        Err(error) => {
                            if failure.is_none() {
                                failure = Some(error);
                            }
                            continue;
                        }
                    };
                    let profile = uri(&directory.join("extensions.json"), &self.authority);
                    for local in installed.as_array().ok_or_else(invalid)? {
                        if local["pinned"] == pinned {
                            continue;
                        }
                        let Some(id) = local["identifier"]["id"].as_str() else {
                            continue;
                        };
                        match self.extensions.update_metadata_in(
                            directory,
                            id,
                            None,
                            &json!({"pinned": pinned}),
                        ) {
                            Ok(updated) => self.emit(
                                "onDidUpdateExtensionMetadata",
                                json!({"local": updated, "profileLocation": profile}),
                            ),
                            Err(error) => {
                                if failure.is_none() {
                                    failure = Some(error);
                                }
                            }
                        }
                    }
                }
                return match failure {
                    Some(error) => Err(error),
                    None => Ok(None),
                };
            }
            "canInstall" => {
                let WireValue::Array(args) = args else {
                    return Err(invalid());
                };
                let extension = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .ok_or_else(invalid)?;
                let platforms: Vec<String> = extension["allTargetPlatforms"]
                    .as_array()
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let target_platform = host_target_platform();
                let compatible = platforms.is_empty()
                    || platforms
                        .iter()
                        .any(|p| p == target_platform || p == "universal" || p == "undefined");
                if compatible {
                    return Ok(Some(json!(true).into()));
                }
                let name = extension["displayName"]
                    .as_str()
                    .or_else(|| extension["identifier"]["id"].as_str())
                    .unwrap_or("extension");
                let msg = format!(
                    "The '{name}' extension is not available for the {target_platform} platform."
                );
                return Ok(Some(json!({"value": msg}).into()));
            }
            "installFromGallery"
            | "installGalleryExtensions"
            | "uninstall"
            | "uninstallExtensions" => (),
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("unsupported extensions operation: {method}"),
                ))
            }
        }
        let WireValue::Array(args) = args else {
            return Err(invalid());
        };
        let source = args.first().ok_or_else(invalid)?;
        let installing = method.starts_with("install");
        let batch = method.ends_with("Extensions");
        let items = if batch {
            match source {
                WireValue::Array(items) => items
                    .iter()
                    .map(|v| v.json().cloned())
                    .collect::<Result<Vec<_>>>()?,
                WireValue::Json(Value::Array(items)) => items.clone(),
                _ => return Err(invalid()),
            }
        } else {
            vec![
                json!({"extension":source.json()?,"options":args.get(1).and_then(|v| v.json().ok()).cloned().unwrap_or(Value::Null)}),
            ]
        };
        if items.is_empty() || items.len() > 64 {
            return Err(invalid());
        }
        // ponytail: serialize installs in this profile; queue only if parallel downloads become necessary.
        let _operation = self.operations.try_lock().map_err(|_| {
            Error::new(
                ErrorKind::WouldBlock,
                "Another extension operation is running; retry when it completes",
            )
        })?;
        let mut results = Vec::new();
        for item in items {
            let extension = &item["extension"];
            let options = &item["options"];
            let (directory, profile) =
                if let Some(location) = options.get("profileLocation").filter(|p| !p.is_null()) {
                    // Report a wrong profile as unsupported: nothing will be written.
                    let directory = self.extension_index(location).map_err(|_| {
                        Error::new(
                            ErrorKind::Unsupported,
                            "Only a known profile extension index is supported",
                        )
                    })?;
                    (directory, location.clone())
                } else {
                    (
                        self.state.join("extensions"),
                        uri(
                            &self.state.join("extensions/extensions.json"),
                            &self.authority,
                        ),
                    )
                };
            let identifier = &extension["identifier"];
            let id = identifier["id"].as_str().ok_or_else(invalid)?;
            let version = if installing {
                Some(extension["version"].as_str().ok_or_else(invalid)?)
            } else {
                None
            };
            let before = self.extensions.installed_in(&directory)?;
            let existing = before.as_array().ok_or_else(invalid)?.iter().any(|e| {
                e["identifier"]["id"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(id))
            });
            let operation = if existing { 3 } else { 2 };
            self.emit(
                if installing {
                    "onInstallExtension"
                } else {
                    "onUninstallExtension"
                },
                json!({"identifier":identifier,"source":extension,"profileLocation":profile}),
            );
            let local_vsix = if installing {
                self.gallery.local_vsix(
                    id,
                    version.filter(|_| options["installGivenVersion"] == true),
                )
            } else {
                None
            };
            let cli = if let Some(vsix) = local_vsix {
                crate::extension_cli::install_vsix(
                    &self.vendor,
                    &self.state,
                    &directory,
                    &vsix,
                    self.stopped.clone(),
                )
            } else {
                crate::extension_cli::run(
                    &self.vendor,
                    &self.state,
                    &directory,
                    if installing { "install" } else { "uninstall" },
                    id,
                    version.filter(|_| options["installGivenVersion"] == true),
                    options["installPreReleaseVersion"] == true,
                    self.stopped.clone(),
                )
            };
            let after = self.extensions.installed_in(&directory)?;
            let mut notifications = Vec::new();
            if installing {
                for local in after.as_array().ok_or_else(invalid)? {
                    if local["identifier"]["id"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(id))
                    {
                        continue;
                    }
                    let previous = before
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                        .find(|old| old["identifier"]["id"] == local["identifier"]["id"]);
                    if previous.is_none_or(|old| {
                        old["manifest"]["version"] != local["manifest"]["version"]
                    }) {
                        notifications.push(json!({"identifier":local["identifier"],"source":local["location"],"local":local,"operation":if previous.is_some(){3}else{2},"profileLocation":profile}));
                    }
                }
            } else {
                for local in before.as_array().ok_or_else(invalid)? {
                    if !after
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                        .any(|remaining| remaining["identifier"]["id"] == local["identifier"]["id"])
                    {
                        self.emit(
                            "onDidUninstallExtension",
                            json!({"identifier":local["identifier"],"profileLocation":profile}),
                        );
                    }
                }
            }
            let outcome = cli.and_then(|_| {
                if installing {
                    after
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                        .find(|e| {
                            e["identifier"]["id"]
                                .as_str()
                                .is_some_and(|v| v.eq_ignore_ascii_case(id))
                        })
                        .cloned()
                        .ok_or_else(|| {
                            Error::other("Installed extension missing from official index")
                        })
                } else if after.as_array().ok_or_else(invalid)?.iter().any(|e| {
                    e["identifier"]["id"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(id))
                }) {
                    Err(Error::other(
                        "Uninstalled extension remains in official index",
                    ))
                } else {
                    Ok(Value::Null)
                }
            });
            let mut result = json!({"identifier":identifier,"source":extension,"operation":operation,"profileLocation":profile});
            match outcome {
                Ok(local) => {
                    if installing {
                        result["local"] = local;
                    }
                }
                Err(error) => {
                    result["error"] =
                        json!({"name":"ExtensionManagementError","message":error.to_string()});
                    notifications.push(result.clone());
                    self.emit(
                        if installing {
                            "onDidInstallExtensions"
                        } else {
                            "onDidUninstallExtension"
                        },
                        if installing {
                            json!(notifications)
                        } else {
                            result.clone()
                        },
                    );
                    if !batch {
                        return Err(error);
                    }
                    results.push(result);
                    continue;
                }
            }
            notifications.push(result.clone());
            if installing {
                self.emit("onDidInstallExtensions", json!(notifications));
            }
            results.push(result);
        }
        if !installing {
            if let Some(failure) = results.iter().find_map(|result| result.get("error")) {
                return Err(Error::other(
                    failure["message"]
                        .as_str()
                        .unwrap_or("Extension uninstall failed"),
                ));
            }
        }
        if batch && installing {
            Ok(Some(json!(results).into()))
        } else if installing {
            Ok(Some(results.remove(0)["local"].clone().into()))
        } else {
            Ok(None)
        }
    }

    fn install_vsix(&self, args: &WireValue) -> Result<Option<WireValue>> {
        let invalid = || Error::new(ErrorKind::InvalidInput, "invalid VSIX install arguments");
        let WireValue::Array(args) = args else {
            return Err(invalid());
        };
        let source = args.first().ok_or_else(invalid)?;
        let vsix = self.path(source, false, false)?;
        let options = args
            .get(1)
            .and_then(|value| value.json().ok())
            .cloned()
            .unwrap_or(Value::Null);
        let manifest = crate::vsix::manifest(&vsix)?;
        let host_version = crate::vsix::read_host_vscode_version(&self.vendor);
        crate::vsix::check_compatibility(&vsix, host_version.as_deref(), host_target_platform())
            .map_err(|error| Error::new(ErrorKind::InvalidData, error.to_string()))?;
        let manifest_error = |message: &str| Error::new(ErrorKind::InvalidData, message.to_owned());
        let id = format!(
            "{}.{}",
            manifest["publisher"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| manifest_error("VSIX manifest has no publisher"))?,
            manifest["name"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| manifest_error("VSIX manifest has no name"))?
        )
        .to_ascii_lowercase();
        // ponytail: one install at a time; queue if parallel VSIX installs ever matter.
        let _operation = self.operations.try_lock().map_err(|_| {
            Error::new(
                ErrorKind::WouldBlock,
                "Another extension operation is running; retry when it completes",
            )
        })?;
        let (directory, profile) =
            if let Some(location) = options.get("profileLocation").filter(|p| !p.is_null()) {
                let directory = self.extension_index(location).map_err(|_| {
                    Error::new(
                        ErrorKind::Unsupported,
                        "Only a known profile extension index is supported",
                    )
                })?;
                (directory, location.clone())
            } else {
                (
                    self.state.join("extensions"),
                    uri(
                        &self.state.join("extensions/extensions.json"),
                        &self.authority,
                    ),
                )
            };
        let identifier = json!({"id": id, "value": id, "_lower": id});
        self.emit(
            "onInstallExtension",
            json!({"identifier": identifier, "source": source.json()?, "profileLocation": profile.clone()}),
        );
        let cli = crate::extension_cli::install_vsix(
            &self.vendor,
            &self.state,
            &directory,
            &vsix,
            self.stopped.clone(),
        );
        let installed = self.extensions.installed_in(&directory)?;
        let local = installed
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| {
                        row["identifier"]["id"]
                            .as_str()
                            .is_some_and(|value| value.eq_ignore_ascii_case(&id))
                    })
                    .cloned()
            })
            .ok_or_else(|| Error::other("Installed extension missing from official index"));
        let result: Result<()> = match (cli, local) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(local)) => {
                let result = json!({"identifier": local["identifier"], "source": source.json()?, "local": local,
                    "operation": 2, "profileLocation": profile.clone()});
                self.emit("onDidInstallExtensions", json!([result]));
                return Ok(Some(local.into()));
            }
        };
        let error = result.err().ok_or_else(invalid)?;
        let result = json!({"identifier": identifier, "source": source.json()?, "operation": 2,
            "profileLocation": profile,
            "error": {"name": "ExtensionManagementError", "message": error.to_string()}});
        self.emit("onDidInstallExtensions", json!([result]));
        Err(error)
    }

    fn path(&self, resource: &WireValue, write: bool, external_write: bool) -> Result<PathBuf> {
        let resource = resource.json()?;
        Self::authorized_path(
            &self.state,
            &self.vendor,
            &self.authority,
            &self.external,
            resource,
            write,
            external_write,
        )
    }

    /// Decode the request path of a file-service resource.
    fn request_path(resource: &Value, authority: &str) -> Result<String> {
        let denied = || {
            Error::new(
                ErrorKind::PermissionDenied,
                "resource outside advertised filesystem roots",
            )
        };
        // The web file picker can hand back either scheme for the same path.
        let scheme = resource["scheme"].as_str().unwrap_or("");
        if (scheme != "vscode-remote" && scheme != "file")
            || (scheme == "vscode-remote" && resource["authority"] != authority)
            || (scheme == "file" && resource["authority"] != "")
            || resource.get("fragment").is_some_and(|v| v != "")
        {
            return Err(denied());
        }
        // Upstream normalizeResourcePath sends webview sub-resources as path
        // "/vscode-resource" with the real path in the query; decode it back.
        // Extension-host URIs arrive percent-encoded ("d%3A/..." for "d:/..."),
        // so decode before matching the advertised roots.
        let encoded = resource["path"]
            .as_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "URI path missing"))?;
        let path = decode_percent(encoded).unwrap_or_else(|| encoded.to_owned());
        let query = resource.get("query").and_then(Value::as_str).unwrap_or("");
        if query.is_empty() {
            return Ok(path);
        }
        if path == "/vscode-resource" {
            return request_resource_path(query).ok_or_else(denied);
        }
        Err(denied())
    }

    /// A granted Save As target does not exist yet, and the file service stats its
    /// parent directory before writing. Only that one directory qualifies here.
    fn grant_parent(
        authority: &str,
        external: &ExternalFiles,
        resource: &Value,
    ) -> Result<Option<PathBuf>> {
        let path = Self::request_path(resource, authority)?;
        for grant in external.lock().unwrap().iter() {
            let Some(parent) = grant.parent() else {
                continue;
            };
            let parent_uri = uri(parent, authority);
            let Some(parent_path) = parent_uri["path"].as_str() else {
                continue;
            };
            let same = if cfg!(windows) {
                path.eq_ignore_ascii_case(parent_path)
            } else {
                path == parent_path
            };
            if same
                && matches!(leaf_metadata(grant), Err(error) if error.kind() == ErrorKind::NotFound)
            {
                return Ok(Some(parent.to_path_buf()));
            }
        }
        Ok(None)
    }

    /// Resolve a file-service resource to a local path. Workspace files stay writable,
    /// the vendor tree stays read-only, and an individually granted external file is
    /// readable and writable only as a whole file, never renamed or replaced.
    fn authorized_path(
        state: &Path,
        vendor: &Path,
        authority: &str,
        external: &ExternalFiles,
        resource: &Value,
        write: bool,
        external_write: bool,
    ) -> Result<PathBuf> {
        let denied = || {
            Error::new(
                ErrorKind::PermissionDenied,
                "resource outside advertised filesystem roots",
            )
        };
        // Local (browser) profiles use vscode-userdata:/User/... URIs, and the
        // profile import/export flow hands those to this channel, so map them
        // onto the state tree instead of rejecting them as foreign.
        if resource["scheme"].as_str() == Some("vscode-userdata") {
            return Self::userdata_path(state, resource);
        }
        let path = Self::request_path(resource, authority)?;
        let path = path.as_str();
        for root in [state, vendor] {
            let root_uri = uri(root, authority);
            let prefix = root_uri["path"].as_str().ok_or_else(denied)?;
            let matches = path.get(..prefix.len()).is_some_and(|p| {
                if cfg!(windows) {
                    p.eq_ignore_ascii_case(prefix)
                } else {
                    p == prefix
                }
            });
            if !matches {
                continue;
            }
            let suffix = &path[prefix.len()..];
            if !suffix.is_empty() && !suffix.starts_with('/') {
                continue;
            }
            if write && (root != state || suffix.trim_matches('/').is_empty()) {
                return Err(denied());
            }
            let mut target = root.to_path_buf();
            for part in suffix.split('/').filter(|part| !part.is_empty()) {
                validate_name(part)?;
                target.push(part);
            }
            return Ok(target);
        }
        for grant in external.lock().unwrap().iter() {
            let grant_uri = uri(grant, authority);
            let grant_path = grant_uri["path"].as_str().ok_or_else(denied)?;
            let matches = if cfg!(windows) {
                path.eq_ignore_ascii_case(grant_path)
            } else {
                path == grant_path
            };
            if matches {
                // A Save As target is granted before it exists, so only the whole-file
                // write may create it; every other operation still needs a real file.
                let existing = match leaf_metadata(grant) {
                    Ok(metadata) => Some(metadata),
                    Err(error) if error.kind() == ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                match existing {
                    Some(metadata) if !metadata.is_file() => return Err(denied()),
                    Some(_) => {}
                    // Only a whole-file write may create the granted target.
                    None if !write => return Err(ErrorKind::NotFound.into()),
                    None => {}
                }
                if write && !external_write {
                    return Err(denied());
                }
                return Ok(grant.clone());
            }
        }
        Err(denied())
    }

    /// Map a vscode-userdata:/User/... resource onto the state tree the way
    /// profile_paths lays it out: /User/profiles/<id>/* -> profiles/<id>/*,
    /// /User/extensions.json -> extensions/extensions.json, every other
    /// /User/* -> profiles/default/*. The web workbench keeps a profile's
    /// extension index at its root while the host keeps it under
    /// extensions/, so a trailing extensions.json gains that directory. A
    /// negative hash id is a legal segment and passes through unchanged.
    fn userdata_path(state: &Path, resource: &Value) -> Result<PathBuf> {
        let denied = || {
            Error::new(
                ErrorKind::PermissionDenied,
                "resource outside advertised filesystem roots",
            )
        };
        if !resource
            .get("authority")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            || resource.get("fragment").is_some_and(|v| v != "")
            || resource.get("query").is_some_and(|v| v != "")
        {
            return Err(denied());
        }
        let encoded = resource["path"]
            .as_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "URI path missing"))?;
        let path = decode_percent(encoded).unwrap_or_else(|| encoded.to_owned());
        let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        if segments.first() != Some(&"User") {
            return Err(denied());
        }
        let rest = &segments[1..];
        let nested = rest.len() > 1 && rest[0] == "profiles";
        let shared_index = rest.len() == 1 && rest[0] == "extensions.json";
        let mut target = if nested {
            validate_profile_id(rest[1])?;
            state.join("profiles").join(rest[1])
        } else if shared_index {
            state.join("extensions")
        } else {
            state.join("profiles").join("default")
        };
        let tail: &[&str] = if nested { &rest[2..] } else { rest };
        if nested && tail.len() == 1 && tail[0] == "extensions.json" {
            target.push("extensions");
        }
        for part in tail {
            validate_name(part)?;
            target.push(part);
        }
        Ok(target)
    }

    fn handle_io(&self, method: &str, args: &[WireValue]) -> Result<Option<WireValue>> {
        let invalid = || {
            Error::new(
                ErrorKind::InvalidInput,
                "invalid remoteFilesystem arguments",
            )
        };
        let fd_value = args[0].json()?;
        let id = fd_value
            .as_u64()
            .or_else(|| fd_value["id"].as_u64())
            .ok_or_else(invalid)? as u32;
        if method == "close" {
            return match self.handles.lock().unwrap().remove(&id) {
                Some(_) => Ok(None),
                None => Err(Error::new(ErrorKind::NotFound, "unknown file handle")),
            };
        }
        let mut handles = self.handles.lock().unwrap();
        let file = handles
            .get_mut(&id)
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "unknown file handle"))?;
        use std::io::{Seek, SeekFrom, Write};
        if method == "read" {
            let length = args[2].json()?.as_u64().ok_or_else(invalid)? as usize;
            let position = args[1].json()?;
            if !position.is_null() {
                file.seek(SeekFrom::Start(position.as_u64().ok_or_else(invalid)?))?;
            }
            let mut bytes = Vec::new();
            file.take(length as u64).read_to_end(&mut bytes)?;
            let count = bytes.len();
            return Ok(Some(WireValue::Array(vec![
                WireValue::Buffer(bytes),
                json!(count).into(),
            ])));
        }
        let WireValue::Buffer(data) = &args[2] else {
            return Err(invalid());
        };
        let offset = args[3].json()?.as_u64().ok_or_else(invalid)? as usize;
        let length = args[4].json()?.as_u64().ok_or_else(invalid)? as usize;
        let end = offset.checked_add(length).ok_or_else(invalid)?;
        let slice = data.get(offset..end).ok_or_else(invalid)?;
        let position = args[1].json()?;
        if !position.is_null() {
            file.seek(SeekFrom::Start(position.as_u64().ok_or_else(invalid)?))?;
        }
        file.write_all(slice)?;
        file.flush()?;
        Ok(Some(json!(slice.len()).into()))
    }

    fn filesystem(&self, method: &str, args: &WireValue) -> Result<Option<WireValue>> {
        let invalid = || {
            Error::new(
                ErrorKind::InvalidInput,
                "invalid remoteFilesystem arguments",
            )
        };
        let unsupported = || {
            Error::new(
                ErrorKind::Unsupported,
                format!("unsupported remoteFilesystem operation or option: {method}"),
            )
        };
        let WireValue::Array(args) = args else {
            return Err(invalid());
        };
        if method == "watch" || method == "unwatch" {
            let text = |index: usize| -> Result<String> {
                args.get(index)
                    .and_then(|value| value.json().ok())
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
                    .ok_or_else(invalid)
            };
            let session = text(0)?;
            let key = format!("{}/{}", session, text(1)?);
            if method == "unwatch" {
                self.watches.lock().unwrap().remove(&key);
                return Ok(None);
            }
            let options = args
                .get(3)
                .and_then(|value| value.json().ok())
                .cloned()
                .unwrap_or(Value::Null);
            let recursive = options["recursive"].as_bool().unwrap_or(false);
            let path = self.path(&args[2], false, false)?;
            // A watched file is observed through its directory. Anything that does
            // not exist yet (a .vscode folder the workspace never created) is
            // watched at the nearest existing ancestor, like upstream does.
            let existing = matches!(leaf_metadata(&path), Ok(metadata) if metadata.is_dir());
            let directory = if existing {
                path.clone()
            } else {
                path.ancestors()
                    .skip(1)
                    .find(
                        |parent| matches!(leaf_metadata(parent), Ok(metadata) if metadata.is_dir()),
                    )
                    .map(Path::to_path_buf)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "watch root missing"))?
            };
            let filter = (!existing).then(|| {
                path.strip_prefix(&directory)
                    .ok()
                    .and_then(|rest| rest.components().next())
                    .map(|name| name.as_os_str().to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            let (sender, authority) = (self.events.clone(), self.authority.clone());
            let watched = directory.clone();
            let watch = crate::native_io::Watch::start(&directory, recursive, move |batch, _| {
                let changes = batch
                    .iter()
                    .filter(|(name, _)| filter.as_deref().is_none_or(|only| only == name))
                    .map(|(name, kind)| {
                        json!({"resource": uri(&watched.join(name), &authority), "type": kind})
                    })
                    .collect::<Vec<_>>();
                if !changes.is_empty() {
                    let _ = sender.send(Event {
                        channel: "remoteFilesystem".into(),
                        name: "fileChange".into(),
                        destination: None,
                        session: Some(session.clone()),
                        body: WireValue::Json(json!(changes)),
                    });
                }
                true
            })
            .map_err(|error| Error::other(format!("file watch unavailable: {error}")))?;
            // ponytail: events go to every "fileChange" subscription on this
            // bridge, not only the watching session, and excludes are ignored.
            // Both are harmless duplicates for one window; add the session id
            // to the dispatch filter if multi-window becomes a real case.
            self.watches.lock().unwrap().insert(key, watch);
            return Ok(None);
        }
        let count = match method {
            "stat" | "readdir" | "mkdir" => 1,
            "readFile" | "delete" | "realpath" | "cloneFile" => 2,
            "open" => 2,
            "close" => 1,
            "read" => 3,
            "write" => 5,
            "writeFile" | "rename" | "renameFileAtomic" | "copy" => 3,
            _ => return Err(unsupported()),
        };
        if args.len() != count {
            return Err(invalid());
        }
        let write = matches!(
            method,
            "writeFile"
                | "mkdir"
                | "rename"
                | "renameFileAtomic"
                | "copy"
                | "cloneFile"
                | "delete"
                | "open"
        );
        if matches!(method, "close" | "read" | "write") {
            return self.handle_io(method, args);
        }
        let path = match self.path(&args[0], write, method == "writeFile") {
            Ok(path) => path,
            // The file service stats the parent of a Save As target before writing.
            Err(error) if method == "stat" && error.kind() == ErrorKind::PermissionDenied => {
                match Self::grant_parent(&self.authority, &self.external, args[0].json()?)? {
                    Some(parent) => parent,
                    None => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let locked = || LockedPath::new(&path, false);
        let boolean = |value: &Value, key: &str| value[key].as_bool().ok_or_else(invalid);
        let result = match method {
            "open" => {
                let options = args[1].json()?;
                let create = options["create"].as_bool().ok_or_else(invalid)?;
                let append = options["append"].as_bool().unwrap_or(false);
                if options["unlock"] == true {
                    #[allow(clippy::permissions_set_readonly_false)]
                    {
                        let _ = fs::metadata(&path).map(|m| {
                            let mut perm = m.permissions();
                            perm.set_readonly(false); // NOSONAR

                            let _ = fs::set_permissions(&path, perm);
                        });
                    }
                }
                let _guard = locked()?;
                let mut opts = OpenOptions::new();
                if create {
                    opts.read(true).write(true).create(true);
                } else {
                    opts.read(true);
                }
                if !create && !append {
                    opts.read(true);
                }
                if create && !append {
                    opts.truncate(true);
                }
                if append {
                    opts.append(true);
                }
                let file = open_no_follow(&path, &mut opts)?;
                if file.metadata()?.is_dir() {
                    return Err(Error::from(ErrorKind::IsADirectory));
                }
                let id = {
                    let mut guard = self.handle_count.lock().unwrap();
                    *guard += 1;
                    *guard
                };
                self.handles.lock().unwrap().insert(id, file);
                json!(id)
            }
            "stat" => {
                let _guard = locked()?;
                let metadata = leaf_metadata(&path)?;
                let millis = |time: std::io::Result<std::time::SystemTime>| {
                    time.ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis())
                };
                json!({"type": if metadata.is_dir() {2} else {1}, "size":metadata.len(), "ctime":millis(metadata.created()), "mtime":millis(metadata.modified())})
            }
            "readdir" => {
                let mut entries = Vec::new();
                let _dirs = LockedPath::directory(&path, false)?;
                for entry in fs::read_dir(&path)? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    entries.push(json!([
                        entry.file_name().to_string_lossy(),
                        if kind.is_symlink() {
                            64
                        } else if kind.is_dir() {
                            2
                        } else {
                            1
                        }
                    ]));
                    if entries.len() > 16384 {
                        return Err(Error::new(
                            ErrorKind::FileTooLarge,
                            "directory response too large",
                        ));
                    }
                }
                json!(entries)
            }
            "readFile" => {
                let mut positioned = false;
                let mut offset = 0u64;
                let mut limit = crate::eh_frame::MAX_PAYLOAD - 31;
                if !matches!(&args[1], WireValue::Undefined) {
                    let Some(options) = args[1].json()?.as_object() else {
                        return Err(invalid());
                    };
                    if let Some(position) = options.get("position").and_then(Value::as_u64) {
                        positioned = true;
                        offset = position;
                    }
                    if let Some(length) = options.get("length").and_then(Value::as_u64) {
                        limit = std::cmp::min(limit as u64, length) as usize;
                    }
                }
                let _guard = locked()?;
                let mut file = open_no_follow(&path, OpenOptions::new().read(true))?;
                if file.metadata()?.is_dir() {
                    return Err(Error::from(ErrorKind::IsADirectory));
                }
                if positioned {
                    use std::io::{Seek, SeekFrom};
                    file.seek(SeekFrom::Start(offset))?;
                }
                let mut bytes = Vec::new();
                file.take(limit as u64).read_to_end(&mut bytes)?;
                if bytes.len() > crate::eh_frame::MAX_PAYLOAD - 32 {
                    return Err(Error::new(
                        ErrorKind::FileTooLarge,
                        "file exceeds RPC response limit",
                    ));
                }
                return Ok(Some(WireValue::Buffer(bytes)));
            }
            "writeFile" => {
                let WireValue::Buffer(bytes) = &args[1] else {
                    return Err(invalid());
                };
                let options = args[2].json()?;
                let create = boolean(options, "create")?;
                let overwrite = boolean(options, "overwrite")?;
                if options["unlock"] == true {
                    #[allow(clippy::permissions_set_readonly_false)]
                    {
                        let _ = fs::metadata(&path).map(|m| {
                            let mut perm = m.permissions();
                            perm.set_readonly(false); // NOSONAR

                            let _ = fs::set_permissions(&path, perm);
                        });
                    }
                }
                // NativeIo::write already commits via a staged temp file + rename,
                // so an `atomic` write request is satisfied without extra work.
                let guard = locked()?;
                let payload: Vec<u8>;
                let (create, overwrite) = if options["append"] == true {
                    let mut combined = match open_no_follow(&path, OpenOptions::new().read(true)) {
                        Ok(mut file) => {
                            if file.metadata()?.is_dir() {
                                return Err(Error::from(ErrorKind::IsADirectory));
                            }
                            let mut old = Vec::new();
                            file.read_to_end(&mut old)?;
                            old
                        }
                        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
                        Err(error) => return Err(error),
                    };
                    combined.extend_from_slice(bytes);
                    payload = combined;
                    (true, true)
                } else {
                    payload = bytes.clone();
                    (create, overwrite)
                };
                NativeIo::write(&guard, &payload, create, overwrite)?;
                return Ok(None);
            }
            "read" => unreachable!(),
            "write" => unreachable!(),
            "mkdir" => {
                LockedPath::directory(&path, true)?;
                return Ok(None);
            }
            "rename" | "renameFileAtomic" => {
                let target = self.path(&args[1], true, false)?;
                let overwrite = boolean(args[2].json()?, "overwrite")?;
                if path == target {
                    return Ok(None);
                }
                let _source = locked()?;
                let destination = LockedPath::new(&target, false)?;
                if overwrite {
                    match leaf_metadata(&target) {
                        Ok(_) => (),
                        Err(error) if error.kind() == ErrorKind::NotFound => (),
                        Err(error) => return Err(error),
                    }
                }
                rename_handle(&open_for_change(&path)?, &destination, overwrite)?;
                return Ok(None);
            }
            "realpath" => {
                let _guard = locked()?;
                let canonical = fs::canonicalize(&path)?;
                return Ok(Some(
                    json!(canonical.to_string_lossy().replace('\\', "/")).into(),
                ));
            }
            "copy" | "cloneFile" => {
                let target = self.path(&args[1], true, false)?;
                let overwrite = if method == "cloneFile" {
                    true
                } else {
                    boolean(args[2].json()?, "overwrite")?
                };
                if path == target {
                    return Ok(None);
                }
                let _source = locked()?;
                let destination = LockedPath::new(&target, false)?;
                let mut source = open_no_follow(&path, OpenOptions::new().read(true))?;
                if source.metadata()?.is_dir() {
                    // ponytail: symlinks inside a copied tree are rejected rather
                    // than followed; add symlink support when actually exercised.
                    fn copy_tree(
                        source: &Path,
                        target: &Path,
                        overwrite: bool,
                        method: &str,
                    ) -> Result<()> {
                        fs::create_dir_all(target)?;
                        if !target.is_dir() {
                            return Err(ErrorKind::AlreadyExists.into());
                        }
                        for entry in fs::read_dir(source)? {
                            let entry = entry?;
                            let kind = entry.file_type()?;
                            let dest = target.join(entry.file_name());
                            if kind.is_symlink() {
                                return Err(Error::new(
                                    ErrorKind::Unsupported,
                                    format!("unsupported remoteFilesystem operation or option: {method}"),
                                ));
                            } else if kind.is_dir() {
                                copy_tree(&entry.path(), &dest, overwrite, method)?;
                            } else {
                                if !overwrite && dest.exists() {
                                    return Err(ErrorKind::AlreadyExists.into());
                                }
                                fs::copy(entry.path(), &dest)?;
                            }
                        }
                        Ok(())
                    }
                    drop(source);
                    if !overwrite && target.exists() {
                        return Err(ErrorKind::AlreadyExists.into());
                    }
                    if target.starts_with(&path) {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "cannot copy a folder into itself",
                        ));
                    }
                    copy_tree(&path, &target, overwrite, method)?;
                    return Ok(None);
                }
                let mut bytes = Vec::new();
                source.read_to_end(&mut bytes)?;
                if bytes.len() > crate::eh_frame::MAX_PAYLOAD - 32 {
                    return Err(Error::new(
                        ErrorKind::FileTooLarge,
                        "file exceeds RPC payload limit",
                    ));
                }
                NativeIo::write(&destination, &bytes, true, overwrite)?;
                return Ok(None);
            }
            "delete" => {
                let options = args[1].json()?;
                let recursive = boolean(options, "recursive")?;
                let use_trash = options
                    .get("useTrash")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let _guard = locked()?;
                if use_trash {
                    trash_locked(&path, recursive)?;
                } else {
                    delete_locked(&path, recursive)?;
                }
                return Ok(None);
            }
            _ => return Err(unsupported()),
        };
        Ok(Some(result.into()))
    }
}

/// A stream buffers at most one chunk, so a slow or vanished consumer cannot
/// pin the whole file in memory.
const STREAM_CHUNK: usize = 256 * 1024;
/// Live streams at once; each holds one OS thread and one file handle.
const MAX_STREAMS: u32 = 32;

fn stream_range(
    path: &Path,
    options: &WireValue,
    stopped: &tokio::sync::watch::Receiver<bool>,
    mut send: impl FnMut(Vec<u8>) -> bool,
) -> Result<()> {
    let invalid = || Error::new(ErrorKind::InvalidInput, "invalid readFileStream options");
    let mut offset = 0u64;
    let mut limit = u64::MAX;
    if !matches!(options, WireValue::Undefined) {
        let Some(options) = options.json()?.as_object() else {
            return Err(invalid());
        };
        if let Some(position) = options.get("position").and_then(Value::as_u64) {
            offset = position;
        }
        if let Some(length) = options.get("length").and_then(Value::as_u64) {
            limit = length;
        }
    }
    let _guard = LockedPath::new(path, false)?;
    let mut file = open_no_follow(path, OpenOptions::new().read(true))?;
    if file.metadata()?.is_dir() {
        return Err(Error::from(ErrorKind::IsADirectory));
    }
    use std::io::Seek;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))?;
    }
    let mut remaining = limit;
    let mut buffer = vec![0u8; STREAM_CHUNK];
    while remaining > 0 && !*stopped.borrow() {
        let want = usize::try_from(remaining.min(STREAM_CHUNK as u64)).unwrap_or(STREAM_CHUNK);
        let read = file.read(&mut buffer[..want])?;
        if read == 0 || !send(buffer[..read].to_vec()) {
            break;
        }
        remaining -= read as u64;
    }
    Ok(())
}

fn stream_error(error: &Error) -> Value {
    let (name, code) = match error.kind() {
        ErrorKind::NotFound => ("EntryNotFound (FileSystemError)", "EntryNotFound"),
        ErrorKind::IsADirectory => ("EntryIsADirectory (FileSystemError)", "EntryIsADirectory"),
        ErrorKind::PermissionDenied => ("NoPermissions (FileSystemError)", "NoPermissions"),
        _ => ("Error", "Unknown"),
    };
    json!({"name": name, "message": error.to_string(), "code": code})
}
#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn streams_in_bounded_chunks_and_stops_with_the_consumer() {
        let dir = std::env::temp_dir().join(format!("stream-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data.bin");
        let bytes: Vec<u8> = (0..STREAM_CHUNK * 2 + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&file, &bytes).unwrap();
        let (_sender, stopped) = tokio::sync::watch::channel(false);

        let mut chunks = Vec::new();
        stream_range(&file, &WireValue::Undefined, &stopped, |chunk| {
            chunks.push(chunk);
            true
        })
        .unwrap();
        assert!(chunks.iter().all(|chunk| chunk.len() <= STREAM_CHUNK));
        assert_eq!(chunks.concat(), bytes);

        let mut seen = 0usize;
        stream_range(&file, &WireValue::Undefined, &stopped, |chunk| {
            seen += chunk.len();
            false
        })
        .unwrap();
        assert_eq!(seen, STREAM_CHUNK);

        let options = WireValue::Json(json!({"position": 5, "length": 10}));
        let mut sliced = Vec::new();
        stream_range(&file, &options, &stopped, |chunk| {
            sliced.extend(chunk);
            true
        })
        .unwrap();
        assert_eq!(sliced, &bytes[5..15]);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

const DEFAULT_PROFILE_ID: &str = "__default__";
const PROFILE_STORE: &str = "profiles/profiles.json";

/// A profile id in the shape upstream mints: 8 hex digits from a random u32.
fn profile_id() -> String {
    format!("{:08x}", rand::random::<u32>())
}

fn validate_profile_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 64
        || id == DEFAULT_PROFILE_ID
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::new(ErrorKind::InvalidInput, "invalid profile id"));
    }
    Ok(())
}

/// The stored id/name pairs, in file order. Only a missing file is empty.
fn stored_profiles(state: &Path) -> Result<Vec<(String, String)>> {
    let bytes = match fs::read(state.join(PROFILE_STORE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let Value::Array(rows) = serde_json::from_slice::<Value>(&bytes)
        .map_err(|error| Error::new(ErrorKind::InvalidData, error))?
    else {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "profile store must be an array",
        ));
    };
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?.to_owned();
            let name = row["name"].as_str()?.to_owned();
            validate_profile_id(&id).ok().map(|()| (id, name))
        })
        .collect())
}

fn save_profiles(state: &Path, rows: &[(String, String)]) -> Result<()> {
    let body = Value::Array(
        rows.iter()
            .map(|(id, name)| json!({"id": id, "name": name}))
            .collect(),
    );
    let path = state.join(PROFILE_STORE);
    let entry = LockedPath::new(&path, true)?;
    NativeIo::write(&entry, body.to_string().as_bytes(), true, true)?;
    Ok(())
}

fn profile_paths(id: &str) -> Vec<(&'static str, String)> {
    if id == DEFAULT_PROFILE_ID {
        // The default profile shares the one extension index the host serves;
        // every other resource already lived under profiles/default.
        return [
            ("location", "profiles/default"),
            ("globalStorageHome", "profiles/default/globalStorage"),
            ("settingsResource", "profiles/default/settings.json"),
            ("keybindingsResource", "profiles/default/keybindings.json"),
            ("tasksResource", "profiles/default/tasks.json"),
            ("snippetsHome", "profiles/default/snippets"),
            ("promptsHome", "profiles/default/prompts"),
            ("extensionsResource", "extensions/extensions.json"),
            ("mcpResource", "profiles/default/mcp.json"),
            (
                "languageModelsResource",
                "profiles/default/languageModels.json",
            ),
            ("agentPluginsHome", "profiles/default/agentPlugins"),
            ("cacheHome", "cache"),
        ]
        .into_iter()
        .map(|(key, file)| (key, file.to_owned()))
        .collect();
    }
    let base = format!("profiles/{id}");
    vec![
        ("location", base.clone()),
        ("globalStorageHome", format!("{base}/globalStorage")),
        ("settingsResource", format!("{base}/settings.json")),
        ("keybindingsResource", format!("{base}/keybindings.json")),
        ("tasksResource", format!("{base}/tasks.json")),
        ("snippetsHome", format!("{base}/snippets")),
        ("promptsHome", format!("{base}/prompts")),
        ("mcpResource", format!("{base}/mcp.json")),
        (
            "languageModelsResource",
            format!("{base}/languageModels.json"),
        ),
        ("agentPluginsHome", format!("{base}/agentPlugins")),
        (
            "extensionsResource",
            format!("{base}/extensions/extensions.json"),
        ),
        ("cacheHome", format!("cache/CachedProfilesData/{id}")),
    ]
}

fn profile_object(state: &Path, authority: &str, id: &str, name: &str) -> Value {
    let mut profile = json!({"id": id, "name": name, "isDefault": id == DEFAULT_PROFILE_ID});
    for (key, file) in profile_paths(id) {
        profile[key] = uri(&state.join(file), authority);
    }
    profile
}

fn profile_list(state: &Path, authority: &str) -> Result<Vec<Value>> {
    let mut profiles = vec![profile_object(
        state,
        authority,
        DEFAULT_PROFILE_ID,
        "Default",
    )];
    profiles.extend(
        stored_profiles(state)?
            .into_iter()
            .map(|(id, name)| profile_object(state, authority, &id, &name)),
    );
    Ok(profiles)
}

fn create_profile(state: &Path, authority: &str, id: &str, name: &str) -> Result<Value> {
    if name.trim().is_empty() {
        return Err(Error::new(ErrorKind::InvalidInput, "profile name missing"));
    }
    let mut rows = stored_profiles(state)?;
    // The Workbench asks for a remote profile once per consumer, so the same id
    // arrives twice in one session; upstream coalesces those by name and so do we.
    if let Some((_, existing)) = rows.iter().find(|(existing, _)| existing == id) {
        return Ok(profile_object(state, authority, id, existing));
    }
    let location = state.join("profiles").join(id);
    LockedPath::directory(&location, true)?;
    // A profile needs its own settings file before the Workbench writes one.
    let settings = location.join("settings.json");
    if !settings.exists() {
        let entry = LockedPath::new(&settings, true)?;
        NativeIo::write(&entry, b"{}", true, true)?;
    }
    rows.push((id.to_owned(), name.to_owned()));
    save_profiles(state, &rows)?;
    Ok(profile_object(state, authority, id, name))
}

fn update_profile(state: &Path, authority: &str, id: &str, name: Option<String>) -> Result<Value> {
    let mut rows = stored_profiles(state)?;
    let row = rows
        .iter_mut()
        .find(|(existing, _)| existing == id)
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "profile does not exist"))?;
    if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
        row.1 = name;
    }
    let name = row.1.clone();
    save_profiles(state, &rows)?;
    Ok(profile_object(state, authority, id, &name))
}

fn remove_profile(state: &Path, authority: &str, id: &str) -> Result<Value> {
    let mut rows = stored_profiles(state)?;
    let index = rows
        .iter()
        .position(|(existing, _)| existing == id)
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "profile does not exist"))?;
    let (_, name) = rows.remove(index);
    let profile = profile_object(state, authority, id, &name);
    save_profiles(state, &rows)?;
    let location = state.join("profiles").join(id);
    match delete_locked(&location, true) {
        Ok(()) => (),
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let cache = state.join("cache/CachedProfilesData").join(id);
    match delete_locked(&cache, true) {
        Ok(()) => (),
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Err(error) => crate::host_log!("WARN", "profile cache cleanup: {error}"),
    }
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let name = format!("native-vscode-service-data-{name}");
        let dir = std::env::temp_dir().join(&name);
        let _ = fs::remove_dir_all(&dir);
        match fs::create_dir(&dir) {
            Ok(()) => dir,
            Err(_) => {
                let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/tmp")
                    .join(&name);
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).expect("scratch directory");
                dir
            }
        }
    }

    #[test]
    fn granted_external_files_stay_readable_but_cannot_be_renamed() {
        let root = scratch("external");
        let state = root.join("state");
        let vendor = root.join("vendor");
        fs::create_dir_all(&state).expect("state");
        fs::create_dir_all(&vendor).expect("vendor");
        let selected = root.join("selected.txt");
        fs::write(&selected, b"payload").expect("external file");
        let external = ExternalFiles::default();
        external.lock().expect("grants").push(selected.clone());
        let authority = "localhost:12345";

        let granted = uri(&selected, authority);
        assert!(Data::authorized_path(
            &state, &vendor, authority, &external, &granted, false, false
        )
        .is_ok());
        assert!(
            Data::authorized_path(&state, &vendor, authority, &external, &granted, true, true)
                .is_ok()
        );

        let rename =
            Data::authorized_path(&state, &vendor, authority, &external, &granted, true, false);
        assert_eq!(
            rename.expect_err("rename").kind(),
            ErrorKind::PermissionDenied
        );

        let directory = uri(&root.join("new-folder"), authority);
        let mkdir = Data::authorized_path(
            &state, &vendor, authority, &external, &directory, true, false,
        );
        assert_eq!(
            mkdir.expect_err("mkdir").kind(),
            ErrorKind::PermissionDenied
        );

        let other = uri(&root.join("other.txt"), authority);
        let read =
            Data::authorized_path(&state, &vendor, authority, &external, &other, false, false);
        assert_eq!(
            read.expect_err("ungranted read").kind(),
            ErrorKind::PermissionDenied
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_granted_save_target_may_be_created_but_not_renamed() {
        let root = scratch("save-target");
        let state = root.join("state");
        let vendor = root.join("vendor");
        fs::create_dir_all(&state).expect("state");
        fs::create_dir_all(&vendor).expect("vendor");
        let target = root.join("new-file.txt");
        let external = ExternalFiles::default();
        external.lock().expect("grants").push(target.clone());
        let authority = "localhost:12345";
        let resource = uri(&target, authority);

        let create =
            Data::authorized_path(&state, &vendor, authority, &external, &resource, true, true);
        assert_eq!(create.expect("save target").as_path(), target.as_path());

        let rename = Data::authorized_path(
            &state, &vendor, authority, &external, &resource, true, false,
        );
        assert_eq!(
            rename.expect_err("rename").kind(),
            ErrorKind::PermissionDenied
        );

        let read = Data::authorized_path(
            &state, &vendor, authority, &external, &resource, false, false,
        );
        assert_eq!(read.expect_err("missing read").kind(), ErrorKind::NotFound);

        // The file service stats the parent before writing a target that does not
        // exist yet, so that one directory must resolve without granting siblings.
        let parent = uri(target.parent().expect("parent"), authority);
        let granted = Data::grant_parent(authority, &external, &parent)
            .expect("parent grant")
            .expect("granted parent");
        assert_eq!(granted.as_path(), target.parent().unwrap());
        let sibling = uri(&root.join("sibling.txt"), authority);
        assert!(
            Data::grant_parent(authority, &external, &sibling)
                .expect("sibling lookup")
                .is_none(),
            "only the granted target's own directory qualifies"
        );
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &parent, false, false)
                .expect_err("parent is not a granted file")
                .kind(),
            ErrorKind::PermissionDenied
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn userdata_uris_map_onto_the_state_tree() {
        let root = scratch("userdata");
        let state = root.join("state");
        let vendor = root.join("vendor");
        fs::create_dir_all(&state).expect("state");
        fs::create_dir_all(&vendor).expect("vendor");
        let external = ExternalFiles::default();
        let authority = "localhost:12345";
        let resource = |path: &str| serde_json::json!({"$mid": 1, "scheme": "vscode-userdata", "authority": "", "path": path, "query": "", "fragment": ""});

        // A negative hash id from the web profile service must survive intact.
        let settings = resource("/User/profiles/-17cc1411/settings.json");
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &settings, true, true)
                .expect("profile settings")
                .as_path(),
            state.join("profiles/-17cc1411/settings.json").as_path()
        );

        let index = resource("/User/profiles/-17cc1411/extensions.json");
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &index, false, false)
                .expect("profile extension index")
                .as_path(),
            state
                .join("profiles/-17cc1411/extensions/extensions.json")
                .as_path()
        );

        let shared = resource("/User/extensions.json");
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &shared, false, false)
                .expect("shared extension index")
                .as_path(),
            state.join("extensions/extensions.json").as_path()
        );

        let defaults = resource("/User/settings.json");
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &defaults, true, true)
                .expect("default settings")
                .as_path(),
            state.join("profiles/default/settings.json").as_path()
        );

        // Traversal and non-/User paths stay denied.
        for path in ["/User/profiles/../../settings.json", "/etc/passwd"] {
            let denied = resource(path);
            assert!(
                Data::authorized_path(&state, &vendor, authority, &external, &denied, false, false)
                    .is_err(),
                "{path} must be denied"
            );
        }
        let foreign = serde_json::json!({"$mid": 1, "scheme": "vscode-userdata", "authority": "evil", "path": "/User/settings.json", "query": "", "fragment": ""});
        assert_eq!(
            Data::authorized_path(&state, &vendor, authority, &external, &foreign, false, false)
                .expect_err("foreign authority")
                .kind(),
            ErrorKind::PermissionDenied
        );

        let _ = fs::remove_dir_all(&root);
    }
}
