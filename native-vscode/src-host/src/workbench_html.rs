use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

// Only the pinned Workbench template is supported; do not rewrite arbitrary HTML.
pub fn rewrite(html: &str, upstream: &str, authority: &str) -> Result<String> {
    rewrite_with_product(html, upstream, authority, None)
}

pub fn rewrite_with_product(
    html: &str,
    upstream: &str,
    authority: &str,
    product: Option<&serde_json::Value>,
) -> Result<String> {
    rewrite_native(html, upstream, authority, product, None)
}

/// Environment variable overriding the Open VSX registry base URL.
pub const OPEN_VSX_URL_ENV: &str = "NATIVE_VSCODE_OPENVSX_URL";
/// User `settings.json` key overriding the Open VSX registry base URL.
pub const OPEN_VSX_SETTINGS_KEY: &str = "nativeVscode.openVsxUrl";
/// Default Open VSX Registry base URL.
pub const OPEN_VSX_BASE_URL: &str = "https://open-vsx.org";

/// Default Open VSX Registry gallery endpoints used when the vendor product
/// configuration does not specify an extension gallery.
pub const OPEN_VSX_SERVICE_URL: &str = "https://open-vsx.org/vscode/gallery";
pub const OPEN_VSX_ITEM_URL: &str = "https://open-vsx.org/vscode/item";
pub const OPEN_VSX_RESOURCE_URL_TEMPLATE: &str =
    "https://open-vsx.org/vscode/unpkg/{publisher}/{name}/{version}/{path}";
pub const OPEN_VSX_EXTENSION_URL_TEMPLATE: &str =
    "https://open-vsx.org/vscode/gallery/{publisher}/{name}/latest";
pub const OPEN_VSX_TRUSTED_DOMAIN: &str = "https://open-vsx.org";

/// Resolved Open VSX registry endpoints and trusted origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenVsxConfig {
    pub base_url: String,
    pub trusted_origin: String,
    pub service_url: String,
    pub item_url: String,
    pub resource_url_template: String,
    pub extension_url_template: String,
    pub is_custom: bool,
}

impl Default for OpenVsxConfig {
    fn default() -> Self {
        Self {
            base_url: OPEN_VSX_BASE_URL.to_owned(),
            trusted_origin: OPEN_VSX_TRUSTED_DOMAIN.to_owned(),
            service_url: OPEN_VSX_SERVICE_URL.to_owned(),
            item_url: OPEN_VSX_ITEM_URL.to_owned(),
            resource_url_template: OPEN_VSX_RESOURCE_URL_TEMPLATE.to_owned(),
            extension_url_template: OPEN_VSX_EXTENSION_URL_TEMPLATE.to_owned(),
            is_custom: false,
        }
    }
}

impl OpenVsxConfig {
    /// Parse and strictly validate a custom Open VSX registry base URL.
    pub fn from_base_url(raw: &str) -> std::result::Result<Self, String> {
        let (base_url, trusted_origin) = validate_open_vsx_url(raw)?;
        Ok(Self {
            service_url: format!("{base_url}/vscode/gallery"),
            item_url: format!("{base_url}/vscode/item"),
            resource_url_template: format!(
                "{base_url}/vscode/unpkg/{{publisher}}/{{name}}/{{version}}/{{path}}"
            ),
            extension_url_template: format!(
                "{base_url}/vscode/gallery/{{publisher}}/{{name}}/latest"
            ),
            base_url,
            trusted_origin,
            is_custom: true,
        })
    }

    /// Resolve the active Open VSX configuration from env var, `settings.json`,
    /// or the default `https://open-vsx.org`.
    pub fn resolve(data_root: Option<&Path>) -> Self {
        let env_override = std::env::var(OPEN_VSX_URL_ENV).ok();
        resolve_open_vsx_config(env_override.as_deref(), data_root)
    }

    /// Serialize this configuration as the Workbench `extensionsGallery` object.
    pub fn to_gallery_json(&self) -> serde_json::Value {
        serde_json::json!({
            "serviceUrl": self.service_url,
            "itemUrl": self.item_url,
            "resourceUrlTemplate": self.resource_url_template,
            "extensionUrlTemplate": self.extension_url_template,
        })
    }

    /// Whether `url` matches this registry's trusted origin.
    pub fn is_trusted_url(&self, url: &str) -> bool {
        is_same_origin_url(url, &self.trusted_origin)
    }
}

