#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
use native_vscode_host::{data_root, devcontainer};
#[path = "../src/host_log.rs"]
mod host_log;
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
        serde_json::json!({"serviceUrl":"https://registry.example/gallery","resourceUrlTemplate":"https://registry.example/{path}"})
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
    // Property names survive minification, so they prove each source patch landed.
    for marker in [
        "__nativeConnectionToken",
        "__nativeSaveFile",
        "__nativeOpenFiles",
        "__nativeOpenFolder",
        "__nativeWorkspaceProvider",
        "vsda is not part of the native payload",
        "remoteExtensionManagementServer.extensionManagementService.copyExtensions(",
        "createProfile(",
    ] {
        assert!(
            script.contains(marker),
            "patched bundle is missing {marker}"
        );
    }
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

#[test]
fn a_remote_override_owns_the_remote_connection() {
    let remote = workbench_html::RemoteOverride {
        authority: "localhost:4321".into(),
        signing_key: "token-1".into(),
        label: "$(remote) WSL: Ubuntu-26.04".into(),
        tooltip: "Editing in WSL: Ubuntu-26.04".into(),
        folder: Some("/home/me/app".into()),
        workspace: None,
    };
    let mut config = serde_json::json!({});
    workbench_html::configure(
        &mut config,
        "localhost:1234",
        None,
        Some("/d:/local"),
        None,
        Some(&remote),
    );
    assert_eq!(config["remoteAuthority"], "localhost:4321");
    assert_eq!(config["connectionToken"], "token-1");
    assert_eq!(config["folderUri"]["authority"], "localhost:4321");
    assert_eq!(config["folderUri"]["path"], "/home/me/app");
    assert_eq!(
        config["windowIndicator"]["label"],
        "$(remote) WSL: Ubuntu-26.04"
    );
    // The local Windows workspace must not leak into a remote window.
    assert!(config.get("workspaceUri").is_none());
    assert_ne!(config["folderUri"]["path"], "/d:/local");
}

#[test]
fn a_remote_workspace_override_owns_the_remote_connection() {
    let remote = workbench_html::RemoteOverride {
        authority: "localhost:4321".into(),
        signing_key: "token-1".into(),
        label: "$(remote) WSL: Ubuntu-26.04".into(),
        tooltip: "Editing in WSL: Ubuntu-26.04".into(),
        folder: None,
        workspace: Some("/home/me/app.code-workspace".into()),
    };
    let mut config = serde_json::json!({});
    workbench_html::configure(
        &mut config,
        "localhost:1234",
        None,
        Some("/d:/local"),
        None,
        Some(&remote),
    );
    assert_eq!(config["remoteAuthority"], "localhost:4321");
    assert_eq!(config["connectionToken"], "token-1");
    assert_eq!(config["workspaceUri"]["authority"], "localhost:4321");
    assert_eq!(
        config["workspaceUri"]["path"],
        "/home/me/app.code-workspace"
    );
    assert!(config.get("folderUri").is_none());
}

#[test]
fn defaults_missing_extensions_gallery_to_open_vsx() {
    let html = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;productConfiguration&quot;:{}}"></div>"#;
    let product = serde_json::json!({"version": "1.151.1"});
    let configured = workbench_html::rewrite_with_product(
        html,
        "localhost:8012",
        "localhost:8015",
        Some(&product),
    )
    .unwrap();
    let raw = configured
        .split("data-settings=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    let settings: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let gallery = &settings["productConfiguration"]["extensionsGallery"];
    assert_eq!(gallery["serviceUrl"], workbench_html::OPEN_VSX_SERVICE_URL);
    assert_eq!(gallery["itemUrl"], workbench_html::OPEN_VSX_ITEM_URL);
    assert_eq!(
        gallery["resourceUrlTemplate"],
        workbench_html::OPEN_VSX_RESOURCE_URL_TEMPLATE
    );
    assert_eq!(
        gallery["extensionUrlTemplate"],
        workbench_html::OPEN_VSX_EXTENSION_URL_TEMPLATE
    );
    assert_eq!(
        settings["productConfiguration"]["linkProtectionTrustedDomains"],
        serde_json::json!([workbench_html::OPEN_VSX_TRUSTED_DOMAIN])
    );
}
