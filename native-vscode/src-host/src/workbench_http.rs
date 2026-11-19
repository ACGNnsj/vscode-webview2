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
            service_fn(|req| async move {
                let response = match proxy(req, upstream, authority).await {
                    Ok(response) => response,
                    Err(_) => reply(StatusCode::BAD_GATEWAY, "Workbench upstream unavailable"),
                };
                Ok::<_, Infallible>(response)
            }),
        )
        .await?;
    Ok(())
}

async fn proxy(
    mut req: Request<Incoming>,
    upstream: SocketAddr,
    authority: &str,
) -> Result<Response<Body>, ErrorBox> {
    if req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        != Some(authority)
    {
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
    let target = req.uri().path_and_query().map_or("/", |v| v.as_str());
    let rewrite = req.method() == Method::GET && req.uri().path() == "/";
    *req.uri_mut() = target.parse::<Uri>()?;
    scrub(req.headers_mut());
    req.headers_mut().insert(
        header::HOST,
        format!("localhost:{}", upstream.port()).parse()?,
    );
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
    let html = timeout(
        Duration::from_secs(5),
        Limited::new(body, 8 * 1024 * 1024).collect(),
    )
    .await??
    .to_bytes();
    let text = crate::workbench_html::rewrite(
        std::str::from_utf8(&html)?,
        &format!("localhost:{}", upstream.port()),
        authority,
    )?;
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::ETAG,
        header::LAST_MODIFIED,
    ] {
        parts.headers.remove(name);
    }
    Ok(Response::from_parts(parts, full(text)))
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
