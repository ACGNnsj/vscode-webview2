#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/workbench_html.rs"]
mod workbench_html;

#[test]
fn rewrites_only_workbench_configuration() {
    let html = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;callback&quot;:&quot;http://localhost:8012/callback&quot;,&quot;label&quot;:&quot;A&amp;B&quot;}"></div><a href="http://localhost:8012/">unchanged</a>"#;
    let result = workbench_html::rewrite(html, "localhost:8012", "localhost:8015").unwrap();
    assert!(result.contains("&quot;remoteAuthority&quot;:&quot;localhost:8015&quot;"));
    assert!(result.contains("http://localhost:8015/callback"));
    assert!(result.contains("A&amp;B"));
    let product = serde_json::json!({
        "extensionsGallery": {"serviceUrl":"https://registry.example/gallery","resourceUrlTemplate":"https://registry.example/{path}"},
        "extensionEnabledApiProposals": {"ms-toolsai.jupyter":["notebookKernelSource"]}
    });
    let configured = workbench_html::rewrite_with_product(
        html,
        "localhost:8012",
        "localhost:8015",
        Some(&product),
    )
    .unwrap();
    let settings = configured
        .split("data-settings=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(
        settings["productConfiguration"]["extensionsGallery"],
        serde_json::json!({"serviceUrl":"http://localhost:8015/gallery","resourceUrlTemplate":"https://registry.example/{path}"})
    );
    assert_eq!(
        settings["productConfiguration"]["extensionEnabledApiProposals"]["ms-toolsai.jupyter"],
        serde_json::json!(["notebookKernelSource"])
    );
    // The About dialog names this product, not the embedded OSS build.
    assert_eq!(
        settings["productConfiguration"]["nameLong"],
        "Native VS Code"
    );
    assert_eq!(
        settings["productConfiguration"]["nameShort"],
        "Native VS Code"
    );
    assert_eq!(
        settings["productConfiguration"]["reportIssueUrl"],
        "https://github.com/ACGNnsj/vscode-webview2/issues"
    );
    let configured = workbench_html::rewrite_native(
        html,
        "localhost:8012",
        "localhost:8015",
        None,
        Some(std::path::Path::new("D:/Native Workspace")),
    )
    .unwrap();
    assert!(configured.contains("/d:/Native Workspace"));
    assert!(configured.contains("&quot;window.menuBarVisibility&quot;:&quot;visible&quot;"));
    assert!(configured.contains("&quot;chat.disableAIFeatures&quot;:true"));
    assert!(configured.contains("&quot;scheme&quot;:&quot;vscode-remote&quot;"));
    let native_settings = configured
        .split("data-settings=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    let native_settings: serde_json::Value = serde_json::from_str(&native_settings).unwrap();
    assert_eq!(
        native_settings["configurationDefaults"]["workbench.editorLargeFileConfirmation"],
        serde_json::json!(64)
    );
    let script = concat!(
        "function vI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));",
        "async onDidChangeLocalProfiles(e){for(let t of e.removed){let i=this.remoteUserDataProfilesService?.profiles.find(n=>n.id===t.id);i&&await this.remoteUserDataProfilesService?.removeProfile(i)}}",
        "return sg(n)&&(i=n.value*dc.MB),{size:i??t}"
    );
    let native = workbench_html::rewrite_native_bundle(script).unwrap();
    assert!(native.contains("globalThis.__nativeWorkspaceProvider(new s(a,i),vI)"));
    assert!(native.contains("return (sg(n)||this.resource?.scheme===se.vscodeRemote)&&(i=(n.value??64)*dc.MB),{size:i??t}"));
    assert!(!native.contains("n.defaultValue"));
    assert!(workbench_html::rewrite_native_bundle(&format!(
        "{script}return sg(n)&&(i=n.value*dc.MB),{{size:i??t}}"
    ))
    .is_err());
    assert!(workbench_html::rewrite_native_bundle(
        "e.registerProvider(se.vscodeRemote,n.add(new s(a,i)))"
    )
    .is_err());
    assert!(workbench_html::rewrite_native_bundle("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_bundle("function vI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));e.registerProvider(se.vscodeRemote,n.add(new s(a,i)))").is_err());
    assert!(
        workbench_html::rewrite_native_bundle(&format!("function vI(s,o={{}}){{}};{script}"))
            .is_err()
    );
    assert!(result.contains(r#"<a href="http://localhost:8012/">unchanged</a>"#));
    assert!(workbench_html::rewrite("<html></html>", "localhost:8012", "localhost:8015").is_err());
}

#[test]
fn merges_the_server_proposed_api_allowlist() {
    let html = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;productConfiguration&quot;:{&quot;extensionEnabledApiProposals&quot;:{&quot;vscode.vscode-test-web-fs&quot;:[&quot;fileSearchProvider&quot;]}}}"></div>"#;
    let product = serde_json::json!({"extensionEnabledApiProposals":{"ms-toolsai.jupyter":["notebookKernelSource"]}});
    let configured = workbench_html::rewrite_with_product(
        html,
        "localhost:8012",
        "localhost:8015",
        Some(&product),
    )
    .unwrap();
    let raw = configured.split("data-settings=").nth(1).unwrap();
    let raw = raw.split('"').nth(1).unwrap();
    let raw = raw.replace("&quot;", "\"").replace("&amp;", "&");
    let settings: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let proposals = &settings["productConfiguration"]["extensionEnabledApiProposals"];
    assert_eq!(
        proposals["vscode.vscode-test-web-fs"],
        serde_json::json!(["fileSearchProvider"])
    );
    assert_eq!(
        proposals["ms-toolsai.jupyter"],
        serde_json::json!(["notebookKernelSource"])
    );
}

#[test]
fn mirrors_new_local_profiles_to_the_host() {
    let script = concat!(
        "function vI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));",
        "async onDidChangeLocalProfiles(e){for(let t of e.removed){let i=this.remoteUserDataProfilesService?.profiles.find(n=>n.id===t.id);i&&await this.remoteUserDataProfilesService?.removeProfile(i)}}",
        "return sg(n)&&(i=n.value*dc.MB),{size:i??t}"
    );
    let native = workbench_html::rewrite_native_bundle(script).unwrap();
    assert!(native.contains("for(let t of e.added)"));
    assert!(native.contains("createProfile(t.id,t.name"));
    assert!(native.contains("for(let t of e.removed)"));
}

#[test]
fn uses_native_connection_token_when_vsda_is_unavailable() {
    let seam = "async sign(o){try{return await this.signValue(o)}catch{}return o}";
    let native = workbench_html::rewrite_native_sign(seam).unwrap();
    assert!(native.contains("return globalThis.__nativeConnectionToken??o"));
    assert!(workbench_html::rewrite_native_sign("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_sign(&seam.repeat(2)).is_err());
}

#[test]
fn rewrites_only_the_pinned_native_save_dialog() {
    let seam = "async showSaveDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showSaveDialogSimplified(e,o);";
    let native = workbench_html::rewrite_native_save_dialog(seam).unwrap();
    assert!(native.contains("if(globalThis.__nativeSaveFile)"));
    assert!(native.contains("return a?L.revive(a):void 0"));
    assert!(
        native.find("if(globalThis.__nativeSaveFile)").unwrap()
            < native.find("if(this.shouldUseSimplified(e))").unwrap(),
        "Save As must reach the native dialog before the browser fallback"
    );
    assert!(workbench_html::rewrite_native_save_dialog("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_save_dialog(&seam.repeat(2)).is_err());
}

#[test]
fn rewrites_only_the_pinned_native_file_dialog() {
    let seam = "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();";
    let native = workbench_html::rewrite_native_file_dialog(seam).unwrap();
    assert!(native.contains("if(o.canSelectFiles&&globalThis.__nativeOpenFiles)"));
    assert!(native.contains("return a?.map(L.revive)"));
    assert!(native.contains("let t=this.getFilePickerWindow();"));
    assert!(
        native
            .find("if(o.canSelectFiles&&globalThis.__nativeOpenFiles)")
            .unwrap()
            < native.find("if(this.shouldUseSimplified(e))").unwrap(),
        "Show Local uses the remote schema and must reach the native branch first"
    );
    assert!(workbench_html::rewrite_native_file_dialog("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_file_dialog(&seam.repeat(2)).is_err());
}

#[test]
fn rewrites_only_the_pinned_native_folder_pick() {
    let seam = "pickResource(o){return this.getSimpleFileDialog().showOpenDialog(o)}";
    let native = workbench_html::rewrite_native_folder_pick(seam).unwrap();
    assert!(native
        .contains("if(o?.canSelectFolders&&!o.canSelectFiles&&globalThis.__nativeOpenFolder)"));
    assert!(native.contains("then(a=>a?[L.revive(a)]:void 0)"));
    assert!(workbench_html::rewrite_native_folder_pick("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_folder_pick(&seam.repeat(2)).is_err());
}

#[test]
fn rewrites_only_the_pinned_native_save_pick() {
    let seam = "async pickFileToSave(o,e){let t=this.getFileSystemSchema({defaultUri:o,availableFileSystems:e}),i=this.getPickFileToSaveDialogOptions(o,e);if(this.shouldUseSimplified(t))return super.pickFileToSaveSimplified(t,i);";
    let native = workbench_html::rewrite_native_save_pick(seam).unwrap();
    assert!(native
        .contains("if(globalThis.__nativeSaveFile){let a=await globalThis.__nativeSaveFile(i)"));
    assert!(native.contains("return a?L.revive(a):void 0"));
    assert!(native.contains("return super.pickFileToSaveSimplified(t,i);"));
    assert!(
        native.find("if(globalThis.__nativeSaveFile)").unwrap()
            < native.find("if(this.shouldUseSimplified(t))").unwrap(),
        "the native branch must run before the simplified picker"
    );
    assert!(workbench_html::rewrite_native_save_pick("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_save_pick(&seam.repeat(2)).is_err());
}

#[test]
fn rewrites_only_the_pinned_native_open_file() {
    let seam = "async pickFileAndOpen(o){let e=this.getFileSystemSchema(o);";
    let native = workbench_html::rewrite_native_open_file(seam).unwrap();
    assert!(native.contains("if(globalThis.__nativeOpenFiles)"));
    assert!(native.contains("const t=L.revive(a[0])"));
    assert!(native.contains(
        "await this.openerService.open(t,{fromUserGesture:!0,editorOptions:{pinned:!0}})"
    ));
    assert!(workbench_html::rewrite_native_open_file("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_open_file(&seam.repeat(2)).is_err());
}

#[test]
fn routes_profile_copy_to_the_remote_extension_service() {
    let seam = "copyExtensions(e,t){if(this.extensionManagementServerService.remoteExtensionManagementServer)throw new Error(\"Not Supported\");";
    let native = workbench_html::rewrite_native_profile_copy(seam).unwrap();
    assert!(native.contains(
        "if(this.extensionManagementServerService.remoteExtensionManagementServer)return this.extensionManagementServerService.remoteExtensionManagementServer.extensionManagementService.copyExtensions(e,t);"
    ));
    assert!(!native.contains("throw new Error(\"Not Supported\")"));
    assert!(workbench_html::rewrite_native_profile_copy("unrecognized build").is_err());
    assert!(workbench_html::rewrite_native_profile_copy(&seam.repeat(2)).is_err());
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn rewrites_real_v1_151_native_bundle() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    // A stale vendor would keep this test green against an old upstream, so the
    // payload must match the pin before any seam is exercised.
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../runtime-manifest.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let server: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(vendor.join("vscode-server/product.json")).unwrap(),
    )
    .unwrap();
    let web: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(vendor.join("vscode-web/package.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        server["version"], manifest["upstream"]["version"],
        "vendor server version must match runtime-manifest.json"
    );
    assert_eq!(
        server["commit"], manifest["upstream"]["commit"],
        "vendor server commit must match runtime-manifest.json"
    );
    assert_eq!(
        web["version"], manifest["upstream"]["version"],
        "vendor web version must match runtime-manifest.json"
    );
    let path = vendor.join("vscode-web/out/vs/workbench/workbench.web.main.internal.js");
    let script = std::fs::read_to_string(path).unwrap();
    let native = workbench_html::rewrite_native_bundle(&script).unwrap();
    let native = workbench_html::rewrite_native_profile_copy(&native).unwrap();
    assert!(native.contains(
        "remoteExtensionManagementServer.extensionManagementService.copyExtensions(e,t)"
    ));
    let native = workbench_html::rewrite_native_sign(&native).unwrap();
    assert!(native.contains("return globalThis.__nativeConnectionToken??o"));
    assert_eq!(
        native
            .matches("globalThis.__nativeWorkspaceProvider(new s(a,i),vI)")
            .count(),
        1
    );
    assert!(native
        .contains("(sg(n)||this.resource?.scheme===se.vscodeRemote)&&(i=(n.value??64)*dc.MB)"));
    let native = workbench_html::rewrite_native_file_dialog(&native).unwrap();
    assert!(native.contains("return a?.map(L.revive)"));
    let native = workbench_html::rewrite_native_open_file(&native).unwrap();
    assert!(native.contains(
        "if(globalThis.__nativeOpenFiles){const a=await globalThis.__nativeOpenFiles(!1)"
    ));
}

#[test]
fn injects_the_secret_storage_provider_before_create() {
    let html = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;productConfiguration&quot;:{}}"></div><script>create(window.document.body, { ...config });</script>"#;
    let out = workbench_html::rewrite_native(html, "localhost:8012", "localhost:8015", None, None)
        .unwrap();
    assert!(out.contains(
        "globalThis.__nativeSecretStorageProvider&&(config.secretStorageProvider=globalThis.__nativeSecretStorageProvider);create(window.document.body, {"
    ));
    // A renamed bootstrap leaves the page usable, just without native secrets.
    let plain = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;productConfiguration&quot;:{}}"></div>"#;
    let out = workbench_html::rewrite_native(plain, "localhost:8012", "localhost:8015", None, None)
        .unwrap();
    assert!(!out.contains("secretStorageProvider"));
}
