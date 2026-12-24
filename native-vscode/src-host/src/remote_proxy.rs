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
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
};

type ProxyBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;

/// Starts a loopback proxy forwarding to `upstream_port`, accepting only
/// requests carrying `allowed_origin`.
pub async fn start(
    upstream_port: u16,
    allowed_origin: String,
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
                    eprintln!("remote proxy accept: {error}");
                    break;
                }
            };
            let allowed = allowed.clone();
            tokio::spawn(async move {
                let service =
                    service_fn(move |req| proxy_request(req, upstream_port, allowed.clone()));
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
    upstream_port: u16,
    allowed_origin: Arc<String>,
) -> Result<Response<ProxyBody>, hyper::Error> {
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
    let Ok(stream) = TcpStream::connect(("127.0.0.1", upstream_port)).await else {
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "remote server unreachable",
        ));
    };
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        return Ok(plain_response(
            StatusCode::BAD_GATEWAY,
            "remote handshake failed",
        ));
    };
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{upstream_port}")) {
        req.headers_mut().insert(header::HOST, host);
    }
    req.headers_mut().remove("proxy-connection");
    let Ok(mut upstream) = sender.send_request(req).await else {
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

#[cfg(test)]
mod tests {
    use super::start;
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
}
