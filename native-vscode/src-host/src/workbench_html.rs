use std::io::{Error, ErrorKind, Result};

pub fn rewrite_native_sign(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd OSS signing fallback; reverify when updating VS Code.
    let seam = "async sign(o){try{return await this.signValue(o)}catch{}return o}";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench signing seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "async sign(o){try{return await this.signValue(o)}catch{}return globalThis.__nativeConnectionToken??o}",
        1,
    ))
}

/// The OSS payload ships no `vsda`, so the Workbench signer's lazy loader always
/// fails; `sign` and `createNewMessage` already catch that and fall back to the
/// native token. Make it fail without fetching the two missing assets, which
/// otherwise leave a 404 for each in the console on every cold start.
pub fn rewrite_native_vsda(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd vsda loader seam; reverify when updating VS Code.
    let seam = "async vsda(){let e=new yk,[t]=await Promise.all([";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench vsda seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "async vsda(){throw new Error(\"vsda is not part of the native payload\");let e=new yk,[t]=await Promise.all([",
        1,
    ))
}

/// The bundled Copilot extension reads its CLI plugin inventory from an agent
/// host this payload does not have. It throws, warns and retries three times
/// before settling on an empty list, so answer the same empty list up front.
pub fn rewrite_native_copilot_plugins(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd Copilot plugin-discovery seam; reverify when updating VS Code.
    let seam = "if(!this._agentHostService.listPluginInstallations)throw new Error(d(17987,null));";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench Copilot plugin seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "if(!this._agentHostService.listPluginInstallations)return [];",
        1,
    ))
}

pub fn rewrite_native_file_dialog(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd file-dialog seam; reverify when updating VS Code.
    let seam = "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench file-dialog seam",
        ));
    }
    Ok(script.replacen(seam, "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(o.canSelectFolders&&!o.canSelectFiles&&globalThis.__nativeOpenFolder){let a=await globalThis.__nativeOpenFolder(o);return a?[L.revive(a)]:void 0}if(o.canSelectFiles&&globalThis.__nativeOpenFiles){let a=await globalThis.__nativeOpenFiles(o);return a?.map(L.revive)}if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();", 1))
}

/// File > Open Folder goes through `pickResource`, not `showOpenDialog`, so
/// the native folder picker needs its own branch on that seam.
pub fn rewrite_native_folder_pick(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd folder-pick seam; reverify when updating VS Code.
    let seam = "pickResource(o){return this.getSimpleFileDialog().showOpenDialog(o)}";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench folder-pick seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "pickResource(o){if(o?.canSelectFolders&&!o.canSelectFiles&&globalThis.__nativeOpenFolder)return globalThis.__nativeOpenFolder(o).then(a=>a?[L.revive(a)]:void 0);return this.getSimpleFileDialog().showOpenDialog(o)}",
        1,
    ))
}
pub fn rewrite_native_save_dialog(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd save-dialog seam; reverify when updating VS Code.
    let seam = "async showSaveDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showSaveDialogSimplified(e,o);";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench save-dialog seam",
        ));
    }
    Ok(script.replacen(seam, "async showSaveDialog(o){let e=this.getFileSystemSchema(o);if(globalThis.__nativeSaveFile){let a=await globalThis.__nativeSaveFile(o);return a?L.revive(a):void 0}if(this.shouldUseSimplified(e))return super.showSaveDialogSimplified(e,o);", 1))
}

/// Editor Save As calls `pickFileToSave`, not `showSaveDialog`, so the native
/// dialog needs its own branch there too.
pub fn rewrite_native_save_pick(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd save-pick seam; reverify when updating VS Code.
    let seam = "async pickFileToSave(o,e){let t=this.getFileSystemSchema({defaultUri:o,availableFileSystems:e}),i=this.getPickFileToSaveDialogOptions(o,e);if(this.shouldUseSimplified(t))return super.pickFileToSaveSimplified(t,i);";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench save-pick seam",
        ));
    }
    Ok(script.replacen(seam, "async pickFileToSave(o,e){let t=this.getFileSystemSchema({defaultUri:o,availableFileSystems:e}),i=this.getPickFileToSaveDialogOptions(o,e);if(globalThis.__nativeSaveFile){let a=await globalThis.__nativeSaveFile(i);return a?L.revive(a):void 0}if(this.shouldUseSimplified(t))return super.pickFileToSaveSimplified(t,i);", 1))
}

pub fn rewrite_native_open_file(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd open-file seam; reverify when updating VS Code.
    let seam = "async pickFileAndOpen(o){let e=this.getFileSystemSchema(o);";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench open-file seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "async pickFileAndOpen(o){if(globalThis.__nativeOpenFiles){const a=await globalThis.__nativeOpenFiles(!1);if(a?.length){const t=L.revive(a[0]);this.addFileToRecentlyOpened(t);await this.openerService.open(t,{fromUserGesture:!0,editorOptions:{pinned:!0}})}return}let e=this.getFileSystemSchema(o);",
        1,
    ))
}