/// Validate a custom Open VSX base URL.
///
/// Allows `https://<host>[:port][path]` or loopback
/// `http://127.0.0.1[:port][path]`, `http://localhost[:port][path]`,
/// `http://[::1][:port][path]`. Trailing slashes are stripped.
pub fn validate_open_vsx_url(raw: &str) -> std::result::Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Open VSX URL is empty".to_owned());
    }
    if trimmed.chars().any(|ch| {
        ch.is_control() || ch.is_whitespace() || ['"', '\'', '<', '>', '\\', '?', '#'].contains(&ch)
    }) {
        return Err("Open VSX URL contains disallowed characters".to_owned());
    }
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return Err("Open VSX URL must use https:// or loopback http:// scheme".to_owned());
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(format!("disallowed Open VSX URL scheme: {scheme}:"));
    }
    let (authority_raw, path_raw) = match rest.split_once('/') {
        Some((authority, path)) => (authority, path),
        None => (rest, ""),
    };
    if authority_raw.is_empty() || authority_raw.contains('@') {
        return Err("Open VSX URL has an invalid authority".to_owned());
    }
    let (host, port) = parse_authority(authority_raw)?;
    let is_loopback = host == "127.0.0.1" || host == "localhost" || host == "[::1]";
    if scheme == "http" && !is_loopback {
        return Err("non-loopback http:// Open VSX URLs are not allowed".to_owned());
    }
    let authority = match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    let trusted_origin = format!("{scheme}://{authority}");
    let trimmed_path = path_raw.trim_end_matches('/');
    let base_url = if trimmed_path.is_empty() {
        trusted_origin.clone()
    } else {
        format!("{trusted_origin}/{trimmed_path}")
    };
    Ok((base_url, trusted_origin))
}

fn parse_authority(authority: &str) -> std::result::Result<(String, Option<u16>), String> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ip, tail)) = after_open.split_once(']') else {
            return Err("unclosed IPv6 host in Open VSX URL".to_owned());
        };
        if ip.is_empty()
            || !ip
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err("invalid IPv6 host in Open VSX URL".to_owned());
        }
        let port = if tail.is_empty() {
            None
        } else if let Some(port_raw) = tail.strip_prefix(':') {
            Some(parse_port(port_raw)?)
        } else {
            return Err("invalid authority suffix in Open VSX URL".to_owned());
        };
        return Ok((format!("[{}]", ip.to_ascii_lowercase()), port));
    }
    let (host_raw, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(parse_port(p)?)),
        None => (authority, None),
    };
    let host = host_raw.to_ascii_lowercase();
    let valid_host = !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.starts_with('-')
        && !host.ends_with('-')
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !valid_host {
        return Err("invalid host in Open VSX URL".to_owned());
    }
    Ok((host, port))
}

fn parse_port(raw: &str) -> std::result::Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid port in Open VSX URL".to_owned());
    }
    let port = raw
        .parse::<u16>()
        .map_err(|_| "port out of range in Open VSX URL".to_owned())?;
    if port == 0 {
        return Err("port must be greater than zero in Open VSX URL".to_owned());
    }
    Ok(port)
}

/// Read the default profile `settings.json` (preferring
/// `<data_root>/rust-host/profiles/default/settings.json`, falling back to
/// `<data_root>/User/settings.json`) with JSONC comment/trailing-comma
/// stripping, returning `None` if missing or unparseable.
pub(crate) fn read_user_settings_json(data_root: &Path) -> Option<serde_json::Value> {
    let candidates = [
        data_root
            .join("rust-host")
            .join("profiles")
            .join("default")
            .join("settings.json"),
        data_root.join("User").join("settings.json"),
    ];
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let stripped = crate::devcontainer::strip_jsonc(&raw);
        if let Some(parsed) = serde_json::from_str::<serde_json::Value>(&stripped)
            .ok()
            .or_else(|| serde_json::from_str::<serde_json::Value>(&raw).ok())
        {
            return Some(parsed);
        }
    }
    None
}

