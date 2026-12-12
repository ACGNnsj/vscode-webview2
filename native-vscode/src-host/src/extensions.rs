use crate::native_io::{open_no_follow, validate_name, LockedPath, NativeIo};
use serde_json::{json, Map, Value};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::{self, Error, ErrorKind, Read},
    path::{Path, PathBuf},
};

const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn native_drop_activation(events: &mut Vec<Value>) {
    if !events.iter().any(|event| event == "*") {
        events.push(Value::String("*".to_owned()));
    }
}

/// The browser client has no showItemInFolder, so the native host's reveal
/// channel is reached through a command the fs extension registers.
pub(crate) fn native_reveal_contribution(manifest: &mut Value) {
    if !manifest["contributes"].is_object() {
        manifest["contributes"] = json!({});
    }
    let contributes = manifest["contributes"].as_object_mut().unwrap();
    contributes.insert(
        "commands".into(),
        json!([{
            "command": "native-vscode.revealFileInOS",
            "title": "Reveal in File Explorer"
        }, {
            "command": "native-vscode.checkForUpdate",
            "title": "Check for native-vscode Update"
        }]),
    );
    contributes.insert(
        "menus".into(),
        json!({
            "explorer/context": [{
                "command": "native-vscode.revealFileInOS",
                "group": "navigation",
                "when": "resourceScheme == vscode-remote"
            }],
            "commandPalette": [{
                "command": "native-vscode.revealFileInOS",
                "when": "resourceScheme == vscode-remote"
            }]
        }),
    );
}

pub struct Extensions {
    directory: PathBuf,
    builtin: PathBuf,
    authority: String,
}

impl Extensions {
    pub fn new(vendor: &Path, state: &Path, authority: &str) -> io::Result<Self> {
        Ok(Self {
            directory: std::path::absolute(state)?.join("extensions"),
            builtin: vendor.join("vscode-server/extensions"),
            authority: authority.to_owned(),
        })
    }

    pub fn installed(&self) -> io::Result<Value> {
        self.installed_in(&self.directory)
    }

    pub fn installed_in(&self, directory: &Path) -> io::Result<Value> {
        Ok(Value::Array(self.inventory(directory)?))
    }

