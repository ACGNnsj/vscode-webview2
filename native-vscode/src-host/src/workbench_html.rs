use std::io::{Error, ErrorKind, Result};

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

/// Default Open VSX Registry gallery endpoints used when the vendor product
/// configuration does not specify an extension gallery.
pub const OPEN_VSX_SERVICE_URL: &str = "https://open-vsx.org/vscode/gallery";
pub const OPEN_VSX_ITEM_URL: &str = "https://open-vsx.org/vscode/item";
pub const OPEN_VSX_RESOURCE_URL_TEMPLATE: &str =
    "https://open-vsx.org/vscode/unpkg/{publisher}/{name}/{version}/{path}";
pub const OPEN_VSX_EXTENSION_URL_TEMPLATE: &str =
    "https://open-vsx.org/vscode/gallery/{publisher}/{name}/latest";
pub const OPEN_VSX_TRUSTED_DOMAIN: &str = "https://open-vsx.org";

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|value| {
        let trimmed = value.trim();
        trimmed == "1"
            || trimmed.eq_ignore_ascii_case("true")
            || trimmed.eq_ignore_ascii_case("yes")
    })
}

fn default_open_vsx_gallery() -> serde_json::Value {
    serde_json::json!({
        "serviceUrl": OPEN_VSX_SERVICE_URL,
        "itemUrl": OPEN_VSX_ITEM_URL,
        "resourceUrlTemplate": OPEN_VSX_RESOURCE_URL_TEMPLATE,
        "extensionUrlTemplate": OPEN_VSX_EXTENSION_URL_TEMPLATE,
    })
}

/// Resolve the Workbench `extensionsGallery` configuration.
///
/// When `local_only` is true (`VSCODE_GALLERY_LOCAL=1`), the loopback `/gallery`
/// router serves offline `.prepare/*.vsix` entries. Otherwise a configured
/// `product["extensionsGallery"]` with a non-empty `serviceUrl` is preserved,
/// and missing OSS gallery config falls back to Open VSX Registry.
pub fn gallery_config_with_mode(
    product: &serde_json::Value,
    authority: &str,
    local_only: bool,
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
    let has_service_url = gallery
        .get("serviceUrl")
        .and_then(|value| value.as_str())
        .is_some_and(|value| !value.trim().is_empty());
    if has_service_url {
        return gallery;
    }
    let mut defaults = default_open_vsx_gallery();
    if let (Some(target), Some(existing)) = (defaults.as_object_mut(), gallery.as_object()) {
        for (key, value) in existing {
            if !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty()) {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    defaults
}

fn gallery_config(product: &serde_json::Value, authority: &str) -> serde_json::Value {
    gallery_config_with_mode(product, authority, env_flag_enabled("VSCODE_GALLERY_LOCAL"))
}

fn is_open_vsx_url(url: &str) -> bool {
    url == OPEN_VSX_TRUSTED_DOMAIN
        || url
            .strip_prefix(OPEN_VSX_TRUSTED_DOMAIN)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn merge_trusted_domains(
    product_config: &mut serde_json::Value,
    source: Option<&serde_json::Value>,
    include_open_vsx: bool,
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
    if include_open_vsx {
        push_unique(OPEN_VSX_TRUSTED_DOMAIN);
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
        let gallery = gallery_config(product, authority);
        let uses_open_vsx = gallery
            .get("serviceUrl")
            .and_then(|value| value.as_str())
            .is_some_and(is_open_vsx_url);
        product_config["extensionsGallery"] = gallery;
        merge_trusted_domains(
            product_config,
            product.get("linkProtectionTrustedDomains"),
            uses_open_vsx,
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
}
