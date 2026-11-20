use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    client::conn,
    header, server,
    service::service_fn,
    Method, Request, Response, StatusCode, Uri,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, error::Error, net::SocketAddr, time::Duration};
use tokio::{net::TcpStream, time::timeout};

type ErrorBox = Box<dyn Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, ErrorBox>;

pub async fn serve(io: TcpStream, upstream: SocketAddr, authority: &str) -> Result<(), ErrorBox> {
    serve_with_upgrade(io, upstream, authority, None, None, None, |_| async {}).await
}

pub async fn serve_with_upgrade<F, Fut>(
    io: TcpStream,
    upstream: SocketAddr,
    authority: &str,
    extension: Option<&str>,
    gallery: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
    handler: F,
) -> Result<(), ErrorBox>
where
    F: Fn(tokio_tungstenite::WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>) -> Fut
        + Clone
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if !upstream.ip().is_loopback()
        || !io.local_addr()?.ip().is_loopback()
        || !io.peer_addr()?.ip().is_loopback()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Workbench HTTP is loopback only",
        )
        .into());
    }
    server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(5))
        .serve_connection(
            TokioIo::new(io),
            service_fn(|mut req: Request<Incoming>| {
                let handler = handler.clone();
                async move {
                    if req.headers().contains_key(header::UPGRADE) {
                        return Ok::<_, Infallible>(upgrade(&mut req, authority, handler));
                    }
                    let response = match proxy(
                        req, upstream, authority, extension, gallery, workspace,
                    )
                    .await
                    {
                        Ok(response) => response,
                        Err(_) => reply(StatusCode::BAD_GATEWAY, "Workbench upstream unavailable"),
                    };
                    Ok::<_, Infallible>(response)
                }
            }),
        )
        .with_upgrades()
        .await?;
    Ok(())
}

async fn proxy(
    mut req: Request<Incoming>,
    upstream: SocketAddr,
    authority: &str,
    extension: Option<&str>,
    gallery: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
) -> Result<Response<Body>, ErrorBox> {
    let public_host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing Host"))?;
    if !valid_public_host(&public_host, authority) {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            "Unexpected Workbench authority",
        ));
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            "Workbench HTTP is read-only",
        ));
    }
    if let Some(script) = extension.filter(|_| {
        public_host == authority
            && req.uri().path() == "/static/extensions/fs/dist/fsExtensionMain.js"
    }) {
        if req.headers().get(header::ORIGIN).is_some_and(|origin| {
            !origin
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("http://"))
                .is_some_and(|host| valid_public_host(host, authority))
        }) {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                "Unexpected extension script origin",
            ));
        }
        let mut response = Response::new(if req.method() == Method::HEAD {
            full(Bytes::new())
        } else {
            full(script.to_owned())
        });
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/javascript; charset=utf-8"),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        response.headers_mut().insert(
            "cross-origin-resource-policy",
            header::HeaderValue::from_static("cross-origin"),
        );
        if let Some(origin) = req.headers().get(header::ORIGIN).filter(|origin| {
            origin
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("http://"))
                .is_some_and(|host| valid_public_host(host, authority))
        }) {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            response
                .headers_mut()
                .insert(header::VARY, header::HeaderValue::from_static("Origin"));
        }
        return Ok(response);
    }
    let target = req.uri().path_and_query().map_or("/", |v| v.as_str());
    let head = req.method() == Method::HEAD;
    let bundle = extension.is_some()
        && req.uri().path() == "/static/build/out/vs/workbench/workbench.web.main.internal.js"
        && public_host == authority;
    let rewrite = bundle || !head && req.uri().path() == "/" && public_host == authority;
    *req.uri_mut() = target.parse::<Uri>()?;
    scrub(req.headers_mut());
    req.headers_mut().insert(header::HOST, public_host.parse()?);
    if rewrite {
        for name in [
            header::ACCEPT_ENCODING,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
            header::RANGE,
        ] {
            req.headers_mut().remove(name);
        }
    }
    let response = timeout(Duration::from_secs(5), async {
        let io = TcpStream::connect(upstream).await?;
        let (mut tx, connection) = conn::http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(connection);
        Ok::<_, ErrorBox>(tx.send_request(req).await?)
    })
    .await??;
    let (mut parts, body) = response.into_parts();
    scrub(&mut parts.headers);
    if !rewrite || parts.status != StatusCode::OK {
        return Ok(Response::from_parts(
            parts,
            body.map_err(Into::into).boxed_unsync(),
        ));
    }
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::ETAG,
        header::LAST_MODIFIED,
    ] {
        parts.headers.remove(name);
    }
    parts.headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if head {
        return Ok(Response::from_parts(parts, full(Bytes::new())));
    }
    let html = timeout(
        Duration::from_secs(5),
        Limited::new(
            body,
            if bundle {
                32 * 1024 * 1024
            } else {
                8 * 1024 * 1024
            },
        )
        .collect(),
    )
    .await??
    .to_bytes();
    let text = if bundle {
        crate::workbench_html::rewrite_native_bundle(std::str::from_utf8(&html)?)?
    } else {
        crate::workbench_html::rewrite_native(
            std::str::from_utf8(&html)?,
            &format!("localhost:{}", upstream.port()),
            authority,
            gallery,
            workspace,
        )?
    };
    Ok(Response::from_parts(parts, full(text)))
}

fn valid_public_host(host: &str, authority: &str) -> bool {
    if host == authority {
        return true;
    }
    let Some(prefix) = host.strip_suffix(&format!(".{authority}")) else {
        return false;
    };
    !prefix.is_empty()
        && prefix.len() <= 63
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !prefix.starts_with('-')
        && !prefix.ends_with('-')
}

fn scrub(headers: &mut header::HeaderMap) {
    let nominated: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|v| header::HeaderName::from_bytes(v.trim().as_bytes()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn full(text: impl Into<Bytes>) -> Body {
    Full::new(text.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn reply(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut response = Response::new(full(text));
    *response.status_mut() = status;
    response
}

fn upgrade<F, Fut>(req: &mut Request<Incoming>, authority: &str, handler: F) -> Response<Body>
where
    F: FnOnce(tokio_tungstenite::WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    use tokio_tungstenite::{
        tungstenite::{
            handshake::server::create_response_with_body,
            protocol::{Role, WebSocketConfig},
        },
        WebSocketStream,
    };
    let origin = format!("http://{authority}");
    let exact = |name, expected: &str| {
        let mut values = req.headers().get_all(name).iter();
        values.next().and_then(|v| v.to_str().ok()) == Some(expected) && values.next().is_none()
    };
    if !exact(header::HOST, authority) || !exact(header::ORIGIN, &origin) {
        return reply(
            StatusCode::FORBIDDEN,
            "Unexpected Workbench authority or origin",
        );
    }
    let connection = req
        .headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("upgrade"));
    if !connection {
        return reply(StatusCode::BAD_REQUEST, "Missing connection upgrade");
    }
    let response = match create_response_with_body(req, || full(Bytes::new())) {
        Ok(response) => response,
        Err(_) => return reply(StatusCode::BAD_REQUEST, "Invalid WebSocket upgrade"),
    };
    let upgraded = hyper::upgrade::on(req);
    tokio::spawn(async move {
        if let Ok(Ok(io)) = timeout(Duration::from_secs(5), upgraded).await {
            let max = crate::eh_frame::MAX_PAYLOAD + crate::eh_frame::HEADER_LEN;
            let config = WebSocketConfig::default()
                .max_message_size(Some(max))
                .max_frame_size(Some(max));
            handler(
                WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(config))
                    .await,
            )
            .await;
        }
    });
    response
}