    /// Merges new metadata into the stored extension row matching id and
    /// version, persists the profile index, and returns the refreshed
    /// local entry. Mirrors the profile scanner updateMetadata upstream:
    /// a missing row is NotFound, never a silent append.
    pub fn update_metadata_in(
        &self,
        directory: &Path,
        id: &str,
        version: Option<&str>,
        new_metadata: &Value,
    ) -> io::Result<Value> {
        let index = directory.join("extensions.json");
        let mut budget = 64 * 1024 * 1024;
        let mut rows = match read_json(&index, &mut budget)? {
            Value::Array(rows) => rows,
            _ => {
                return Err(invalid(format!(
                    "{}: expected a JSON array",
                    index.display()
                )))
            }
        };
        let new_fields = new_metadata
            .as_object()
            .ok_or_else(|| invalid("metadata must be an object"))?;
        let mut merged_row: Option<Value> = None;
        for row in &mut rows {
            let row_id = row["identifier"]["id"].as_str().unwrap_or_default();
            if !row_id.eq_ignore_ascii_case(id) {
                continue;
            }
            if let Some(version) = version {
                if row["version"].as_str() != Some(version) {
                    continue;
                }
            }
            let mut merged = metadata(&row["metadata"])?;
            for (key, value) in new_fields {
                merged.insert(key.clone(), value.clone());
            }
            row["metadata"] = Value::Object(merged);
            merged_row = Some(row.clone());
            break;
        }
        let row = merged_row.ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("extension {id} not found in {}", index.display()),
            )
        })?;
        let entry = LockedPath::new(&index, true)?;
        crate::native_io::NativeIo::write(
            &entry,
            Value::Array(rows).to_string().as_bytes(),
            true,
            true,
        )?;
        let mut budget = 64 * 1024 * 1024;
        let relative = required_string(&row["relativeLocation"], "relativeLocation")?;
        let version = row["version"].as_str();
        let directory = directory.join(relative);
        let manifest: Value = read_json(&directory.join("package.json"), &mut budget)?;
        self.describe(&directory, manifest, id, version, &row)
    }

    /// System (built-in) extensions shipped in the payload. The local
    /// extension management service asks for these by type, so they must
    /// come from the payload inventory, not the profile index.
    pub fn system(&self) -> io::Result<Value> {
        Ok(Value::Array(self.builtin_inventory()?))
    }

    /// User and system extensions merged, user entries winning on id
    /// collisions. This is the untyped `getInstalled` answer upstream
    /// sends, and the base list `scanned_in` reshapes into manifests.
    pub fn installed_all_in(&self, directory: &Path) -> io::Result<Value> {
        let mut result = self.inventory(directory)?;
        let user_ids: HashSet<String> = result
            .iter()
            .filter_map(|extension| extension["identifier"]["id"].as_str().map(str::to_owned))
            .collect();
        for extension in self.builtin_inventory()? {
            let id = extension["identifier"]["id"].as_str().unwrap_or_default();
            if !user_ids.contains(id) {
                result.push(extension);
            }
        }
        Ok(Value::Array(result))
    }

    pub fn scanned(&self) -> io::Result<Value> {
        self.scanned_in(&self.directory)
    }

    pub fn scanned_in(&self, directory: &Path) -> io::Result<Value> {
        let mut result = self
            .installed_all_in(directory)?
            .as_array()
            .cloned()
            .unwrap_or_default();
        for extension in &mut result {
            let mut manifest = extension["manifest"].take();
            manifest["id"] = extension["identifier"]["id"].clone();
            if manifest["id"] == "vscode.vscode-test-web-fs" {
                let events = manifest["activationEvents"]
                    .as_array_mut()
                    .ok_or_else(|| invalid("native fs activationEvents must be an array"))?;
                native_drop_activation(events);
                native_reveal_contribution(&mut manifest);
            }
            manifest["identifier"] = extension["identifier"].clone();
            manifest["isBuiltin"] = json!(extension["type"] == 0);
            manifest["isUserBuiltin"] =
                json!(extension["type"] == 1 && extension["isBuiltin"] == true);
            manifest["isUnderDevelopment"] = json!(false);
            for key in [
                "extensionLocation",
                "targetPlatform",
                "preRelease",
                "publisherDisplayName",
            ] {
                if let Some(value) = extension.get(key) {
                    manifest[key] = value.clone();
                }
            }
            if let Some(uuid) = extension["identifier"].get("uuid") {
                manifest["uuid"] = uuid.clone();
            }
            *extension = manifest;
        }
        Ok(Value::Array(result))
    }

    /// The remote scanner upstream scans serves the node extension host, so
    /// it must carry the built-in extensions that ship in the payload
    /// (git, language features, ...) as system extensions, not only the
    /// profile inventory: an empty remote list leaves the remote host with
    /// nothing to activate and the SCM view has no provider at all.
    fn builtin_inventory(&self) -> io::Result<Vec<Value>> {
        let entries = match std::fs::read_dir(&self.builtin) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut budget = 64 * 1024 * 1024;
        let mut result = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest: Value = match read_json(&path.join("package.json"), &mut budget) {
                Ok(manifest) => manifest,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let id = match (manifest.get("publisher"), manifest.get("name")) {
                (Some(publisher), Some(name)) => match (publisher.as_str(), name.as_str()) {
                    (Some(publisher), Some(name)) if !publisher.is_empty() && !name.is_empty() => {
                        format!("{publisher}.{name}").to_ascii_lowercase()
                    }
                    _ => continue,
                },
                _ => continue,
            };
            let row = json!({"identifier":{"id":id},"metadata":{"isSystem":true}});
            let mut extension = self.describe(&path, manifest, &id, None, &row)?;
            match read_json(&path.join("package.nls.json"), &mut budget) {
                Ok(messages) => localize_manifest(&mut extension["manifest"], &messages),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) if error.kind() == ErrorKind::FileTooLarge => return Err(error),
                Err(error) => eprintln!("extension manifest localization: {error}"),
            }
            result.push(extension);
        }
        Ok(result)
    }

    fn inventory(&self, directory: &Path) -> io::Result<Vec<Value>> {
        let index = directory.join("extensions.json");
        let mut budget = 64 * 1024 * 1024;
        let rows = match read_json(&index, &mut budget) {
            Ok(Value::Array(rows)) => rows,
            Ok(_) => {
                return Err(invalid(format!(
                    "{}: expected a JSON array",
                    index.display()
                )))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut seen = HashSet::new();
        let mut result = Vec::with_capacity(rows.len());
        for (i, row) in rows.into_iter().enumerate() {
            let invalid_field =
                |error| invalid(format!("{} entry {}: {error}", index.display(), i + 1));
            let id = required_string(&row["identifier"]["id"], "identifier.id")
                .map_err(invalid_field)?
                .to_ascii_lowercase();
            let version = required_string(&row["version"], "version").map_err(invalid_field)?;
            let relative = required_string(&row["relativeLocation"], "relativeLocation")
                .map_err(invalid_field)?;
            if relative.contains('/') || validate_name(relative).is_err() {
                return Err(invalid(format!(
                    "{}: invalid relativeLocation {relative:?}",
                    index.display()
                )));
            }
            if !seen.insert(id.clone()) {
                return Err(invalid(format!(
                    "{}: duplicate extension ID {id}",
                    index.display()
                )));
            }
            let directory = directory.join(relative);
            let manifest: Value = read_json(&directory.join("package.json"), &mut budget)?;
            let mut extension = self.describe(&directory, manifest, &id, Some(version), &row)?;
            match read_json(&directory.join("package.nls.json"), &mut budget) {
                Ok(messages) => localize_manifest(&mut extension["manifest"], &messages),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) if error.kind() == ErrorKind::FileTooLarge => return Err(error),
                Err(error) => eprintln!("extension manifest localization: {error}"),
            }
            result.push(extension);
        }
        Ok(result)
    }

    fn describe(
        &self,
        directory: &Path,
        mut manifest: Value,
        id: &str,
        version: Option<&str>,
        row: &Value,
    ) -> io::Result<Value> {
        let problem = |message: &str| {
            invalid(format!(
                "{}: {message}",
                directory.join("package.json").display()
            ))
        };
        let fields = manifest
            .as_object_mut()
            .ok_or_else(|| problem("manifest must be an object"))?;
        let publisher = fields
            .get("publisher")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| problem("publisher missing"))?;
        let name = fields
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| problem("name missing"))?;
        if !id.eq_ignore_ascii_case(&format!("{publisher}.{name}")) {
            return Err(problem("extension ID does not match manifest"));
        }
        if version
            .is_some_and(|version| fields.get("version").and_then(Value::as_str) != Some(version))
        {
            return Err(problem("extension version does not match manifest"));
        }
        let embedded = fields.remove("__metadata").unwrap_or(Value::Null);
        let package = metadata(&embedded).map_err(|_| problem("__metadata must be an object"))?;
        let profile = metadata(&row["metadata"])
            .map_err(|_| problem("profile metadata must be an object"))?;
        let mut uuid = None;
        for value in [
            &row["identifier"]["uuid"],
            profile.get("id").unwrap_or(&Value::Null),
            package.get("id").unwrap_or(&Value::Null),
        ] {
            if !value.is_null() {
                let value = required_string(value, "UUID")
                    .map_err(|_| problem("invalid extension UUID"))?;
                if uuid.is_some_and(|previous: &str| !previous.eq_ignore_ascii_case(value)) {
                    return Err(problem("extension UUID does not match metadata"));
                }
                uuid = Some(value);
            }
        }
        let mut identifier = json!({"id":id,"value":id,"_lower":id});
        if let Some(uuid) = uuid {
            identifier["uuid"] = json!(uuid);
        }
        let mut metadata = package;
        metadata.extend(profile);
        let target = match metadata.get("targetPlatform") {
            Some(value) => required_string(value, "targetPlatform")
                .map_err(|_| problem("invalid targetPlatform"))?,
            None if version.is_none() => "universal",
            None => "undefined",
        };
        let location = uri(directory, &self.authority);
        let system = metadata.get("isSystem") == Some(&Value::Bool(true));
        let source = if identifier.get("uuid").is_some() {
            "gallery"
        } else {
            "vsix"
        };
        let mut local = json!({
            "type": if system { 0 } else { 1 }, "isBuiltin": system || metadata.get("isBuiltin") == Some(&Value::Bool(true)),
            "identifier": identifier, "manifest": manifest, "location": location, "extensionLocation": location,
            "targetPlatform": target, "isWorkspaceScoped": false, "isValid": true, "validations": [],
            "publisherId": metadata.get("publisherId"),
            "source": metadata.get("source").and_then(Value::as_str).unwrap_or(source),
            "size": metadata.get("size").and_then(Value::as_u64).unwrap_or(0),
        });
        for key in [
            "isMachineScoped",
            "isApplicationScoped",
            "isPreReleaseVersion",
            "hasPreReleaseVersion",
            "preRelease",
            "pinned",
            "updated",
            "forceAutoUpdate",
            "private",
        ] {
            local[key] = json!(metadata.get(key).and_then(Value::as_bool).unwrap_or(false));
        }
        for key in ["publisherDisplayName", "installedTimestamp"] {
            if let Some(value) = metadata.get(key) {
                local[key] = value.clone();
            }
        }
        local["metadata"] = Value::Object(metadata);
        Ok(local)
    }
}

