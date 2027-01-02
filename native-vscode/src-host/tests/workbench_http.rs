#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/conpty.rs"]
mod conpty;
#[path = "../src/data_root.rs"]
mod data_root;
#[path = "../src/docker.rs"]
mod docker;
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/extensions.rs"]
mod extensions;
#[path = "../src/gallery.rs"]
mod gallery;
#[path = "../src/host_log.rs"]
mod host_log;
#[path = "../src/launch.rs"]
mod launch;
#[path = "../src/native_io.rs"]
mod native_io;
use native_vscode_host::{devcontainer, jump_list, workspace_state};
#[path = "../src/remote_diagnostics.rs"]
mod remote_diagnostics;
#[path = "../src/remote_proxy.rs"]
mod remote_proxy;
#[path = "../src/remote_server.rs"]
mod remote_server;
#[path = "../src/ssh.rs"]
mod ssh;
#[path = "../src/static_assets.rs"]
mod static_assets;
#[path = "../src/uninstall_metadata.rs"]
mod uninstall_metadata;
#[path = "../src/update.rs"]
mod update;
#[path = "../src/vsix.rs"]
mod vsix;
#[path = "../src/workbench_html.rs"]
mod workbench_html;
#[path = "../src/workbench_http.rs"]
mod workbench_http;
#[path = "../src/wsl.rs"]
mod wsl;

