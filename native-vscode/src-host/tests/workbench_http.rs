#[path = "../src/eh_frame.rs"]
mod eh_frame;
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
        for body in [
            r#"<div id="vscode-workbench-web-configuration" data-settings="{}"></div>"#,
            "asset bytes",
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
            io.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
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
        for _ in 0..2 {
            let (io, _) = bridge.accept().await.unwrap();
            workbench_http::serve(io, addr, &authority).await.unwrap();
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for (path, expected) in [("/", "remoteAuthority"), ("/asset.js?x=1", "asset bytes")] {
            let mut io = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            io.write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let mut response = String::new();
            io.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains(expected), "{response}");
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
        io.read(&mut request).await.unwrap();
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
