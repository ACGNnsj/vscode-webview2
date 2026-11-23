use crate::{
    management::{Event, Value as WireValue},
    native_io::{
        delete_locked, leaf_metadata, open_for_change, open_no_follow, rename_handle,
        validate_name, LockedPath, NativeIo,
    },
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Read,
    sync::Mutex,
};
use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

pub struct Data {
    environment: Value,
    extensions: crate::extensions::Extensions,
    operations: Mutex<()>,
    watches: Mutex<HashMap<String, crate::native_io::Watch>>,
    events: tokio::sync::broadcast::Sender<crate::management::Event>,
    stopped: tokio::sync::watch::Receiver<bool>,
    state: PathBuf,
    _state_dirs: Vec<File>,
    vendor: PathBuf,
    authority: String,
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

/// Extension-host URIs arrive percent-encoded ("d%3A/..." for "d:/...");
/// decode them before matching the advertised roots. Invalid escapes stay raw.
fn decode_percent(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

fn uri(path: &Path, authority: &str) -> Value {
    let text = path.to_string_lossy().replace(char::from(92), "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let text = if text.as_bytes().get(1) == Some(&b':') {
        format!("/{}{}", text[..1].to_lowercase(), &text[1..])
    } else {
        text.to_owned()
    };
    json!({"$mid":1,"scheme":"vscode-remote","authority":authority,"path":text,"query":"","fragment":""})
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
        let state = vendor
            .parent()
            .ok_or(ErrorKind::InvalidInput)?
            .join(".srv-data/rust-host");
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
        let mut profile = json!({"id":"__default__","isDefault":true,"name":"Default"});
        for (key, file) in [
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
        ] {
            profile[key] = r(file);
        }
        let mut environment = json!({"pid":std::process::id(),"execPath":vendor.join("vscode-server/node.exe"),"os":1,"arch":std::env::consts::ARCH.replace("x86_64","x64"),"marks":[],"useHostProxy":false,"profiles":{"home":r("profiles"),"all":[profile]},"isUnsupportedGlibc":false});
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
        Ok(Self {
            environment,
            extensions: crate::extensions::Extensions::new(&vendor, &state, authority)?,
            operations: Mutex::new(()),
            watches: Mutex::new(HashMap::new()),
            events: tokio::sync::broadcast::channel(128).0,
            stopped,
            state,
            _state_dirs: state_dirs,
            vendor,
            authority: authority.to_owned(),
        })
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
        let value = match (channel, method) {
            ("remoteextensionsenvironment", "getEnvironmentData") => self.environment.clone(),
            ("remoteExtensionsScanner", "scanExtensions") => self.extensions.scanned()?,
            (_, "getInstalled") | (_, "getRegisteredLoggers") => json!([]),
            (_, "getExtensionsControlManifest") => {
                json!({"malicious":[],"deprecated":{},"search":[]})
            }
            (_, "load") | (_, "ping") => json!({}),
            (_, "whenExtensionsReady") => json!({"failed":[]}),
            // Upstream sets these once per session; a null reply is the
            // documented "nothing to restore" answer and keeps the console clean.
            (_, "setMcpGalleryManifest") | (_, "setExtensionGalleryManifest") | (_, "setLogLevel") => {
                return Ok(None)
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("unsupported management call {channel}.{method}"),
                ))
            }
        };
        Ok(Some(value.into()))
    }

    pub fn events(&self) -> tokio::sync::broadcast::Receiver<crate::management::Event> {
        self.events.subscribe()
    }

    fn emit(&self, name: &str, body: Value) {
        let _ = self.events.send(crate::management::Event {
            channel: "extensions".into(),
            name: name.into(),
            body,
        });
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
                if let Some(resource) = args
                    .get(1)
                    .and_then(|v| v.json().ok())
                    .filter(|v| !v.is_null())
                {
                    if self.path(&resource.clone().into(), false)?
                        != self.state.join("extensions/extensions.json")
                    {
                        return Err(Error::new(
                            ErrorKind::Unsupported,
                            "Only the default extension profile is supported",
                        ));
                    }
                }
                let kind = args
                    .first()
                    .and_then(|v| v.json().ok())
                    .filter(|v| !v.is_null());
                return match kind.and_then(Value::as_u64) {
                    Some(0) => Ok(Some(json!([]).into())),
                    Some(1) | None if kind.is_none() || kind == Some(&json!(1)) => {
                        Ok(Some(self.extensions.installed()?.into()))
                    }
                    _ => Err(invalid()),
                };
            }
            "getTargetPlatform" => return Ok(Some(json!("win32-x64").into())),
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
                let vsix = self.path(args.first().ok_or_else(invalid)?, false)?;
                return Ok(Some(crate::vsix::manifest(&vsix)?.into()));
            }
            "install" => return self.install_vsix(args),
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
        let profile = uri(
            &self.state.join("extensions/extensions.json"),
            &self.authority,
        );
        let mut results = Vec::new();
        for item in items {
            let extension = &item["extension"];
            let options = &item["options"];
            if options.get("profileLocation").is_some_and(|p| {
                !p.is_null()
                    && (p["scheme"] != profile["scheme"]
                        || p["authority"] != profile["authority"]
                        || !p["path"].as_str().is_some_and(|path| {
                            path.eq_ignore_ascii_case(profile["path"].as_str().unwrap_or(""))
                        }))
            }) {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "Only the default extension profile is supported",
                ));
            }
            let identifier = &extension["identifier"];
            let id = identifier["id"].as_str().ok_or_else(invalid)?;
            let version = if installing {
                Some(extension["version"].as_str().ok_or_else(invalid)?)
            } else {
                None
            };
            let before = self.extensions.installed()?;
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
            let cli = crate::extension_cli::run(
                &self.vendor,
                &self.state,
                if installing { "install" } else { "uninstall" },
                id,
                version.filter(|_| options["installGivenVersion"] == true),
                options["installPreReleaseVersion"] == true,
                self.stopped.clone(),
            );
            let after = self.extensions.installed()?;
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
        let vsix = self.path(source, false)?;
        let options = args
            .get(1)
            .and_then(|value| value.json().ok())
            .cloned()
            .unwrap_or(Value::Null);
        let manifest = crate::vsix::manifest(&vsix)?;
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
        let profile = uri(
            &self.state.join("extensions/extensions.json"),
            &self.authority,
        );
        if options.get("profileLocation").is_some_and(|p| {
            !p.is_null()
                && (p["scheme"] != profile["scheme"]
                    || p["authority"] != profile["authority"]
                    || !p["path"].as_str().is_some_and(|path| {
                        path.eq_ignore_ascii_case(profile["path"].as_str().unwrap_or(""))
                    }))
        }) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Only the default extension profile is supported",
            ));
        }
        let identifier = json!({"id": id, "value": id, "_lower": id});
        self.emit(
            "onInstallExtension",
            json!({"identifier": identifier, "source": source.json()?, "profileLocation": profile.clone()}),
        );
        let cli = crate::extension_cli::install_vsix(
            &self.vendor,
            &self.state,
            &vsix,
            self.stopped.clone(),
        );
        let installed = self.extensions.installed()?;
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

    fn path(&self, resource: &WireValue, write: bool) -> Result<PathBuf> {
        let resource = resource.json()?;
        let denied = || {
            Error::new(
                ErrorKind::PermissionDenied,
                "resource outside advertised filesystem roots",
            )
        };
        // The web file picker can hand back either scheme for the same path.
        let scheme = resource["scheme"].as_str().unwrap_or("");
        if (scheme != "vscode-remote" && scheme != "file")
            || (scheme == "vscode-remote" && resource["authority"] != self.authority)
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
        let decoded_path;
        let path = match decode_percent(encoded) {
            Some(decoded) => {
                decoded_path = decoded;
                decoded_path.as_str()
            }
            None => encoded,
        };
        let query = resource.get("query").and_then(Value::as_str).unwrap_or("");
        let decoded;
        let path = if query.is_empty() {
            path
        } else if path == "/vscode-resource" {
            decoded = request_resource_path(query).ok_or_else(denied)?;
            decoded.as_str()
        } else {
            return Err(denied());
        };
        for root in [&self.state, &self.vendor] {
            let root_uri = uri(root, &self.authority);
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
            if write && (root != &self.state || suffix.trim_matches('/').is_empty()) {
                return Err(denied());
            }
            let mut target = root.clone();
            for part in suffix.split('/').filter(|part| !part.is_empty()) {
                validate_name(part)?;
                target.push(part);
            }
            return Ok(target);
        }
        Err(denied())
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
            let key = format!("{}/{}", text(0)?, text(1)?);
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
            let path = self.path(&args[2], false)?;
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
                        body: json!(changes),
                    });
                }
                true
            })
            .map_err(|error| {
                Error::new(ErrorKind::Other, format!("file watch unavailable: {error}"))
            })?;
            // ponytail: events go to every "fileChange" subscription on this
            // bridge, not only the watching session, and excludes are ignored.
            // Both are harmless duplicates for one window; add the session id
            // to the dispatch filter if multi-window becomes a real case.
            self.watches.lock().unwrap().insert(key, watch);
            return Ok(None);
        }
        let count = match method {
            "stat" | "readdir" | "mkdir" => 1,
            "readFile" | "delete" => 2,
            "writeFile" | "rename" => 3,
            _ => return Err(unsupported()),
        };
        if args.len() != count {
            return Err(invalid());
        }
        let write = matches!(method, "writeFile" | "mkdir" | "rename" | "delete");
        let path = self.path(&args[0], write)?;
        let locked = || LockedPath::new(&path, false);
        let boolean = |value: &Value, key: &str| value[key].as_bool().ok_or_else(invalid);
        let result = match method {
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
                if !matches!(&args[1], WireValue::Undefined) && !args[1].json()?.is_object() {
                    return Err(invalid());
                }
                let _guard = locked()?;
                let file = open_no_follow(&path, OpenOptions::new().read(true))?;
                if file.metadata()?.is_dir() {
                    return Err(Error::from(ErrorKind::IsADirectory));
                }
                let mut bytes = Vec::new();
                file.take((crate::eh_frame::MAX_PAYLOAD - 31) as u64)
                    .read_to_end(&mut bytes)?;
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
                if options
                    .get("atomic")
                    .is_some_and(|v| v != &Value::Bool(false))
                    || options["unlock"] == true
                {
                    return Err(unsupported());
                }
                NativeIo::write(&locked()?, bytes, create, overwrite)?;
                return Ok(None);
            }
            "mkdir" => {
                LockedPath::directory(&path, true)?;
                return Ok(None);
            }
            "rename" => {
                let target = self.path(&args[1], true)?;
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
            "delete" => {
                let options = args[1].json()?;
                let recursive = boolean(options, "recursive")?;
                if options["useTrash"] == true
                    || options
                        .get("atomic")
                        .is_some_and(|v| v != &Value::Bool(false))
                {
                    return Err(unsupported());
                }
                let _guard = locked()?;
                delete_locked(&path, recursive)?;
                return Ok(None);
            }
            _ => return Err(unsupported()),
        };
        Ok(Some(result.into()))
    }
}