pub fn rewrite_native_bundle(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd Workbench seam; reverify when updating VS Code.
    let seam = "e.registerProvider(se.vscodeRemote,n.add(new s(a,i)))";
    if script.matches(seam).count() != 1 || script.matches("function vI(s,o={}){").count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench provider seam",
        ));
    }
    let profiles = "async onDidChangeLocalProfiles(e){for(let t of e.removed)";
    if script.matches(profiles).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench profile seam",
        ));
    }
    let large_file = "return sg(n)&&(i=n.value*dc.MB),{size:i??t}";
    if script.matches(large_file).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench large-file seam",
        ));
    }
    let script = script.replacen(seam, "e.registerProvider(se.vscodeRemote,n.add(globalThis.__nativeWorkspaceProvider(new s(a,i),vI)))", 1);
    let script = script.replacen(profiles, "async onDidChangeLocalProfiles(e){for(let t of e.added){this.remoteUserDataProfilesService&&!this.remoteUserDataProfilesService.profiles.some(i=>i.id===t.id)&&await this.remoteUserDataProfilesService.createProfile(t.id,t.name,{transient:t.isTransient,useDefaultFlags:t.useDefaultFlags})}for(let t of e.removed)", 1);
    Ok(script.replacen(
        large_file,
        "return (sg(n)||this.resource?.scheme===se.vscodeRemote)&&(i=(n.value??64)*dc.MB),{size:i??t}",
        1,
    ))
}

/// In the web Workbench the common extension service refuses to copy extensions
/// whenever a remote server exists, which makes Save Current Profile As throw
/// 'Not Supported' and silently roll the new profile back. Route the copy to the
/// remote server, which forwards it to the host's profile extension index.
pub fn rewrite_native_profile_copy(script: &str) -> Result<String> {
    // ponytail: pinned 5333c1dd Workbench profile-copy seam; reverify when updating VS Code.
    let seam = "copyExtensions(e,t){if(this.extensionManagementServerService.remoteExtensionManagementServer)throw new Error(\"Not Supported\");";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench profile-copy seam",
        ));
    }
    Ok(script.replacen(
        seam,
        "copyExtensions(e,t){if(this.extensionManagementServerService.remoteExtensionManagementServer)return this.extensionManagementServerService.remoteExtensionManagementServer.extensionManagementService.copyExtensions(e,t);",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vsda_loader_fails_before_it_fetches_the_missing_assets() {
        // The payload has no vsda; the signer already falls back on failure, so
        // the rewrite only needs to fail before the two fetches.
        let seam = "async vsda(){let e=new yk,[t]=await Promise.all([";
        let script = format!("prefix {seam}rest()}};suffix");
        let out = rewrite_native_vsda(&script).unwrap();
        assert!(out.contains("async vsda(){throw new Error("));
        assert!(out.contains("rest()};suffix"));
        assert!(!out.contains(seam));
    }

    #[test]
    fn copilot_plugin_discovery_answers_an_empty_inventory() {
        // No agent host exists in this payload, so the extension must not warn
        // and retry three times before settling on the same empty list.
        let seam =
            "if(!this._agentHostService.listPluginInstallations)throw new Error(d(17987,null));";
        let script = format!("prefix {seam} suffix");
        let out = rewrite_native_copilot_plugins(&script).unwrap();
        assert!(out.contains("if(!this._agentHostService.listPluginInstallations)return [];"));
        assert!(!out.contains("throw new Error(d(17987,null))"));
    }

    #[test]
    fn file_dialog_routes_folders_to_the_native_picker() {
        // ponytail: the seam is pinned; upstream changes fail loudly in rewrite.
        let seam = "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();";
        let script = format!("prefix {seam} suffix");
        let out = rewrite_native_file_dialog(&script).unwrap();
        assert!(out.contains("canSelectFiles&&globalThis.__nativeOpenFiles"));
        assert!(out.contains("a?.map(L.revive)"));
    }

    #[test]
    fn folder_pick_routes_folders_to_the_native_picker() {
        // ponytail: the seam is pinned; upstream changes fail loudly in rewrite.
        let seam = "pickResource(o){return this.getSimpleFileDialog().showOpenDialog(o)}";
        let script = format!("prefix {seam} suffix");
        let out = rewrite_native_folder_pick(&script).unwrap();
        assert!(
            out.contains("o?.canSelectFolders&&!o.canSelectFiles&&globalThis.__nativeOpenFolder")
        );
        assert!(out.contains("then(a=>a?[L.revive(a)]:void 0)"));
    }
}
