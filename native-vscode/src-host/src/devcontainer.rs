//! Dev Containers (`devcontainer.json`) support: parses `.devcontainer/devcontainer.json`
//! or `.devcontainer.json` (JSONC with comments and trailing commas), builds or reuses a
//! labeled Docker container with the workspace bind-mounted, runs `postCreateCommand`, and
//! hands the running container off to the existing `attached-container+<name>` flow.

use crate::remote_proxy;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

const MAX_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_GITCONFIG_BYTES: u64 = 64 * 1024;
const DOCKER_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const DOCKER_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_BUILD_TIMEOUT: Duration = Duration::from_secs(600);
const DOCKER_RUN_TIMEOUT: Duration = Duration::from_secs(120);
const POST_CREATE_TIMEOUT: Duration = Duration::from_secs(300);
const EXT_INSTALL_TIMEOUT: Duration = Duration::from_secs(120);
const FEATURE_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FEATURE_TARBALL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FEATURE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FEATURE_FILES: usize = 256;
const LABEL_ID: &str = "native-vscode.devcontainer.id";
const LABEL_WORKSPACE: &str = "native-vscode.devcontainer.workspace";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookCommand {
    Shell(String),
    Args(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostCreateCommand {
    Shell(String),
    Args(Vec<String>),
    Parallel(BTreeMap<String, HookCommand>),
}

pub use crate::docker::PortAttributes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownAction {
    None,
    StopContainer,
    StopCompose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownTarget {
    StopContainer(String),
    StopCompose {
        project_name: String,
        compose_files: Vec<PathBuf>,
    },
}

/// Tracks active Dev Container shutdown policies keyed by container name so
/// closing the last window attached to a container or Compose project stops it.
#[derive(Debug, Default)]
pub struct ShutdownRegistry {
    targets: HashMap<String, ShutdownTarget>,
}

impl ShutdownRegistry {
    pub fn set_policy(&mut self, container: String, target: Option<ShutdownTarget>) {
        match target {
            Some(t) => {
                self.targets.insert(container, t);
            }
            None => {
                if let Some(prev) = self.targets.remove(&container) {
                    if matches!(prev, ShutdownTarget::StopCompose { .. }) {
                        self.targets.retain(|_, v| v != &prev);
                    }
                }
            }
        }
    }

    pub fn release_if_unused(
        &mut self,
        closed_container: &str,
        remaining_containers: &[&str],
    ) -> Option<ShutdownTarget> {
        let target = self.targets.get(closed_container)?.clone();
        let still_in_use = remaining_containers
            .iter()
            .any(|name| *name == closed_container || self.targets.get(*name) == Some(&target));
        if still_in_use {
            return None;
        }
        self.targets.retain(|_, v| v != &target);
        Some(target)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WaitForStage {
    InitializeCommand,
    OnCreateCommand,
    UpdateContentCommand,
    PostCreateCommand,
    PostStartCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecyclePhase {
    OnCreate,
    UpdateContent,
    PostCreate,
    PostStart,
    PostAttach,
}

impl LifecyclePhase {
    pub fn name(self) -> &'static str {
        match self {
            Self::OnCreate => "onCreateCommand",
            Self::UpdateContent => "updateContentCommand",
            Self::PostCreate => "postCreateCommand",
            Self::PostStart => "postStartCommand",
            Self::PostAttach => "postAttachCommand",
        }
    }

    pub fn stage_label(self) -> &'static str {
        match self {
            Self::OnCreate => "Running onCreateCommand...",
            Self::UpdateContent => "Running updateContentCommand...",
            Self::PostCreate => "Running postCreateCommand...",
            Self::PostStart => "Running postStartCommand...",
            Self::PostAttach => "Running postAttachCommand...",
        }
    }

    pub fn should_wait(self, wait_for: WaitForStage) -> bool {
        match self {
            Self::OnCreate => wait_for >= WaitForStage::OnCreateCommand,
            Self::UpdateContent => wait_for >= WaitForStage::UpdateContentCommand,
            Self::PostCreate => wait_for >= WaitForStage::PostCreateCommand,
            Self::PostStart => wait_for >= WaitForStage::PostStartCommand,
            Self::PostAttach => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevContainerConfig {
    pub name: Option<String>,
    pub image: Option<String>,
    pub dockerfile: Option<String>,
    pub context: Option<String>,
    pub build_args: BTreeMap<String, String>,
    pub build_target: Option<String>,
    pub docker_compose_files: Vec<String>,
    pub service: Option<String>,
    pub run_services: Vec<String>,
    pub workspace_folder: String,
    pub workspace_mount: Option<String>,
    pub mounts: Vec<String>,
    pub forward_ports: Vec<u16>,
    pub ports_attributes: BTreeMap<u16, PortAttributes>,
    pub other_ports_attributes: Option<PortAttributes>,
    pub cap_add: Vec<String>,
    pub security_opt: Vec<String>,
    pub privileged: bool,
    pub init: bool,
    pub override_command: bool,
    pub run_args: Vec<String>,
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    pub container_env: BTreeMap<String, String>,
    pub remote_env: BTreeMap<String, String>,
    pub initialize_command: Option<PostCreateCommand>,
    pub on_create_command: Option<PostCreateCommand>,
    pub update_content_command: Option<PostCreateCommand>,
    pub post_create_command: Option<PostCreateCommand>,
    pub post_start_command: Option<PostCreateCommand>,
    pub post_attach_command: Option<PostCreateCommand>,
    pub extensions: Vec<String>,
    pub settings: serde_json::Map<String, Value>,
    pub shutdown_action: ShutdownAction,
    pub wait_for: WaitForStage,
    pub features: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevContainerReady {
    pub container: String,
    pub workspace_folder: String,
    pub forward_ports: Vec<u16>,
    pub ports_attributes: BTreeMap<u16, PortAttributes>,
    pub other_ports_attributes: Option<PortAttributes>,
    pub remote_user: Option<String>,
    pub remote_env: BTreeMap<String, String>,
    pub extensions: Vec<String>,
    pub settings: serde_json::Map<String, Value>,
    pub reused: bool,
    pub shutdown_target: Option<ShutdownTarget>,
}

/// Locates `.devcontainer/devcontainer.json` or `.devcontainer.json` in `workspace`.
pub fn find_devcontainer_json(workspace: &Path) -> Option<PathBuf> {
    let primary = workspace.join(".devcontainer").join("devcontainer.json");
    if primary.is_file() {
        return Some(primary);
    }
    let fallback = workspace.join(".devcontainer.json");
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas
/// before `}` or `]` from JSONC while preserving string literals verbatim.
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            let ch = input[i..].chars().next().unwrap();
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        no_comments.push(ch);
        i += ch.len_utf8();
    }

    strip_trailing_commas(&no_comments)
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && (bytes[look] == b'}' || bytes[look] == b']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn expand_local_env_refs_with<F>(input: &str, lookup: &F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    const PREFIX: &str = "${localEnv:";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(PREFIX) {
        out.push_str(&rest[..start]);
        let after = &rest[start + PREFIX.len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let body = &after[..end];
        let (var_name, default_val) = match body.split_once(':') {
            Some((name, def)) => (name, Some(def)),
            None => (body, None),
        };
        if is_valid_env_name(var_name) {
            if let Some(val) = lookup(var_name).filter(|v| !v.is_empty()) {
                out.push_str(&val);
            } else if let Some(def) = default_val {
                out.push_str(def);
            }
        } else {
            out.push_str(&rest[start..start + PREFIX.len() + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_basic_vars(value: &str, basename: &str, container_folder: &str) -> String {
    let container_basename = container_folder
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(basename);
    value
        .replace("${localWorkspaceFolderBasename}", basename)
        .replace("${containerWorkspaceFolder}", container_folder)
        .replace("${containerWorkspaceFolderBasename}", container_basename)
}

fn expand_vars_with_env<F>(
    value: &str,
    basename: &str,
    container_folder: &str,
    lookup_local_env: &F,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let basic = expand_basic_vars(value, basename, container_folder);
    expand_local_env_refs_with(&basic, lookup_local_env)
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 24 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "workspace".to_owned()
    } else {
        trimmed
    }
}

fn validate_safe_token(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.starts_with('-') || value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid {label} in devcontainer.json"));
    }
    Ok(())
}

fn is_reserved_host_env(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("DOCKER_")
        || upper.starts_with("BUILDKIT_")
        || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("SSL_")
        || upper.starts_with("CURL_")
        || matches!(
            upper.as_str(),
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "SYSTEMROOT"
                | "COMSPEC"
                | "PATHEXT"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
        )
}

fn is_valid_env_name(key: &str) -> bool {
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !key.as_bytes()[0].is_ascii_digit()
}

fn validate_env_key(key: &str) -> Result<(), String> {
    if !is_valid_env_name(key) || is_reserved_host_env(key) {
        return Err(format!(
            "invalid or reserved environment key '{key}' in devcontainer.json"
        ));
    }
    Ok(())
}

fn validate_extension_id(id: &str) -> bool {
    let Some((publisher, name)) = id.split_once('.') else {
        return false;
    };
    !publisher.is_empty()
        && !name.is_empty()
        && !name.contains('.')
        && !publisher.starts_with('-')
        && !name.starts_with('-')
        && publisher
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_local_forward_port(item: &Value) -> Option<u16> {
    if let Some(port) = item.as_u64().and_then(|p| u16::try_from(p).ok()) {
        return (port > 0).then_some(port);
    }
    let raw = item.as_str()?.trim();
    if let Ok(port) = raw.parse::<u16>() {
        return (port > 0).then_some(port);
    }
    // Only forward loopback/local entries; skip host-qualified service entries like "db:5432".
    if let Some((host, port_str)) = raw.rsplit_once(':') {
        let h = host.trim();
        if matches!(h, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]") {
            if let Ok(port) = port_str.trim().parse::<u16>() {
                return (port > 0).then_some(port);
            }
        }
    }
    None
}

fn parse_port_attributes_entry(value: &Value) -> Option<PortAttributes> {
    let attr_obj = value.as_object()?;
    let label = attr_obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let on_auto_forward = attr_obj
        .get("onAutoForward")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| matches!(*mode, "notify" | "openBrowser" | "silent" | "ignore"))
        .map(ToOwned::to_owned);
    if label.is_some() || on_auto_forward.is_some() {
        Some(PortAttributes {
            label,
            on_auto_forward,
        })
    } else {
        None
    }
}

fn validate_cap_add(cap: &str) -> Result<(), String> {
    if cap.is_empty() || !cap.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("invalid capAdd entry '{cap}' in devcontainer.json"));
    }
    Ok(())
}

fn is_blocked_run_arg(arg: &str) -> bool {
    let flag = arg.split('=').next().unwrap_or(arg);
    matches!(
        flag,
        "--name"
            | "--label"
            | "-l"
            | "--env-file"
            | "--mount"
            | "-v"
            | "--volume"
            | "-w"
            | "--workdir"
            | "--rm"
            | "-d"
            | "--detach"
            | "--entrypoint"
    )
}

fn validate_run_args(args: &[String]) -> Result<(), String> {
    for arg in args {
        if arg.is_empty() || arg.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("invalid control character in runArgs in devcontainer.json".to_owned());
        }
        if is_blocked_run_arg(arg) {
            return Err(format!(
                "disallowed runArgs flag '{arg}' in devcontainer.json"
            ));
        }
    }
    Ok(())
}

fn parse_hook_command(val: &Value) -> Option<HookCommand> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(HookCommand::Shell(s.trim().to_owned())),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(HookCommand::Args(parts))
            }
        }
        _ => None,
    }
}

fn parse_lifecycle_command(val: Option<&Value>) -> Option<PostCreateCommand> {
    match val {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            Some(PostCreateCommand::Shell(s.trim().to_owned()))
        }
        Some(Value::Array(arr)) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(PostCreateCommand::Args(parts))
            }
        }
        Some(Value::Object(map)) => {
            let mut parallel = BTreeMap::new();
            for (k, v) in map {
                if let Some(cmd) = parse_hook_command(v) {
                    parallel.insert(k.clone(), cmd);
                }
            }
            if parallel.is_empty() {
                None
            } else {
                Some(PostCreateCommand::Parallel(parallel))
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureSource {
    Local(String),
    Oci {
        registry: String,
        repo: String,
        tag: String,
    },
}

pub fn parse_feature_reference(raw: &str) -> Result<FeatureSource, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(format!(
            "invalid feature reference '{raw}' in devcontainer.json"
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("./") {
        if rest.is_empty()
            || rest.ends_with('/')
            || rest.starts_with('/')
            || !rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        {
            return Err(format!(
                "invalid local feature reference '{raw}' in devcontainer.json"
            ));
        }
        return Ok(FeatureSource::Local(trimmed.to_owned()));
    }
    if trimmed.starts_with('-')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('@')
    {
        return Err(format!(
            "invalid feature reference '{raw}' in devcontainer.json"
        ));
    }
    let Some((registry, repo_and_tag)) = trimmed.split_once('/') else {
        return Err(format!(
            "feature reference '{raw}' must be a local './...' path or OCI registry reference"
        ));
    };
    if registry.is_empty()
        || (!registry.contains('.') && !registry.contains(':'))
        || !registry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(format!("invalid OCI registry in feature reference '{raw}'"));
    }
    let (repo, tag) = match repo_and_tag.rsplit_once(':') {
        Some((r, t)) if !t.contains('/') => (r, t),
        _ => (repo_and_tag, "latest"),
    };
    if repo.is_empty()
        || !repo.contains('/')
        || repo.starts_with('/')
        || repo.ends_with('/')
        || !repo.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'/')
        })
    {
        return Err(format!(
            "invalid OCI repository in feature reference '{raw}'"
        ));
    }
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid OCI tag in feature reference '{raw}'"));
    }
    Ok(FeatureSource::Oci {
        registry: registry.to_owned(),
        repo: repo.to_owned(),
        tag: tag.to_owned(),
    })
}

pub fn normalize_feature_option_key(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    if trimmed.is_empty() || !is_valid_env_name(trimmed) || is_reserved_host_env(trimmed) {
        return Err(format!(
            "invalid or reserved feature option key '{raw}' in devcontainer.json"
        ));
    }
    Ok(trimmed.to_owned())
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureMetadata {
    pub id: Option<String>,
    pub installs_after: Vec<String>,
    pub container_env: BTreeMap<String, String>,
    pub cap_add: Vec<String>,
    pub security_opt: Vec<String>,
    pub privileged: bool,
    pub init: bool,
    pub extensions: Vec<String>,
    pub settings: serde_json::Map<String, Value>,
}

pub fn parse_feature_metadata(raw: &str) -> Result<FeatureMetadata, String> {
    let stripped = strip_jsonc(raw);
    let val: Value = serde_json::from_str(&stripped)
        .map_err(|e| format!("invalid devcontainer-feature.json: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "devcontainer-feature.json must be a JSON object".to_owned())?;
    let mut meta = FeatureMetadata {
        id: obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        privileged: obj
            .get("privileged")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        init: obj.get("init").and_then(Value::as_bool).unwrap_or(false),
        ..FeatureMetadata::default()
    };
    if let Some(arr) = obj.get("installsAfter").and_then(Value::as_array) {
        for item in arr {
            if let Some(dep) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                meta.installs_after.push(dep.to_owned());
            }
        }
    }
    if let Some(env_obj) = obj.get("containerEnv").and_then(Value::as_object) {
        for (k, v) in env_obj {
            if validate_env_key(k).is_ok() {
                if let Some(val_str) = v.as_str() {
                    meta.container_env.insert(k.clone(), val_str.to_owned());
                }
            }
        }
    }
    if let Some(arr) = obj.get("capAdd").and_then(Value::as_array) {
        for item in arr {
            if let Some(cap) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if validate_cap_add(cap).is_ok() && !meta.cap_add.iter().any(|c| c == cap) {
                    meta.cap_add.push(cap.to_owned());
                }
            }
        }
    }
    if let Some(arr) = obj.get("securityOpt").and_then(Value::as_array) {
        for item in arr {
            if let Some(opt) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if validate_safe_token(opt, "securityOpt").is_ok()
                    && !meta.security_opt.iter().any(|o| o == opt)
                {
                    meta.security_opt.push(opt.to_owned());
                }
            }
        }
    }
    if let Some(arr) = obj
        .get("customizations")
        .and_then(|c| c.get("vscode"))
        .and_then(|v| v.get("extensions"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(ext) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if validate_extension_id(ext) && !meta.extensions.iter().any(|e| e == ext) {
                    meta.extensions.push(ext.to_owned());
                }
            }
        }
    }
    if let Some(settings_obj) = obj
        .get("customizations")
        .and_then(|c| c.get("vscode"))
        .and_then(|v| v.get("settings"))
        .and_then(Value::as_object)
    {
        meta.settings = settings_obj.clone();
    }
    Ok(meta)
}

fn feature_ref_matches_dep(feat_ref: &str, feat_id: Option<&str>, dep: &str) -> bool {
    fn strip_tag(r: &str) -> &str {
        match r.rsplit_once(':') {
            Some((base, tag)) if !tag.contains('/') => base,
            _ => r,
        }
    }
    if feat_ref == dep || strip_tag(feat_ref) == strip_tag(dep) {
        return true;
    }
    if let Some(id) = feat_id {
        if dep == id || dep.rsplit('/').next() == Some(id) {
            return true;
        }
    }
    false
}

/// Topologically orders feature indices according to `installsAfter` dependencies,
/// preserving deterministic order and safely breaking cycles.
pub fn order_features_by_installs_after(items: &[(String, FeatureMetadata)]) -> Vec<usize> {
    let n = items.len();
    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree = vec![0usize; n];
    for (i, (_ref, meta)) in items.iter().enumerate() {
        for dep in &meta.installs_after {
            for (j, (other_ref, other_meta)) in items.iter().enumerate() {
                if i != j
                    && feature_ref_matches_dep(other_ref, other_meta.id.as_deref(), dep)
                    && !deps[j].contains(&i)
                {
                    deps[j].push(i);
                    in_degree[i] += 1;
                }
            }
        }
    }
    let mut order = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    while order.len() < n {
        let next = (0..n).find(|&i| !placed[i] && in_degree[i] == 0);
        let chosen = match next {
            Some(idx) => idx,
            None => match (0..n).find(|&i| !placed[i]) {
                Some(idx) => idx,
                None => break,
            },
        };
        placed[chosen] = true;
        order.push(chosen);
        for &dependent in &deps[chosen] {
            in_degree[dependent] = in_degree[dependent].saturating_sub(1);
        }
    }
    order
}

