//! Shared loopback HTTP/WebSocket proxy for Linux `code-server` backends.
//!
//! The Workbench page stays on the host origin; only `remoteAuthority` and
//! the folder URI point at this proxy, so themes, secrets, window chrome and
//! the WebView2 profile work unchanged for WSL and SSH remotes alike.

use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::Notify,
};

type ProxyBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;

/// Starts a loopback proxy forwarding to `upstream_port`, accepting only
/// requests carrying `allowed_origin`. Kept for fixed-upstream backends (WSL).
pub async fn start(
    upstream_port: u16,
    allowed_origin: String,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    start_dynamic(
        Arc::new(AtomicU16::new(upstream_port)),
        allowed_origin,
        None,
        None,
    )
    .await
}

/// Starts a loopback proxy whose upstream port can change across SSH tunnel
/// reconnects without disturbing the browser's fixed `proxy_port`. When the
/// upstream is unreachable, `on_unreachable` wakes the tunnel supervisor and
/// `unreachable` records the failure so a wakeup raised while the supervisor
/// is busy is never lost.
pub async fn start_dynamic(
    upstream_port: Arc<AtomicU16>,
    allowed_origin: String,
    on_unreachable: Option<Arc<Notify>>,
    unreachable: Option<Arc<AtomicBool>>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("bind remote proxy: {e}"))?;
    let proxy_port = listener
        .local_addr()
        .map_err(|e| format!("proxy local_addr: {e}"))?
        .port();
    let allowed = Arc::new(allowed_origin);
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Session liveness checks see this finished task and
                    // restart both the server and the proxy on the next request.
                    crate::host_log!("ERROR", "remote proxy accept: {error}");
                    break;
                }
            };
            let allowed = allowed.clone();
            let upstream_port = upstream_port.clone();
            let on_unreachable = on_unreachable.clone();
            let unreachable = unreachable.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    proxy_request(
                        req,
                        upstream_port.clone(),
                        allowed.clone(),
                        on_unreachable.clone(),
                        unreachable.clone(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(5))
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    Ok((proxy_port, task))
}