use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn upgrades_only_the_workbench_origin() {
    use tokio_tungstenite::{client_async, tungstenite::client::IntoClientRequest};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let authority = format!("localhost:{}", addr.port());
    let server_authority = authority.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (io, _) = listener.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &server_authority,
                None,
                None,
                Some(&gallery()),
                None,
                None,
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        for (origin, expected) in [
            ("https://example.invalid".to_string(), false),
            (format!("http://{authority}"), true),
        ] {
            let mut request = format!("ws://{authority}/").into_client_request().unwrap();
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
            let io = TcpStream::connect(addr).await.unwrap();
            assert_eq!(client_async(request, io).await.is_ok(), expected);
        }
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn accepts_only_local_worker_asset_hosts() {
    let web_root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/worker-assets");
    std::fs::create_dir_all(&web_root).unwrap();
    std::fs::write(web_root.join("worker.js"), "worker").unwrap();
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    let proxy = tokio::spawn(async move {
        let reference = std::path::PathBuf::new();
        let assets = static_assets::Assets {
            web_root: &web_root,
            reference: &reference,
        };
        for _ in 0..4 {
            let (io, _) = bridge.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &format!("localhost:{port}"),
                None,
                None,
                None,
                Some(&assets),
                None,
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });
    for (host, status) in [
        (format!("v--abc.localhost:{port}"), "200"),
        (format!("evil.localhost.example:{port}"), "403"),
        ("v--abc.localhost:1".into(), "403"),
        (format!("a.b.localhost:{port}"), "403"),
    ] {
        let mut io = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        io.write_all(
            format!(
                "GET /static/build/worker.js HTTP/1.1
Host: {host}
Connection: close

"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut response = String::new();
        io.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{host}: {response}"
        );
    }
    proxy.await.unwrap();
}

#[tokio::test]
async fn serves_only_files_inside_the_extension_resource_root() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // The system temp directory can be unwritable under a sandbox; fall back to
    // a scratch directory inside the build tree.
    let scratch = {
        let candidate = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        if std::fs::write(candidate.join(".native-vscode-probe"), b"").is_ok() {
            let _ = std::fs::remove_file(candidate.join(".native-vscode-probe"));
            candidate
        } else {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }
    };
    let base = scratch.join(format!("native-resource-{}-{nonce}", std::process::id()));
    let root = base.join("rust-host").join("extensions");
    std::fs::create_dir_all(root.join("publisher.extension")).unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let resource = root.join("publisher.extension/welcome.webp");
    std::fs::write(&resource, b"image-data").unwrap();
    let localization = root.join("publisher.extension/package.nls.json");
    std::fs::write(&localization, br#"{"walkthrough.title":"Welcome"}"#).unwrap();
    let outside = base.join("outside.json");
    std::fs::write(&outside, b"outside").unwrap();

    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    let authority = format!("localhost:{port}");
    let synthetic_host = format!(
        "vscode-remote+{}.vscode-resource.vscode-cdn.net",
        authority.replace(':', "-003a")
    );
    let root_for_server = root.clone();
    let server_authority = authority.clone();
    let server = tokio::spawn(async move {
        for _ in 0..7 {
            let (io, _) = bridge.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &server_authority,
                None,
                Some(&root_for_server),
                Some(&gallery()),
                None,
                None,
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });

    fn encode_path(path: &std::path::Path) -> String {
        let text = path.to_string_lossy().replace('\\', "/");
        let text = text.strip_prefix("//?/").unwrap_or(&text);
        let text = if text.as_bytes().get(1) == Some(&b':') {
            format!("/{}{}", text[..1].to_ascii_lowercase(), &text[1..])
        } else {
            text.to_owned()
        };
        let mut encoded = String::new();
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                encoded.push(byte as char);
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }
    async fn request(
        port: u16,
        host: &str,
        method: &str,
        route: &str,
        path: &std::path::Path,
    ) -> Vec<u8> {
        let mut io = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        io.write_all(
            format!(
                "{method} {route}?path={} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n",
                encode_path(path)
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut response = Vec::new();
        io.read_to_end(&mut response).await.unwrap();
        response
    }

    let get = request(
        port,
        &synthetic_host,
        "GET",
        "/vscode-remote-resource",
        &resource,
    )
    .await;
    let get = String::from_utf8(get).unwrap();
    assert!(get.starts_with("HTTP/1.1 200"), "{get}");
    assert!(
        get.to_ascii_lowercase()
            .contains("content-type: image/webp"),
        "{get}"
    );
    assert!(get.ends_with("image-data"), "{get}");

    let prefixed = request(
        port,
        &authority,
        "GET",
        "/stable-0123456789abcdef0123456789abcdef01234567/vscode-remote-resource",
        &resource,
    )
    .await;
    assert!(
        prefixed.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&prefixed)
    );
    assert!(prefixed.ends_with(b"image-data"), "{prefixed:?}");

    let nls = request(
        port,
        &synthetic_host,
        "GET",
        "/vscode-remote-resource",
        &localization,
    )
    .await;
    let nls = String::from_utf8(nls).unwrap();
    assert!(nls.starts_with("HTTP/1.1 200"), "{nls}");
    assert!(
        nls.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{nls}"
    );
    assert!(nls.ends_with(r#"{"walkthrough.title":"Welcome"}"#), "{nls}");

    let head = request(
        port,
        &synthetic_host,
        "HEAD",
        "/vscode-remote-resource",
        &resource,
    )
    .await;
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("content-length: 10"),
        "{head}"
    );
    assert!(head.ends_with("\r\n\r\n"), "{head}");

    let traversal = request(
        port,
        &synthetic_host,
        "GET",
        "/vscode-remote-resource",
        &outside,
    )
    .await;
    assert!(
        traversal.starts_with(b"HTTP/1.1 403"),
        "{}",
        String::from_utf8_lossy(&traversal)
    );

    let missing = request(
        port,
        &synthetic_host,
        "GET",
        "/vscode-remote-resource",
        &root.join("missing.png"),
    )
    .await;
    assert!(
        missing.starts_with(b"HTTP/1.1 404"),
        "{}",
        String::from_utf8_lossy(&missing)
    );

    let unicode = request(
        port,
        &synthetic_host,
        "GET",
        "/vscode-remote-resource",
        std::path::Path::new("é:/missing.png"),
    )
    .await;
    assert!(
        unicode.starts_with(b"HTTP/1.1 403"),
        "{}",
        String::from_utf8_lossy(&unicode)
    );

    server.await.unwrap();
    std::fs::remove_dir_all(base).unwrap();
}
fn gallery() -> gallery::Gallery {
    // Each call gets its own directory: tests run in parallel and share a pid.
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/tmp")
        .join(format!(
            "gallery-http-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
    std::fs::create_dir_all(dir.join(".prepare")).unwrap();
    std::fs::write(
        dir.join("runtime-manifest.json"),
        r#"{"prettier":{"id":"esbenp.prettier-vscode","version":"12.4.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".prepare/esbenp.prettier-vscode-12.4.0.vsix"),
        b"fake-vsix",
    )
    .unwrap();
    gallery::Gallery::load(&dir, &dir)
}

#[tokio::test]
async fn serves_local_gallery() {
    let (listener, _socket) = (TcpListener::bind("127.0.0.1:0").await.unwrap(), ());
    let addr = listener.local_addr().unwrap();
    let port = addr.port();
    let authority = format!("localhost:{port}");
    let server_authority = authority.clone();
    let shared = std::sync::Arc::new(gallery());
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (io, _) = listener.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &server_authority,
                None,
                None,
                Some(shared.as_ref()),
                None,
                None,
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });
    let mut io = TcpStream::connect(addr).await.unwrap();
    let payload = r#"{"filters":[{"criteria":[{"filterType":"SearchText","value":"prett"}],"pageNumber":1,"pageSize":50}],"flags":658}"#;
    io.write_all(
        format!(
            "POST /gallery/extensionquery HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = Vec::new();
    io.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(
        text.contains("\"extensionName\":\"prettier-vscode\""),
        "{text}"
    );
    assert!(
        text.contains("\"count\":1") && text.contains("\"name\":\"TotalCount\""),
        "{text}"
    );
    let mut io = TcpStream::connect(addr).await.unwrap();
    io.write_all(
        format!(
            "GET /gallery/vscode/esbenp/prettier-vscode/latest HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = Vec::new();
    io.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("\"version\":\"12.4.0\""), "{text}");
    let mut io = TcpStream::connect(addr).await.unwrap();
    io.write_all(
        format!(
            "GET /gallery/vsix/esbenp/prettier-vscode/12.4.0/Microsoft.VisualStudio.Services.VSIXPackage HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = Vec::new();
    io.read_to_end(&mut response).await.unwrap();
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&response)
    );
    assert!(response.ends_with(b"fake-vsix"));
    server.await.unwrap();
}

#[tokio::test]
async fn serves_pages_and_workbench_files_from_the_build_tree() {
    const BUNDLE: &str = "/static/build/out/vs/workbench/workbench.web.main.internal.js";
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/tmp")
        .join(format!("static-assets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("web/out/vs/workbench")).unwrap();
    std::fs::write(root.join("web/hello.txt"), "hello").unwrap();
    std::fs::write(root.join("web/out/data.json"), "{}").unwrap();
    std::fs::write(
        root.join("web/out/vs/workbench/workbench.web.main.internal.js"),
        concat!(
            "function vI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));",
            "globalThis.__nativeWorkspaceProvider(new s(a,i),vI);",
            "return globalThis.__nativeConnectionToken??o"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("reference/views")).unwrap();
    std::fs::create_dir_all(root.join("reference/out/browser/esm")).unwrap();
    std::fs::write(
        root.join("reference/views/workbench-esm.html"),
        "<meta id=\"vscode-workbench-web-configuration\" data-settings=\"{{WORKBENCH_WEB_CONFIGURATION}}\">\n<script src=\"{{WORKBENCH_WEB_BASE_URL}}/x.js\"></script>\n{{WORKBENCH_MAIN}}",
    )
    .unwrap();
    std::fs::write(
        root.join("reference/views/callback.html"),
        "<html>callback</html>",
    )
    .unwrap();
    std::fs::write(
        root.join("reference/out/browser/esm/main.js"),
        "import './workbench.api';\ncreate(window.document.body, {});",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("reference/fs-provider")).unwrap();
    std::fs::write(
        root.join("reference/fs-provider/package.json"),
        r#"{"activationEvents":["onFileSystem:vscode-test-web"],"browser":"./dist/fsExtensionMain.js"}"#,
    )
    .unwrap();
    let web_root = root.join("web");
    let reference = root.join("reference");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let authority = format!("localhost:{}", addr.port());
    let root_page = format!(
        "/?folder=vscode-remote%3A%2F%2F{}%2Fd%3A%2FNative%20Workspace",
        authority.replace(':', "%3A")
    );
    let server_authority = authority.clone();
    let server = tokio::spawn(async move {
        let assets = static_assets::Assets {
            web_root: &web_root,
            reference: &reference,
        };
        for _ in 0..15 {
            let (io, _) = listener.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &server_authority,
                None,
                None,
                None,
                Some(&assets),
                Some("native script"),
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });
    let mut bundle_etag = String::new();
    let mut asset_etag = String::default();
    for (method, path, origin) in [
        ("GET", root_page.as_str(), None),
        ("GET", "/callback", None),
        ("GET", "/static/build/hello.txt", None),
        ("HEAD", "/static/build/hello.txt", None),
        ("GET", "/static/extensions/fs/dist/fsExtensionMain.js", None),
        ("GET", "/static/extensions/fs/package.nls.json", None),
        ("GET", "/static/extensions/fs/package.json", None),
        ("GET", BUNDLE, None),
        ("HEAD", BUNDLE, None),
        ("GET", "/static/build/out/data.json", None),
        ("GET", "/static/build/../views/workbench-esm.html", None),
        ("POST", "/static/build/hello.txt", None),
        ("GET", "/static/build/hello.txt", Some("sub")),
    ] {
        let mut io = TcpStream::connect(addr).await.unwrap();
        let origin_label = origin;
        let origin = origin_label.map(|label| format!("Origin: http://{label}.{authority}\r\n"));
        io.write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {authority}\r\n{}Connection: close\r\n\r\n",
                origin.unwrap_or_default()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut response = String::new();
        io.read_to_string(&mut response).await.unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        match (method, path) {
            ("GET", _) if path == root_page => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(body.contains(&authority), "{response}");
                assert!(
                    body.contains("/static/build/out/vs/workbench/workbench.web.main.internal.js"),
                    "{response}"
                );
                assert!(body.contains("__nativeSecretStorageProvider"), "{response}");
                assert!(body.contains("/d:/Native Workspace"), "{response}");
                assert!(body.contains("/static/extensions/fs"), "{response}");
            }
            ("GET", BUNDLE) => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                // The bundle is served as built: every adaptation is a source patch.
                assert!(body.contains("__nativeConnectionToken"), "{response}");
                let headers = headers.to_ascii_lowercase();
                assert!(
                    headers.contains("cache-control: public, max-age=31536000, immutable"),
                    "{response}"
                );
                assert!(headers.contains("vary: accept-encoding"), "{response}");
                bundle_etag = headers
                    .split("\r\n")
                    .find(|line| line.starts_with("etag:"))
                    .unwrap()
                    .split_once(':')
                    .unwrap()
                    .1
                    .trim()
                    .to_owned();
            }
            ("HEAD", BUNDLE) => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(
                    headers.to_ascii_lowercase().contains("content-length:"),
                    "{response}"
                );
                assert!(body.is_empty(), "{response}");
            }
            ("GET", "/callback") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(!body.is_empty(), "{response}");
            }
            ("GET", "/static/build/hello.txt") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains("content-type: text/plain"),
                    "{response}"
                );
                assert_eq!(body, "hello", "{response}");
                // Keep the value's case: the weak prefix is `W/`, not `w/`.
                asset_etag = headers
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("etag:"))
                    .unwrap()
                    .split_once(':')
                    .unwrap()
                    .1
                    .trim()
                    .to_owned();
            }
            ("GET", "/static/extensions/fs/dist/fsExtensionMain.js") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert_eq!(body, "native script", "{response}");
            }
            ("GET", "/static/extensions/fs/package.nls.json") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert_eq!(body, "{}", "{response}");
            }
            ("GET", "/static/extensions/fs/package.json") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(body.contains("native-vscode.revealFileInOS"), "{response}");
            }
            ("HEAD", "/static/build/hello.txt") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(
                    headers.to_ascii_lowercase().contains("content-length: 5"),
                    "{response}"
                );
                assert!(body.is_empty(), "{response}");
            }
            ("GET", "/static/build/out/data.json") => {
                assert!(response.starts_with("HTTP/1.1 200"), "{response}");
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains("content-type: application/json"),
                    "{response}"
                );
                assert_eq!(body, "{}", "{response}");
            }
            ("GET", "/static/build/../views/workbench-esm.html") => {
                assert!(response.starts_with("HTTP/1.1 404"), "{response}");
            }
            ("POST", "/static/build/hello.txt") => {
                assert!(response.starts_with("HTTP/1.1 405"), "{response}");
            }
            _ => {}
        }
        if let Some(label) = origin_label {
            let headers = headers.to_ascii_lowercase();
            assert!(
                headers.contains(&format!(
                    "access-control-allow-origin: http://{label}.{authority}"
                )),
                "{response}"
            );
            assert!(
                headers.contains("cross-origin-resource-policy: cross-origin"),
                "{response}"
            );
        }
    }
    // A revalidation with the cached tag answers 304 from the bundle cache.
    let mut io = TcpStream::connect(addr).await.unwrap();
    io.write_all(
        format!(
            "GET {BUNDLE} HTTP/1.1\r\nHost: {authority}\r\nIf-None-Match: {bundle_etag}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = String::new();
    io.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 304"), "{response}");
    assert!(
        response.split_once("\r\n\r\n").unwrap().1.is_empty(),
        "{response}"
    );
    // A plain asset revalidates with its weak tag too.
    let mut io = TcpStream::connect(addr).await.unwrap();
    io.write_all(
        format!(
            "GET /static/build/hello.txt HTTP/1.1\r\nHost: {authority}\r\nIf-None-Match: {asset_etag}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = String::default();
    io.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 304"), "{response}");
    server.await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn wsl_page_requests_need_the_host_key() {
    let wsl = wsl::WslManager::new(
        "5333c1dd678257d8b3d71cbd683e0923ad2d3d0d".to_owned(),
        "http://localhost:51789".to_owned(),
        std::path::PathBuf::from("."),
        std::path::PathBuf::from("."),
        std::path::PathBuf::from("."),
    );
    // Missing and wrong keys are refused before any distro is touched; a
    // regression that dropped the comparison would try to start wsl.exe.
    for query in [
        "wsl=Ubuntu-26.04&wslFolder=%2Fhome",
        "wsl=Ubuntu-26.04&wslKey=wrong&wslFolder=%2Fhome",
    ] {
        match workbench_http::wsl_remote(Some(&wsl), Some(query)).await {
            Err(workbench_http::WslPageError::Refused) => {}
            other => panic!("expected a refusal for {query}: {other:?}"),
        }
    }
    // A request that is not a WSL page stays local.
    assert!(
        workbench_http::wsl_remote(Some(&wsl), Some("folder=%2Ftmp"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(workbench_http::wsl_remote(None, Some("wsl=Ubuntu-26.04"))
        .await
        .unwrap()
        .is_none());
    // Even with a valid key, a malformed WSL parameter or relative Linux path
    // must be refused rather than render a local window or start wsl.exe.
    for query in [
        format!("wsl=%FF&wslKey={}&wslFolder=%2Fhome", wsl.key()),
        format!("wsl=Ubuntu-26.04&wslKey={}&wslFolder=%FF", wsl.key()),
        format!("wsl=Ubuntu-26.04&wslKey={}&wslWorkspace=%ZZ", wsl.key()),
        format!("wsl=Ubuntu-26.04&wslKey={}&wslFolder", wsl.key()),
        format!(
            "wsl=Ubuntu-26.04&wslKey={}&wslWorkspace=relative.code-workspace",
            wsl.key()
        ),
        // Both paths present: each one is validated on its own, so a valid
        // folder must not let an invalid workspace through (and vice versa).
        format!(
            "wsl=Ubuntu-26.04&wslKey={}&wslFolder=%2Fhome&wslWorkspace=relative.code-workspace",
            wsl.key()
        ),
        format!(
            "wsl=Ubuntu-26.04&wslKey={}&wslFolder=relative&wslWorkspace=%2Fhome%2Fws.code-workspace",
            wsl.key()
        ),
    ] {
        match workbench_http::wsl_remote(Some(&wsl), Some(&query)).await {
            Err(workbench_http::WslPageError::Refused) => {}
            other => panic!("expected a refusal for {query}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn ssh_page_requires_a_valid_ssh_key() {
    let manager = ssh::SshManager::new(
        String::new(),
        String::new(),
        PathBuf::from("."),
        PathBuf::from("."),
        PathBuf::from("."),
    );
    for query in [
        "ssh=user@example.com&sshKey=wrong&sshFolder=%2Fhome".to_owned(),
        format!(
            "ssh=user@example.com&sshKey={}&sshFolder=relative",
            manager.key()
        ),
        format!("ssh=-oProxyCommand=calc&sshKey={}", manager.key()),
        // Both paths present: each one is validated on its own, so a valid
        // folder must not let an invalid workspace through (and vice versa).
        format!(
            "ssh=user@example.com&sshKey={}&sshFolder=%2Fhome&sshWorkspace=relative",
            manager.key()
        ),
        format!(
            "ssh=user@example.com&sshKey={}&sshFolder=relative&sshWorkspace=%2Fhome%2Fws.code-workspace",
            manager.key()
        ),
    ] {
        match workbench_http::remote_override(None, Some(&manager), None, Some(&query)).await {
            Err(workbench_http::WslPageError::Refused) => {}
            other => panic!("expected a refusal for {query}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn caches_templates_gzip_bundle_and_rejects_traversals() {
    use std::io::Read as _;
    const BUNDLE: &str = "/static/build/out/vs/workbench/workbench.web.main.internal.js";
    const BUNDLE_BODY: &str = concat!(
        "function vI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));",
        "globalThis.__nativeWorkspaceProvider(new s(a,i),vI);",
        "return globalThis.__nativeConnectionToken??o"
    );
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/tmp")
        .join(format!("static-cache-311-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("web/out/vs/workbench")).unwrap();
    std::fs::write(root.join("web/asset.js"), "console.log('ok');").unwrap();
    std::fs::write(
        root.join("web/out/vs/workbench/workbench.web.main.internal.js"),
        BUNDLE_BODY,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("reference/views")).unwrap();
    std::fs::create_dir_all(root.join("reference/out/browser/esm")).unwrap();
    let html_path = root.join("reference/views/workbench-esm.html");
    let main_path = root.join("reference/out/browser/esm/main.js");
    std::fs::write(
        &html_path,
        "<div id=\"v1\">{{WORKBENCH_WEB_CONFIGURATION}}</div>{{WORKBENCH_MAIN}}",
    )
    .unwrap();
    std::fs::write(&main_path, "const m='v1';create(window.document.body,{});").unwrap();

    let web_root = root.join("web");
    let reference = root.join("reference");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let authority = format!("localhost:{}", addr.port());
    let server_authority = authority.clone();
    let server = tokio::spawn(async move {
        let assets = static_assets::Assets {
            web_root: &web_root,
            reference: &reference,
        };
        for _ in 0..10 {
            let (io, _) = listener.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                &server_authority,
                None,
                None,
                None,
                Some(&assets),
                None,
                None,
                None,
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });

    async fn send_raw(addr: std::net::SocketAddr, request: String) -> Vec<u8> {
        let mut io = TcpStream::connect(addr).await.unwrap();
        io.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        io.read_to_end(&mut response).await.unwrap();
        response
    }

    fn split_response(bytes: &[u8]) -> (String, &[u8]) {
        let pos = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header terminator");
        (
            String::from_utf8_lossy(&bytes[..pos]).into_owned(),
            &bytes[pos + 4..],
        )
    }

    // 1. First GET / caches workbench-esm.html and main.js in memory.
    let raw = send_raw(
        addr,
        format!("GET / HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    let (headers, body) = split_response(&raw);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let body_text = String::from_utf8_lossy(body);
    assert!(body_text.contains("id=\"v1\""), "{body_text}");
    assert!(body_text.contains("const m='v1';"), "{body_text}");

    // Overwrite both files on disk; cached render must still serve v1.
    std::fs::write(
        &html_path,
        "<div id=\"v2\">{{WORKBENCH_WEB_CONFIGURATION}}</div>{{WORKBENCH_MAIN}}",
    )
    .unwrap();
    std::fs::write(&main_path, "const m='v2';create(window.document.body,{});").unwrap();
    let raw = send_raw(
        addr,
        format!("GET / HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    let (headers, body) = split_response(&raw);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let body_text = String::from_utf8_lossy(body);
    assert!(body_text.contains("id=\"v1\""), "{body_text}");
    assert!(body_text.contains("const m='v1';"), "{body_text}");

    // 2. Bundle with Accept-Encoding: gzip returns pre-compressed payload.
    let raw = send_raw(
        addr,
        format!(
            "GET {BUNDLE} HTTP/1.1\r\nHost: {authority}\r\nAccept-Encoding: gzip, deflate\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let (headers, body) = split_response(&raw);
    let lower = headers.to_ascii_lowercase();
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(lower.contains("content-encoding: gzip"), "{headers}");
    assert!(lower.contains("vary: accept-encoding"), "{headers}");
    assert!(
        lower.contains("cache-control: public, max-age=31536000, immutable"),
        "{headers}"
    );
    let mut decoder = flate2::read::GzDecoder::new(body);
    let mut decoded = String::new();
    decoder.read_to_string(&mut decoded).unwrap();
    assert_eq!(decoded, BUNDLE_BODY);

    let bundle_etag = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("etag:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .to_owned();

    // 3. Revalidation with ETag returns 304 and preserves immutable cache header.
    let raw = send_raw(
        addr,
        format!(
            "GET {BUNDLE} HTTP/1.1\r\nHost: {authority}\r\nAccept-Encoding: gzip\r\nIf-None-Match: {bundle_etag}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let (headers, body) = split_response(&raw);
    let lower = headers.to_ascii_lowercase();
    assert!(headers.starts_with("HTTP/1.1 304"), "{headers}");
    assert!(
        lower.contains("cache-control: public, max-age=31536000, immutable"),
        "{headers}"
    );
    assert!(lower.contains("vary: accept-encoding"), "{headers}");
    assert!(body.is_empty());

    // 4. gzip;q=0 disables gzip negotiation and serves raw bundle bytes.
    let raw = send_raw(
        addr,
        format!(
            "GET {BUNDLE} HTTP/1.1\r\nHost: {authority}\r\nAccept-Encoding: gzip;q=0\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let (headers, body) = split_response(&raw);
    let lower = headers.to_ascii_lowercase();
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(!lower.contains("content-encoding: gzip"), "{headers}");
    assert_eq!(body, BUNDLE_BODY.as_bytes());

    // 5. Plain static assets under /static/build/ carry immutable Cache-Control.
    let raw = send_raw(
        addr,
        format!(
            "GET /static/build/asset.js HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    let (headers, body) = split_response(&raw);
    let lower = headers.to_ascii_lowercase();
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(
        lower.contains("cache-control: public, max-age=31536000, immutable"),
        "{headers}"
    );
    assert_eq!(body, b"console.log('ok');");

    // 6. Lexical traversal checks reject malformed paths with 404.
    for path in [
        "/static/build/%2e%2e/secret",
        "/static/build/out/..%5csecret",
        "/static/build/out//asset.js",
        "/static/build/C:/secret",
    ] {
        let raw = send_raw(
            addr,
            format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        let (headers, _) = split_response(&raw);
        assert!(headers.starts_with("HTTP/1.1 404"), "{path}: {headers}");
    }

    server.await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
