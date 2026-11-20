#[path = "../src/workbench_html.rs"]
mod workbench_html;

#[test]
fn rewrites_only_workbench_configuration() {
    let html = r#"<div id="vscode-workbench-web-configuration" data-settings="{&quot;callback&quot;:&quot;http://localhost:8012/callback&quot;,&quot;label&quot;:&quot;A&amp;B&quot;}"></div><a href="http://localhost:8012/">unchanged</a>"#;
    let result = workbench_html::rewrite(html, "localhost:8012", "localhost:8015").unwrap();
    assert!(result.contains("&quot;remoteAuthority&quot;:&quot;localhost:8015&quot;"));
    assert!(result.contains("http://localhost:8015/callback"));
    assert!(result.contains("A&amp;B"));
    let gallery = serde_json::json!({"serviceUrl":"https://registry.example/gallery","resourceUrlTemplate":"https://registry.example/{path}"});
    let configured = workbench_html::rewrite_with_gallery(
        html,
        "localhost:8012",
        "localhost:8015",
        Some(&gallery),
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
        gallery
    );
    assert!(result.contains(r#"<a href="http://localhost:8012/">unchanged</a>"#));
    assert!(workbench_html::rewrite("<html></html>", "localhost:8012", "localhost:8015").is_err());
}
