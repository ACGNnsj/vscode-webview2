use crate::{
    management::Value as WireValue,
    native_io::{
        delete_locked, leaf_metadata, open_for_change, open_no_follow, rename_handle,
        validate_name, LockedPath, NativeIo,
    },
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
};
use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

pub struct Data {
    environment: Value,
    installed: Value,
    scanned: Value,
    state: PathBuf,
    _state_dirs: Vec<File>,
    vendor: PathBuf,
    authority: String,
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
        let vendor = vendor.canonicalize()?;
        let extension = vendor
            .join("extensions/prettier-vscode/extension")
            .canonicalize()?;
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(extension.join("package.json"))?)?;
        let name = manifest["name"]
            .as_str()
            .ok_or_else(|| Error::other("extension name missing"))?;
        let publisher = manifest["publisher"]
            .as_str()
            .ok_or_else(|| Error::other("extension publisher missing"))?;
        let id = format!("{publisher}.{name}");
        let identifier = json!({"id":id,"value":id,"_lower":id.to_lowercase()});
        let location = uri(&extension, authority);
        let installed = json!([{"type":1,"isBuiltin":false,"identifier":identifier,"manifest":manifest,"location":location,"extensionLocation":location,"targetPlatform":"universal","isWorkspaceScoped":false,"isMachineScoped":false,"isApplicationScoped":false,"isPreReleaseVersion":false,"hasPreReleaseVersion":false,"preRelease":false,"pinned":false}]);
        let mut flat = manifest.clone();
        let fields = flat
            .as_object_mut()
            .ok_or_else(|| Error::other("invalid extension manifest"))?;
        for (key, value) in [
            ("id", json!(id)),
            ("identifier", identifier),
            ("isBuiltin", json!(false)),
            ("isUserBuiltin", json!(false)),
            ("isUnderDevelopment", json!(false)),
            ("extensionLocation", location),
            ("targetPlatform", json!("universal")),
            ("preRelease", json!(false)),
        ] {
            fields.insert(key.into(), value);
        }
        let mut events = manifest["activationEvents"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if !events.contains(&json!("onStartupFinished")) {
            events.push(json!("onStartupFinished"));
        }
        fields.insert("activationEvents".into(), json!(events));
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
            ("extensionsResource", "extensions"),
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
            installed,
            scanned: json!([flat]),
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
        let value = match (channel, method) {
            ("remoteextensionsenvironment", "getEnvironmentData") => self.environment.clone(),
            ("remoteExtensionsScanner", "scanExtensions") => self.scanned.clone(),
            ("extensions", "getInstalled") => self.installed.clone(),
            (_, "getInstalled") | (_, "getRegisteredLoggers") => json!([]),
            (_, "getExtensionsControlManifest") => {
                json!({"malicious":[],"deprecated":{},"search":[]})
            }
            (_, "load") | (_, "ping") => json!({}),
            (_, "whenExtensionsReady") => json!({"failed":[]}),
            (_, "setMcpGalleryManifest") => return Ok(None),
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("unsupported management call {channel}.{method}"),
                ))
            }
        };
        Ok(Some(value.into()))
    }

    fn path(&self, resource: &WireValue, write: bool) -> Result<PathBuf> {
        let resource = resource.json()?;
        let denied = || {
            Error::new(
                ErrorKind::PermissionDenied,
                "resource outside advertised filesystem roots",
            )
        };
        if resource["scheme"] != "vscode-remote"
            || resource["authority"] != self.authority
            || resource.get("query").is_some_and(|v| v != "")
            || resource.get("fragment").is_some_and(|v| v != "")
        {
            return Err(denied());
        }
        let path = resource["path"]
            .as_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "URI path missing"))?;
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
