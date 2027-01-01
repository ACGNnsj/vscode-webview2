use std::{
    collections::HashMap,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
};

/// Read-only trees the Rust host serves without the Node helper server.
pub struct Assets<'a> {
    /// The built web Workbench (`vendor/vscode-web`).
    pub web_root: &'a Path,
    /// The pinned vscode-test-web checkout whose views drive the page shell.
    pub reference: &'a Path,
}

impl Assets<'_> {
    /// The URL prefix every Workbench asset lives under.
    pub const BASE: &'static str = "/static/build";
}

#[derive(Clone)]
struct CachedPageTemplates {
    template: String,
    main: String,
}

static CANONICAL_ROOTS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
static PAGE_TEMPLATES: OnceLock<Mutex<HashMap<PathBuf, CachedPageTemplates>>> = OnceLock::new();

fn canonical_roots() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    CANONICAL_ROOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn page_templates_cache() -> &'static Mutex<HashMap<PathBuf, CachedPageTemplates>> {
    PAGE_TEMPLATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dev_no_cache() -> bool {
    std::env::var("VSCODE_DEV_NO_CACHE").is_ok_and(|value| value == "1")
}

/// Canonicalize a static root once per process and cache the result.
pub fn cached_canonical_root(root: &Path) -> Option<PathBuf> {
    if let Some(cached) = canonical_roots()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(root)
        .cloned()
    {
        return Some(cached);
    }
    let canonical = root.canonicalize().ok()?;
    let mut cache = canonical_roots()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !cache.contains_key(root) && cache.len() >= 16 {
        cache.clear();
    }
    cache.insert(root.to_path_buf(), canonical.clone());
    Some(canonical)
}

/// Return the cached canonical root without touching the filesystem.
pub fn lookup_cached_root(root: &Path) -> Option<PathBuf> {
    canonical_roots()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(root)
        .cloned()
}

/// Pure lexical normalization for `/static/build/...`.
/// Rejects traversal (`..`, `.`), empty segments, NUL bytes, backslashes,
/// drive prefixes and encoded separators without touching the filesystem.
fn lexical_relative_path(path: &str) -> Option<PathBuf> {
    let rest = path.strip_prefix(Assets::BASE)?.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let decoded = crate::workbench_http::percent_decode(rest)?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    let mut relative = PathBuf::new();
    for segment in decoded.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        let bytes = segment.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return None;
        }
        relative.push(segment);
    }
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(relative)
}

/// Resolve `/static/build/...` against an already-canonicalized `web_root`
/// using pure lexical normalization (zero `fs::canonicalize()` syscalls).
pub fn web_file_under(canonical_root: &Path, path: &str) -> Option<PathBuf> {
    let relative = lexical_relative_path(path)?;
    let target = canonical_root.join(relative);
    target.starts_with(canonical_root).then_some(target)
}

/// Resolve `/static/build/...` to a file inside the Workbench build.
/// Rejects traversal, encoded separators and paths leaving the tree.
pub fn web_file(web_root: &Path, path: &str) -> Option<PathBuf> {
    let root = cached_canonical_root(web_root)?;
    let target = web_file_under(&root, path)?;
    target.is_file().then_some(target)
}

/// Substitute `{{NAME}}` placeholders in one pass: inserted values are never
/// scanned again, so a workspace path containing a placeholder stays literal.
fn substitute(template: &str, values: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some(length) = rest[start..].find("}}") else {
            break;
        };
        let key = &rest[start + 2..start + length];
        output.push_str(&rest[..start]);
        match values.iter().find(|(name, _)| *name == key) {
            Some((_, value)) => output.push_str(value),
            None => output.push_str(&rest[start..start + length + 2]),
        }
        rest = &rest[start + length + 2..];
    }
    output.push_str(rest);
    output
}

/// Encode a value for a quoted HTML attribute, matching the reference server.
fn html_attribute_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '<' => encoded.push_str("&lt;"),
            '>' => encoded.push_str("&gt;"),
            '"' => encoded.push_str("&quot;"),
            '\'' => encoded.push_str("&apos;"),
            '&' => encoded.push_str("&amp;"),
            _ => encoded.push(ch),
        }
    }
    encoded
}

fn invalid(error: serde_json::Error) -> io::Error {
    io::Error::other(error)
}

fn load_page_templates(reference: &Path) -> io::Result<CachedPageTemplates> {
    if !dev_no_cache() {
        if let Some(cached) = page_templates_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(reference)
            .cloned()
        {
            return Ok(cached);
        }
    }
    let templates = CachedPageTemplates {
        template: fs::read_to_string(reference.join("views/workbench-esm.html"))?,
        main: fs::read_to_string(reference.join("out/browser/esm/main.js"))?,
    };
    if !dev_no_cache() {
        let mut cache = page_templates_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !cache.contains_key(reference) && cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(reference.to_path_buf(), templates.clone());
    }
    Ok(templates)
}