async fn proxy_request(
    mut req: Request<Incoming>,
    upstream_port: Arc<AtomicU16>,
    allowed_origin: Arc<String>,
    on_unreachable: Option<Arc<Notify>>,
    unreachable: Option<Arc<AtomicBool>>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let failed = |on_unreachable: &Option<Arc<Notify>>, unreachable: &Option<Arc<AtomicBool>>| {
        if let Some(flag) = unreachable {
            flag.store(true, Ordering::Release);
        }
        if let Some(notify) = on_unreachable {
            notify.notify_waiters();
        }
    };
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        if origin != allowed_origin.as_str() {
            return Ok(plain_response(StatusCode::FORBIDDEN, "forbidden origin"));
        }
    }
    if req.method() == Method::OPTIONS {
        let mut response = plain_response(StatusCode::NO_CONTENT, "");
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&allowed_origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, POST, OPTIONS"),
        );
        if let Some(requested) = req.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
        }
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        return Ok(response);
    }

    let is_upgrade = req.headers().contains_key(header::UPGRADE);
    let client_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut req));
    let port = upstream_port.load(Ordering::Acquire);
    if port == 0 {
        // The supervisor is already in its recovery loop: answer 503 so
        // VS Code Web backs off, but do not record a failure or wake it —
        // browser retries must not collapse the exponential backoff.
        return Ok(plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "remote server reconnecting",
        ));
    }
    let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await else {
        failed(&on_unreachable, &unreachable);
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "remote server unreachable",
        ));
    };
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        // code-server can die while ssh -L stays connected; the local forward
        // then accepts TCP but the HTTP exchange fails.
        failed(&on_unreachable, &unreachable);
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "remote handshake failed",
        ));
    };
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{port}")) {
        req.headers_mut().insert(header::HOST, host);
    }
    req.headers_mut().remove("proxy-connection");
    let Ok(mut upstream) = sender.send_request(req).await else {
        failed(&on_unreachable, &unreachable);
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "remote upstream error",
        ));
    };

    if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(client) = client_upgrade {
            let server = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                if let (Ok(client), Ok(server)) = tokio::join!(client, server) {
                    let mut client = TokioIo::new(client);
                    let mut server = TokioIo::new(server);
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    } else if let Ok(value) = HeaderValue::from_str(&allowed_origin) {
        upstream
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        upstream
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    Ok(upstream.map(|body| body.boxed()))
}

fn plain_response(status: StatusCode, text: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(
            Full::new(Bytes::from_static(text.as_bytes()))
                .map_err(|never| match never {})
                .boxed(),
        )
        .expect("static proxy response")
}

/// Drains a child's stderr into a bounded shared log: the tail explains a
/// failure, and an undrained pipe can deadlock the child.
pub fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    log: Arc<Mutex<String>>,
    cap: usize,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                    log.push_str(&String::from_utf8_lossy(&line));
                    if log.len() > cap {
                        // Drain at a char boundary: cutting a multibyte character
                        // would make String::drain panic.
                        let mut cut = log.len() - cap;
                        while !log.is_char_boundary(cut) {
                            cut += 1;
                        }
                        log.drain(..cut);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

pub fn log_tail(log: &Arc<Mutex<String>>) -> String {
    log.lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim()
        .to_owned()
}

#[cfg(windows)]
pub fn hide_window_tokio(cmd: &mut Command) {
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn hide_window_tokio(_cmd: &mut Command) {}

/// Runs a short-lived non-interactive probe command with `CREATE_NO_WINDOW`,
/// bounded execution timeout, and explicit kill + bounded wait on error or timeout.
pub async fn run_probe_stdout(
    mut cmd: Command,
    label: &str,
    timeout: Duration,
) -> Result<String, String> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    hide_window_tokio(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("{label}: {e}"))?;
    let mut stdout = child.stdout.take().unwrap();
    let output = tokio::time::timeout(timeout, async {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut buf).await;
        let status = child.wait().await;
        (buf, status)
    })
    .await;
    let bytes = match output {
        Ok((buf, Ok(status))) if status.success() => buf,
        Ok((_, Ok(status))) => return Err(format!("{label} failed ({status})")),
        Ok((_, Err(e))) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(format!("waiting for {label}: {e}"));
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(format!("{label} timed out"));
        }
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::{start, start_dynamic};
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};

    fn control(body: &str) -> Vec<u8> {
        let mut wire = vec![2, 0, 0, 0, 0, 0, 0, 0, 0];
        wire.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
        wire.extend(body.as_bytes());
        wire
    }

    /// Plain HTTP is forwarded to the upstream and carries the Workbench
    /// origin in CORS.
    #[tokio::test]
    async fn forwards_plain_http_with_cors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _read = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .await
                .unwrap();
        });
        let (proxy_port, proxy) = start(upstream_port, "http://localhost:51789".to_owned())
            .await
            .unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: localhost:51789\r\nOrigin: http://localhost:51789\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response
                .to_ascii_lowercase()
                .contains("access-control-allow-origin: http://localhost:51789"),
            "{response}"
        );
        server.await.unwrap();
        proxy.abort();
    }

    /// A WebSocket upgrade is tunneled to the upstream byte for byte.
    #[tokio::test]
    async fn tunnels_websocket_upgrades() {
        use futures_util::{SinkExt, StreamExt};

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let reply = tokio_tungstenite::tungstenite::Message::Binary(message.into_data());
                if ws.send(reply).await.is_err() {
                    break;
                }
            }
        });
        let (proxy_port, proxy) = start(upstream_port, "http://localhost:51789".to_owned())
            .await
            .unwrap();
        let url = format!(
            "ws://127.0.0.1:{proxy_port}/?reconnectionToken=t&reconnection=false&skipWebSocketFrames=false"
        );
        let (mut client, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        client
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                control("{\"type\":\"auth\"}").into(),
            ))
            .await
            .unwrap();
        let echoed = client.next().await.unwrap().unwrap();
        assert_eq!(echoed.into_data().first(), Some(&2));
        drop(client);
        proxy.abort();
        server.abort();
    }

    #[tokio::test]
    async fn start_dynamic_switches_upstream_and_notifies() {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::{
            atomic::{AtomicU16, Ordering},
            Arc,
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            sync::Notify,
        };

        async fn http_upstream(body: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 1024];
                        let _ = stream.read(&mut buffer).await;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            (port, handle)
        }

        async fn get(proxy_port: u16) -> String {
            let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
            client
                .write_all(
                    b"GET / HTTP/1.1\r\nHost: localhost:51789\r\nOrigin: http://localhost:51789\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            response
        }

        let (port_a, server_a) = http_upstream("A").await;
        let (port_b, server_b) = http_upstream("B").await;
        let port = Arc::new(AtomicU16::new(port_a));
        let notify = Arc::new(Notify::new());
        let unreachable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (proxy_port, proxy) = start_dynamic(
            port.clone(),
            "http://localhost:51789".to_owned(),
            Some(notify.clone()),
            Some(unreachable.clone()),
        )
        .await
        .unwrap();

        assert!(get(proxy_port).await.ends_with("A"));
        // Port 0 (tunnel rebuilding) answers 503 without waking the
        // supervisor or setting the failure flag: browser polling must not
        // collapse the exponential backoff.
        let waiting = tokio::spawn({
            let notify = notify.clone();
            async move { notify.notified().await }
        });
        tokio::task::yield_now().await;
        port.store(0, Ordering::Release);
        assert!(get(proxy_port).await.starts_with("HTTP/1.1 503"));
        assert!(!unreachable.load(Ordering::Acquire));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), waiting)
                .await
                .is_err(),
            "503 polling must not wake the supervisor"
        );
        // A real upstream failure (port != 0) does wake and flag it.
        let dead = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        let dead_server = tokio::spawn(async move {
            let (stream, _) = dead.accept().await.unwrap();
            drop(stream);
        });
        let waiting = tokio::spawn({
            let notify = notify.clone();
            async move { notify.notified().await }
        });
        tokio::task::yield_now().await;
        port.store(dead_port, Ordering::Release);
        assert!(get(proxy_port).await.starts_with("HTTP/1.1 502"));
        assert!(unreachable.load(Ordering::Acquire));
        dead_server.await.unwrap();
        tokio::time::timeout(Duration::from_millis(500), waiting)
            .await
            .expect("the supervisor must be woken")
            .unwrap();
        assert!(unreachable.load(Ordering::Acquire));
        unreachable.store(false, Ordering::Release);
        // The very same proxy port seamlessly serves the new upstream,
        // including WebSocket upgrades.
        port.store(port_b, Ordering::Release);
        assert!(get(proxy_port).await.ends_with("B"));
        let ws_server = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let local_port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    let reply =
                        tokio_tungstenite::tungstenite::Message::Binary(message.into_data());
                    if ws.send(reply).await.is_err() {
                        break;
                    }
                }
            });
            port.store(local_port, Ordering::Release);
            server
        };
        let url = format!(
            "ws://127.0.0.1:{proxy_port}/?reconnectionToken=t&reconnection=false&skipWebSocketFrames=false"
        );
        let (mut client, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        client
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                control("{\"type\":\"auth\"}").into(),
            ))
            .await
            .unwrap();
        let echoed = client.next().await.unwrap().unwrap();
        assert_eq!(echoed.into_data().first(), Some(&2));
        drop(client);
        proxy.abort();
        server_a.abort();
        server_b.abort();
        ws_server.abort();
    }
}
