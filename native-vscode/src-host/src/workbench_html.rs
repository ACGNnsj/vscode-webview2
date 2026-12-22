use std::io::{Error, ErrorKind, Result};

/// The web Workbench has no server-backed workspace provider; the native host
/// injects one so workspace folders are served through the bridge.
pub fn rewrite_native_workspace_provider(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd Workbench seam; reverify when updating VS Code.
    let seam = "e.registerProvider(se.vscodeRemote,n.add(new s(a,i)))";
    if script.matches(seam).count() != 1 || script.matches("function vI(s,o={}){").count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench provider seam",
        ));
    }
    // A vendor bundle that never saw the source patches still satisfies the
    // seam check, but would silently lose the native dialogs, profiles and
    // signer. The marker comes from 0004-native-sign.patch.
    if !script.contains("__nativeConnectionToken") {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "vendor Workbench is not patched; run native-vscode/scripts/build-native.cjs",
        ));
    }
    Ok(script.replacen(
        seam,
        "e.registerProvider(se.vscodeRemote,n.add(globalThis.__nativeWorkspaceProvider(new s(a,i),vI)))",
        1,
    ))
}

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

/// The local gallery serves this host, so the vendor gallery config
/// loses any upstream serviceUrl in favor of the loopback router.
fn gallery_config(product: &serde_json::Value, authority: &str) -> serde_json::Value {
    let mut gallery = product["extensionsGallery"].clone();
    if gallery.is_object() {
        gallery["serviceUrl"] = serde_json::json!(format!("http://{authority}/gallery"));
    } else {
        gallery = serde_json::json!({ "serviceUrl": format!("http://{authority}/gallery") });
    }
    gallery
}

pub fn rewrite_native(
    html: &str,
    upstream: &str,
    authority: &str,
    product: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
) -> Result<String> {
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
    configure(&mut config, authority, product, workspace, None);
    let escaped = serde_json::to_string(&config)?
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let rebuilt = format!("{}{escaped}{}", &html[..start], &html[start + raw.len()..]);
    Ok(inject_secret_provider(rebuilt))
}

/// Configuration overrides shared by the proxied Workbench page and the one
/// the Rust host renders itself.
pub fn configure(
    config: &mut serde_json::Value,
    authority: &str,
    product: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
    workspace_uri: Option<&str>,
) {
    config["remoteAuthority"] = authority.into();
    if let Some(product) = product {
        let product_config = &mut config["productConfiguration"];
        product_config["extensionsGallery"] = gallery_config(product, authority);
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
    if let Some(workspace_uri) = workspace_uri {
        // A multi-root window opens the workspace file itself; the folders
        // come from the file, not from a single folder URI.
        config["workspaceUri"] = serde_json::json!({
            "scheme": "vscode-remote",
            "authority": authority,
            "path": workspace_uri,
        });
    } else if let Some(workspace) = workspace {
        let path = workspace.to_string_lossy().replace(char::from(92), "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        let path = if path.as_bytes().get(1) == Some(&b':') {
            format!("/{}{}", path[..1].to_lowercase(), &path[1..])
        } else {
            path.to_owned()
        };
        config["folderUri"] =
            serde_json::json!({"scheme":"vscode-remote","authority":authority,"path":path});
    }
    if workspace.is_some() {
        config["configurationDefaults"]["window.menuBarVisibility"] = "visible".into();
        config["configurationDefaults"]["chat.disableAIFeatures"] = true.into();
        config["configurationDefaults"]["workbench.editorLargeFileConfirmation"] = 64.into();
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