fn data_root_from_env() -> Option<PathBuf> {
    std::env::var_os("VSCODE_DATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Pure priority resolver: `env_override` > `<data_root>/User/settings.json`
/// (`nativeVscode.openVsxUrl`) > default `https://open-vsx.org`.
pub fn resolve_open_vsx_config(
    env_override: Option<&str>,
    data_root: Option<&Path>,
) -> OpenVsxConfig {
    if let Some(raw) = env_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return match OpenVsxConfig::from_base_url(raw) {
            Ok(config) => config,
            Err(reason) => {
                crate::host_log!(
                    "WARN",
                    "ignoring invalid {OPEN_VSX_URL_ENV}: {reason}; \
                     falling back to {OPEN_VSX_BASE_URL}"
                );
                OpenVsxConfig::default()
            }
        };
    }
    if let Some(raw) = data_root
        .and_then(read_user_settings_json)
        .and_then(|settings| {
            settings
                .get(OPEN_VSX_SETTINGS_KEY)
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .filter(|value| !value.trim().is_empty())
    {
        return match OpenVsxConfig::from_base_url(&raw) {
            Ok(config) => config,
            Err(reason) => {
                crate::host_log!(
                    "WARN",
                    "ignoring invalid {OPEN_VSX_SETTINGS_KEY}: {reason}; \
                     falling back to {OPEN_VSX_BASE_URL}"
                );
                OpenVsxConfig::default()
            }
        };
    }
    OpenVsxConfig::default()
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        let trimmed = value.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

/// Resolve the Workbench `extensionsGallery` configuration using an explicit
/// `OpenVsxConfig`.
///
/// Precedence:
/// 1. `local_only` (`VSCODE_GALLERY_LOCAL=1`) -> loopback `/gallery`
/// 2. Custom `open_vsx` override (env var or `settings.json`)
/// 3. Non-empty `product["extensionsGallery"].serviceUrl`
/// 4. Default Open VSX Registry endpoints (merging non-empty extra fields from
///    `product["extensionsGallery"]`).
pub fn gallery_config_with_mode_and_open_vsx(
    product: &serde_json::Value,
    authority: &str,
    local_only: bool,
    open_vsx: &OpenVsxConfig,
) -> serde_json::Value {
    let mut gallery = product["extensionsGallery"].clone();
    if local_only {
        let local_url = format!("http://{authority}/gallery");
        if gallery.is_object() {
            gallery["serviceUrl"] = serde_json::json!(local_url);
        } else {
            gallery = serde_json::json!({ "serviceUrl": local_url });
        }
        return gallery;
    }
    if open_vsx.is_custom {
        return open_vsx.to_gallery_json();
    }
    let has_service_url = gallery
        .get("serviceUrl")
        .and_then(|value| value.as_str())
        .is_some_and(|value| !value.trim().is_empty());
    if has_service_url {
        return gallery;
    }
    let mut defaults = open_vsx.to_gallery_json();
    if let (Some(target), Some(existing)) = (defaults.as_object_mut(), gallery.as_object()) {
        for (key, value) in existing {
            if !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty()) {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    defaults
}

/// Resolve the Workbench `extensionsGallery` configuration.
///
/// When `local_only` is true (`VSCODE_GALLERY_LOCAL=1`), the loopback `/gallery`
/// router serves offline `.prepare/*.vsix` entries. Otherwise a custom Open VSX
/// mirror (`NATIVE_VSCODE_OPENVSX_URL` / `nativeVscode.openVsxUrl`) overrides
/// `product["extensionsGallery"]`, and missing OSS gallery config falls back to
/// Open VSX Registry.
pub fn gallery_config_with_mode(
    product: &serde_json::Value,
    authority: &str,
    local_only: bool,
) -> serde_json::Value {
    let open_vsx = OpenVsxConfig::resolve(data_root_from_env().as_deref());
    gallery_config_with_mode_and_open_vsx(product, authority, local_only, &open_vsx)
}

fn is_same_origin_url(url: &str, origin: &str) -> bool {
    url == origin
        || url
            .strip_prefix(origin)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_open_vsx_url(url: &str) -> bool {
    is_same_origin_url(url, OPEN_VSX_TRUSTED_DOMAIN)
}

fn merge_trusted_domains(
    product_config: &mut serde_json::Value,
    source: Option<&serde_json::Value>,
    trusted_gallery_origin: Option<&str>,
) {
    let mut domains: Vec<String> = product_config
        .get("linkProtectionTrustedDomains")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut push_unique = |domain: &str| {
        if !domain.is_empty() && !domains.iter().any(|existing| existing == domain) {
            domains.push(domain.to_owned());
        }
    };
    if let Some(items) = source.and_then(|value| value.as_array()) {
        for item in items {
            if let Some(domain) = item.as_str() {
                push_unique(domain);
            }
        }
    }
    if let Some(origin) = trusted_gallery_origin {
        push_unique(origin);
    }
    if !domains.is_empty() {
        product_config["linkProtectionTrustedDomains"] = serde_json::json!(domains);
    }
}

pub fn rewrite_native(
    html: &str,
    upstream: &str,
    authority: &str,
    product: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
) -> Result<String> {
    let folder = workspace.map(uri_path);
    let invalid = || {
        Error::new(
            ErrorKind::InvalidData,
            "missing or invalid Workbench configuration",
        )
    };
    let id = "id=\"vscode-workbench-web-configuration\"";
    let attr = "data-settings=\"";
    let after_id = html.find(id).ok_or_else(invalid)? + id.len();
    let tag = html[after_id..].split_once('>').ok_or_else(invalid)?.0;
    let start = after_id + tag.find(attr).ok_or_else(invalid)? + attr.len();
    let raw = html[start..].split_once('"').ok_or_else(invalid)?.0;
    let decoded = raw
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let mut config: serde_json::Value =
        serde_json::from_str(&decoded.replace(upstream, authority))?;
    config.as_object_mut().ok_or_else(invalid)?;
    configure(
        &mut config,
        authority,
        product,
        folder.as_deref(),
        None,
        None,
    );
    let escaped = serde_json::to_string(&config)?
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let rebuilt = format!("{}{escaped}{}", &html[..start], &html[start + raw.len()..]);
    Ok(inject_secret_provider(rebuilt))
}

/// A remote backend (currently WSL) that takes over the Workbench's remote
/// connection while the page keeps this host's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteOverride {
    /// Loopback proxy authority the Workbench connects to (`localhost:<port>`).
    pub authority: String,
    pub signing_key: String,
    /// Status bar label for the remote connection (transport-agnostic).
    pub label: String,
    /// Status bar tooltip for the remote connection.
    pub tooltip: String,
    /// Linux folder opened in the remote window.
    pub folder: Option<String>,
    /// Linux `.code-workspace` file opened in the remote window.
    pub workspace: Option<String>,
}

/// Configuration overrides shared by the proxied Workbench page and the one
/// the Rust host renders itself.
pub fn configure(
    config: &mut serde_json::Value,
    authority: &str,
    product: Option<&serde_json::Value>,
    folder_uri: Option<&str>,
    workspace_uri: Option<&str>,
    remote: Option<&RemoteOverride>,
) {
    let open_vsx = OpenVsxConfig::resolve(data_root_from_env().as_deref());
    configure_with_open_vsx(
        config,
        authority,
        product,
        folder_uri,
        workspace_uri,
        remote,
        &open_vsx,
    );
}

/// Same as [`configure`], but takes an explicit resolved [`OpenVsxConfig`].
pub fn configure_with_open_vsx(
    config: &mut serde_json::Value,
    authority: &str,
    product: Option<&serde_json::Value>,
    folder_uri: Option<&str>,
    workspace_uri: Option<&str>,
    remote: Option<&RemoteOverride>,
    open_vsx: &OpenVsxConfig,
) {
    config["remoteAuthority"] = remote
        .map_or(authority, |remote| remote.authority.as_str())
        .into();
    if let Some(remote) = remote {
        config["connectionToken"] = remote.signing_key.as_str().into();
        config["windowIndicator"] = serde_json::json!({
            "label": remote.label,
            "tooltip": remote.tooltip,
        });
    }
    if let Some(product) = product {
        let product_config = &mut config["productConfiguration"];
        let gallery = gallery_config_with_mode_and_open_vsx(
            product,
            authority,
            env_flag_enabled("VSCODE_GALLERY_LOCAL"),
            open_vsx,
        );
        let trusted_origin = gallery
            .get("serviceUrl")
            .and_then(|value| value.as_str())
            .and_then(|service_url| {
                if open_vsx.is_trusted_url(service_url) {
                    Some(open_vsx.trusted_origin.as_str())
                } else if is_open_vsx_url(service_url) {
                    Some(OPEN_VSX_TRUSTED_DOMAIN)
                } else {
                    None
                }
            });
        product_config["extensionsGallery"] = gallery;
        merge_trusted_domains(
            product_config,
            product.get("linkProtectionTrustedDomains"),
            trusted_origin,
        );
        // The About dialog and window titles should name this product, not the
        // upstream OSS build it embeds. Version stays the upstream VS Code one,
        // which extensions use for compatibility.
        product_config["nameShort"] = serde_json::json!("Native VS Code");
        product_config["nameLong"] = serde_json::json!("Native VS Code");
        product_config["reportIssueUrl"] =
            serde_json::json!("https://github.com/ACGNnsj/vscode-webview2/issues");
        product_config["licenseUrl"] =
            serde_json::json!("https://github.com/ACGNnsj/vscode-webview2/blob/master/LICENSE");
        // The upstream server hands the web client a minimal product configuration
        // without extensionEnabledApiProposals, so extensions that rely on proposed
        // APIs (Jupyter, Python) get their proposals nulled and fail to activate.
        // Merge the server's own allowlist into the client's list.
        if !product_config["extensionEnabledApiProposals"].is_object() {
            product_config["extensionEnabledApiProposals"] = serde_json::json!({});
        }
        if let Some(source) = product["extensionEnabledApiProposals"].as_object() {
            if let Some(target) = product_config["extensionEnabledApiProposals"].as_object_mut() {
                for (id, list) in source {
                    target.entry(id.clone()).or_insert_with(|| list.clone());
                }
            }
        }
    }
    if let Some(remote) = remote {
        if let Some(workspace) = &remote.workspace {
            config["workspaceUri"] = serde_json::json!({
                "scheme": "vscode-remote",
                "authority": remote.authority,
                "path": workspace,
            });
        } else if let Some(folder) = &remote.folder {
            // The remote folder is already a Linux path: no drive-letter
            // normalization, and the authority is the proxy, not this host.
            config["folderUri"] = serde_json::json!({
                "scheme": "vscode-remote",
                "authority": remote.authority,
                "path": folder,
            });
        }
    } else if let Some(workspace_uri) = workspace_uri {
        // A multi-root window opens the workspace file itself; the folders
        // come from the file, not from a single folder URI.
        config["workspaceUri"] = serde_json::json!({
            "scheme": "vscode-remote",
            "authority": authority,
            "path": workspace_uri,
        });
    } else if let Some(folder_uri) = folder_uri {
        config["folderUri"] = serde_json::json!({
            "scheme": "vscode-remote",
            "authority": authority,
            "path": folder_uri,
        });
    }
    if folder_uri.is_some() || workspace_uri.is_some() || remote.is_some() {
        config["configurationDefaults"]["window.menuBarVisibility"] = "visible".into();
        config["configurationDefaults"]["chat.disableAIFeatures"] = true.into();
        config["configurationDefaults"]["workbench.editorLargeFileConfirmation"] = 64.into();
    }
}

/// The Workbench's URI path form of a host path: forward slashes, a lowercase
/// drive letter and the leading slash (`/d:/Work`).
pub fn uri_path(path: &std::path::Path) -> String {
    let path = path.to_string_lossy().replace(char::from(92), "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    if path.as_bytes().get(1) == Some(&b':') {
        format!("/{}{}", path[..1].to_lowercase(), &path[1..])
    } else {
        path.to_owned()
    }
}

/// The web client reads the provider after parsing the settings JSON. If a
/// future bootstrap renames the call, secrets fall back to in-memory storage
/// instead of blocking startup.
fn inject_secret_provider(html: String) -> String {
    let anchor = "create(window.document.body, {";
    if html.matches(anchor).count() == 1 {
        html.replacen(
            anchor,
            "globalThis.__nativeSecretStorageProvider&&(config.secretStorageProvider=globalThis.__nativeSecretStorageProvider);create(window.document.body, {",
            1,
        )
    } else {
        html
    }
}

/// The bootstrap snippet that swaps a remote page's `payload` query value
/// for the authority-substituted one before the Workbench reads
/// `window.location.search`. Remote payloads carry the
/// `launch::REMOTE_PAYLOAD_AUTHORITY` placeholder because the proxy port
/// does not exist yet at window-construction time; the server validates and
/// rewrites the payload and hands the result here.
///
/// Only the `payload` pair is spliced into the raw query string: going
/// through `URLSearchParams.set` would re-serialize the whole query as
/// `application/x-www-form-urlencoded` and turn the folder paths' `%20`
/// into `+`, which the Rust side decodes literally.
pub fn remote_payload_bootstrap(payload: &str) -> String {
    // The literal sits inside an inline <script>: escape `<` so a profile
    // value containing `</script>` cannot close the element and inject HTML.
    // Inside a JS string literal `\u003c` still evaluates to `<`.
    let literal = serde_json::to_string(payload)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c");
    format!(
        "<script>(function(){{var s=location.search.slice(1);\
if(!/(^|&)payload=/.test(s)){{return;}}\
var v=encodeURIComponent({literal});\
var parts=s.split(\"&\").map(function(p){{return p.split(\"=\")[0]===\"payload\"?\"payload=\"+v:p;}});\
history.replaceState(history.state,\"\",location.pathname+\"?\"+parts.join(\"&\")+location.hash);\
}})();</script>\n"
    )
}

/// Rewrite the bootstrap module the Workbench page inlines: point it at the
/// local Workbench bundle and inject the native providers.
pub fn rewrite_native_main(main: &str, base_url: &str) -> String {
    let main = main.replacen(
        "./workbench.api",
        &format!("{base_url}/out/vs/workbench/workbench.web.main.internal.js"),
        1,
    );
    inject_secret_provider(main)
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_payload_bootstrap_escapes_script_closing_sequences() {
        let snippet = super::remote_payload_bootstrap(r#"[["profile","x</script><img>"]]"#);
        // Only the real closing tag of the injected script may appear.
        assert_eq!(snippet.matches("</script>").count(), 1);
        assert!(snippet.contains(r"\u003c/script>"));
        assert!(snippet.contains(r"\u003cimg>"));
    }

    #[test]
    fn gallery_config_defaults_to_open_vsx_and_supports_local_mode() {
        let empty = serde_json::json!({});
        let open_vsx = super::gallery_config_with_mode(&empty, "localhost:8015", false);
        assert_eq!(open_vsx["serviceUrl"], super::OPEN_VSX_SERVICE_URL);
        assert_eq!(open_vsx["itemUrl"], super::OPEN_VSX_ITEM_URL);
        assert_eq!(
            open_vsx["resourceUrlTemplate"],
            super::OPEN_VSX_RESOURCE_URL_TEMPLATE
        );
        assert_eq!(
            open_vsx["extensionUrlTemplate"],
            super::OPEN_VSX_EXTENSION_URL_TEMPLATE
        );

        let local = super::gallery_config_with_mode(&empty, "localhost:8015", true);
        assert_eq!(
            local,
            serde_json::json!({"serviceUrl": "http://localhost:8015/gallery"})
        );

        let custom = serde_json::json!({
            "extensionsGallery": {
                "serviceUrl": "https://registry.example/gallery",
                "resourceUrlTemplate": "https://registry.example/{path}"
            }
        });
        let kept = super::gallery_config_with_mode(&custom, "localhost:8015", false);
        assert_eq!(kept["serviceUrl"], "https://registry.example/gallery");
        assert_eq!(
            kept["resourceUrlTemplate"],
            "https://registry.example/{path}"
        );

        let forced_local = super::gallery_config_with_mode(&custom, "localhost:8015", true);
        assert_eq!(forced_local["serviceUrl"], "http://localhost:8015/gallery");
        assert_eq!(
            forced_local["resourceUrlTemplate"],
            "https://registry.example/{path}"
        );

        assert!(super::is_open_vsx_url(
            "https://open-vsx.org/vscode/gallery"
        ));
        assert!(!super::is_open_vsx_url(
            "https://open-vsx.org.evil.example/vscode/gallery"
        ));
    }

    #[test]
    fn open_vsx_url_validation_accepts_https_and_loopback_http() {
        let https = super::OpenVsxConfig::from_base_url("HTTPS://Mirror.Example.COM/open-vsx///")
            .expect("https mirror");
        assert_eq!(https.base_url, "https://mirror.example.com/open-vsx");
        assert_eq!(https.trusted_origin, "https://mirror.example.com");
        assert_eq!(
            https.service_url,
            "https://mirror.example.com/open-vsx/vscode/gallery"
        );
        assert_eq!(
            https.item_url,
            "https://mirror.example.com/open-vsx/vscode/item"
        );
        assert_eq!(
            https.resource_url_template,
            "https://mirror.example.com/open-vsx/vscode/unpkg/{publisher}/{name}/{version}/{path}"
        );
        assert_eq!(
            https.extension_url_template,
            "https://mirror.example.com/open-vsx/vscode/gallery/{publisher}/{name}/latest"
        );
        assert!(https.is_custom);
        assert!(https.is_trusted_url(&https.service_url));
        assert!(!https.is_trusted_url("https://mirror.example.com.evil.test/vscode/gallery"));

        for raw in [
            "http://127.0.0.1:8080/mirror/",
            "http://localhost:9000/",
            "http://[::1]:8123/registry",
            "http://LOCALHOST",
        ] {
            let cfg = super::OpenVsxConfig::from_base_url(raw).expect("loopback http mirror");
            assert!(cfg.base_url.starts_with("http://"));
            assert!(!cfg.base_url.ends_with('/'));
            assert!(cfg.is_custom);
        }
    }

    #[test]
    fn open_vsx_url_validation_rejects_invalid_and_non_loopback_http() {
        for bad in [
            "",
            "   ",
            "javascript:alert(1)",
            "file:///C:/vsx",
            "ftp://open-vsx.org",
            "http://open-vsx.org",
            "http://mirror.example.com:8080",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "https://",
            "https://user:pass@mirror.example.com",
            "https://mirror.example.com:0",
            "https://mirror.example.com:99999",
            "https://mirror.example.com?foo=bar",
            "https://mirror.example.com#frag",
            "not-a-url",
        ] {
            assert!(
                super::OpenVsxConfig::from_base_url(bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn open_vsx_priority_order_and_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "workbench-html-openvsx-test-{}",
            std::process::id()
        ));
        let user_dir = dir.join("User");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(
            user_dir.join("settings.json"),
            concat!(
                "{\n",
                "  // JSONC comment\n",
                "  \"nativeVscode.openVsxUrl\": \"https://settings.example.com/vsx/\",\n",
                "}\n",
            ),
        )
        .unwrap();

        let from_default = super::resolve_open_vsx_config(None, None);
        assert_eq!(from_default, super::OpenVsxConfig::default());
        assert!(!from_default.is_custom);

        let from_settings = super::resolve_open_vsx_config(None, Some(&dir));
        assert_eq!(from_settings.base_url, "https://settings.example.com/vsx");
        assert!(from_settings.is_custom);

        let from_env = super::resolve_open_vsx_config(Some("https://env.example.com/"), Some(&dir));
        assert_eq!(from_env.base_url, "https://env.example.com");
        assert!(from_env.is_custom);

        let invalid_env_fallback =
            super::resolve_open_vsx_config(Some("http://evil.example.com"), Some(&dir));
        assert_eq!(invalid_env_fallback, super::OpenVsxConfig::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn configure_injects_custom_mirror_and_trusted_origin() {
        let mirror = super::OpenVsxConfig::from_base_url("https://mirror.example.com:8443/ovsx/")
            .expect("custom mirror");
        let product = serde_json::json!({
            "extensionsGallery": {
                "serviceUrl": "https://open-vsx.org/vscode/gallery"
            },
            "linkProtectionTrustedDomains": ["https://existing.example.com"]
        });
        let mut config = serde_json::json!({ "productConfiguration": {} });
        super::configure_with_open_vsx(
            &mut config,
            "localhost:8015",
            Some(&product),
            None,
            None,
            None,
            &mirror,
        );
        let gallery = &config["productConfiguration"]["extensionsGallery"];
        assert_eq!(
            gallery["serviceUrl"],
            "https://mirror.example.com:8443/ovsx/vscode/gallery"
        );
        assert_eq!(
            gallery["itemUrl"],
            "https://mirror.example.com:8443/ovsx/vscode/item"
        );
        let trusted = config["productConfiguration"]["linkProtectionTrustedDomains"]
            .as_array()
            .unwrap();
        assert!(trusted.contains(&serde_json::json!("https://existing.example.com")));
        assert!(trusted.contains(&serde_json::json!("https://mirror.example.com:8443")));

        let local =
            super::gallery_config_with_mode_and_open_vsx(&product, "localhost:8015", true, &mirror);
        assert_eq!(local["serviceUrl"], "http://localhost:8015/gallery");
    }
}