fn localize_manifest(value: &mut Value, messages: &Value) {
    match value {
        Value::String(text) => {
            let key = text
                .strip_prefix('%')
                .and_then(|text| text.strip_suffix('%'));
            if let Some(message) = key
                .and_then(|key| messages.get(key))
                .and_then(|entry| entry.as_str().or_else(|| entry.get("message")?.as_str()))
                .filter(|message| !message.is_empty())
            {
                *text = message.to_owned();
            }
        }
        Value::Array(values) => {
            for value in values {
                localize_manifest(value, messages);
            }
        }
        Value::Object(fields) => {
            for value in fields.values_mut() {
                localize_manifest(value, messages);
            }
        }
        _ => (),
    }
}

fn metadata(value: &Value) -> io::Result<Map<String, Value>> {
    match value {
        Value::Null => Ok(Map::new()),
        Value::Object(fields) => Ok(fields.clone()),
        _ => Err(invalid("metadata must be an object")),
    }
}

fn required_string<'a>(value: &'a Value, name: &str) -> io::Result<&'a str> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(format!("invalid or missing {name}")))
}

fn read_json(path: &Path, budget: &mut u64) -> io::Result<Value> {
    let read = || -> io::Result<Vec<u8>> {
        let _locked = LockedPath::new(path, false)?;
        let file = open_no_follow(path, OpenOptions::new().read(true))?;
        if !file.metadata()?.is_file() {
            return Err(invalid("expected a regular file"));
        }
        let limit = MAX_JSON_BYTES.min(*budget);
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(ErrorKind::FileTooLarge.into());
        }
        Ok(bytes)
    };
    let bytes =
        read().map_err(|error| Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    *budget -= bytes.len() as u64;
    serde_json::from_slice(&bytes).map_err(|error| invalid(format!("{}: {error}", path.display())))
}

fn invalid(message: impl Into<String>) -> io::Error {
    Error::new(ErrorKind::InvalidData, message.into())
}

fn uri(path: &Path, authority: &str) -> Value {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let text = if text.as_bytes().get(1) == Some(&b':') {
        format!("/{}{}", text[..1].to_ascii_lowercase(), &text[1..])
    } else {
        text.to_owned()
    };
    json!({"$mid":1,"scheme":"vscode-remote","authority":authority,"path":text,"query":"","fragment":""})
}