/// Merges `devcontainer-feature.json` metadata into `config`; user-specified
/// `devcontainer.json` `containerEnv` and `settings` keys take precedence.
pub fn merge_feature_metadata_into_config(
    config: &mut DevContainerConfig,
    metas: &[FeatureMetadata],
) {
    for meta in metas {
        for (k, v) in &meta.container_env {
            config
                .container_env
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        for cap in &meta.cap_add {
            if !config.cap_add.iter().any(|c| c == cap) {
                config.cap_add.push(cap.clone());
            }
        }
        for opt in &meta.security_opt {
            if !config.security_opt.iter().any(|o| o == opt) {
                config.security_opt.push(opt.clone());
            }
        }
        config.privileged |= meta.privileged;
        config.init |= meta.init;
        for ext in &meta.extensions {
            if !config.extensions.iter().any(|e| e == ext) {
                config.extensions.push(ext.clone());
            }
        }
        for (k, v) in &meta.settings {
            config
                .settings
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
}

/// Extracts `(base_image, has_build)` for `service` from `docker compose config --format json`.
pub fn extract_compose_service_image(
    compose_json: &str,
    service: &str,
    project_name: &str,
) -> Result<(String, bool), String> {
    let root: Value = serde_json::from_str(compose_json)
        .map_err(|e| format!("parse docker compose config json: {e}"))?;
    let svc = root
        .get("services")
        .and_then(|s| s.get(service))
        .and_then(Value::as_object)
        .ok_or_else(|| format!("compose service '{service}' not found in config"))?;
    let has_build = svc.get("build").is_some_and(|v| !v.is_null());
    let image = svc
        .get("image")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{project_name}-{service}"));
    validate_safe_token(&image, "compose service image")?;
    Ok((image, has_build))
}

/// Generates a minimal Docker Compose override YAML swapping `service`'s image
/// to the derived features image and applying merged feature runtime flags.
pub fn generate_compose_features_override(
    service: &str,
    derived_image: &str,
    metas: &[FeatureMetadata],
) -> Result<String, String> {
    validate_safe_token(service, "service")?;
    validate_safe_token(derived_image, "derived image")?;
    let mut yaml = format!("services:\n  {service}:\n    image: {derived_image}\n");
    let mut caps = Vec::new();
    let mut sec_opts = Vec::new();
    let mut envs = BTreeMap::new();
    let mut privileged = false;
    let mut init = false;
    for meta in metas {
        for c in &meta.cap_add {
            if !caps.iter().any(|x| x == c) {
                caps.push(c.clone());
            }
        }
        for o in &meta.security_opt {
            if !sec_opts.iter().any(|x| x == o) {
                sec_opts.push(o.clone());
            }
        }
        for (k, v) in &meta.container_env {
            envs.entry(k.clone()).or_insert_with(|| v.clone());
        }
        privileged |= meta.privileged;
        init |= meta.init;
    }
    if privileged {
        yaml.push_str("    privileged: true\n");
    }
    if init {
        yaml.push_str("    init: true\n");
    }
    if !caps.is_empty() {
        yaml.push_str("    cap_add:\n");
        for cap in caps {
            yaml.push_str(&format!("      - {cap}\n"));
        }
    }
    if !sec_opts.is_empty() {
        yaml.push_str("    security_opt:\n");
        for opt in sec_opts {
            let escaped = opt.replace('"', "\\\"");
            yaml.push_str(&format!("      - \"{escaped}\"\n"));
        }
    }
    if !envs.is_empty() {
        yaml.push_str("    environment:\n");
        for (k, v) in envs {
            let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
            yaml.push_str(&format!("      {k}: \"{escaped}\"\n"));
        }
    }
    Ok(yaml)
}

pub fn generate_features_dockerfile(
    base_image: &str,
    remote_user: Option<&str>,
    container_user: Option<&str>,
    restore_user: Option<&str>,
    features: &[(String, BTreeMap<String, String>)],
) -> Result<String, String> {
    validate_safe_token(base_image, "base image")?;
    if base_image.contains('\n') || base_image.contains('\r') {
        return Err("invalid newline in base image".to_owned());
    }
    let mut df = format!("FROM {base_image}\nUSER root\n");
    let effective_remote = remote_user.or(container_user).unwrap_or("root");
    let effective_container = container_user.unwrap_or("root");
    let remote_home = if effective_remote == "root" {
        "/root".to_owned()
    } else {
        format!("/home/{effective_remote}")
    };
    let container_home = if effective_container == "root" {
        "/root".to_owned()
    } else {
        format!("/home/{effective_container}")
    };
    for (idx, (_feat_ref, options)) in features.iter().enumerate() {
        let dir = format!("feat_{idx}");
        df.push_str(&format!("COPY {dir} /tmp/nvsc-features/{dir}\n"));
        let mut env_parts = vec![
            format!("_REMOTE_USER={}", shell_single_quote(effective_remote)),
            format!(
                "_CONTAINER_USER={}",
                shell_single_quote(effective_container)
            ),
            format!("_REMOTE_USER_HOME={}", shell_single_quote(&remote_home)),
            format!(
                "_CONTAINER_USER_HOME={}",
                shell_single_quote(&container_home)
            ),
        ];
        for (k, v) in options {
            if !is_valid_env_name(k) {
                return Err(format!("invalid feature env key '{k}'"));
            }
            if v.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
                return Err(format!("invalid control character in feature option '{k}'"));
            }
            env_parts.push(format!("{k}={}", shell_single_quote(v)));
        }
        let env_prefix = env_parts.join(" ");
        df.push_str(&format!(
            "RUN chmod +x /tmp/nvsc-features/{dir}/install.sh && cd /tmp/nvsc-features/{dir} && {env_prefix} ./install.sh && rm -rf /tmp/nvsc-features/{dir}\n"
        ));
    }
    if let Some(user) = restore_user.map(str::trim).filter(|u| !u.is_empty()) {
        validate_safe_token(user, "USER")?;
        df.push_str(&format!("USER {user}\n"));
    }
    Ok(df)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BearerChallenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

fn parse_www_authenticate_bearer(header_val: &str) -> Option<BearerChallenge> {
    let trimmed = header_val.trim();
    let rest = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        &trimmed[7..]
    } else {
        return None;
    };
    let mut realm = None;
    let mut service = None;
    let mut scope = None;
    for part in rest.split(',') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').to_owned();
        if val.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'"') {
            return None;
        }
        match key.as_str() {
            "realm" => realm = Some(val),
            "service" => service = Some(val),
            "scope" => scope = Some(val),
            _ => {}
        }
    }
    let realm = realm?;
    if !realm.starts_with("https://") {
        return None;
    }
    Some(BearerChallenge {
        realm,
        service,
        scope,
    })
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, String> {
    let s = std::str::from_utf8(field)
        .map_err(|_| "invalid non-UTF8 octal header in feature archive".to_owned())?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| format!("invalid tar octal value '{s}'"))
}

fn parse_tar_cstr(field: &[u8]) -> Result<String, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end])
        .map_err(|_| "invalid non-UTF8 path in feature archive".to_owned())?;
    Ok(s.to_owned())
}

fn validate_tar_rel_path(raw: &str) -> Result<PathBuf, String> {
    let normalized = raw.trim_start_matches("./");
    if normalized.is_empty() || normalized == "." {
        return Ok(PathBuf::new());
    }
    if normalized.starts_with('/') || normalized.contains('\\') {
        return Err(format!("unsafe path '{raw}' in feature archive"));
    }
    let mut out = PathBuf::new();
    for comp in normalized.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." || comp.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("path traversal '{raw}' in feature archive"));
        }
        out.push(comp);
    }
    Ok(out)
}

/// Safely extracts a POSIX/ustar tar (optionally gzip-compressed) into `dest_dir`,
/// rejecting symlinks, hardlinks, absolute paths, traversal, and oversized payloads.
pub fn extract_feature_tar_bytes(archive_bytes: &[u8], dest_dir: &Path) -> Result<(), String> {
    use std::io::Read as _;
    let mut tar_data = Vec::new();
    if archive_bytes.len() >= 2 && archive_bytes[0] == 0x1f && archive_bytes[1] == 0x8b {
        let decoder = flate2::read::GzDecoder::new(archive_bytes);
        let mut limited = decoder.take(MAX_FEATURE_TARBALL_BYTES + 1);
        limited
            .read_to_end(&mut tar_data)
            .map_err(|e| format!("decompress feature tarball: {e}"))?;
        if tar_data.len() as u64 > MAX_FEATURE_TARBALL_BYTES {
            return Err("decompressed feature archive exceeds 32 MiB limit".to_owned());
        }
    } else {
        if archive_bytes.len() as u64 > MAX_FEATURE_TARBALL_BYTES {
            return Err("feature archive exceeds 32 MiB limit".to_owned());
        }
        tar_data.extend_from_slice(archive_bytes);
    }
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("create feature staging dir {}: {e}", dest_dir.display()))?;

    let mut offset = 0usize;
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    while offset + 512 <= tar_data.len() {
        let header = &tar_data[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name = parse_tar_cstr(&header[0..100])?;
        let prefix = parse_tar_cstr(&header[345..500])?;
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size = parse_tar_octal(&header[124..136])?;
        let typeflag = header[156];
        let padded = ((size as usize).saturating_add(511) / 512) * 512;
        if offset.saturating_add(size as usize) > tar_data.len() {
            return Err("truncated entry in feature archive".to_owned());
        }
        let content = &tar_data[offset..offset + size as usize];
        offset = offset.saturating_add(padded).min(tar_data.len());

        // Skip PAX extended headers ('x', 'g').
        if typeflag == b'x' || typeflag == b'g' {
            continue;
        }
        if typeflag == b'1' || typeflag == b'2' {
            return Err(format!(
                "disallowed symlink or hardlink '{full_name}' in feature archive"
            ));
        }
        let rel = validate_tar_rel_path(&full_name)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&rel);
        if typeflag == b'5' {
            fs::create_dir_all(&target)
                .map_err(|e| format!("create feature subdir {}: {e}", target.display()))?;
            continue;
        }
        if typeflag != 0 && typeflag != b'0' {
            return Err(format!(
                "unsupported tar entry type '{typeflag}' for '{full_name}'"
            ));
        }
        file_count += 1;
        if file_count > MAX_FEATURE_FILES {
            return Err("feature archive exceeds 256 file limit".to_owned());
        }
        if size > MAX_FEATURE_FILE_BYTES {
            return Err(format!("feature file '{full_name}' exceeds 16 MiB limit"));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_FEATURE_TARBALL_BYTES {
            return Err("extracted feature archive exceeds 32 MiB limit".to_owned());
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create feature parent {}: {e}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|e| format!("write feature file {}: {e}", target.display()))?;
    }
    Ok(())
}

fn copy_local_feature_dir(
    src_dir: &Path,
    dest_dir: &Path,
    file_count: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("create feature staging dir {}: {e}", dest_dir.display()))?;
    let entries = fs::read_dir(src_dir)
        .map_err(|e| format!("read local feature dir {}: {e}", src_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read local feature entry: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("stat local feature {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "local feature cannot contain symlinks ({})",
                path.display()
            ));
        }
        let target = dest_dir.join(entry.file_name());
        if meta.is_dir() {
            copy_local_feature_dir(&path, &target, file_count, total_bytes)?;
        } else if meta.is_file() {
            *file_count += 1;
            if *file_count > MAX_FEATURE_FILES {
                return Err("local feature exceeds 256 file limit".to_owned());
            }
            if meta.len() > MAX_FEATURE_FILE_BYTES {
                return Err("local feature file exceeds 16 MiB limit".to_owned());
            }
            *total_bytes = total_bytes.saturating_add(meta.len());
            if *total_bytes > MAX_FEATURE_TARBALL_BYTES {
                return Err("local feature exceeds 32 MiB total size limit".to_owned());
            }
            fs::copy(&path, &target)
                .map_err(|e| format!("copy local feature file {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

async fn run_curl_request(
    url: &str,
    headers: &[String],
    bearer_token: Option<&str>,
    include_headers: bool,
    max_bytes: u64,
) -> Result<(u16, Vec<u8>, Vec<u8>), String> {
    use tokio::io::AsyncWriteExt as _;
    if !url.starts_with("https://") || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("invalid HTTPS URL '{url}'"));
    }
    let mut cmd = Command::new("curl.exe");
    cmd.arg("-sS")
        .arg("--fail-with-body")
        .arg("--location")
        .arg("--proto")
        .arg("=https")
        .arg("--proto-redir")
        .arg("=https")
        .arg("--max-filesize")
        .arg(max_bytes.to_string())
        .arg("--connect-timeout")
        .arg("15")
        .arg("--max-time")
        .arg("60")
        .arg("-K")
        .arg("-");
    let mut header_dump: Option<PathBuf> = None;
    if include_headers {
        let nonce = crate::docker::random_token();
        let hdr_path = std::env::temp_dir().join(format!("nvsc-feat-hdr-{nonce}.txt"));
        cmd.arg("-D").arg(&hdr_path);
        header_dump = Some(hdr_path);
    }
    cmd.arg("-w").arg("\n%{http_code}");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("launch curl.exe for feature download: {e}"))?;
    let mut config_input = format!("url = \"{url}\"\n");
    for h in headers {
        config_input.push_str(&format!("header = \"{h}\"\n"));
    }
    if let Some(tok) = bearer_token {
        config_input.push_str(&format!("header = \"Authorization: Bearer {tok}\"\n"));
    }
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config_input.as_bytes()).await;
    }
    let output = tokio::time::timeout(FEATURE_FETCH_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("timed out fetching {url}"))?
        .map_err(|e| format!("wait for curl.exe: {e}"))?;
    let hdr_bytes = if let Some(ref p) = header_dump {
        let bytes = tokio::fs::read(p).await.unwrap_or_default();
        let _ = tokio::fs::remove_file(p).await;
        bytes
    } else {
        Vec::new()
    };
    let stdout = output.stdout;
    let split_pos = stdout.iter().rposition(|&b| b == b'\n');
    let (body, code) = match split_pos {
        Some(pos) => {
            let code_str = String::from_utf8_lossy(&stdout[pos + 1..]);
            let status = code_str.trim().parse::<u16>().unwrap_or(0);
            (stdout[..pos].to_vec(), status)
        }
        None => {
            let status = String::from_utf8_lossy(&stdout)
                .trim()
                .parse::<u16>()
                .unwrap_or(0);
            (Vec::new(), status)
        }
    };
    if code == 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl.exe failed for {url}: {}", stderr.trim()));
    }
    Ok((code, hdr_bytes, body))
}

const DOCKER_CRED_HELPER_TIMEOUT: Duration = Duration::from_secs(5);

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn normalize_registry_host(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host = without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "index.docker.io" | "registry-1.docker.io" | "docker.io"
    ) {
        "docker.io".to_owned()
    } else {
        host
    }
}

fn is_safe_base64_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

fn is_valid_cred_helper_suffix(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Extracts a sanitized Basic auth token (base64 `user:pass`) from Docker `config.json` `auths`.
pub fn resolve_docker_registry_basic_auth_from_config(
    config_json: &str,
    registry: &str,
) -> Option<String> {
    let val: Value = serde_json::from_str(config_json).ok()?;
    let auths = val.get("auths")?.as_object()?;
    let target = normalize_registry_host(registry);
    for (key, entry) in auths {
        if normalize_registry_host(key) != target {
            continue;
        }
        if let Some(auth) = entry
            .get("auth")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_safe_base64_token(s))
        {
            return Some(auth.to_owned());
        }
    }
    None
}

/// Resolves the Docker credential helper suffix (`credHelpers[registry]` or `credsStore`) if any.
pub fn resolve_docker_cred_helper_name(config_json: &str, registry: &str) -> Option<String> {
    let val: Value = serde_json::from_str(config_json).ok()?;
    let target = normalize_registry_host(registry);
    if let Some(helpers) = val.get("credHelpers").and_then(Value::as_object) {
        for (key, helper_val) in helpers {
            if normalize_registry_host(key) == target {
                if let Some(name) = helper_val
                    .as_str()
                    .map(str::trim)
                    .filter(|s| is_valid_cred_helper_suffix(s))
                {
                    return Some(name.to_owned());
                }
            }
        }
    }
    val.get("credsStore")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_cred_helper_suffix(s))
        .map(ToOwned::to_owned)
}

fn docker_config_json_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DOCKER_CONFIG").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("config.json"));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".docker").join("config.json"))
}

async fn invoke_docker_cred_helper(helper: &str, registry: &str) -> Option<String> {
    use tokio::io::AsyncWriteExt as _;
    let bin = format!("docker-credential-{helper}");
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(DOCKER_CRED_HELPER_TIMEOUT, async {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(registry.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
        }
        child.wait_with_output().await
    })
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let json: Value = serde_json::from_slice(&output.stdout).ok()?;
    let user = json.get("Username").and_then(Value::as_str)?;
    let secret = json.get("Secret").and_then(Value::as_str)?;
    if user.is_empty() && secret.is_empty() {
        return None;
    }
    Some(encode_base64(format!("{user}:{secret}").as_bytes()))
}

async fn resolve_docker_registry_auth(registry: &str) -> Option<String> {
    let path = docker_config_json_path()?;
    let raw = tokio::fs::read_to_string(&path).await.ok()?;
    if let Some(basic) = resolve_docker_registry_basic_auth_from_config(&raw, registry) {
        return Some(basic);
    }
    let helper = resolve_docker_cred_helper_name(&raw, registry)?;
    invoke_docker_cred_helper(&helper, registry).await
}

fn extract_host_no_port(host_or_url: &str) -> Option<String> {
    let rest = host_or_url
        .strip_prefix("https://")
        .or_else(|| host_or_url.strip_prefix("http://"))
        .unwrap_or(host_or_url);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = if authority.starts_with('[') {
        authority.split(']').next()?.trim_start_matches('[')
    } else {
        authority.split(':').next()?
    };
    let lower = host.trim().to_ascii_lowercase();
    (!lower.is_empty()).then_some(lower)
}

fn is_trusted_token_realm(registry: &str, realm: &str) -> bool {
    const SHARED_SUFFIXES: &[&str] = &[
        "amazonaws.com",
        "azurecr.io",
        "pkg.dev",
        "gcr.io",
        "run.app",
        "cloudfront.net",
        "herokuapp.com",
        "github.io",
    ];
    let Some(reg_host) = extract_host_no_port(registry) else {
        return false;
    };
    let Some(realm_host) = extract_host_no_port(realm) else {
        return false;
    };
    if realm_host == reg_host {
        return true;
    }
    if matches!(
        reg_host.as_str(),
        "registry-1.docker.io" | "index.docker.io" | "docker.io"
    ) && realm_host == "auth.docker.io"
    {
        return true;
    }
    if realm_host.ends_with(&format!(".{reg_host}")) {
        return true;
    }
    if realm_host.contains('.')
        && !SHARED_SUFFIXES.contains(&realm_host.as_str())
        && reg_host.ends_with(&format!(".{realm_host}"))
    {
        return true;
    }
    false
}

async fn fetch_oci_bearer_token(
    challenge: &BearerChallenge,
    basic_auth: Option<&str>,
) -> Result<String, String> {
    let mut url = challenge.realm.clone();
    let mut sep = if url.contains('?') { '&' } else { '?' };
    if let Some(ref svc) = challenge.service {
        url.push(sep);
        url.push_str("service=");
        url.push_str(svc);
        sep = '&';
    }
    if let Some(ref scope) = challenge.scope {
        url.push(sep);
        url.push_str("scope=");
        url.push_str(scope);
    }
    let mut headers = Vec::new();
    if let Some(basic) = basic_auth {
        headers.push(format!("Authorization: Basic {basic}"));
    }
    let (code, _, body) = run_curl_request(&url, &headers, None, false, 1024 * 1024).await?;
    if !(200..300).contains(&code) {
        return Err(format!(
            "OCI registry auth token request failed with HTTP {code}"
        ));
    }
    let json: Value =
        serde_json::from_slice(&body).map_err(|e| format!("parse OCI auth token JSON: {e}"))?;
    json.get("token")
        .or_else(|| json.get("access_token"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'"'))
        .map(ToOwned::to_owned)
        .ok_or_else(|| "OCI registry auth response missing token".to_owned())
}

async fn fetch_and_extract_oci_feature(
    registry: &str,
    repo: &str,
    tag: &str,
    dest_dir: &Path,
) -> Result<(), String> {
    let manifest_url = format!("https://{registry}/v2/{repo}/manifests/{tag}");
    let accept = vec![
        "Accept: application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"
            .to_owned(),
    ];
    let (mut code, hdr_bytes, mut body) =
        run_curl_request(&manifest_url, &accept, None, true, 1024 * 1024).await?;
    let mut bearer_token: Option<String> = None;
    let mut basic_header: Option<String> = None;
    if code == 401 {
        let basic_auth = resolve_docker_registry_auth(registry).await;
        let hdr_text = String::from_utf8_lossy(&hdr_bytes);
        let challenge = hdr_text.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("www-authenticate")
                .then(|| parse_www_authenticate_bearer(v))
                .flatten()
        });
        if let Some(challenge) = challenge {
            let token_basic = basic_auth
                .as_deref()
                .filter(|_| is_trusted_token_realm(registry, &challenge.realm));
            let token = fetch_oci_bearer_token(&challenge, token_basic).await?;
            let retry =
                run_curl_request(&manifest_url, &accept, Some(&token), false, 1024 * 1024).await?;
            code = retry.0;
            body = retry.2;
            bearer_token = Some(token);
        } else if let Some(basic) = basic_auth {
            let mut auth_headers = accept.clone();
            let hdr = format!("Authorization: Basic {basic}");
            auth_headers.push(hdr.clone());
            let retry =
                run_curl_request(&manifest_url, &auth_headers, None, false, 1024 * 1024).await?;
            code = retry.0;
            body = retry.2;
            basic_header = Some(hdr);
        } else {
            return Err(format!(
                "OCI registry {registry} requires authentication (unsupported challenge)"
            ));
        }
    }
    if !(200..300).contains(&code) {
        return Err(format!(
            "fetch OCI feature manifest {registry}/{repo}:{tag} failed with HTTP {code}"
        ));
    }
    let manifest: Value =
        serde_json::from_slice(&body).map_err(|e| format!("parse OCI feature manifest: {e}"))?;
    let layers = manifest
        .get("layers")
        .and_then(Value::as_array)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| format!("OCI feature manifest {registry}/{repo}:{tag} has no layers"))?;
    let layer = layers
        .iter()
        .find(|l| {
            l.get("mediaType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.contains("devcontainer") || m.contains("tar"))
        })
        .unwrap_or(&layers[0]);
    let digest = layer
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| "OCI feature layer missing digest".to_owned())?;
    let expected_hex = digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| format!("unsupported OCI feature digest '{digest}'"))?;
    if let Some(size) = layer.get("size").and_then(Value::as_u64) {
        if size > MAX_FEATURE_TARBALL_BYTES {
            return Err(format!(
                "OCI feature {registry}/{repo}:{tag} exceeds 32 MiB size limit"
            ));
        }
    }
    let blob_url = format!("https://{registry}/v2/{repo}/blobs/{digest}");
    let blob_headers: Vec<String> = basic_header.into_iter().collect();
    let (blob_code, _, blob_bytes) = run_curl_request(
        &blob_url,
        &blob_headers,
        bearer_token.as_deref(),
        false,
        MAX_FEATURE_TARBALL_BYTES,
    )
    .await?;
    if !(200..300).contains(&blob_code) {
        return Err(format!(
            "download OCI feature blob {registry}/{repo}:{tag} failed with HTTP {blob_code}"
        ));
    }
    let actual_digest = Sha256::digest(&blob_bytes);
    let mut actual_hex = String::with_capacity(64);
    for byte in actual_digest {
        use std::fmt::Write as _;
        let _ = write!(actual_hex, "{byte:02x}");
    }
    if !actual_hex.eq_ignore_ascii_case(expected_hex) {
        return Err(format!(
            "OCI feature {registry}/{repo}:{tag} SHA-256 mismatch"
        ));
    }
    let dest = dest_dir.to_path_buf();
    tokio::task::spawn_blocking(move || extract_feature_tar_bytes(&blob_bytes, &dest))
        .await
        .map_err(|e| format!("extract OCI feature archive: {e}"))??;
    Ok(())
}

