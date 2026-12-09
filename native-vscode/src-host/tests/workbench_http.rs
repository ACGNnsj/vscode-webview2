#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/extensions.rs"]
mod extensions;
#[path = "../src/native_io.rs"]
mod native_io;
#[path = "../src/workbench_html.rs"]
mod workbench_html;
#[path = "../src/workbench_http.rs"]
mod workbench_http;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn serves_rewritten_root_and_proxies_asset_bytes() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream.local_addr().unwrap();
    let expected_port = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));
    let observed_port = expected_port.clone();
    let task = tokio::spawn(async move {
        for (method, body) in [
            (
                "get",
                r#"<div id="vscode-workbench-web-configuration" data-settings="{}"></div>"#,
            ),
            ("get", "asset bytes"),
            (
                "get",
                concat!(
                    "function aI(s,o={}){};e.registerProvider(se.vscodeRemote,n.add(new s(a,i)));",
                    "async onDidChangeLocalProfiles(e){for(let t of e.removed){let i=this.remoteUserDataProfilesService?.profiles.find(n=>n.id===t.id);i&&await this.remoteUserDataProfilesService?.removeProfile(i)}}",
                    "async sign(o){try{return await this.signValue(o)}catch{}return o}",
                    "async vsda(){let e=new IC,[t]=await Promise.all([",
                    "if(!this._agentHostService.listPluginInstallations)throw new Error(d(16882,null));",
                    "async showOpenDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showOpenDialogSimplified(e,o);let t=this.getFilePickerWindow();",
                    "async showSaveDialog(o){let e=this.getFileSystemSchema(o);if(this.shouldUseSimplified(e))return super.showSaveDialogSimplified(e,o);",
                    "async pickFileToSave(o,e){let t=this.getFileSystemSchema({defaultUri:o,availableFileSystems:e}),i=this.getPickFileToSaveDialogOptions(o,e);if(this.shouldUseSimplified(t))return super.pickFileToSaveSimplified(t,i);",
                    "pickResource(o){return this.getSimpleFileDialog().showOpenDialog(o)}",
                    "async pickFileAndOpen(o){let e=this.getFileSystemSchema(o);if(o.defaultUri||(o.defaultUri=await this.defaultFilePath(e)),this.shouldUseSimplified(e))return super.pickFileAndOpenSimplified(e,o,!1);let t=Ko();if(!af.supported(t))return this.showUnsupportedBrowserWarning(\"open\");",
                    "return kf(n)&&(i=n.value*Za.MB),{size:i??t}"
                ),
            ),
            ("head", ""),
        ] {
            let (mut io, _) = upstream.accept().await.unwrap();
            let mut data = [0; 1024];
            let size = io.read(&mut data).await.unwrap();
            let request = std::str::from_utf8(&data[..size])
                .unwrap()
                .to_ascii_lowercase();
            assert!(
                request.contains(&format!(
                    "host: localhost:{}",
                    observed_port.load(std::sync::atomic::Ordering::SeqCst)
                )),
                "{request}"
            );
            assert!(request.starts_with(method), "{request}");
            io.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"original\"\r\nCache-Control: max-age=3600\r\nConnection: close\r\n\r\n{body}",
                    if method == "head" { 123 } else { body.len() }
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        }
    });
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    expected_port.store(port, std::sync::atomic::Ordering::SeqCst);
    let authority = format!("localhost:{port}");
    let proxy = tokio::spawn(async move {
        for _ in 0..4 {
            let (io, _) = bridge.accept().await.unwrap();
            workbench_http::serve_with_upgrade(
                io,
                addr,
                &authority,
                Some("native script"),
                None,
                Some(std::path::Path::new("D:/Native Workspace")),
                None,
                |_| async {},
            )
            .await
            .unwrap();
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let bundle = "/static/build/out/vs/workbench/workbench.web.main.internal.js";
        for (method, path, expected) in [
            ("GET", "/", "/d:/Native Workspace"),
            ("GET", "/asset.js?x=1", "asset bytes"),
            (
                "GET",
                bundle,
                "globalThis.__nativeWorkspaceProvider(new s(a,i),aI)",
            ),
            ("HEAD", bundle, ""),
        ] {
            let mut io = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            io.write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let mut response = String::new();
            io.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(body.contains(expected), "{response}");
            if path == bundle {
                if method == "GET" {
                    assert!(body.contains("globalThis.__nativeConnectionToken"), "{response}");
                }
                let headers = headers.to_ascii_lowercase();
                assert!(headers.contains("cache-control: no-store"), "{response}");
                assert!(!headers.contains("etag:"), "{response}");
                if method == "HEAD" {
                    assert!(!headers.contains("content-length:"), "{response}");
                    assert!(body.is_empty(), "{response}");
                }
            }
        }
        proxy.await.unwrap();
        task.await.unwrap();
    })
    .await
    .unwrap();
}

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
                addr,
                &server_authority,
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
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream.local_addr().unwrap();
    let origin = tokio::spawn(async move {
        let (mut io, _) = upstream.accept().await.unwrap();
        let mut request = [0; 2048];
        let _ = io.read(&mut request).await.unwrap();
        io.write_all(
            b"HTTP/1.1 200 OK
Content-Length: 6
Connection: close

worker",
        )
        .await
        .unwrap();
    });
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    let proxy = tokio::spawn(async move {
        for _ in 0..4 {
            let (io, _) = bridge.accept().await.unwrap();
            workbench_http::serve(io, addr, &format!("localhost:{port}"))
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
                "GET /static/worker.js HTTP/1.1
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
    origin.await.unwrap();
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
        let candidate = std::env::temp_dir();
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
                "127.0.0.1:1".parse().unwrap(),
                &server_authority,
                None,
                None,
                None,
                Some(&root_for_server),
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
