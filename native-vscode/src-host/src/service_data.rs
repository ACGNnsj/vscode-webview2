use serde_json::{json, Value};
use std::{
    io::{Error, ErrorKind, Result},
    path::Path,
};

pub struct Data {
    environment: Value,
    installed: Value,
    scanned: Value,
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
        let state = vendor.join("../.srv-data/rust-host");
        std::fs::create_dir_all(&state)?;
        let state = state.canonicalize()?;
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
        })
    }

    pub fn route(&self, channel: &str, method: &str) -> Result<Option<Value>> {
        let value = match (channel, method) {
            ("remoteextensionsenvironment", "getEnvironmentData") => self.environment.clone(),
            ("remoteextensionsenvironment", "scanExtensions") => self.scanned.clone(),
            ("extensions", "getInstalled") => self.installed.clone(),
            (_, "getInstalled") | (_, "getRegisteredLoggers") => json!([]),
            (_, "getExtensionsControlManifest") | (_, "load") | (_, "ping") => json!({}),
            (_, "whenExtensionsReady") => json!({"failed":[]}),
            (_, "setMcpGalleryManifest") => return Ok(None),
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("unsupported management call {channel}.{method}"),
                ))
            }
        };
        Ok(Some(value))
    }
}