/// Render the Workbench page the same way vscode-test-web's static build does,
/// with this host's authority and product overrides.
pub fn workbench_page(
    reference: &Path,
    authority: &str,
    product: Option<&serde_json::Value>,
    folder_uri: Option<&str>,
    workspace_uri: Option<&str>,
    remote: Option<&crate::workbench_html::RemoteOverride>,
    remote_payload: Option<&str>,
) -> io::Result<String> {
    let templates = load_page_templates(reference)?;
    let template = templates.template;
    let main = templates.main;
    let base_url = format!("http://{authority}{}", Assets::BASE);
    // The Workbench reads both endpoint templates from the product
    // configuration; they point subresource origins (webviews, extension host
    // worker) back at this server instead of the VS Code CDN.
    let mut config = serde_json::json!({
        // The same native-io script runs in the extension host as this
        // built-in extension, where it registers the native commands and
        // listens for update/drop broadcasts.
        "additionalBuiltinExtensions": [{
            "scheme": "http",
            "authority": authority,
            "path": "/static/extensions/fs",
        }],
        "productConfiguration": {
            "enableTelemetry": false,
            "webEndpointUrlTemplate": format!("http://{{{{uuid}}}}.{authority}{}", Assets::BASE),
            "webviewContentExternalBaseUrlTemplate": format!(
                "http://{{{{uuid}}}}.{authority}{}/out/vs/workbench/contrib/webview/browser/pre/",
                Assets::BASE
            ),
        },
    });
    crate::workbench_html::configure(
        &mut config,
        authority,
        product,
        folder_uri,
        workspace_uri,
        remote,
    );
    let config = html_attribute_encode(&serde_json::to_string(&config).map_err(invalid)?);
    let base_url = html_attribute_encode(&base_url);
    let main = crate::workbench_html::rewrite_native_main(&main, &base_url);
    // A rewritten remote payload must reach `location.search` before the
    // Workbench bootstrap reads it: the swap runs as a classic script ahead
    // of the module bootstrap. The order of the script tags is part of the
    // startup contract.
    let bootstrap = remote_payload
        .map(crate::workbench_html::remote_payload_bootstrap)
        .unwrap_or_default();
    let main = format!(
        "<script src=\"{base_url}/out/nls.messages.js\"></script>\n{bootstrap}<script type=\"module\">{main}</script>"
    );
    Ok(substitute(
        &template,
        &[
            ("WORKBENCH_WEB_CONFIGURATION", &config),
            ("WORKBENCH_WEB_BASE_URL", &base_url),
            ("WORKBENCH_BUILTIN_EXTENSIONS", "[]"),
            ("WORKBENCH_MAIN", &main),
        ],
    ))
}

/// The OAuth callback page is a static view of the reference server.
pub fn callback_page(reference: &Path) -> io::Result<String> {
    fs::read_to_string(reference.join("views/callback.html"))
}

/// Content type for a served asset, by extension.
pub fn mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") => "application/json; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{mime, web_file, workbench_page};
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn static_paths_stay_inside_the_build() {
        let root = scratch("native-static-root");
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("out/data.json"), "{}").unwrap();
        // A real file resolves, so the assertions below reach the
        // confinement checks instead of failing at canonicalize.
        assert_eq!(
            web_file(&root, "/static/build/package.json"),
            Some(root.join("package.json").canonicalize().unwrap())
        );
        for path in [
            "/static/build/../secret",
            "/static/build/%2e%2e/secret",
            "/static/build/out/..%5csecret",
            "/static/build/out//data.json",
            "/static/build/./package.json",
            "/static/build/C:/secret",
            "/static/build/out/a%00b.js",
            "/static/build/out/",
            "/static/build/",
            "/static/other/file.js",
        ] {
            assert!(web_file(&root, path).is_none(), "{path}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_path_placeholders_stay_literal() {
        let reference = scratch("native-static-reference");
        std::fs::create_dir_all(reference.join("views")).unwrap();
        std::fs::create_dir_all(reference.join("out/browser/esm")).unwrap();
        std::fs::write(
            reference.join("views/workbench-esm.html"),
            "<meta id=\"vscode-workbench-web-configuration\" data-settings=\"{{WORKBENCH_WEB_CONFIGURATION}}\">\n<script src=\"{{WORKBENCH_WEB_BASE_URL}}/x.js\"></script>\n{{WORKBENCH_MAIN}}",
        )
        .unwrap();
        std::fs::write(
            reference.join("out/browser/esm/main.js"),
            "import './workbench.api';\ncreate(window.document.body, {});",
        )
        .unwrap();
        let page = workbench_page(
            &reference,
            "localhost:1234",
            None,
            Some("/d:/{{WORKBENCH_MAIN}}"),
            None,
            None,
            Some(r#"[["openFile","vscode-remote://localhost:9999/home/me/a.rs:42"]]"#),
        )
        .unwrap();
        assert!(
            page.contains("{{WORKBENCH_MAIN}}"),
            "the path must stay literal"
        );
        assert_eq!(page.matches("<script type=\"module\">").count(), 1);
        assert!(page.contains(
            "http://localhost:1234/static/build/out/vs/workbench/workbench.web.main.internal.js"
        ));
        // The rewritten remote payload swap runs before the module bootstrap
        // and carries the substituted payload verbatim.
        let bootstrap = page
            .find("history.replaceState")
            .expect("payload bootstrap");
        let module = page
            .find("<script type=\"module\">")
            .expect("module script");
        assert!(
            bootstrap < module,
            "bootstrap must run before the bootstrap module"
        );
        // The swap splices only the payload pair into the raw query string
        // (URLSearchParams.set would re-encode the whole query and turn
        // folder paths' %20 into '+'), and embeds the payload as an
        // encodeURIComponent'd JS string literal.
        assert!(page.contains(r#"p.split("=")[0]==="payload"?"payload="+v:p"#));
        assert!(page.contains(
            r#"var v=encodeURIComponent("[[\"openFile\",\"vscode-remote://localhost:9999/home/me/a.rs:42\"]]")"#
        ));
        std::fs::remove_dir_all(reference).unwrap();
    }

    #[test]
    fn asset_content_types_cover_the_workbench() {
        assert_eq!(mime(Path::new("a.js")), "text/javascript; charset=utf-8");
        assert_eq!(mime(Path::new("a.css")), "text/css; charset=utf-8");
        assert_eq!(mime(Path::new("a.woff2")), "font/woff2");
        assert_eq!(mime(Path::new("a.bin")), "application/octet-stream");
    }
}