async fn build_image_with_features(
    base_image: &str,
    config: &DevContainerConfig,
    workspace: &Path,
    config_dir: &Path,
    id: &str,
    rebuild: bool,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<(String, Vec<FeatureMetadata>), String> {
    let derived_tag = format!("nvsc-dev-feat-{}", &id[..12]);
    let image_exists = if rebuild {
        false
    } else {
        let inspect = vec![
            "image".to_owned(),
            "inspect".to_owned(),
            derived_tag.clone(),
        ];
        run_docker_bounded(
            &inspect,
            None,
            "check cached feature image",
            DOCKER_LIST_TIMEOUT,
        )
        .await
        .is_ok()
    };
    let nonce = crate::docker::random_token();
    let stage_dir = std::env::temp_dir().join(format!("nvsc-dev-feat-{nonce}"));
    tokio::fs::create_dir_all(&stage_dir)
        .await
        .map_err(|e| format!("create feature build staging dir: {e}"))?;

    let build_res: Result<(String, Vec<FeatureMetadata>), String> = async {
        let mut staged: Vec<(PathBuf, String, BTreeMap<String, String>, FeatureMetadata)> =
            Vec::new();
        for (idx, (feat_ref, options)) in config.features.iter().enumerate() {
            let feat_dir = stage_dir.join(format!("raw_{idx}"));
            match parse_feature_reference(feat_ref)? {
                FeatureSource::Local(rel) => {
                    let ws = workspace.to_path_buf();
                    let cfg_dir = config_dir.to_path_buf();
                    let dst = feat_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        let resolved = resolve_contained_path(&ws, &cfg_dir, &rel, "feature")?;
                        if !resolved.is_dir() {
                            return Err(format!("local feature '{rel}' is not a directory"));
                        }
                        let mut count = 0usize;
                        let mut total = 0u64;
                        copy_local_feature_dir(&resolved, &dst, &mut count, &mut total)
                    })
                    .await
                    .map_err(|e| format!("stage local feature {feat_ref}: {e}"))??;
                }
                FeatureSource::Oci {
                    registry,
                    repo,
                    tag,
                } => {
                    if let Some(cb) = on_log {
                        cb(&format!("[feature] Downloading {registry}/{repo}:{tag}..."));
                    }
                    fetch_and_extract_oci_feature(&registry, &repo, &tag, &feat_dir).await?;
                }
            }
            let has_install = tokio::fs::metadata(feat_dir.join("install.sh"))
                .await
                .is_ok_and(|m| m.is_file());
            if !has_install {
                return Err(format!(
                    "Dev Container feature '{feat_ref}' missing install.sh"
                ));
            }
            let meta_path = feat_dir.join("devcontainer-feature.json");
            let meta = match tokio::fs::read_to_string(&meta_path).await {
                Ok(raw_meta) => parse_feature_metadata(&raw_meta)?,
                Err(_) => FeatureMetadata::default(),
            };
            staged.push((feat_dir, feat_ref.clone(), options.clone(), meta));
        }

        let order_input: Vec<(String, FeatureMetadata)> = staged
            .iter()
            .map(|(_, r, _, m)| (r.clone(), m.clone()))
            .collect();
        let order = order_features_by_installs_after(&order_input);
        let mut ordered_features = Vec::with_capacity(order.len());
        let mut ordered_metas = Vec::with_capacity(order.len());
        for (new_idx, old_idx) in order.into_iter().enumerate() {
            let (raw_dir, feat_ref, options, meta) = &staged[old_idx];
            let target_dir = stage_dir.join(format!("feat_{new_idx}"));
            tokio::fs::rename(raw_dir, &target_dir)
                .await
                .map_err(|e| format!("reorder staged feature {feat_ref}: {e}"))?;
            ordered_features.push((feat_ref.clone(), options.clone()));
            ordered_metas.push(meta.clone());
        }

        if image_exists {
            return Ok((derived_tag, ordered_metas));
        }

        let base_user = {
            let inspect_user = vec![
                "image".to_owned(),
                "inspect".to_owned(),
                "--format".to_owned(),
                "{{.Config.User}}".to_owned(),
                base_image.to_owned(),
            ];
            run_docker_bounded(
                &inspect_user,
                None,
                "inspect base image user",
                DOCKER_LIST_TIMEOUT,
            )
            .await
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        };
        let restore_user = config.container_user.as_deref().or(base_user.as_deref());
        let dockerfile_content = generate_features_dockerfile(
            base_image,
            config.remote_user.as_deref(),
            config.container_user.as_deref(),
            restore_user,
            &ordered_features,
        )?;
        let df_path = stage_dir.join("Dockerfile");
        tokio::fs::write(&df_path, dockerfile_content)
            .await
            .map_err(|e| format!("write derived features Dockerfile: {e}"))?;
        let mut build_args = vec![
            "build".to_owned(),
            "-f".to_owned(),
            normalize_host_bind_path(&df_path),
            "-t".to_owned(),
            derived_tag.clone(),
        ];
        if rebuild {
            build_args.push("--no-cache".to_owned());
        }
        build_args.push(normalize_host_bind_path(&stage_dir));
        run_docker_streaming(
            &build_args,
            None,
            &format!("build dev container features image {derived_tag}"),
            DOCKER_BUILD_TIMEOUT,
            on_log,
        )
        .await?;
        Ok((derived_tag, ordered_metas))
    }
    .await;

    let stage_cleanup = stage_dir.clone();
    let _ = tokio::task::spawn_blocking(move || fs::remove_dir_all(stage_cleanup)).await;
    build_res
}

/// Parses a `devcontainer.json` (JSONC) string for a workspace with basename `workspace_basename`.
pub fn parse_config(raw: &str, workspace_basename: &str) -> Result<DevContainerConfig, String> {
    parse_config_with_env(raw, workspace_basename, |key| std::env::var(key).ok())
}

pub fn parse_config_with_env<F>(
    raw: &str,
    workspace_basename: &str,
    lookup_local_env: F,
) -> Result<DevContainerConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    let stripped = strip_jsonc(raw);
    let json: Value =
        serde_json::from_str(&stripped).map_err(|e| format!("invalid devcontainer.json: {e}"))?;
    let obj = json
        .as_object()
        .ok_or_else(|| "devcontainer.json must be a JSON object".to_owned())?;

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let image = obj
        .get("image")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let build = obj.get("build").and_then(Value::as_object);
    let dockerfile = build
        .and_then(|b| b.get("dockerfile"))
        .or_else(|| obj.get("dockerFile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let context = build
        .and_then(|b| b.get("context"))
        .or_else(|| obj.get("context"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let build_target = build
        .and_then(|b| b.get("target"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut build_args = BTreeMap::new();
    if let Some(args_obj) = build.and_then(|b| b.get("args")).and_then(Value::as_object) {
        for (k, v) in args_obj {
            validate_env_key(k)?;
            if let Some(s) = v.as_str() {
                build_args.insert(k.clone(), s.to_owned());
            } else if v.is_number() || v.is_boolean() {
                build_args.insert(k.clone(), v.to_string());
            }
        }
    }

    let mut docker_compose_files = Vec::new();
    match obj.get("dockerComposeFile") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            docker_compose_files.push(s.trim().to_owned());
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    docker_compose_files.push(s.to_owned());
                }
            }
        }
        _ => {}
    }
    let service = obj
        .get("service")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref svc) = service {
        validate_safe_token(svc, "service")?;
    }
    let mut run_services = Vec::new();
    if let Some(arr) = obj.get("runServices").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                validate_safe_token(s, "runServices entry")?;
                run_services.push(s.to_owned());
            }
        }
    }
    if !docker_compose_files.is_empty() && service.is_none() {
        return Err("devcontainer.json with dockerComposeFile must specify \"service\"".to_owned());
    }
    if image.is_none() && dockerfile.is_none() && docker_compose_files.is_empty() {
        return Err(
            "devcontainer.json must specify \"image\", \"build.dockerfile\", or \"dockerComposeFile\""
                .to_owned(),
        );
    }
    if let Some(ref img) = image {
        validate_safe_token(img, "image")?;
    }
    if let Some(ref target) = build_target {
        validate_safe_token(target, "build.target")?;
    }

    let safe_base = sanitize_slug(workspace_basename);
    let default_folder = format!("/workspaces/{safe_base}");
    let workspace_folder = obj
        .get("workspaceFolder")
        .and_then(Value::as_str)
        .map(|s| expand_basic_vars(s.trim(), workspace_basename, &default_folder))
        .filter(|s| !s.is_empty())
        .unwrap_or(default_folder);
    crate::wsl::validate_linux_path(&workspace_folder)
        .map_err(|e| format!("invalid workspaceFolder: {e}"))?;

    let workspace_mount = obj
        .get("workspaceMount")
        .and_then(Value::as_str)
        .map(|s| {
            expand_vars_with_env(
                s.trim(),
                workspace_basename,
                &workspace_folder,
                &lookup_local_env,
            )
        })
        .filter(|s| !s.is_empty());
    if let Some(ref mount) = workspace_mount {
        validate_safe_token(mount, "workspaceMount")?;
    }

    let mut mounts = Vec::new();
    if let Some(arr) = obj.get("mounts").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let expanded = expand_vars_with_env(
                    s.trim(),
                    workspace_basename,
                    &workspace_folder,
                    &lookup_local_env,
                );
                if !expanded.is_empty() {
                    validate_safe_token(&expanded, "mount")?;
                    mounts.push(expanded);
                }
            }
        }
    }

    let mut forward_ports = Vec::new();
    if let Some(arr) = obj.get("forwardPorts").and_then(Value::as_array) {
        for item in arr {
            if let Some(port) = parse_local_forward_port(item) {
                if !forward_ports.contains(&port) {
                    forward_ports.push(port);
                }
            }
        }
    }

    let container_user = obj
        .get("containerUser")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref user) = container_user {
        validate_safe_token(user, "containerUser")?;
    }

    let remote_user = obj
        .get("remoteUser")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref user) = remote_user {
        validate_safe_token(user, "remoteUser")?;
    }

    let mut container_env = BTreeMap::new();
    if let Some(env_obj) = obj.get("containerEnv").and_then(Value::as_object) {
        for (k, v) in env_obj {
            validate_env_key(k)?;
            if let Some(s) = v.as_str() {
                container_env.insert(
                    k.clone(),
                    expand_vars_with_env(
                        s,
                        workspace_basename,
                        &workspace_folder,
                        &lookup_local_env,
                    ),
                );
            }
        }
    }

    let mut remote_env = BTreeMap::new();
    if let Some(env_obj) = obj.get("remoteEnv").and_then(Value::as_object) {
        for (k, v) in env_obj {
            validate_env_key(k)?;
            if let Some(s) = v.as_str() {
                let expanded = expand_container_env_refs(
                    &expand_vars_with_env(
                        s,
                        workspace_basename,
                        &workspace_folder,
                        &lookup_local_env,
                    ),
                    &container_env,
                );
                remote_env.insert(k.clone(), expanded);
            }
        }
    }

    let mut ports_attributes = BTreeMap::new();
    if let Some(attrs_obj) = obj.get("portsAttributes").and_then(Value::as_object) {
        for (key, value) in attrs_obj {
            let Ok(port) = key.trim().parse::<u16>() else {
                continue;
            };
            if port == 0 {
                continue;
            }
            if let Some(attr) = parse_port_attributes_entry(value) {
                ports_attributes.insert(port, attr);
            }
        }
    }
    let other_ports_attributes = obj
        .get("otherPortsAttributes")
        .and_then(parse_port_attributes_entry);

    let mut cap_add = Vec::new();
    if let Some(arr) = obj.get("capAdd").and_then(Value::as_array) {
        for item in arr {
            if let Some(cap) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                validate_cap_add(cap)?;
                cap_add.push(cap.to_owned());
            }
        }
    }
    let mut security_opt = Vec::new();
    if let Some(arr) = obj.get("securityOpt").and_then(Value::as_array) {
        for item in arr {
            if let Some(opt) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                validate_safe_token(opt, "securityOpt")?;
                security_opt.push(opt.to_owned());
            }
        }
    }
    let privileged = obj
        .get("privileged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let init = obj.get("init").and_then(Value::as_bool).unwrap_or(false);
    let override_command = obj
        .get("overrideCommand")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut run_args = Vec::new();
    if let Some(arr) = obj.get("runArgs").and_then(Value::as_array) {
        for item in arr {
            if let Some(arg) = item.as_str() {
                run_args.push(expand_vars_with_env(
                    arg,
                    workspace_basename,
                    &workspace_folder,
                    &lookup_local_env,
                ));
            }
        }
    }
    validate_run_args(&run_args)?;

    let initialize_command = parse_lifecycle_command(obj.get("initializeCommand"));
    let on_create_command = parse_lifecycle_command(obj.get("onCreateCommand"));
    let update_content_command = parse_lifecycle_command(obj.get("updateContentCommand"));
    let post_create_command = parse_lifecycle_command(obj.get("postCreateCommand"));
    let post_start_command = parse_lifecycle_command(obj.get("postStartCommand"));
    let post_attach_command = parse_lifecycle_command(obj.get("postAttachCommand"));

    let mut extensions = Vec::new();
    let ext_arr = obj
        .get("customizations")
        .and_then(|c| c.get("vscode"))
        .and_then(|v| v.get("extensions"))
        .or_else(|| obj.get("extensions"))
        .and_then(Value::as_array);
    if let Some(arr) = ext_arr {
        for item in arr {
            if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if validate_extension_id(id) && !extensions.iter().any(|e| e == id) {
                    extensions.push(id.to_owned());
                }
            }
        }
    }

    let settings = obj
        .get("customizations")
        .and_then(|c| c.get("vscode"))
        .and_then(|v| v.get("settings"))
        .or_else(|| obj.get("settings"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let default_shutdown = if docker_compose_files.is_empty() {
        ShutdownAction::StopContainer
    } else {
        ShutdownAction::StopCompose
    };
    let shutdown_action = match obj.get("shutdownAction") {
        None | Some(Value::Null) => default_shutdown,
        Some(Value::String(s)) => match s.trim() {
            "none" => ShutdownAction::None,
            "stopContainer" => ShutdownAction::StopContainer,
            "stopCompose" => ShutdownAction::StopCompose,
            _ => {
                return Err(
                    "invalid shutdownAction in devcontainer.json; expected \"none\", \"stopContainer\", or \"stopCompose\""
                        .to_owned(),
                );
            }
        },
        Some(_) => {
            return Err(
                "invalid shutdownAction in devcontainer.json; expected a string".to_owned(),
            );
        }
    };

    let wait_for = match obj.get("waitFor") {
        None | Some(Value::Null) => WaitForStage::UpdateContentCommand,
        Some(Value::String(s)) => match s.trim() {
            "initializeCommand" => WaitForStage::InitializeCommand,
            "onCreateCommand" => WaitForStage::OnCreateCommand,
            "updateContentCommand" => WaitForStage::UpdateContentCommand,
            "postCreateCommand" => WaitForStage::PostCreateCommand,
            "postStartCommand" => WaitForStage::PostStartCommand,
            _ => {
                return Err(concat!(
                    "invalid waitFor in devcontainer.json; expected ",
                    "\"initializeCommand\", \"onCreateCommand\", ",
                    "\"updateContentCommand\", \"postCreateCommand\", ",
                    "or \"postStartCommand\"",
                )
                .to_owned());
            }
        },
        Some(_) => {
            return Err("invalid waitFor in devcontainer.json; expected a string".to_owned());
        }
    };

    let mut features = BTreeMap::new();
    if let Some(feats_val) = obj.get("features") {
        let Some(feats_obj) = feats_val.as_object() else {
            return Err("invalid features in devcontainer.json; expected an object".to_owned());
        };
        for (raw_ref, raw_opts) in feats_obj {
            let feat_ref = raw_ref.trim();
            parse_feature_reference(feat_ref)?;
            let mut opts_map = BTreeMap::new();
            match raw_opts {
                Value::Object(map) => {
                    for (k, v) in map {
                        let norm_k = normalize_feature_option_key(k)?;
                        match v {
                            Value::String(s) => {
                                opts_map.insert(
                                    norm_k,
                                    expand_vars_with_env(
                                        s,
                                        workspace_basename,
                                        &workspace_folder,
                                        &lookup_local_env,
                                    ),
                                );
                            }
                            Value::Bool(b) => {
                                opts_map.insert(norm_k, b.to_string());
                            }
                            Value::Number(n) => {
                                opts_map.insert(norm_k, n.to_string());
                            }
                            Value::Null => {}
                            _ => {
                                return Err(format!(
                                    "unsupported option value for '{k}' in feature '{feat_ref}'"
                                ));
                            }
                        }
                    }
                }
                Value::String(ver) => {
                    opts_map.insert(
                        "VERSION".to_owned(),
                        expand_vars_with_env(
                            ver,
                            workspace_basename,
                            &workspace_folder,
                            &lookup_local_env,
                        ),
                    );
                }
                _ => {
                    return Err(format!(
                        "invalid options for feature '{feat_ref}'; expected an object or version string"
                    ));
                }
            }
            features.insert(feat_ref.to_owned(), opts_map);
        }
    }

    Ok(DevContainerConfig {
        name,
        image,
        dockerfile,
        context,
        build_args,
        build_target,
        docker_compose_files,
        service,
        run_services,
        workspace_folder,
        workspace_mount,
        mounts,
        forward_ports,
        ports_attributes,
        other_ports_attributes,
        cap_add,
        security_opt,
        privileged,
        init,
        override_command,
        run_args,
        container_user,
        remote_user,
        container_env,
        remote_env,
        initialize_command,
        on_create_command,
        update_content_command,
        post_create_command,
        post_start_command,
        post_attach_command,
        extensions,
        settings,
        shutdown_action,
        wait_for,
        features,
    })
}

pub fn resolve_shutdown_target(
    action: ShutdownAction,
    container: &str,
    compose: Option<(&str, &[PathBuf])>,
) -> Option<ShutdownTarget> {
    match action {
        ShutdownAction::None => None,
        ShutdownAction::StopContainer => Some(ShutdownTarget::StopContainer(container.to_owned())),
        ShutdownAction::StopCompose => {
            compose.map(
                |(project_name, compose_files)| ShutdownTarget::StopCompose {
                    project_name: project_name.to_owned(),
                    compose_files: compose_files.to_vec(),
                },
            )
        }
    }
}

fn mount_targets_path(mounts: &[String], target_path: &str) -> bool {
    mounts.iter().any(|m| {
        m.split(',').any(|part| {
            let trimmed = part.trim();
            trimmed
                .strip_prefix("target=")
                .or_else(|| trimmed.strip_prefix("dst="))
                .or_else(|| trimmed.strip_prefix("destination="))
                .is_some_and(|val| val == target_path)
        }) || m.split(':').nth(1).is_some_and(|val| val == target_path)
    })
}

/// Augments `remoteEnv` with host `SSH_AUTH_SOCK` when it is a valid Unix
/// socket path explicitly mounted into the container and not already set.
pub fn augment_remote_env(
    remote_env: &BTreeMap<String, String>,
    host_ssh_auth_sock: Option<&str>,
    mounts: &[String],
) -> BTreeMap<String, String> {
    let mut out = remote_env.clone();
    if !out.contains_key("SSH_AUTH_SOCK") {
        if let Some(sock) = host_ssh_auth_sock.map(str::trim) {
            if sock.starts_with('/')
                && !sock.bytes().any(|b| b < 0x20 || b == 0x7f)
                && mount_targets_path(mounts, sock)
            {
                out.insert("SSH_AUTH_SOCK".to_owned(), sock.to_owned());
            }
        }
    }
    out
}

fn is_safe_gitconfig_entry(section: &str, key: &str) -> bool {
    match section {
        "user" => matches!(key, "name" | "email"),
        "init" => key == "defaultbranch",
        "pull" => matches!(key, "rebase" | "ff"),
        "push" => matches!(key, "default" | "autosetupremote"),
        "fetch" => key == "prune",
        "merge" => key == "conflictstyle",
        "diff" => matches!(key, "algorithm" | "colormoved"),
        "core" => matches!(
            key,
            "editor" | "autocrlf" | "eol" | "safecrlf" | "quotepath" | "ignorecase"
        ),
        "color" => key == "ui",
        _ => false,
    }
}

/// Filters a host `.gitconfig` down to an allowlist of safe non-credential
/// settings (identity and basic Git workflow preferences) with LF endings.
pub fn prepare_gitconfig_content(raw: &str) -> Vec<u8> {
    let mut sections: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut current_section: Option<String> = None;
    for raw_line in raw.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header = trimmed[1..trimmed.len() - 1].trim();
            // Reject subsections (e.g. [credential "https://..."], [http "..."], [url "..."]).
            if header.contains('"') || header.contains(char::is_whitespace) {
                current_section = None;
            } else {
                current_section = Some(header.to_ascii_lowercase());
            }
            continue;
        }
        let Some(ref section) = current_section else {
            continue;
        };
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let key_lower = key.to_ascii_lowercase();
        if !val.is_empty() && is_safe_gitconfig_entry(section, &key_lower) {
            sections
                .entry(section.clone())
                .or_default()
                .push((key.to_owned(), val.to_owned()));
        }
    }
    let mut out = String::new();
    for (section, entries) in sections {
        out.push('[');
        out.push_str(&section);
        out.push_str("]\n");
        for (k, v) in entries {
            out.push('\t');
            out.push_str(&k);
            out.push_str(" = ");
            out.push_str(&v);
            out.push('\n');
        }
    }
    out.into_bytes()
}

