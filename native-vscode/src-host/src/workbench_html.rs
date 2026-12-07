use std::io::{Error, ErrorKind, Result};

pub fn rewrite_native_sign(script: &str) -> Result<String> {
    // ponytail: pinned 661626d0 OSS signing fallback; reverify when updating VS Code.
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

pub fn rewrite_native_file_dialog(script: &str) -> Result<String> {
    // ponytail: pinned 661626d0 file-dialog seam; reverify when updating VS Code.
    let seam = "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();";
    if script.matches(seam).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench file-dialog seam",
        ));
    }
    Ok(script.replacen(seam, "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(o.canSelectFiles&&globalThis.__nativeOpenFiles){let a=await globalThis.__nativeOpenFiles(o.canSelectMany??!1);return a?.map(L.revive)}if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();", 1))
}

pub fn rewrite_native_save_dialog(script: &str) -> Result<String> {
    // ponytail: pinned 661626d0 save-dialog seam; reverify when updating VS Code.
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
    // ponytail: pinned 661626d0 save-pick seam; reverify when updating VS Code.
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
    // ponytail: pinned 661626d0 open-file seam; reverify when updating VS Code.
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
    // ponytail: pinned 661626d0 Workbench seam; reverify this match when updating VS Code.
    let seam = "e.registerProvider(ae.vscodeRemote,n.add(new s(a,i)))";
    if script.matches(seam).count() != 1 || script.matches("function bw(s,o={}){").count() != 1 {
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
    let large_file = "return Ib(n)&&(i=n.value*$a.MB),{size:i??t}";
    if script.matches(large_file).count() != 1 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unsupported native Workbench large-file seam",
        ));
    }
    let script = script.replacen(seam, "e.registerProvider(ae.vscodeRemote,n.add(globalThis.__nativeWorkspaceProvider(new s(a,i),bw)))", 1);
    let script = script.replacen(profiles, "async onDidChangeLocalProfiles(e){for(let t of e.added){this.remoteUserDataProfilesService&&!this.remoteUserDataProfilesService.profiles.some(i=>i.id===t.id)&&await this.remoteUserDataProfilesService.createProfile(t.id,t.name,{transient:t.isTransient,useDefaultFlags:t.useDefaultFlags})}for(let t of e.removed)", 1);
    Ok(script.replacen(
        large_file,
        "return (Ib(n)||this.resource?.scheme===ae.vscodeRemote)&&(i=(n.value??64)*$a.MB),{size:i??t}",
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
    config
        .as_object_mut()
        .ok_or_else(invalid)?
        .insert("remoteAuthority".into(), authority.into());
    if let Some(product) = product {
        let product_config = &mut config["productConfiguration"];
        product_config["extensionsGallery"] = product["extensionsGallery"].clone();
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
    if let Some(workspace) = workspace {
        let path = workspace.to_string_lossy().replace(char::from(92), "/");
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        let path = if path.as_bytes().get(1) == Some(&b':') {
            format!("/{}{}", path[..1].to_lowercase(), &path[1..])
        } else {
            path.to_owned()
        };
        config["folderUri"] =
            serde_json::json!({"scheme":"vscode-remote","authority":authority,"path":path});
        config["configurationDefaults"]["window.menuBarVisibility"] = "visible".into();
        config["configurationDefaults"]["chat.disableAIFeatures"] = true.into();
        config["configurationDefaults"]["workbench.editorLargeFileConfirmation"] = 64.into();
    }
    let escaped = serde_json::to_string(&config)?
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Ok(format!(
        "{}{escaped}{}",
        &html[..start],
        &html[start + raw.len()..]
    ))
}