fn read_host_gitconfig() -> Option<Vec<u8>> {
    let path = std::env::var_os("GIT_CONFIG_GLOBAL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".gitconfig"))
        })?;
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_GITCONFIG_BYTES {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let filtered = prepare_gitconfig_content(&raw);
    (!filtered.is_empty()).then_some(filtered)
}

fn expand_container_env_refs(input: &str, container_env: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${containerEnv:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "${containerEnv:".len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &after[..end];
        if let Some(value) = container_env.get(key) {
            out.push_str(value);
        } else {
            out.push_str(&rest[start..start + "${containerEnv:".len() + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Computes a deterministic 16-hex-char identifier from the workspace path,
/// raw `devcontainer.json`, and optional `Dockerfile` contents.
pub fn config_id(workspace: &Path, raw_config: &str, dockerfile_raw: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(raw_config.as_bytes());
    if let Some(df) = dockerfile_raw {
        hasher.update(b"\0");
        hasher.update(df.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub fn container_name_for(workspace_basename: &str, id: &str) -> String {
    let slug = sanitize_slug(workspace_basename);
    let short = &id[..id.len().min(12)];
    format!("nvsc-dev-{slug}-{short}")
}

/// Computes a stable Docker Compose project name derived solely from the
/// canonical workspace path so edits to `devcontainer.json` or Compose files
/// update the existing stack instead of spawning orphaned projects.
pub fn compose_project_name(workspace: &Path, workspace_basename: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(workspace.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    let slug = sanitize_slug(workspace_basename);
    format!("nvsc-dev-{slug}-{hex}")
}

/// Resolves a relative path inside `base_dir` while rejecting path traversal outside `workspace`.
pub fn resolve_contained_path(
    workspace: &Path,
    base_dir: &Path,
    rel: &str,
    label: &str,
) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid {label} path in devcontainer.json"));
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!(
            "{label} must be a relative path inside the workspace"
        ));
    }
    let candidate = base_dir.join(rel_path);
    let canonical_ws = fs::canonicalize(workspace)
        .map_err(|e| format!("canonicalize workspace {}: {e}", workspace.display()))?;
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|e| format!("resolve {label} ({rel}): {e}"))?;
    if !canonical_target.starts_with(&canonical_ws) {
        return Err(format!("{label} ({rel}) escapes the workspace root"));
    }
    Ok(canonical_target)
}

/// Validates a Docker `--mount` spec so `type=bind` (or default bind) mounts
/// cannot bind arbitrary host paths outside `canonical_ws`. Named volumes
/// (`type=volume`) and `type=tmpfs` are allowed.
pub fn validate_mount_spec(
    spec: &str,
    workspace: &Path,
    canonical_ws: &Path,
) -> Result<(), String> {
    let host_ws = normalize_host_bind_path(workspace);
    let expanded = spec.replace("${localWorkspaceFolder}", &host_ws);
    let mut mount_type = "bind";
    let mut source: Option<&str> = None;
    for part in expanded.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "type" => mount_type = v.trim(),
            "source" | "src" => source = Some(v.trim()),
            _ => {}
        }
    }
    if mount_type.eq_ignore_ascii_case("volume") || mount_type.eq_ignore_ascii_case("tmpfs") {
        return Ok(());
    }
    if !mount_type.eq_ignore_ascii_case("bind") {
        return Err(format!(
            "unsupported mount type '{mount_type}' in devcontainer.json"
        ));
    }
    let Some(src) = source.filter(|s| !s.is_empty()) else {
        return Err("bind mount in devcontainer.json must specify a source".to_owned());
    };
    let canonical_src =
        fs::canonicalize(src).map_err(|e| format!("resolve bind mount source ({src}): {e}"))?;
    if !canonical_src.starts_with(canonical_ws) {
        return Err(format!(
            "bind mount source ({src}) escapes the workspace root"
        ));
    }
    Ok(())
}

fn validate_compose_bind_source(src: &str, canonical_ws: &Path) -> Result<(), String> {
    if src.is_empty() || src.starts_with('~') || src.contains('$') {
        return Err(format!(
            "compose bind mount source ({src}) must be a literal path inside the workspace"
        ));
    }
    let path = Path::new(src);
    if !path.is_absolute() {
        return Err(format!(
            "compose bind mount source ({src}) must resolve to an absolute workspace path"
        ));
    }
    // Walk up to the nearest existing ancestor so valid missing in-workspace bind
    // directories (auto-created by Compose short syntax) are allowed while symlinks
    // and `..` components cannot escape `canonical_ws`.
    let mut existing = path.to_path_buf();
    let mut trailing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(format!(
                "compose bind mount source ({src}) has no existing ancestor"
            ));
        };
        trailing.push(name.to_os_string());
        if !existing.pop() {
            return Err(format!(
                "compose bind mount source ({src}) has no existing ancestor"
            ));
        }
    }
    let canonical_ancestor = fs::canonicalize(&existing)
        .map_err(|e| format!("resolve compose bind mount source ({src}): {e}"))?;
    if !canonical_ancestor.starts_with(canonical_ws) {
        return Err(format!(
            "compose bind mount source ({src}) escapes the workspace root"
        ));
    }
    for part in trailing.iter().rev() {
        let s = part.to_string_lossy();
        if s == ".." || s == "." {
            return Err(format!(
                "compose bind mount source ({src}) contains invalid traversal component"
            ));
        }
    }
    Ok(())
}

/// Validates the resolved JSON output of `docker compose ... config --format json`
/// so no service can bind-mount a host path outside `canonical_ws`.
pub fn validate_compose_config_json(compose_json: &str, canonical_ws: &Path) -> Result<(), String> {
    let root: Value = serde_json::from_str(compose_json)
        .map_err(|e| format!("parse docker compose config json: {e}"))?;
    let Some(services) = root.get("services").and_then(Value::as_object) else {
        return Err("docker compose config has no services object".to_owned());
    };
    for (svc_name, svc_val) in services {
        let Some(volumes) = svc_val.get("volumes").and_then(Value::as_array) else {
            continue;
        };
        for vol in volumes {
            let Some(obj) = vol.as_object() else {
                return Err(format!(
                    "compose service '{svc_name}' has an unverifiable volume entry"
                ));
            };
            let vtype = obj.get("type").and_then(Value::as_str).unwrap_or("bind");
            if vtype.eq_ignore_ascii_case("volume") || vtype.eq_ignore_ascii_case("tmpfs") {
                continue;
            }
            if !vtype.eq_ignore_ascii_case("bind") {
                return Err(format!(
                    "compose service '{svc_name}' uses unsupported volume type '{vtype}'"
                ));
            }
            let Some(src) = obj
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Err(format!(
                    "compose service '{svc_name}' has a bind mount without source"
                ));
            };
            validate_compose_bind_source(src, canonical_ws)?;
        }
    }
    Ok(())
}

fn normalize_host_bind_path(workspace: &Path) -> String {
    let raw = workspace.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
}

/// Builds the argument list for `docker run -d ...` (env values are passed via
/// `--env-file`, never embedded in argv or the host `docker` CLI environment).
pub fn build_run_args(
    config: &DevContainerConfig,
    container_name: &str,
    id: &str,
    image_tag: &str,
    workspace: &Path,
    env_file: Option<&Path>,
) -> Vec<String> {
    let host_ws = normalize_host_bind_path(workspace);
    let mut args = vec![
        "run".to_owned(),
        "-d".to_owned(),
        "--init".to_owned(),
        "--name".to_owned(),
        container_name.to_owned(),
        "--label".to_owned(),
        format!("{LABEL_ID}={id}"),
        "--label".to_owned(),
        format!("{LABEL_WORKSPACE}={host_ws}"),
    ];
    if let Some(ref custom_mount) = config.workspace_mount {
        let mount = custom_mount.replace("${localWorkspaceFolder}", &host_ws);
        args.push("--mount".to_owned());
        args.push(mount);
    } else {
        args.push("-v".to_owned());
        args.push(format!("{host_ws}:{}", config.workspace_folder));
    }
    for m in &config.mounts {
        args.push("--mount".to_owned());
        args.push(m.replace("${localWorkspaceFolder}", &host_ws));
    }
    if let Some(path) = env_file {
        args.push("--env-file".to_owned());
        args.push(normalize_host_bind_path(path));
    }
    if config.init {
        args.push("--init".to_owned());
    }
    if config.privileged {
        args.push("--privileged".to_owned());
    }
    for cap in &config.cap_add {
        args.push("--cap-add".to_owned());
        args.push(cap.clone());
    }
    for opt in &config.security_opt {
        args.push("--security-opt".to_owned());
        args.push(opt.clone());
    }
    args.extend(config.run_args.iter().cloned());
    if let Some(ref user) = config.container_user {
        args.push("-u".to_owned());
        args.push(user.clone());
    }
    args.push("-w".to_owned());
    args.push(config.workspace_folder.clone());
    args.push(image_tag.to_owned());
    if config.override_command {
        args.push("sleep".to_owned());
        args.push("infinity".to_owned());
    }
    args
}

/// Builds the argument list for `docker build ...` (build-arg values are passed
/// via the child process environment using `--build-arg KEY`, never in argv).
pub fn build_image_args(
    config: &DevContainerConfig,
    dockerfile: &Path,
    context_dir: &Path,
    image_tag: &str,
    no_cache: bool,
) -> Vec<String> {
    let mut args = vec![
        "build".to_owned(),
        "-f".to_owned(),
        normalize_host_bind_path(dockerfile),
        "-t".to_owned(),
        image_tag.to_owned(),
    ];
    if no_cache {
        args.push("--no-cache".to_owned());
    }
    if let Some(ref target) = config.build_target {
        args.push("--target".to_owned());
        args.push(target.clone());
    }
    for k in config.build_args.keys() {
        args.push("--build-arg".to_owned());
        args.push(k.clone());
    }
    args.push(normalize_host_bind_path(context_dir));
    args
}

/// Builds the argument list for `docker compose ... build --no-cache ...`.
pub fn build_compose_build_args(
    compose_files: &[PathBuf],
    project_name: &str,
    run_services: &[String],
) -> Vec<String> {
    let mut args = vec![
        "compose".to_owned(),
        "-p".to_owned(),
        project_name.to_owned(),
    ];
    for file in compose_files {
        args.push("-f".to_owned());
        args.push(normalize_host_bind_path(file));
    }
    args.push("build".to_owned());
    args.push("--no-cache".to_owned());
    for svc in run_services {
        args.push(svc.clone());
    }
    args
}

/// Builds the argument list for `docker compose ... up -d ...`.
pub fn build_compose_up_args(
    compose_files: &[PathBuf],
    project_name: &str,
    rebuild: bool,
    run_services: &[String],
) -> Vec<String> {
    let mut args = vec![
        "compose".to_owned(),
        "-p".to_owned(),
        project_name.to_owned(),
    ];
    for file in compose_files {
        args.push("-f".to_owned());
        args.push(normalize_host_bind_path(file));
    }
    args.push("up".to_owned());
    args.push("-d".to_owned());
    if rebuild {
        args.push("--build".to_owned());
        args.push("--force-recreate".to_owned());
    }
    for svc in run_services {
        args.push(svc.clone());
    }
    args
}

const MAX_LOG_LINE_BYTES: usize = 4096;

fn truncate_log_line(line: &str) -> &str {
    if line.len() <= MAX_LOG_LINE_BYTES {
        return line;
    }
    let mut end = MAX_LOG_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

async fn run_single_container_hook(
    container: &str,
    exec_user: Option<&str>,
    workspace_folder: &str,
    label: &str,
    cmd: &HookCommand,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<(), String> {
    let mut exec_args = vec!["exec".to_owned()];
    if let Some(user) = exec_user {
        exec_args.push("-u".to_owned());
        exec_args.push(user.to_owned());
    }
    exec_args.push("-w".to_owned());
    exec_args.push(workspace_folder.to_owned());
    exec_args.push(container.to_owned());
    match cmd {
        HookCommand::Shell(script) => {
            exec_args.push("sh".to_owned());
            exec_args.push("-c".to_owned());
            exec_args.push(script.clone());
        }
        HookCommand::Args(parts) => {
            exec_args.extend(parts.iter().cloned());
        }
    }
    run_docker_streaming(
        &exec_args,
        None,
        &format!("run {label} in {container}"),
        POST_CREATE_TIMEOUT,
        on_log,
    )
    .await?;
    Ok(())
}

async fn run_lifecycle_hook(
    container: &str,
    exec_user: Option<&str>,
    workspace_folder: &str,
    hook_name: &str,
    cmd: &PostCreateCommand,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<(), String> {
    match cmd {
        PostCreateCommand::Shell(script) => {
            run_single_container_hook(
                container,
                exec_user,
                workspace_folder,
                hook_name,
                &HookCommand::Shell(script.clone()),
                on_log,
            )
            .await
        }
        PostCreateCommand::Args(parts) => {
            run_single_container_hook(
                container,
                exec_user,
                workspace_folder,
                hook_name,
                &HookCommand::Args(parts.clone()),
                on_log,
            )
            .await
        }
        PostCreateCommand::Parallel(tasks) => {
            let futs = tasks.iter().map(|(task_name, task_cmd)| {
                let label = format!("{hook_name}[{task_name}]");
                async move {
                    run_single_container_hook(
                        container,
                        exec_user,
                        workspace_folder,
                        &label,
                        task_cmd,
                        on_log,
                    )
                    .await
                }
            });
            futures_util::future::try_join_all(futs).await?;
            Ok(())
        }
    }
}

async fn write_devcontainer_marker(container_name: &str, marker_path: &str, value: &str) {
    let args = vec![
        "exec".to_owned(),
        container_name.to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        format!("printf '%s' \"$1\" > {marker_path}"),
        "--".to_owned(),
        value.to_owned(),
    ];
    let _ = run_docker_bounded(
        &args,
        None,
        "write devcontainer lifecycle marker",
        DOCKER_LIST_TIMEOUT,
    )
    .await;
}

fn spawn_deferred_lifecycle_hooks(
    container_name: String,
    exec_user: Option<String>,
    workspace_folder: String,
    hooks: Vec<(LifecyclePhase, PostCreateCommand)>,
    deferred_create_count: usize,
    compose_marker_id: Option<String>,
) {
    if hooks.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let mut create_completed = 0usize;
        for (phase, cmd) in hooks {
            let hook_name = phase.name();
            crate::host_log!(
                "INFO",
                "devcontainer: running deferred {hook_name} in {container_name}"
            );
            let log_sink = |line: &str| {
                crate::host_log!("INFO", "devcontainer[{hook_name}]: {line}");
            };
            if let Err(error) = run_lifecycle_hook(
                &container_name,
                exec_user.as_deref(),
                &workspace_folder,
                hook_name,
                &cmd,
                Some(&log_sink),
            )
            .await
            {
                crate::host_log!(
                    "WARN",
                    "devcontainer: deferred {hook_name} failed in {container_name}: {error}"
                );
                if create_completed < deferred_create_count && compose_marker_id.is_none() {
                    write_devcontainer_marker(
                        &container_name,
                        "/tmp/.nvsc-devcontainer-init-failed",
                        hook_name,
                    )
                    .await;
                }
                break;
            }
            if create_completed < deferred_create_count {
                create_completed += 1;
                if create_completed == deferred_create_count {
                    if let Some(ref marker_id) = compose_marker_id {
                        write_devcontainer_marker(
                            &container_name,
                            "/tmp/.nvsc-devcontainer-id",
                            marker_id,
                        )
                        .await;
                    }
                }
            }
        }
    });
}

async fn run_single_host_hook(
    workspace: &Path,
    label: &str,
    cmd: &HookCommand,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<(), String> {
    let mut process = match cmd {
        HookCommand::Shell(script) => {
            let mut c = Command::new("cmd");
            c.args(["/C", script]);
            c
        }
        HookCommand::Args(parts) => {
            let (program, rest) = parts
                .split_first()
                .ok_or_else(|| format!("empty {label} command"))?;
            let mut c = Command::new(program);
            c.args(rest);
            c
        }
    };
    process.current_dir(workspace);
    run_command_streaming(
        process,
        &format!("run {label}"),
        POST_CREATE_TIMEOUT,
        on_log,
    )
    .await?;
    Ok(())
}

async fn run_host_lifecycle_hook(
    workspace: &Path,
    hook_name: &str,
    cmd: &PostCreateCommand,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<(), String> {
    match cmd {
        PostCreateCommand::Shell(script) => {
            run_single_host_hook(
                workspace,
                hook_name,
                &HookCommand::Shell(script.clone()),
                on_log,
            )
            .await
        }
        PostCreateCommand::Args(parts) => {
            run_single_host_hook(
                workspace,
                hook_name,
                &HookCommand::Args(parts.clone()),
                on_log,
            )
            .await
        }
        PostCreateCommand::Parallel(tasks) => {
            let futs = tasks.iter().map(|(task_name, task_cmd)| {
                let label = format!("{hook_name}[{task_name}]");
                async move { run_single_host_hook(workspace, &label, task_cmd, on_log).await }
            });
            futures_util::future::try_join_all(futs).await?;
            Ok(())
        }
    }
}

async fn run_docker_bounded(
    args: &[String],
    extra_env: Option<&BTreeMap<String, String>>,
    label: &str,
    timeout: Duration,
) -> Result<String, String> {
    run_docker_streaming(args, extra_env, label, timeout, None).await
}

async fn run_docker_streaming(
    args: &[String],
    extra_env: Option<&BTreeMap<String, String>>,
    label: &str,
    timeout: Duration,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    let mut cmd = Command::new("docker");
    cmd.args(args);
    if let Some(env_map) = extra_env {
        for (k, v) in env_map {
            cmd.env(k, v);
        }
    }
    run_command_streaming(cmd, label, timeout, on_log).await
}

async fn run_command_streaming(
    mut cmd: Command,
    label: &str,
    timeout: Duration,
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if on_log.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("{label}: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take();
    let output = tokio::time::timeout(timeout, async {
        let mut out_text = String::new();
        if let Some(log_fn) = on_log {
            use tokio::io::AsyncBufReadExt;
            let mut out_reader = tokio::io::BufReader::new(stdout);
            let mut err_reader = stderr.map(tokio::io::BufReader::new);
            let mut out_line = Vec::new();
            let mut err_line = Vec::new();
            let mut out_done = false;
            let mut err_done = err_reader.is_none();
            while !out_done || !err_done {
                tokio::select! {
                    res = out_reader.read_until(b'\n', &mut out_line), if !out_done => {
                        let eof = matches!(res, Ok(0) | Err(_));
                        if !out_line.is_empty() {
                            let raw = String::from_utf8_lossy(&out_line);
                            let text = raw.trim_end_matches(['\r', '\n']);
                            out_text.push_str(text);
                            out_text.push('\n');
                            log_fn(&crate::host_log::sanitize(truncate_log_line(text)));
                            out_line.clear();
                        }
                        if eof {
                            out_done = true;
                        }
                    }
                    res = async {
                        match err_reader.as_mut() {
                            Some(r) => r.read_until(b'\n', &mut err_line).await,
                            None => Ok(0),
                        }
                    }, if !err_done => {
                        let eof = matches!(res, Ok(0) | Err(_));
                        if !err_line.is_empty() {
                            let raw = String::from_utf8_lossy(&err_line);
                            let text = raw.trim_end_matches(['\r', '\n']);
                            log_fn(&crate::host_log::sanitize(truncate_log_line(text)));
                            err_line.clear();
                        }
                        if eof {
                            err_done = true;
                        }
                    }
                }
            }
        } else {
            let mut stdout = stdout;
            let mut out_buf = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut out_buf).await;
            out_text = String::from_utf8_lossy(&out_buf).into_owned();
        }
        let status = child.wait().await;
        (out_text, status)
    })
    .await;
    match output {
        Ok((out_text, Ok(status))) if status.success() => Ok(out_text),
        Ok((_, Ok(status))) => Err(format!("{label} failed ({status})")),
        Ok((_, Err(e))) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            Err(format!("waiting for {label}: {e}"))
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            Err(format!("{label} timed out after {}s", timeout.as_secs()))
        }
    }
}

struct LoadedDevContainer {
    config: DevContainerConfig,
    id: String,
    container_name: String,
    compose_project: String,
    canonical_ws: PathBuf,
    config_dir: PathBuf,
    dockerfile_and_context: Option<(PathBuf, PathBuf)>,
    compose_files: Vec<PathBuf>,
}

fn load_workspace_config(workspace: PathBuf) -> Result<LoadedDevContainer, String> {
    let config_path = find_devcontainer_json(&workspace).ok_or_else(|| {
        "No .devcontainer/devcontainer.json or .devcontainer.json found in this workspace."
            .to_owned()
    })?;
    let canonical_ws = fs::canonicalize(&workspace)
        .map_err(|e| format!("canonicalize workspace {}: {e}", workspace.display()))?;
    let canonical_cfg = fs::canonicalize(&config_path)
        .map_err(|e| format!("resolve {}: {e}", config_path.display()))?;
    if !canonical_cfg.starts_with(&canonical_ws) {
        return Err("devcontainer.json escapes the workspace root".to_owned());
    }
    let meta = fs::metadata(&canonical_cfg)
        .map_err(|e| format!("read {}: {e}", canonical_cfg.display()))?;
    if meta.len() > MAX_CONFIG_BYTES {
        return Err("devcontainer.json exceeds the 512 KiB size limit".to_owned());
    }
    let raw = fs::read_to_string(&canonical_cfg)
        .map_err(|e| format!("read {}: {e}", canonical_cfg.display()))?;
    let basename = workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let config = parse_config(&raw, basename)?;
    if let Some(ref wm) = config.workspace_mount {
        validate_mount_spec(wm, &workspace, &canonical_ws)?;
    }
    for m in &config.mounts {
        validate_mount_spec(m, &workspace, &canonical_ws)?;
    }

    let base_dir = canonical_cfg.parent().unwrap_or(&canonical_ws);
    let mut compose_files = Vec::new();
    let mut extra_hash_input = String::new();
    for rel in &config.docker_compose_files {
        let cf_path = resolve_contained_path(&workspace, base_dir, rel, "dockerComposeFile")?;
        let cf_meta =
            fs::metadata(&cf_path).map_err(|e| format!("read {}: {e}", cf_path.display()))?;
        if cf_meta.len() > MAX_CONFIG_BYTES {
            return Err("dockerComposeFile exceeds the 512 KiB size limit".to_owned());
        }
        let cf_raw =
            fs::read_to_string(&cf_path).map_err(|e| format!("read {}: {e}", cf_path.display()))?;
        extra_hash_input.push_str(&cf_raw);
        extra_hash_input.push('\0');
        compose_files.push(cf_path);
    }

    let dockerfile_and_context = if config.image.is_none() && compose_files.is_empty() {
        let df_rel = config
            .dockerfile
            .as_deref()
            .ok_or_else(|| "missing build.dockerfile".to_owned())?;
        let dockerfile_path = resolve_contained_path(&workspace, base_dir, df_rel, "dockerfile")?;
        let ctx_rel = config.context.as_deref().unwrap_or(".");
        let context_path = resolve_contained_path(&workspace, base_dir, ctx_rel, "build.context")?;
        let df_meta = fs::metadata(&dockerfile_path)
            .map_err(|e| format!("read {}: {e}", dockerfile_path.display()))?;
        if df_meta.len() > MAX_CONFIG_BYTES {
            return Err("Dockerfile exceeds the 512 KiB size limit".to_owned());
        }
        let df_raw = fs::read_to_string(&dockerfile_path)
            .map_err(|e| format!("read {}: {e}", dockerfile_path.display()))?;
        extra_hash_input.push_str(&df_raw);
        Some((dockerfile_path, context_path))
    } else {
        None
    };
    if let Some(ref wm) = config.workspace_mount {
        extra_hash_input.push_str("\0wm=");
        extra_hash_input.push_str(wm);
    }
    for m in &config.mounts {
        extra_hash_input.push_str("\0m=");
        extra_hash_input.push_str(m);
    }
    for (k, v) in &config.container_env {
        extra_hash_input.push_str("\0ce=");
        extra_hash_input.push_str(k);
        extra_hash_input.push('=');
        extra_hash_input.push_str(v);
    }
    for (feat_ref, opts) in &config.features {
        extra_hash_input.push_str("\0feat=");
        extra_hash_input.push_str(feat_ref);
        for (k, v) in opts {
            extra_hash_input.push_str("\0fo=");
            extra_hash_input.push_str(k);
            extra_hash_input.push('=');
            extra_hash_input.push_str(v);
        }
        if feat_ref.starts_with("./") {
            let feat_dir = resolve_contained_path(&workspace, base_dir, feat_ref, "feature")?;
            let install_sh = feat_dir.join("install.sh");
            if let Ok(script) = fs::read_to_string(&install_sh) {
                extra_hash_input.push_str("\0fsh=");
                extra_hash_input.push_str(&script);
            }
        }
    }
    let extra_opt = (!extra_hash_input.is_empty()).then_some(extra_hash_input.as_str());
    let id = config_id(&workspace, &raw, extra_opt);
    let container_name = container_name_for(basename, &id);
    let compose_project = compose_project_name(&canonical_ws, basename);

    let config_dir = base_dir.to_path_buf();
    Ok(LoadedDevContainer {
        config,
        id,
        container_name,
        compose_project,
        canonical_ws,
        config_dir,
        dockerfile_and_context,
        compose_files,
    })
}

fn write_temp_env_file(env_map: &BTreeMap<String, String>) -> Result<PathBuf, String> {
    use std::io::Write as _;
    let mut body = String::new();
    for (k, v) in env_map {
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            return Err(format!("invalid newline in containerEnv '{k}'"));
        }
        body.push_str(k);
        body.push('=');
        body.push_str(v);
        body.push('\n');
    }
    let nonce = crate::docker::random_token();
    let path = std::env::temp_dir().join(format!("nvsc-dev-env-{nonce}.env"));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("create devcontainer env file: {e}"))?;
    if let Err(e) = file.write_all(body.as_bytes()) {
        let _ = fs::remove_file(&path);
        return Err(format!("write devcontainer env file: {e}"));
    }
    Ok(path)
}

/// Ensures the Dev Container for `workspace` is built, running, and initialized.
pub async fn reopen_in_container(workspace: &Path) -> Result<DevContainerReady, String> {
    reopen_in_container_with_options(workspace, false).await
}

/// Ensures the Dev Container for `workspace` is ready; when `rebuild` is true,
/// removes any existing container and rebuilds without cache (or runs
/// `docker compose up -d --build --force-recreate`).
pub async fn reopen_in_container_with_options(
    workspace: &Path,
    rebuild: bool,
) -> Result<DevContainerReady, String> {
    reopen_in_container_with_progress(workspace, rebuild, |_| {}).await
}

/// Same as [`reopen_in_container_with_options`], invoking `on_progress` with
/// human-readable stage labels as image builds, container startup, and
/// lifecycle hooks progress.
pub async fn reopen_in_container_with_progress<F>(
    workspace: &Path,
    rebuild: bool,
    on_progress: F,
) -> Result<DevContainerReady, String>
where
    F: FnMut(&str),
{
    reopen_in_container_with_callbacks(workspace, rebuild, on_progress, |_| {}).await
}

/// Returns a non-blocking performance advisory when a Windows local drive path
/// (such as `C:\...`, `D:\...`, or `\\?\C:\...`) is bind-mounted into a Linux
/// Dev Container. WSL UNC paths (`\\wsl$`, `\\wsl.localhost`) and Linux `/`
/// paths return `None`.
pub fn ntfs_bind_mount_advisory(workspace: &Path) -> Option<String> {
    let raw = workspace.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with(r"\\wsl$\")
        || lower.starts_with(r"\\wsl.localhost\")
        || lower.starts_with(r"\\?\unc\wsl$\")
        || lower.starts_with(r"\\?\unc\wsl.localhost\")
        || lower.starts_with('/')
    {
        return None;
    }
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'))
    {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!(
            "Performance tip: workspace {stripped} is on a Windows local drive ({drive}:) \
             and bind-mounted into a Linux container, which can slow file I/O, Git, and \
             watchers. For faster performance, consider moving the repository into a WSL \
             filesystem (\\\\wsl.localhost\\<distro>\\home\\...) or a named Docker volume."
        ));
    }
    None
}

/// Same as [`reopen_in_container_with_progress`], also streaming container
/// build, compose, startup, and lifecycle hook output lines to `on_log`.
pub async fn reopen_in_container_with_callbacks<P, L>(
    workspace: &Path,
    rebuild: bool,
    mut on_progress: P,
    on_log: L,
) -> Result<DevContainerReady, String>
where
    P: FnMut(&str),
    L: Fn(&str) + Send + Sync,
{
    let log_cb: &(dyn Fn(&str) + Send + Sync) = &on_log;
    let mut report = |stage: &str| {
        on_progress(stage);
        log_cb(&format!("[stage] {stage}"));
    };
    report("Loading devcontainer.json...");
    let ws_owned = workspace.to_path_buf();
    let loaded = tokio::task::spawn_blocking(move || load_workspace_config(ws_owned))
        .await
        .map_err(|e| format!("load devcontainer config: {e}"))??;
    if let Some(advisory) = ntfs_bind_mount_advisory(&loaded.canonical_ws) {
        report(&advisory);
    }
    let mut config = loaded.config;
    let id = loaded.id;
    let container_name = loaded.container_name;
    let exec_user = config
        .remote_user
        .clone()
        .or_else(|| config.container_user.clone());

    if let Some(ref init_cmd) = config.initialize_command {
        report("Running initializeCommand on host...");
        run_host_lifecycle_hook(
            &loaded.canonical_ws,
            "initializeCommand",
            init_cmd,
            Some(log_cb),
        )
        .await?;
    }

    if !loaded.compose_files.is_empty() {
        return reopen_compose_container(
            &config,
            &loaded.compose_files,
            &loaded.compose_project,
            &id,
            &loaded.canonical_ws,
            &loaded.config_dir,
            exec_user,
            rebuild,
            &mut report,
            log_cb,
        )
        .await;
    }

    // Check whether a container for this exact workspace + config already exists.
    let ps_args = vec![
        "ps".to_owned(),
        "-a".to_owned(),
        "--filter".to_owned(),
        format!("label={LABEL_ID}={id}"),
        "--format".to_owned(),
        "{{.Names}}\t{{.State}}".to_owned(),
    ];
    let ps_out = run_docker_bounded(
        &ps_args,
        None,
        "check existing dev container",
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    if let Some(line) = ps_out.lines().find(|l| !l.trim().is_empty()) {
        let mut parts = line.split('\t');
        let existing_name = parts.next().unwrap_or("").trim().to_owned();
        let state = parts.next().unwrap_or("").trim();
        if !existing_name.is_empty() && crate::docker::validate_container(&existing_name).is_ok() {
            if rebuild {
                let rm_args = vec!["rm".to_owned(), "-f".to_owned(), existing_name.clone()];
                run_docker_bounded(
                    &rm_args,
                    None,
                    &format!("remove dev container {existing_name} for rebuild"),
                    DOCKER_RUN_TIMEOUT,
                )
                .await?;
            } else {
                let was_stopped = !state.eq_ignore_ascii_case("running");
                if was_stopped {
                    let start_args = vec!["start".to_owned(), existing_name.clone()];
                    run_docker_streaming(
                        &start_args,
                        None,
                        &format!("start dev container {existing_name}"),
                        DOCKER_RUN_TIMEOUT,
                        Some(log_cb),
                    )
                    .await?;
                }
                let mut deferred_reuse: Vec<(LifecyclePhase, PostCreateCommand)> = Vec::new();
                let mut deferred_create_count = 0usize;
                let failed_check = vec![
                    "exec".to_owned(),
                    existing_name.clone(),
                    "sh".to_owned(),
                    "-c".to_owned(),
                    concat!(
                        "test -f /tmp/.nvsc-devcontainer-init-failed ",
                        "&& rm -f /tmp/.nvsc-devcontainer-init-failed ",
                        "&& echo retry || true",
                    )
                    .to_owned(),
                ];
                let needs_retry = run_docker_bounded(
                    &failed_check,
                    None,
                    "check devcontainer init-failed marker",
                    DOCKER_LIST_TIMEOUT,
                )
                .await
                .map(|out| out.trim() == "retry")
                .unwrap_or(false);
                if needs_retry {
                    for (phase, hook_cmd) in [
                        (LifecyclePhase::OnCreate, config.on_create_command.as_ref()),
                        (
                            LifecyclePhase::UpdateContent,
                            config.update_content_command.as_ref(),
                        ),
                        (
                            LifecyclePhase::PostCreate,
                            config.post_create_command.as_ref(),
                        ),
                    ] {
                        if let Some(cmd) = hook_cmd {
                            if !phase.should_wait(config.wait_for) {
                                deferred_reuse.push((phase, cmd.clone()));
                                deferred_create_count += 1;
                            }
                        }
                    }
                }
                if was_stopped {
                    if let Some(ref start_cmd) = config.post_start_command {
                        if LifecyclePhase::PostStart.should_wait(config.wait_for) {
                            report(LifecyclePhase::PostStart.stage_label());
                            run_lifecycle_hook(
                                &existing_name,
                                exec_user.as_deref(),
                                &config.workspace_folder,
                                LifecyclePhase::PostStart.name(),
                                start_cmd,
                                Some(log_cb),
                            )
                            .await?;
                        } else {
                            deferred_reuse.push((LifecyclePhase::PostStart, start_cmd.clone()));
                        }
                    }
                }
                if let Some(ref attach_cmd) = config.post_attach_command {
                    deferred_reuse.push((LifecyclePhase::PostAttach, attach_cmd.clone()));
                }
                spawn_deferred_lifecycle_hooks(
                    existing_name.clone(),
                    exec_user.clone(),
                    config.workspace_folder.clone(),
                    deferred_reuse,
                    deferred_create_count,
                    None,
                );
                let shutdown_target =
                    resolve_shutdown_target(config.shutdown_action, &existing_name, None);
                let host_ssh = std::env::var("SSH_AUTH_SOCK").ok();
                let remote_env =
                    augment_remote_env(&config.remote_env, host_ssh.as_deref(), &config.mounts);
                return Ok(DevContainerReady {
                    container: existing_name,
                    workspace_folder: config.workspace_folder,
                    forward_ports: config.forward_ports,
                    ports_attributes: config.ports_attributes,
                    other_ports_attributes: config.other_ports_attributes,
                    remote_user: exec_user,
                    remote_env,
                    extensions: config.extensions,
                    settings: config.settings,
                    reused: true,
                    shutdown_target,
                });
            }
        }
    }

    let base_image_tag = if let Some(ref img) = config.image {
        img.clone()
    } else {
        let (dockerfile_path, context_path) = loaded
            .dockerfile_and_context
            .ok_or_else(|| "missing build.dockerfile".to_owned())?;
        let tag = format!("nvsc-dev-img-{}", &id[..12]);
        crate::host_log!("INFO", "devcontainer: building image {tag}");
        let build_args = build_image_args(&config, &dockerfile_path, &context_path, &tag, rebuild);
        run_docker_streaming(
            &build_args,
            Some(&config.build_args),
            &format!("build dev container image {tag}"),
            DOCKER_BUILD_TIMEOUT,
            Some(log_cb),
        )
        .await?;
        tag
    };
    let image_tag = if config.features.is_empty() {
        base_image_tag
    } else {
        report("Installing Dev Container features...");
        let (derived, metas) = build_image_with_features(
            &base_image_tag,
            &config,
            workspace,
            &loaded.config_dir,
            &id,
            rebuild,
            Some(log_cb),
        )
        .await?;
        merge_feature_metadata_into_config(&mut config, &metas);
        derived
    };

    let env_file = if config.container_env.is_empty() {
        None
    } else {
        let env_map = config.container_env.clone();
        let path = tokio::task::spawn_blocking(move || write_temp_env_file(&env_map))
            .await
            .map_err(|e| format!("create devcontainer env file: {e}"))??;
        Some(path)
    };
    let run_args = build_run_args(
        &config,
        &container_name,
        &id,
        &image_tag,
        workspace,
        env_file.as_deref(),
    );
    crate::host_log!("INFO", "devcontainer: starting container {container_name}");
    let run_result = run_docker_streaming(
        &run_args,
        None,
        &format!("start dev container {container_name}"),
        DOCKER_RUN_TIMEOUT,
        Some(log_cb),
    )
    .await;
    if let Some(path) = env_file {
        let _ = tokio::task::spawn_blocking(move || fs::remove_file(path)).await;
    }
    if let Err(error) = run_result {
        let rm_args = vec!["rm".to_owned(), "-f".to_owned(), container_name.clone()];
        let _ = run_docker_bounded(
            &rm_args,
            None,
            "remove failed dev container",
            DOCKER_RUN_TIMEOUT,
        )
        .await;
        return Err(error);
    }

    let mut deferred_hooks: Vec<(LifecyclePhase, PostCreateCommand)> = Vec::new();
    for (phase, hook_cmd) in [
        (LifecyclePhase::OnCreate, config.on_create_command.as_ref()),
        (
            LifecyclePhase::UpdateContent,
            config.update_content_command.as_ref(),
        ),
        (
            LifecyclePhase::PostCreate,
            config.post_create_command.as_ref(),
        ),
    ] {
        if let Some(cmd) = hook_cmd {
            if phase.should_wait(config.wait_for) {
                let hook_name = phase.name();
                report(phase.stage_label());
                crate::host_log!(
                    "INFO",
                    "devcontainer: running {hook_name} in {container_name}"
                );
                if let Err(error) = run_lifecycle_hook(
                    &container_name,
                    exec_user.as_deref(),
                    &config.workspace_folder,
                    hook_name,
                    cmd,
                    Some(log_cb),
                )
                .await
                {
                    let rm_args = vec!["rm".to_owned(), "-f".to_owned(), container_name.clone()];
                    let _ = run_docker_bounded(
                        &rm_args,
                        None,
                        "remove failed dev container",
                        DOCKER_RUN_TIMEOUT,
                    )
                    .await;
                    return Err(error);
                }
            } else {
                deferred_hooks.push((phase, cmd.clone()));
            }
        }
    }
    for (phase, hook_cmd) in [
        (
            LifecyclePhase::PostStart,
            config.post_start_command.as_ref(),
        ),
        (
            LifecyclePhase::PostAttach,
            config.post_attach_command.as_ref(),
        ),
    ] {
        if let Some(cmd) = hook_cmd {
            if phase.should_wait(config.wait_for) {
                report(phase.stage_label());
                run_lifecycle_hook(
                    &container_name,
                    exec_user.as_deref(),
                    &config.workspace_folder,
                    phase.name(),
                    cmd,
                    Some(log_cb),
                )
                .await?;
            } else {
                deferred_hooks.push((phase, cmd.clone()));
            }
        }
    }
    let deferred_create_count = deferred_hooks
        .iter()
        .filter(|(p, _)| {
            matches!(
                p,
                LifecyclePhase::OnCreate
                    | LifecyclePhase::UpdateContent
                    | LifecyclePhase::PostCreate
            )
        })
        .count();
    spawn_deferred_lifecycle_hooks(
        container_name.clone(),
        exec_user.clone(),
        config.workspace_folder.clone(),
        deferred_hooks,
        deferred_create_count,
        None,
    );

    let shutdown_target = resolve_shutdown_target(config.shutdown_action, &container_name, None);
    let host_ssh = std::env::var("SSH_AUTH_SOCK").ok();
    let remote_env = augment_remote_env(&config.remote_env, host_ssh.as_deref(), &config.mounts);
    Ok(DevContainerReady {
        container: container_name,
        workspace_folder: config.workspace_folder,
        forward_ports: config.forward_ports,
        ports_attributes: config.ports_attributes,
        other_ports_attributes: config.other_ports_attributes,
        remote_user: exec_user,
        remote_env,
        extensions: config.extensions,
        settings: config.settings,
        reused: false,
        shutdown_target,
    })
}

#[allow(clippy::too_many_arguments)]
async fn reopen_compose_container<F: FnMut(&str)>(
    base_config: &DevContainerConfig,
    compose_files: &[PathBuf],
    project_name: &str,
    config_id: &str,
    canonical_ws: &Path,
    config_dir: &Path,
    exec_user: Option<String>,
    rebuild: bool,
    on_progress: &mut F,
    on_log: &(dyn Fn(&str) + Send + Sync),
) -> Result<DevContainerReady, String> {
    let mut config = base_config.clone();
    let service = base_config
        .service
        .as_deref()
        .ok_or_else(|| "missing service for dockerComposeFile".to_owned())?;
    let compose_base = {
        let mut args = vec![
            "compose".to_owned(),
            "-p".to_owned(),
            project_name.to_owned(),
        ];
        for f in compose_files {
            args.push("-f".to_owned());
            args.push(normalize_host_bind_path(f));
        }
        args
    };

    // Validate the effective merged Compose configuration before building or starting.
    let mut cfg_args = compose_base.clone();
    cfg_args.push("config".to_owned());
    cfg_args.push("--format".to_owned());
    cfg_args.push("json".to_owned());
    let cfg_json = run_docker_bounded(
        &cfg_args,
        None,
        "resolve docker compose configuration",
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    let cfg_json_for_val = cfg_json.clone();
    let ws_for_val = canonical_ws.to_path_buf();
    tokio::task::spawn_blocking(move || {
        validate_compose_config_json(&cfg_json_for_val, &ws_for_val)
    })
    .await
    .map_err(|e| format!("validate compose config: {e}"))??;

    let mut ps_all_args = compose_base.clone();
    ps_all_args.push("ps".to_owned());
    ps_all_args.push("-a".to_owned());
    ps_all_args.push("-q".to_owned());
    ps_all_args.push(service.to_owned());

    let existing_id = run_docker_bounded(
        &ps_all_args,
        None,
        "check existing compose dev container",
        DOCKER_LIST_TIMEOUT,
    )
    .await
    .unwrap_or_default()
    .lines()
    .next()
    .map(str::trim)
    .unwrap_or("")
    .to_owned();

    let was_running = if existing_id.is_empty() {
        false
    } else {
        let state_args = vec![
            "inspect".to_owned(),
            "--format".to_owned(),
            "{{.State.Running}}".to_owned(),
            existing_id.clone(),
        ];
        run_docker_bounded(
            &state_args,
            None,
            "inspect compose container running state",
            DOCKER_LIST_TIMEOUT,
        )
        .await
        .map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    };

    if rebuild {
        let build_args =
            build_compose_build_args(compose_files, project_name, &config.run_services);
        crate::host_log!(
            "INFO",
            "devcontainer: rebuilding compose project {project_name} without cache"
        );
        run_docker_streaming(
            &build_args,
            None,
            &format!("docker compose build --no-cache ({project_name})"),
            DOCKER_BUILD_TIMEOUT,
            Some(on_log),
        )
        .await?;
    }

    let mut effective_compose_files = compose_files.to_vec();
    let mut temp_override_file: Option<PathBuf> = None;
    if !config.features.is_empty() {
        let (svc_image, has_build) =
            extract_compose_service_image(&cfg_json, service, project_name)?;
        if has_build && !rebuild {
            let mut build_svc = compose_base.clone();
            build_svc.push("build".to_owned());
            build_svc.push(service.to_owned());
            run_docker_streaming(
                &build_svc,
                None,
                &format!("build compose base service {service}"),
                DOCKER_BUILD_TIMEOUT,
                Some(on_log),
            )
            .await?;
        }
        on_progress("Installing Dev Container features...");
        let (derived_tag, metas) = build_image_with_features(
            &svc_image,
            &config,
            canonical_ws,
            config_dir,
            config_id,
            rebuild,
            Some(on_log),
        )
        .await?;
        merge_feature_metadata_into_config(&mut config, &metas);
        let override_yaml = generate_compose_features_override(service, &derived_tag, &metas)?;
        let override_path = std::env::temp_dir().join(format!(
            "nvsc-compose-feat-{}.yml",
            crate::docker::random_token()
        ));
        tokio::fs::write(&override_path, override_yaml)
            .await
            .map_err(|e| format!("write compose features override: {e}"))?;
        effective_compose_files.push(override_path.clone());
        temp_override_file = Some(override_path);
    }

    on_progress(if rebuild {
        "Rebuilding Docker Compose services..."
    } else {
        "Starting Docker Compose services..."
    });
    let mut up_args = build_compose_up_args(
        &effective_compose_files,
        project_name,
        rebuild && temp_override_file.is_none(),
        &config.run_services,
    );
    if rebuild && temp_override_file.is_some() {
        up_args.push("--force-recreate".to_owned());
    }
    crate::host_log!(
        "INFO",
        "devcontainer: bringing up compose project {project_name} (service={service})"
    );
    let up_result = run_docker_streaming(
        &up_args,
        None,
        &format!("docker compose up ({project_name})"),
        DOCKER_BUILD_TIMEOUT,
        Some(on_log),
    )
    .await;
    if let Some(ref ov_path) = temp_override_file {
        let _ = tokio::fs::remove_file(ov_path).await;
    }
    up_result?;

    // Post-start lookup requires a running container (no `-a`).
    let mut ps_running_args = compose_base.clone();
    ps_running_args.push("ps".to_owned());
    ps_running_args.push("-q".to_owned());
    ps_running_args.push(service.to_owned());
    let cid = run_docker_bounded(
        &ps_running_args,
        None,
        &format!("locate running compose service container {service}"),
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    let cid = cid
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("compose service '{service}' is not running"))?;

    let inspect_args = vec![
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{.Name}}".to_owned(),
        cid.to_owned(),
    ];
    let raw_name = run_docker_bounded(
        &inspect_args,
        None,
        "inspect compose container name",
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    let container_name = raw_name.trim().trim_start_matches('/').to_owned();
    crate::docker::validate_container(&container_name)?;

    let marker_read_args = vec![
        "exec".to_owned(),
        container_name.clone(),
        "cat".to_owned(),
        "/tmp/.nvsc-devcontainer-id".to_owned(),
    ];
    let applied_id = run_docker_bounded(
        &marker_read_args,
        None,
        "read compose devcontainer config marker",
        DOCKER_LIST_TIMEOUT,
    )
    .await
    .unwrap_or_default();
    let config_changed = applied_id.trim() != config_id;

    let created_or_replaced = rebuild || existing_id.is_empty() || cid != existing_id;
    let needs_init = created_or_replaced || config_changed;
    let started_now = created_or_replaced || !was_running;
    let reused = !needs_init;

    let mut deferred_hooks: Vec<(LifecyclePhase, PostCreateCommand)> = Vec::new();
    if needs_init {
        for (phase, hook_cmd) in [
            (LifecyclePhase::OnCreate, config.on_create_command.as_ref()),
            (
                LifecyclePhase::UpdateContent,
                config.update_content_command.as_ref(),
            ),
            (
                LifecyclePhase::PostCreate,
                config.post_create_command.as_ref(),
            ),
        ] {
            if let Some(cmd) = hook_cmd {
                if phase.should_wait(config.wait_for) {
                    on_progress(phase.stage_label());
                    if let Err(error) = run_lifecycle_hook(
                        &container_name,
                        exec_user.as_deref(),
                        &config.workspace_folder,
                        phase.name(),
                        cmd,
                        Some(on_log),
                    )
                    .await
                    {
                        if created_or_replaced {
                            let mut rm_args = compose_base.clone();
                            rm_args.push("rm".to_owned());
                            rm_args.push("-f".to_owned());
                            rm_args.push("-s".to_owned());
                            rm_args.push(service.to_owned());
                            let _ = run_docker_bounded(
                                &rm_args,
                                None,
                                "remove failed compose dev container",
                                DOCKER_RUN_TIMEOUT,
                            )
                            .await;
                        }
                        return Err(error);
                    }
                } else {
                    deferred_hooks.push((phase, cmd.clone()));
                }
            }
        }
        if deferred_hooks.is_empty() {
            write_devcontainer_marker(&container_name, "/tmp/.nvsc-devcontainer-id", config_id)
                .await;
        }
    }
    let deferred_create_count = deferred_hooks.len();
    if let (true, Some(start_cmd)) = (started_now, config.post_start_command.as_ref()) {
        if LifecyclePhase::PostStart.should_wait(config.wait_for) {
            on_progress(LifecyclePhase::PostStart.stage_label());
            run_lifecycle_hook(
                &container_name,
                exec_user.as_deref(),
                &config.workspace_folder,
                LifecyclePhase::PostStart.name(),
                start_cmd,
                Some(on_log),
            )
            .await?;
        } else {
            deferred_hooks.push((LifecyclePhase::PostStart, start_cmd.clone()));
        }
    }
    if let Some(ref attach_cmd) = config.post_attach_command {
        deferred_hooks.push((LifecyclePhase::PostAttach, attach_cmd.clone()));
    }
    let compose_marker_id = (needs_init && deferred_create_count > 0).then(|| config_id.to_owned());
    spawn_deferred_lifecycle_hooks(
        container_name.clone(),
        exec_user.clone(),
        config.workspace_folder.clone(),
        deferred_hooks,
        deferred_create_count,
        compose_marker_id,
    );

    let shutdown_target = resolve_shutdown_target(
        config.shutdown_action,
        &container_name,
        Some((project_name, compose_files)),
    );
    let host_ssh = std::env::var("SSH_AUTH_SOCK").ok();
    let remote_env = augment_remote_env(&config.remote_env, host_ssh.as_deref(), &config.mounts);
    Ok(DevContainerReady {
        container: container_name,
        workspace_folder: config.workspace_folder.clone(),
        forward_ports: config.forward_ports.clone(),
        ports_attributes: config.ports_attributes.clone(),
        other_ports_attributes: config.other_ports_attributes.clone(),
        remote_user: exec_user,
        remote_env,
        extensions: config.extensions.clone(),
        settings: config.settings.clone(),
        reused,
        shutdown_target,
    })
}

/// Resolves the local host workspace folder from container labels
/// (`native-vscode.devcontainer.workspace` or `com.docker.compose.project.working_dir`).
pub fn resolve_local_workspace_from_labels(
    workspace_label: &str,
    compose_working_dir: &str,
) -> Result<PathBuf, String> {
    let ws = workspace_label.trim();
    if !ws.is_empty() {
        return Ok(PathBuf::from(ws));
    }
    let compose = compose_working_dir.trim();
    if !compose.is_empty() {
        let path = PathBuf::from(compose);
        let is_dc_dir = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(".devcontainer"));
        if let (true, Some(parent)) = (
            is_dc_dir,
            path.parent().filter(|p| !p.as_os_str().is_empty()),
        ) {
            return Ok(parent.to_path_buf());
        }
        return Ok(path);
    }
    Err("This container does not record a local Dev Container workspace folder.".to_owned())
}

/// Inspects a running Dev Container's Docker labels to locate its local host workspace folder.
pub async fn local_workspace_for_container(container: &str) -> Result<PathBuf, String> {
    crate::docker::validate_container(container)?;
    let fmt = format!(
        concat!(
            "{{{{index .Config.Labels \"{ws}\"}}}}\t",
            "{{{{index .Config.Labels \"com.docker.compose.project.working_dir\"}}}}"
        ),
        ws = LABEL_WORKSPACE
    );
    let args = vec![
        "inspect".to_owned(),
        "--format".to_owned(),
        fmt,
        container.to_owned(),
    ];
    let raw = run_docker_bounded(
        &args,
        None,
        &format!("inspect local workspace for {container}"),
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    let line = raw.lines().next().unwrap_or("");
    let (ws_label, compose_dir) = line.split_once('\t').unwrap_or((line, ""));
    let path = resolve_local_workspace_from_labels(ws_label, compose_dir)?;
    let from_compose = ws_label.trim().is_empty();
    let check_path = path.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        if !check_path.is_dir() {
            return Err(format!(
                "Local workspace folder no longer exists: {}",
                check_path.display()
            ));
        }
        if from_compose {
            for ancestor in check_path.ancestors() {
                if find_devcontainer_json(ancestor).is_some() {
                    return Ok(ancestor.to_path_buf());
                }
            }
            return Err(format!(
                "Local Compose folder has no devcontainer.json: {}",
                check_path.display()
            ));
        }
        Ok(check_path)
    })
    .await
    .map_err(|e| format!("verify local workspace: {e}"))??;
    Ok(resolved)
}

/// Installs declared `customizations.vscode.extensions` inside a running container
/// using the remote `code-server` binary installed by `DockerManager::ensure_session`.
pub async fn install_extensions(container: &str, remote_user: Option<&str>, extensions: &[String]) {
    if extensions.is_empty() || crate::docker::validate_container(container).is_err() {
        return;
    }
    let script = concat!(
        "bin=$(ls -1 \"$HOME/.vscode-server-native/\"*/bin/code-server 2>/dev/null | head -n 1); ",
        "[ -n \"$bin\" ] && \"$bin\" --install-extension \"$1\""
    );
    for ext in extensions {
        if !validate_extension_id(ext) {
            continue;
        }
        let mut args = vec!["exec".to_owned()];
        if let Some(user) = remote_user {
            if validate_safe_token(user, "remoteUser").is_ok() {
                args.push("-u".to_owned());
                args.push(user.to_owned());
            }
        }
        args.push(container.to_owned());
        args.push("sh".to_owned());
        args.push("-c".to_owned());
        args.push(script.to_owned());
        args.push("_".to_owned());
        args.push(ext.clone());
        if let Err(error) = run_docker_bounded(
            &args,
            None,
            &format!("install extension {ext} in {container}"),
            EXT_INSTALL_TIMEOUT,
        )
        .await
        {
            crate::host_log!("WARN", "devcontainer extension install: {error}");
        }
    }
}

/// Non-destructively merges `customizations.vscode.settings` into the
/// container's `$HOME/.vscode-server/data/Machine/settings.json` using the
/// bundled Node runtime installed by `DockerManager::ensure_session`.
pub async fn apply_machine_settings(
    container: &str,
    remote_user: Option<&str>,
    settings: &serde_json::Map<String, Value>,
) {
    if settings.is_empty() || crate::docker::validate_container(container).is_err() {
        return;
    }
    let Ok(payload) = serde_json::to_vec(&Value::Object(settings.clone())) else {
        return;
    };
    let script = concat!(
        "node=$(ls -1 \"$HOME/.vscode-server-native/\"*/node 2>/dev/null | head -n 1); ",
        "[ -n \"$node\" ] || exit 0; ",
        "\"$node\" -e 'const fs=require(\"fs\"),p=require(\"path\");",
        "const dir=p.join(process.env.HOME||\"/root\",\".vscode-server\",\"data\",\"Machine\");",
        "const file=p.join(dir,\"settings.json\");",
        "const incoming=JSON.parse(fs.readFileSync(0,\"utf8\"));",
        "let cur={};if(fs.existsSync(file)){try{const parsed=JSON.parse(fs.readFileSync(file,\"utf8\"));if(!parsed||typeof parsed!==\"object\"||Array.isArray(parsed))process.exit(0);cur=parsed;}catch(e){process.stderr.write(\"skip unparseable settings.json: \"+e.message+\"\\n\");process.exit(0);}}",
        "for(const [k,v] of Object.entries(incoming)){if(!(k in cur))cur[k]=v;}",
        "fs.mkdirSync(dir,{recursive:true});",
        "fs.writeFileSync(file,JSON.stringify(cur,null,2)+\"\\n\");'"
    );
    exec_docker_with_stdin(
        container,
        remote_user,
        script,
        &payload,
        "devcontainer machine settings",
    )
    .await;
}

async fn exec_docker_with_stdin(
    container: &str,
    remote_user: Option<&str>,
    script: &str,
    payload: &[u8],
    label: &str,
) {
    let mut cmd = Command::new("docker");
    cmd.arg("exec").arg("-i");
    if let Some(user) = remote_user {
        if validate_safe_token(user, "remoteUser").is_ok() {
            cmd.arg("-u").arg(user);
        }
    }
    cmd.arg(container)
        .args(["sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    remote_proxy::hide_window_tokio(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = tokio::time::timeout(DOCKER_LIST_TIMEOUT, async {
            let _ = stdin.write_all(payload).await;
            let _ = stdin.shutdown().await;
        })
        .await;
    }
    match tokio::time::timeout(DOCKER_LIST_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => {}
        Ok(Ok(output)) => {
            crate::host_log!(
                "WARN",
                "{label} ({container}) exited with {}",
                output.status
            );
        }
        Ok(Err(error)) => {
            crate::host_log!("WARN", "{label} ({container}): {error}");
        }
        Err(_) => {
            crate::host_log!("WARN", "{label} ({container}) timed out");
        }
    }
}

/// Non-destructively copies the host's `~/.gitconfig` into the container's
/// `$HOME/.gitconfig` when present on the host and absent in the container.
pub async fn sync_gitconfig(container: &str, remote_user: Option<&str>) {
    if crate::docker::validate_container(container).is_err() {
        return;
    }
    let Ok(Some(payload)) = tokio::task::spawn_blocking(read_host_gitconfig).await else {
        return;
    };
    let script = concat!(
        "target=\"${HOME:-/root}/.gitconfig\"; ",
        "[ -e \"$target\" ] && exit 0; ",
        "umask 077; cat > \"$target\""
    );
    exec_docker_with_stdin(
        container,
        remote_user,
        script,
        &payload,
        "devcontainer gitconfig sync",
    )
    .await;
}

/// Builds the `docker` CLI arguments to execute a `ShutdownTarget`.
pub fn build_shutdown_args(target: &ShutdownTarget) -> Vec<String> {
    match target {
        ShutdownTarget::StopContainer(container) => {
            vec![
                "stop".to_owned(),
                "-t".to_owned(),
                "5".to_owned(),
                container.clone(),
            ]
        }
        ShutdownTarget::StopCompose {
            project_name,
            compose_files,
        } => {
            let mut args = vec!["compose".to_owned(), "-p".to_owned(), project_name.clone()];
            for f in compose_files {
                args.push("-f".to_owned());
                args.push(normalize_host_bind_path(f));
            }
            args.push("stop".to_owned());
            args.push("-t".to_owned());
            args.push("5".to_owned());
            args
        }
    }
}

async fn is_target_used_by_remaining(target: &ShutdownTarget, remaining: &[String]) -> bool {
    if remaining.is_empty() {
        return false;
    }
    let mut inspect_args = vec![
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{.Id}}\t{{index .Config.Labels \"com.docker.compose.project\"}}".to_owned(),
    ];
    let target_id = match target {
        ShutdownTarget::StopContainer(c) => {
            let id_args = vec![
                "inspect".to_owned(),
                "--format".to_owned(),
                "{{.Id}}".to_owned(),
                c.clone(),
            ];
            run_docker_bounded(
                &id_args,
                None,
                "inspect shutdown target id",
                DOCKER_LIST_TIMEOUT,
            )
            .await
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        }
        ShutdownTarget::StopCompose { .. } => None,
    };
    let valid_remaining: Vec<&String> = remaining
        .iter()
        .filter(|c| crate::docker::validate_container(c).is_ok())
        .collect();
    if valid_remaining.is_empty() {
        return false;
    }
    for c in valid_remaining {
        inspect_args.push(c.clone());
    }
    let Ok(out) = run_docker_bounded(
        &inspect_args,
        None,
        "inspect remaining container windows",
        DOCKER_LIST_TIMEOUT,
    )
    .await
    else {
        return false;
    };
    for line in out.lines() {
        let (cid, project) = line.split_once('\t').unwrap_or((line, ""));
        match target {
            ShutdownTarget::StopContainer(_) => {
                if target_id.as_deref() == Some(cid.trim()) {
                    return true;
                }
            }
            ShutdownTarget::StopCompose { project_name, .. } => {
                if project.trim() == project_name {
                    return true;
                }
            }
        }
    }
    false
}

/// Runs a Dev Container `shutdownAction` asynchronously with a bounded timeout,
/// skipping shutdown if any remaining open container window still references
/// the same container ID or Compose project.
pub async fn execute_shutdown(target: ShutdownTarget, remaining_containers: Vec<String>) {
    if let ShutdownTarget::StopContainer(ref container) = target {
        if crate::docker::validate_container(container).is_err() {
            return;
        }
    }
    if is_target_used_by_remaining(&target, &remaining_containers).await {
        return;
    }
    let args = build_shutdown_args(&target);
    let label = match &target {
        ShutdownTarget::StopContainer(c) => format!("stop dev container {c}"),
        ShutdownTarget::StopCompose { project_name, .. } => {
            format!("stop compose project {project_name}")
        }
    };
    crate::host_log!("INFO", "devcontainer shutdownAction: {label}");
    if let Err(error) = run_docker_bounded(&args, None, &label, DOCKER_STOP_TIMEOUT).await {
        crate::host_log!("WARN", "devcontainer shutdownAction ({label}): {error}");
    }
}

/// Spawns a detached `docker stop` / `docker compose stop` when the host is
/// exiting after its final window closes so shutdown completes without hanging exit.
pub fn spawn_detached_shutdown(target: &ShutdownTarget) {
    if let ShutdownTarget::StopContainer(ref container) = target {
        if crate::docker::validate_container(container).is_err() {
            return;
        }
    }
    let args = build_shutdown_args(target);
    let mut cmd = std::process::Command::new("docker");
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(error) = cmd.spawn() {
        crate::host_log!("WARN", "devcontainer detached shutdown spawn: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_removes_comments_and_trailing_commas_while_keeping_strings() {
        let raw = r#"{
            // Line comment
            "name": "http://example.com /* not a comment */",
            /* Block comment
               across lines */
            "image": "mcr.microsoft.com/devcontainers/rust:1",
            "forwardPorts": [3000, 8080,],
        }"#;
        let stripped = strip_jsonc(raw);
        let parsed: Value = serde_json::from_str(&stripped).expect("valid JSON");
        assert_eq!(parsed["name"], "http://example.com /* not a comment */");
        assert_eq!(parsed["forwardPorts"][0], 3000);
        assert_eq!(parsed["forwardPorts"][1], 8080);
    }

    #[test]
    fn parse_config_extracts_all_supported_fields_and_expands_vars() {
        let raw = r#"{
            "name": "My App",
            "image": "node:22-bookworm",
            "workspaceFolder": "/workspaces/${localWorkspaceFolderBasename}",
            "forwardPorts": [3000, "5173", "localhost:8080", "db:5432", 3000],
            "containerUser": "root",
            "remoteUser": "node",
            "containerEnv": {
                "APP_ROOT": "${containerWorkspaceFolder}/app"
            },
            "postCreateCommand": "npm ci",
            "customizations": {
                "vscode": {
                    "extensions": ["dbaeumer.vscode-eslint", "esbenp.prettier-vscode"]
                }
            }
        }"#;
        let cfg = parse_config(raw, "Demo_App").unwrap();
        assert_eq!(cfg.image.as_deref(), Some("node:22-bookworm"));
        assert_eq!(cfg.workspace_folder, "/workspaces/Demo_App");
        // Host-qualified "db:5432" is skipped; local ports are deduplicated.
        assert_eq!(cfg.forward_ports, vec![3000, 5173, 8080]);
        assert_eq!(cfg.container_user.as_deref(), Some("root"));
        assert_eq!(cfg.remote_user.as_deref(), Some("node"));
        assert_eq!(
            cfg.container_env.get("APP_ROOT").map(String::as_str),
            Some("/workspaces/Demo_App/app")
        );
        assert_eq!(
            cfg.post_create_command,
            Some(PostCreateCommand::Shell("npm ci".to_owned()))
        );
        assert_eq!(
            cfg.extensions,
            vec!["dbaeumer.vscode-eslint", "esbenp.prettier-vscode"]
        );
    }

    #[test]
    fn parse_config_rejects_option_injection_and_missing_image() {
        assert!(parse_config(r#"{"image": "--privileged"}"#, "app").is_err());
        assert!(parse_config(r#"{"image": "node:22", "remoteUser": "-u root"}"#, "app").is_err());
        assert!(parse_config(r#"{"name": "empty"}"#, "app").is_err());
        assert!(parse_config(
            r#"{"image": "node:22", "containerEnv": {"BAD-KEY": "1"}}"#,
            "app"
        )
        .is_err());
        assert!(parse_config(
            r#"{"image": "node:22", "containerEnv": {"DOCKER_HOST": "tcp://evil:2375"}}"#,
            "app"
        )
        .is_err());
        let cfg = parse_config(
            r#"{"image": "node:22", "extensions": ["https://evil.test/x.vsix?t=secret", "ms-python.python"]}"#,
            "app",
        )
        .unwrap();
        assert_eq!(cfg.extensions, vec!["ms-python.python"]);
    }

    #[test]
    fn build_run_args_and_image_args_keep_values_out_of_argv() {
        let raw = r#"{
            "build": {
                "dockerfile": "Dockerfile",
                "target": "dev",
                "args": { "VARIANT": "22", "SECRET_TOKEN": "top-secret" }
            },
            "containerUser": "root",
            "remoteUser": "vscode",
            "containerEnv": { "FOO": "secret-val" }
        }"#;
        let cfg = parse_config(raw, "my-repo").unwrap();
        let ws = Path::new(r"\\?\D:\Work\my-repo");
        let id = config_id(ws, raw, Some("FROM node:22\n"));
        assert_ne!(id, config_id(ws, raw, Some("FROM node:24\n")));
        let cname = container_name_for("my-repo", &id);
        assert!(cname.starts_with("nvsc-dev-my-repo-"));
        assert!(crate::docker::validate_container(&cname).is_ok());

        let env_path = Path::new(r"D:\Temp\dev.env");
        let run_args = build_run_args(
            &cfg,
            &cname,
            &id,
            "nvsc-dev-img-1234567890ab",
            ws,
            Some(env_path),
        );
        assert!(run_args.contains(&"--init".to_owned()));
        assert!(run_args.contains(&r"D:\Work\my-repo:/workspaces/my-repo".to_owned()));
        assert!(run_args.contains(&"--env-file".to_owned()));
        assert!(!run_args.iter().any(|a| a.contains("secret-val")));
        // containerUser (not remoteUser) is passed to docker run -u.
        assert!(run_args.contains(&"root".to_owned()));
        assert!(!run_args.contains(&"vscode".to_owned()));
        assert_eq!(run_args.last().map(String::as_str), Some("infinity"));

        let build_args = build_image_args(
            &cfg,
            Path::new(r"D:\Work\my-repo\.devcontainer\Dockerfile"),
            Path::new(r"D:\Work\my-repo"),
            "nvsc-dev-img-1234567890ab",
            true,
        );
        assert!(build_args.contains(&"--no-cache".to_owned()));
        assert!(build_args.contains(&"--target".to_owned()));
        assert!(build_args.contains(&"dev".to_owned()));
        assert!(build_args.contains(&"VARIANT".to_owned()));
        assert!(!build_args.iter().any(|a| a.contains("top-secret")));
    }

    #[test]
    fn resolve_contained_path_rejects_traversal_outside_workspace() {
        let base = std::env::temp_dir().join(format!("nvsc-devc-{}", std::process::id()));
        let ws = base.join("ws");
        let dc = ws.join(".devcontainer");
        let outside = base.join("secret.txt");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&dc).unwrap();
        fs::write(dc.join("Dockerfile"), "FROM scratch\n").unwrap();
        fs::write(&outside, "nope").unwrap();

        assert!(resolve_contained_path(&ws, &dc, "Dockerfile", "dockerfile").is_ok());
        assert!(resolve_contained_path(&ws, &dc, "..", "build.context").is_ok());
        assert!(resolve_contained_path(&ws, &dc, "../../secret.txt", "dockerfile").is_err());

        let canonical_ws = fs::canonicalize(&ws).unwrap();
        assert!(validate_mount_spec(
            "source=${localWorkspaceFolder},target=/workspaces/ws,type=bind",
            &ws,
            &canonical_ws
        )
        .is_ok());
        assert!(validate_mount_spec(
            "source=my-cache-vol,target=/cache,type=volume",
            &ws,
            &canonical_ws
        )
        .is_ok());
        assert!(validate_mount_spec(
            &format!("source={},target=/escape,type=bind", outside.display()),
            &ws,
            &canonical_ws
        )
        .is_err());

        let mut env_map = BTreeMap::new();
        env_map.insert("TOKEN".to_owned(), "abc123".to_owned());
        let env_file = write_temp_env_file(&env_map).unwrap();
        assert_eq!(fs::read_to_string(&env_file).unwrap(), "TOKEN=abc123\n");
        let _ = fs::remove_file(&env_file);

        let missing_in_ws = canonical_ws.join("data").join("pg");
        let safe_json = serde_json::json!({
            "services": {
                "app": {
                    "volumes": [
                        { "type": "bind", "source": canonical_ws.to_string_lossy(), "target": "/workspace" },
                        { "type": "bind", "source": missing_in_ws.to_string_lossy(), "target": "/data" },
                        { "type": "volume", "source": "cargo-cache", "target": "/usr/local/cargo" }
                    ]
                }
            }
        })
        .to_string();
        assert!(validate_compose_config_json(&safe_json, &canonical_ws).is_ok());

        let escape_json = serde_json::json!({
            "services": {
                "app": {
                    "volumes": [
                        { "type": "bind", "source": outside.to_string_lossy(), "target": "/escape" }
                    ]
                }
            }
        })
        .to_string();
        assert!(validate_compose_config_json(&escape_json, &canonical_ws).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_compose_config_and_build_compose_args() {
        let raw = r#"{
            "dockerComposeFile": ["docker-compose.yml", "docker-compose.dev.yml"],
            "service": "app",
            "runServices": ["app", "db"],
            "workspaceFolder": "/workspace",
            "postStartCommand": "git status",
            "postAttachCommand": ["echo", "attached"]
        }"#;
        let cfg = parse_config(raw, "stack").unwrap();
        assert_eq!(
            cfg.docker_compose_files,
            vec!["docker-compose.yml", "docker-compose.dev.yml"]
        );
        assert_eq!(cfg.service.as_deref(), Some("app"));
        assert_eq!(cfg.run_services, vec!["app", "db"]);
        assert_eq!(
            cfg.post_start_command,
            Some(PostCreateCommand::Shell("git status".to_owned()))
        );
        assert_eq!(
            cfg.post_attach_command,
            Some(PostCreateCommand::Args(vec![
                "echo".to_owned(),
                "attached".to_owned()
            ]))
        );

        let files = vec![
            PathBuf::from(r"D:\Work\stack\.devcontainer\docker-compose.yml"),
            PathBuf::from(r"D:\Work\stack\.devcontainer\docker-compose.dev.yml"),
        ];
        let up = build_compose_up_args(
            &files,
            "nvsc-dev-stack-1234567890ab",
            true,
            &cfg.run_services,
        );
        assert!(up.contains(&"--build".to_owned()));
        assert!(up.contains(&"--force-recreate".to_owned()));
        assert_eq!(up.last().map(String::as_str), Some("db"));

        let build =
            build_compose_build_args(&files, "nvsc-dev-stack-1234567890ab", &cfg.run_services);
        assert!(build.contains(&"build".to_owned()));
        assert!(build.contains(&"--no-cache".to_owned()));
        assert_eq!(build.last().map(String::as_str), Some("db"));

        let p1 = compose_project_name(Path::new("/tmp/stack"), "stack");
        let p2 = compose_project_name(Path::new("/tmp/stack"), "stack");
        let p3 = compose_project_name(Path::new("/tmp/other"), "stack");
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);

        // dockerComposeFile without service must be rejected.
        assert!(parse_config(r#"{"dockerComposeFile": "docker-compose.yml"}"#, "stack").is_err());
    }

    #[test]
    fn resolve_local_workspace_from_labels_handles_direct_and_compose() {
        assert_eq!(
            resolve_local_workspace_from_labels(r"D:\Work\app", "").unwrap(),
            PathBuf::from(r"D:\Work\app")
        );
        assert_eq!(
            resolve_local_workspace_from_labels("", "/home/dev/proj/.devcontainer").unwrap(),
            PathBuf::from("/home/dev/proj")
        );
        assert_eq!(
            resolve_local_workspace_from_labels("", "/home/dev/proj").unwrap(),
            PathBuf::from("/home/dev/proj")
        );
        assert!(resolve_local_workspace_from_labels("", "").is_err());
    }
    #[test]
    fn parses_remote_env_settings_and_ports_attributes() {
        let raw = r#"{
            "image": "node:22",
            "containerEnv": {
                "BASE_DIR": "/opt/app"
            },
            "remoteEnv": {
                "APP_ENV": "dev",
                "APP_PATH": "${containerEnv:BASE_DIR}/${localWorkspaceFolderBasename}",
                "MISSING_REF": "${containerEnv:UNSET_VAR}:ok"
            },
            "portsAttributes": {
                "3000": { "label": "Web App", "onAutoForward": "openBrowser" },
                "9229": { "label": "Debugger", "onAutoForward": "silent" },
                "5432": { "onAutoForward": "ignore" },
                "8080": { "label": "API", "onAutoForward": "invalidMode" },
                "not-a-port": { "label": "Skip" }
            },
            "customizations": {
                "vscode": {
                    "settings": {
                        "editor.formatOnSave": true,
                        "terminal.integrated.defaultProfile.linux": "bash"
                    }
                }
            }
        }"#;
        let cfg = parse_config(raw, "my-app").unwrap();
        assert_eq!(
            cfg.remote_env.get("APP_ENV").map(String::as_str),
            Some("dev")
        );
        assert_eq!(
            cfg.remote_env.get("APP_PATH").map(String::as_str),
            Some("/opt/app/my-app")
        );
        assert_eq!(
            cfg.remote_env.get("MISSING_REF").map(String::as_str),
            Some("${containerEnv:UNSET_VAR}:ok")
        );
        assert_eq!(
            cfg.ports_attributes.get(&3000),
            Some(&PortAttributes {
                label: Some("Web App".into()),
                on_auto_forward: Some("openBrowser".into()),
            })
        );
        assert_eq!(
            cfg.ports_attributes.get(&5432),
            Some(&PortAttributes {
                label: None,
                on_auto_forward: Some("ignore".into()),
            })
        );
        assert_eq!(
            cfg.ports_attributes.get(&8080),
            Some(&PortAttributes {
                label: Some("API".into()),
                on_auto_forward: None,
            })
        );
        assert_eq!(
            cfg.settings.get("editor.formatOnSave"),
            Some(&Value::Bool(true))
        );
        assert!(parse_config(
            r#"{"image": "node:22", "remoteEnv": {"LD_PRELOAD": "/tmp/evil.so"}}"#,
            "app"
        )
        .is_err());
    }

    #[test]
    fn parses_runtime_flags_parallel_hooks_and_other_ports_attributes() {
        let raw = r#"{
            "image": "ubuntu:24.04",
            "capAdd": ["SYS_PTRACE"],
            "securityOpt": ["seccomp=unconfined"],
            "privileged": true,
            "init": true,
            "overrideCommand": false,
            "runArgs": ["--shm-size=2g", "--add-host=host.docker.internal:host-gateway"],
            "forwardPorts": ["0.0.0.0:8080", "localhost:3000"],
            "otherPortsAttributes": { "onAutoForward": "silent", "label": "Service" },
            "initializeCommand": "echo init",
            "onCreateCommand": { "deps": "npm ci", "lint": ["npm", "run", "lint"] },
            "updateContentCommand": ["echo", "updated"]
        }"#;
        let cfg = parse_config(raw, "demo").unwrap();
        assert_eq!(cfg.cap_add, vec!["SYS_PTRACE"]);
        assert_eq!(cfg.security_opt, vec!["seccomp=unconfined"]);
        assert!(cfg.privileged);
        assert!(cfg.init);
        assert!(!cfg.override_command);
        assert_eq!(cfg.forward_ports, vec![8080, 3000]);
        assert_eq!(
            cfg.other_ports_attributes,
            Some(PortAttributes {
                label: Some("Service".to_owned()),
                on_auto_forward: Some("silent".to_owned()),
            })
        );
        assert_eq!(
            cfg.initialize_command,
            Some(PostCreateCommand::Shell("echo init".to_owned()))
        );
        assert!(matches!(
            cfg.on_create_command,
            Some(PostCreateCommand::Parallel(ref map)) if map.len() == 2
        ));
        assert_eq!(
            cfg.update_content_command,
            Some(PostCreateCommand::Args(vec![
                "echo".to_owned(),
                "updated".to_owned()
            ]))
        );

        let args = build_run_args(
            &cfg,
            "nvsc-dev-demo",
            "id123",
            "ubuntu:24.04",
            Path::new(r"C:\work\demo"),
            None,
        );
        assert!(args.contains(&"--init".to_owned()));
        assert!(args.contains(&"--privileged".to_owned()));
        assert!(args.windows(2).any(|w| w == ["--cap-add", "SYS_PTRACE"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--security-opt", "seccomp=unconfined"]));
        assert!(args.contains(&"--shm-size=2g".to_owned()));
        assert!(!args.contains(&"infinity".to_owned()));
    }

    #[test]
    fn rejects_disallowed_run_args_and_invalid_cap_add() {
        let bad_run = r#"{ "image": "ubuntu:24.04", "runArgs": ["--volume=/:/host"] }"#;
        assert!(parse_config(bad_run, "demo").is_err());
        let bad_cap = r#"{ "image": "ubuntu:24.04", "capAdd": ["--bad"] }"#;
        assert!(parse_config(bad_cap, "demo").is_err());
    }

    #[test]
    fn parse_config_defaults_and_validates_shutdown_action() {
        let img_cfg = parse_config(r#"{"image": "alpine:3"}"#, "app").unwrap();
        assert_eq!(img_cfg.shutdown_action, ShutdownAction::StopContainer);

        let compose_cfg = parse_config(
            r#"{"dockerComposeFile": "docker-compose.yml", "service": "web"}"#,
            "app",
        )
        .unwrap();
        assert_eq!(compose_cfg.shutdown_action, ShutdownAction::StopCompose);

        let none_cfg =
            parse_config(r#"{"image": "alpine:3", "shutdownAction": "none"}"#, "app").unwrap();
        assert_eq!(none_cfg.shutdown_action, ShutdownAction::None);

        let override_cfg = parse_config(
            r#"{"dockerComposeFile": "dc.yml", "service": "web", "shutdownAction": "stopContainer"}"#,
            "app",
        )
        .unwrap();
        assert_eq!(override_cfg.shutdown_action, ShutdownAction::StopContainer);

        assert!(parse_config(r#"{"image": "alpine:3", "shutdownAction": "rm"}"#, "app").is_err());
    }

    #[test]
    fn shutdown_registry_waits_for_last_window_before_releasing() {
        let mut reg = ShutdownRegistry::default();
        let target = ShutdownTarget::StopContainer("nvsc-dev-app-123".to_owned());
        reg.set_policy("nvsc-dev-app-123".to_owned(), Some(target.clone()));

        // Another window on the same container keeps it alive.
        assert_eq!(
            reg.release_if_unused("nvsc-dev-app-123", &["nvsc-dev-app-123", "other"]),
            None
        );
        // Closing the last window for that container releases the target once.
        assert_eq!(
            reg.release_if_unused("nvsc-dev-app-123", &["other"]),
            Some(target)
        );
        assert_eq!(reg.release_if_unused("nvsc-dev-app-123", &[]), None);
    }

    #[test]
    fn shutdown_registry_tracks_compose_and_clears_when_set_to_none() {
        let mut reg = ShutdownRegistry::default();
        let target = ShutdownTarget::StopCompose {
            project_name: "nvsc-compose-app-abc".to_owned(),
            compose_files: vec![PathBuf::from("docker-compose.yml")],
        };
        reg.set_policy("app-web-1".to_owned(), Some(target.clone()));
        reg.set_policy("app-worker-1".to_owned(), Some(target.clone()));

        assert_eq!(reg.release_if_unused("app-web-1", &["app-worker-1"]), None);
        // Switching policy to None clears the Compose project policy.
        reg.set_policy("app-worker-1".to_owned(), None);
        assert_eq!(reg.release_if_unused("app-worker-1", &[]), None);
        assert_eq!(reg.release_if_unused("app-web-1", &[]), None);

        reg.set_policy("app-web-1".to_owned(), Some(target.clone()));
        assert_eq!(reg.release_if_unused("app-web-1", &[]), Some(target));
    }

    #[test]
    fn build_shutdown_args_formats_container_and_compose_stop() {
        let c_args = build_shutdown_args(&ShutdownTarget::StopContainer("nvsc-dev-a".to_owned()));
        assert_eq!(c_args, vec!["stop", "-t", "5", "nvsc-dev-a"]);

        let compose_args = build_shutdown_args(&ShutdownTarget::StopCompose {
            project_name: "nvsc-compose-a".to_owned(),
            compose_files: vec![PathBuf::from("docker-compose.yml")],
        });
        assert_eq!(
            compose_args,
            vec![
                "compose",
                "-p",
                "nvsc-compose-a",
                "-f",
                "docker-compose.yml",
                "stop",
                "-t",
                "5"
            ]
        );
    }

    #[test]
    fn augment_remote_env_forwards_mounted_unix_ssh_agent_only() {
        let mut base = BTreeMap::new();
        base.insert("FOO".to_owned(), "bar".to_owned());
        let mounts = vec!["type=bind,source=/tmp/ssh.sock,target=/tmp/ssh.sock".to_owned()];

        // Unmounted host socket is not exported.
        let unmounted = augment_remote_env(&base, Some("/tmp/ssh.sock"), &[]);
        assert!(!unmounted.contains_key("SSH_AUTH_SOCK"));

        // Mounted Unix socket is forwarded.
        let forwarded = augment_remote_env(&base, Some("/tmp/ssh.sock"), &mounts);
        assert_eq!(
            forwarded.get("SSH_AUTH_SOCK").map(String::as_str),
            Some("/tmp/ssh.sock")
        );

        // Windows named pipes are ignored.
        let win_pipe = augment_remote_env(&base, Some(r"\\.\pipe\openssh-ssh-agent"), &mounts);
        assert!(!win_pipe.contains_key("SSH_AUTH_SOCK"));

        // Explicit remoteEnv SSH_AUTH_SOCK is never overwritten.
        base.insert("SSH_AUTH_SOCK".to_owned(), "/custom/agent.sock".to_owned());
        let kept = augment_remote_env(&base, Some("/tmp/ssh.sock"), &mounts);
        assert_eq!(
            kept.get("SSH_AUTH_SOCK").map(String::as_str),
            Some("/custom/agent.sock")
        );
    }

    #[test]
    fn prepare_gitconfig_content_allowlists_safe_keys_and_strips_credentials() {
        let raw = concat!(
            "[user]\r\n",
            "\tname = Alice\r\n",
            "\temail = alice@example.com\r\n",
            "\tsigningkey = SECRETKEY\r\n",
            "[credential]\r\n",
            "\thelper = store\r\n",
            "[http \"https://github.com\"]\r\n",
            "\textraHeader = AUTHORIZATION: basic abc123\r\n",
            "[url \"https://tok@github.com/\"]\r\n",
            "\tinsteadOf = https://github.com/\r\n",
            "[init]\r\n",
            "\tdefaultBranch = main\r\n",
        );
        let out = String::from_utf8(prepare_gitconfig_content(raw)).unwrap();
        assert!(out.contains("[user]\n\tname = Alice\n\temail = alice@example.com\n"));
        assert!(out.contains("[init]\n\tdefaultBranch = main\n"));
        assert!(!out.contains("SECRETKEY"));
        assert!(!out.contains("credential"));
        assert!(!out.contains("AUTHORIZATION"));
        assert!(!out.contains("tok@github.com"));
        assert!(prepare_gitconfig_content("").is_empty());
    }

    #[test]
    fn expands_local_env_with_defaults_and_preserves_invalid_keys() {
        let lookup = |k: &str| match k {
            "NPM_TOKEN" => Some("tok_123".to_owned()),
            "EMPTY_VAR" => Some(String::new()),
            "CACHE_DIR" => Some("my-cache".to_owned()),
            "USERPROFILE" => Some("C:\\Users\\alice".to_owned()),
            _ => None,
        };
        let raw = r#"{
            "image": "ubuntu:24.04",
            "containerEnv": {
                "TOKEN": "${localEnv:NPM_TOKEN}",
                "HOST_HOME": "${localEnv:USERPROFILE}",
                "FALLBACK": "${localEnv:MISSING_VAR:default-val}",
                "EMPTY_FALLBACK": "${localEnv:EMPTY_VAR:used-default}",
                "NO_DEFAULT": "${localEnv:MISSING_VAR}",
                "INVALID_KEY": "${localEnv:bad-key:keep}"
            },
            "remoteEnv": {
                "COMBINED": "${containerEnv:TOKEN}:${localEnv:CACHE_DIR:none}"
            },
            "mounts": [
                "source=${localEnv:CACHE_DIR:fallback},target=/cache,type=volume"
            ]
        }"#;
        let cfg = parse_config_with_env(raw, "demo", lookup).unwrap();
        assert_eq!(
            cfg.container_env.get("TOKEN").map(String::as_str),
            Some("tok_123")
        );
        assert_eq!(
            cfg.container_env.get("HOST_HOME").map(String::as_str),
            Some("C:\\Users\\alice")
        );
        assert_eq!(
            cfg.container_env.get("FALLBACK").map(String::as_str),
            Some("default-val")
        );
        assert_eq!(
            cfg.container_env.get("EMPTY_FALLBACK").map(String::as_str),
            Some("used-default")
        );
        assert_eq!(
            cfg.container_env.get("NO_DEFAULT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            cfg.container_env.get("INVALID_KEY").map(String::as_str),
            Some("${localEnv:bad-key:keep}")
        );
        assert_eq!(
            cfg.remote_env.get("COMBINED").map(String::as_str),
            Some("tok_123:my-cache")
        );
        assert_eq!(
            cfg.mounts,
            vec!["source=my-cache,target=/cache,type=volume".to_owned()]
        );
    }

    #[test]
    fn parses_wait_for_stages_and_checks_lifecycle_gating() {
        let default_cfg = parse_config(r#"{"image": "ubuntu:24.04"}"#, "demo").unwrap();
        assert_eq!(default_cfg.wait_for, WaitForStage::UpdateContentCommand);
        assert!(LifecyclePhase::OnCreate.should_wait(default_cfg.wait_for));
        assert!(LifecyclePhase::UpdateContent.should_wait(default_cfg.wait_for));
        assert!(!LifecyclePhase::PostCreate.should_wait(default_cfg.wait_for));
        assert!(!LifecyclePhase::PostStart.should_wait(default_cfg.wait_for));
        assert!(!LifecyclePhase::PostAttach.should_wait(default_cfg.wait_for));

        for (raw_val, expected) in [
            ("initializeCommand", WaitForStage::InitializeCommand),
            ("onCreateCommand", WaitForStage::OnCreateCommand),
            ("updateContentCommand", WaitForStage::UpdateContentCommand),
            ("postCreateCommand", WaitForStage::PostCreateCommand),
            ("postStartCommand", WaitForStage::PostStartCommand),
        ] {
            let json = format!(r#"{{"image":"ubuntu:24.04","waitFor":"{raw_val}"}}"#);
            let cfg = parse_config(&json, "demo").unwrap();
            assert_eq!(cfg.wait_for, expected);
        }
        assert!(LifecyclePhase::PostStart.should_wait(WaitForStage::PostStartCommand));
        assert!(!LifecyclePhase::PostAttach.should_wait(WaitForStage::PostStartCommand));
        assert!(!LifecyclePhase::OnCreate.should_wait(WaitForStage::InitializeCommand));

        let invalid = parse_config(
            r#"{"image": "ubuntu:24.04", "waitFor": "bogusStage"}"#,
            "demo",
        );
        assert!(invalid.is_err());
    }
    #[test]
    fn shutdown_registry_waits_for_last_window_and_clears_none_policy() {
        let mut reg = ShutdownRegistry::default();
        let target = ShutdownTarget::StopContainer("nvsc-demo".to_owned());
        reg.set_policy("nvsc-demo".to_owned(), Some(target.clone()));
        assert_eq!(reg.release_if_unused("nvsc-demo", &["nvsc-demo"]), None);
        assert_eq!(
            reg.release_if_unused("nvsc-demo", &[]),
            Some(target.clone())
        );
        assert_eq!(reg.release_if_unused("nvsc-demo", &[]), None);

        reg.set_policy("nvsc-demo".to_owned(), Some(target));
        reg.set_policy("nvsc-demo".to_owned(), None);
        assert_eq!(reg.release_if_unused("nvsc-demo", &[]), None);
    }

    #[test]
    fn truncate_log_line_preserves_utf8_boundaries() {
        let prefix = "a".repeat(MAX_LOG_LINE_BYTES - 1);
        let input = format!("{prefix}中");
        let truncated = truncate_log_line(&input);
        assert!(truncated.len() <= MAX_LOG_LINE_BYTES);
        assert_eq!(truncated, prefix);
    }

    #[test]
    fn config_id_changes_when_extra_creation_settings_change() {
        let ws = Path::new(r"C:\work\demo");
        let raw = r#"{"image":"ubuntu:24.04","containerEnv":{"TOKEN":"${localEnv:T}"}}"#;
        let id1 = config_id(ws, raw, Some("\0ce=TOKEN=v1"));
        let id2 = config_id(ws, raw, Some("\0ce=TOKEN=v2"));
        assert_ne!(id1, id2);
        assert_eq!(id1.len(), 16);
    }

    #[test]
    fn parse_config_parses_oci_and_local_features_with_normalized_options() {
        let raw = r#"{
            "image": "ubuntu:24.04",
            "features": {
                "ghcr.io/devcontainers/features/node:1": {
                    "version": "20",
                    "node-gyp-dependencies": true,
                    "nvmVersion": "${localEnv:NVM_VER:0.39.7}"
                },
                "ghcr.io/devcontainers/features/git:1": "2.45",
                "./my-local-feature": {}
            }
        }"#;
        let cfg = parse_config_with_env(raw, "demo", |_| None).expect("valid config");
        assert_eq!(cfg.features.len(), 3);
        let node = &cfg.features["ghcr.io/devcontainers/features/node:1"];
        assert_eq!(node.get("VERSION").map(String::as_str), Some("20"));
        assert_eq!(
            node.get("NODE_GYP_DEPENDENCIES").map(String::as_str),
            Some("true")
        );
        assert_eq!(node.get("NVMVERSION").map(String::as_str), Some("0.39.7"));
        let git = &cfg.features["ghcr.io/devcontainers/features/git:1"];
        assert_eq!(git.get("VERSION").map(String::as_str), Some("2.45"));
        assert!(cfg.features["./my-local-feature"].is_empty());
    }

    #[test]
    fn parse_config_rejects_invalid_feature_references() {
        for bad in [
            "../outside",
            "./bad\\path",
            "not-an-oci-ref",
            "ghcr.io/onlyone",
            "ghcr.io/org/feat?foo=bar",
            "-flag/org/feat",
        ] {
            let raw = format!(r#"{{"image":"ubuntu:24.04","features":{{"{bad}":{{}}}}}}"#);
            assert!(
                parse_config(&raw, "demo").is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn parse_www_authenticate_bearer_extracts_fields_and_rejects_http() {
        let ok = parse_www_authenticate_bearer(
            r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:devcontainers/features/node:pull""#,
        )
        .expect("valid bearer");
        assert_eq!(ok.realm, "https://ghcr.io/token");
        assert_eq!(ok.service.as_deref(), Some("ghcr.io"));
        assert_eq!(
            ok.scope.as_deref(),
            Some("repository:devcontainers/features/node:pull")
        );
        assert!(parse_www_authenticate_bearer(
            r#"Bearer realm="http://insecure.example/token",service="x""#
        )
        .is_none());
    }

    #[test]
    fn generate_features_dockerfile_escapes_env_and_restores_user() {
        let mut opts = BTreeMap::new();
        opts.insert("VERSION".to_owned(), "20's".to_owned());
        let df = generate_features_dockerfile(
            "ubuntu:24.04",
            Some("vscode"),
            None,
            Some("vscode"),
            &[("ghcr.io/devcontainers/features/node:1".to_owned(), opts)],
        )
        .expect("dockerfile");
        assert!(df.starts_with("FROM ubuntu:24.04\nUSER root\n"));
        assert!(df.contains("COPY feat_0 /tmp/nvsc-features/feat_0\n"));
        assert!(df.contains("VERSION='20'\\''s'"));
        assert!(df.contains("_REMOTE_USER='vscode'"));
        assert!(df.ends_with("USER vscode\n"));
    }

    fn make_tar_entry(name: &str, typeflag: u8, body: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        let size_oct = format!("{:011o}\0", body.len());
        header[124..136].copy_from_slice(size_oct.as_bytes());
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        let mut out = header.to_vec();
        out.extend_from_slice(body);
        let rem = body.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
        out
    }

    #[test]
    fn extract_feature_tar_safely_extracts_and_rejects_traversal() {
        use std::io::Write as _;
        let tmp_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("nvsc-feat-test-{}", crate::docker::random_token()));
        let mut tar = make_tar_entry("./install.sh", b'0', b"#!/bin/sh\necho ok\n");
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).expect("gz write");
        let gz_bytes = gz.finish().expect("gz finish");

        extract_feature_tar_bytes(&gz_bytes, &tmp_root).expect("extract valid gz tar");
        assert_eq!(
            fs::read_to_string(tmp_root.join("install.sh")).expect("read install.sh"),
            "#!/bin/sh\necho ok\n"
        );

        let mut bad_tar = make_tar_entry("../escape.sh", b'0', b"bad");
        bad_tar.extend_from_slice(&[0u8; 1024]);
        assert!(extract_feature_tar_bytes(&bad_tar, &tmp_root).is_err());

        let mut sym_tar = make_tar_entry("link", b'2', b"");
        sym_tar.extend_from_slice(&[0u8; 1024]);
        assert!(extract_feature_tar_bytes(&sym_tar, &tmp_root).is_err());

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn parse_feature_metadata_extracts_env_caps_extensions_and_installs_after() {
        let raw = r#"{
            "id": "docker-in-docker",
            "installsAfter": ["ghcr.io/devcontainers/features/common-utils"],
            "privileged": true,
            "init": true,
            "capAdd": ["SYS_PTRACE"],
            "securityOpt": ["seccomp=unconfined"],
            "containerEnv": { "MY_FEATURE_MODE": "enabled", "DOCKER_HOST": "tcp://ignored" },
            "customizations": {
                "vscode": {
                    "extensions": ["ms-azuretools.vscode-docker"],
                    "settings": { "docker.showStartPage": false }
                }
            }
        }"#;
        let meta = parse_feature_metadata(raw).expect("valid feature metadata");
        assert_eq!(meta.id.as_deref(), Some("docker-in-docker"));
        assert_eq!(
            meta.installs_after,
            vec!["ghcr.io/devcontainers/features/common-utils"]
        );
        assert!(meta.privileged);
        assert!(meta.init);
        assert_eq!(meta.cap_add, vec!["SYS_PTRACE"]);
        assert_eq!(meta.security_opt, vec!["seccomp=unconfined"]);
        let mode = meta.container_env.get("MY_FEATURE_MODE");
        assert_eq!(mode.map(String::as_str), Some("enabled"));
        assert!(!meta.container_env.contains_key("DOCKER_HOST"));
        assert_eq!(meta.extensions, vec!["ms-azuretools.vscode-docker"]);
        assert_eq!(
            meta.settings.get("docker.showStartPage"),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn order_features_by_installs_after_respects_dependencies_and_breaks_cycles() {
        let mut node_meta = FeatureMetadata {
            id: Some("node".to_owned()),
            ..FeatureMetadata::default()
        };
        node_meta
            .installs_after
            .push("ghcr.io/devcontainers/features/common-utils".to_owned());
        let common_meta = FeatureMetadata {
            id: Some("common-utils".to_owned()),
            ..FeatureMetadata::default()
        };
        let items = vec![
            (
                "ghcr.io/devcontainers/features/node:1".to_owned(),
                node_meta,
            ),
            (
                "ghcr.io/devcontainers/features/common-utils:2".to_owned(),
                common_meta,
            ),
        ];
        assert_eq!(order_features_by_installs_after(&items), vec![1, 0]);
    }

    #[test]
    fn merge_feature_metadata_preserves_user_overrides() {
        let mut cfg = parse_config(
            r#"{
                "image": "ubuntu:24.04",
                "containerEnv": { "FOO": "user-val" },
                "customizations": { "vscode": { "settings": { "a": 1 } } }
            }"#,
            "demo",
        )
        .expect("cfg");
        let mut meta = FeatureMetadata::default();
        meta.container_env
            .insert("FOO".to_owned(), "feat-val".to_owned());
        meta.container_env
            .insert("BAR".to_owned(), "bar-val".to_owned());
        meta.extensions.push("rust-lang.rust-analyzer".to_owned());
        meta.settings.insert("a".to_owned(), Value::from(2));
        meta.settings.insert("b".to_owned(), Value::Bool(true));
        meta.init = true;

        merge_feature_metadata_into_config(&mut cfg, &[meta]);
        assert_eq!(
            cfg.container_env.get("FOO").map(String::as_str),
            Some("user-val")
        );
        assert_eq!(
            cfg.container_env.get("BAR").map(String::as_str),
            Some("bar-val")
        );
        assert!(cfg.init);
        assert!(cfg
            .extensions
            .contains(&"rust-lang.rust-analyzer".to_owned()));
        assert_eq!(cfg.settings.get("a"), Some(&Value::from(1)));
        assert_eq!(cfg.settings.get("b"), Some(&Value::Bool(true)));
    }

    #[test]
    fn extract_compose_service_image_and_generate_override_yaml() {
        let cfg_json = r#"{
            "services": {
                "app": { "image": "node:20", "build": { "context": "." } },
                "worker": { "build": { "context": "." } }
            }
        }"#;
        assert_eq!(
            extract_compose_service_image(cfg_json, "app", "proj").expect("app"),
            ("node:20".to_owned(), true)
        );
        assert_eq!(
            extract_compose_service_image(cfg_json, "worker", "proj").expect("worker"),
            ("proj-worker".to_owned(), true)
        );
        let mut meta = FeatureMetadata {
            init: true,
            ..FeatureMetadata::default()
        };
        meta.cap_add.push("SYS_PTRACE".to_owned());
        let yaml = generate_compose_features_override("app", "nvsc-dev-feat-abc", &[meta])
            .expect("override yaml");
        assert!(yaml.contains("services:\n  app:\n    image: nvsc-dev-feat-abc\n"));
        assert!(yaml.contains("    init: true\n"));
        assert!(yaml.contains("      - SYS_PTRACE\n"));
    }

    #[test]
    fn resolve_docker_registry_auth_matches_exact_url_and_docker_hub() {
        let hub_encoded = encode_base64(b"alice:example");
        let gh_encoded = encode_base64(b"bob:sample");
        let cfg = serde_json::json!({
            "auths": {
                "https://index.docker.io/v1/": { "auth": hub_encoded },
                "ghcr.io": { "auth": gh_encoded }
            },
            "credHelpers": {
                "mycorp.azurecr.io": "acr-env"
            },
            "credsStore": "desktop"
        })
        .to_string();
        assert_eq!(
            resolve_docker_registry_basic_auth_from_config(&cfg, "ghcr.io").as_deref(),
            Some(gh_encoded.as_str())
        );
        assert_eq!(
            resolve_docker_registry_basic_auth_from_config(&cfg, "registry-1.docker.io").as_deref(),
            Some(hub_encoded.as_str())
        );
        assert!(resolve_docker_registry_basic_auth_from_config(&cfg, "unknown.io").is_none());
        assert_eq!(
            resolve_docker_cred_helper_name(&cfg, "mycorp.azurecr.io").as_deref(),
            Some("acr-env")
        );
        assert_eq!(
            resolve_docker_cred_helper_name(&cfg, "other.registry.io").as_deref(),
            Some("desktop")
        );
        assert_eq!(encode_base64(b"abc"), "YWJj");
    }

    #[test]
    fn trusted_token_realm_allows_same_host_and_known_auth_hosts_only() {
        let allowed = [
            ("ghcr.io", "https://ghcr.io/token"),
            ("registry-1.docker.io", "https://auth.docker.io/token"),
            ("registry.gitlab.com", "https://gitlab.com/jwt/auth"),
            (
                "corp.example.com:5000",
                "https://auth.corp.example.com/token",
            ),
        ];
        for (reg, realm) in allowed {
            assert!(is_trusted_token_realm(reg, realm), "{reg} -> {realm}");
        }
        let denied = [
            ("ghcr.io", "https://evil.example.com/token"),
            ("myreg.azurecr.io", "https://other.azurecr.io/oauth2/token"),
            ("myreg.azurecr.io", "https://azurecr.io/oauth2/token"),
        ];
        for (reg, realm) in denied {
            assert!(!is_trusted_token_realm(reg, realm), "{reg} -> {realm}");
        }
    }

    #[test]
    fn expands_container_workspace_basename_and_run_args_local_env() {
        let raw = r#"{
            "image": "ubuntu:24.04",
            "workspaceFolder": "/workspaces/custom-app",
            "containerEnv": {
                "APP_NAME": "${containerWorkspaceFolderBasename}",
                "LOCAL_NAME": "${localWorkspaceFolderBasename}"
            },
            "runArgs": ["--hostname", "${localEnv:DEV_HOST:devbox}"]
        }"#;
        let cfg = parse_config_with_env(raw, "host-repo", |key| {
            (key == "DEV_HOST").then(|| "my-node".to_owned())
        })
        .expect("parse");
        assert_eq!(
            cfg.container_env.get("APP_NAME").map(String::as_str),
            Some("custom-app")
        );
        assert_eq!(
            cfg.container_env.get("LOCAL_NAME").map(String::as_str),
            Some("host-repo")
        );
        assert_eq!(cfg.run_args, vec!["--hostname", "my-node"]);
    }

    #[test]
    fn ntfs_bind_mount_advisory_detects_windows_local_drives_only() {
        let advised = [
            (r"C:\Users\dev\repo", "C:"),
            (r"D:\work\app", "D:"),
            ("c:/projects/demo", "C:"),
            (r"\\?\C:\Users\dev\repo", "C:"),
            (r"\\?\d:\work\app", "D:"),
            ("C:", "C:"),
        ];
        for (raw, drive) in advised {
            let msg = ntfs_bind_mount_advisory(Path::new(raw))
                .unwrap_or_else(|| panic!("expected advisory for {raw}"));
            assert!(msg.contains(drive), "missing drive {drive} in {msg}");
            assert!(msg.contains("WSL"), "missing WSL guidance in {msg}");
        }

        let excluded = [
            "",
            r"\\wsl$\Ubuntu\home\user\repo",
            r"\\wsl.localhost\Ubuntu-24.04\home\user\repo",
            r"\\?\UNC\wsl$\Ubuntu\home\user\repo",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\user\repo",
            "//wsl$/Ubuntu/home/user/repo",
            "/home/user/repo",
            "/mnt/c/Users/dev/repo",
            r"\\server\share\repo",
            r"relative\path",
            "foo:bar",
        ];
        for raw in excluded {
            assert_eq!(
                ntfs_bind_mount_advisory(Path::new(raw)),
                None,
                "unexpected advisory for {raw}"
            );
        }
    }
}
