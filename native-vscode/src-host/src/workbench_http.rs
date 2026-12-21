use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header, server,
    service::service_fn,
    Method, Request, Response, StatusCode, Uri,
};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    error::Error,
    fs,
    io::Read,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};

type ErrorBox = Box<dyn Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, ErrorBox>;

#[derive(Clone)]
struct CachedBundle {
    body: Bytes,
    etag: String,
}

/// The vendor tree is read-only for the process lifetime, so the rewritten
/// Workbench bundle is computed once per upstream and shared by every reload
/// and window. The upstream key keeps separate servers in one process apart.
static BUNDLE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::net::SocketAddr, CachedBundle>>,
> = std::sync::OnceLock::new();

fn bundle_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<std::net::SocketAddr, CachedBundle>> {
    BUNDLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

type UpstreamClient = Client<HttpConnector, Incoming>;

/// One pooled client for the read-only upstream: startup requests hundreds of
/// assets, and a fresh TCP handshake per asset is the slow path.
static UPSTREAM: std::sync::OnceLock<UpstreamClient> = std::sync::OnceLock::new();

fn upstream_client() -> &'static UpstreamClient {
    UPSTREAM.get_or_init(|| {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        Client::builder(TokioExecutor::new())
            .pool_idle_timeout(std::time::Duration::from_secs(30))
            .pool_max_idle_per_host(16)
            // Without a timer the pool never expires idle connections.
            .timer(TokioTimer::new())
            .build(connector)
    })
}

/// `If-None-Match` uses weak comparison: `*` matches any representation, and
/// a `W/` prefix does not matter for GET/HEAD revalidation.
fn etag_matches(value: Option<&header::HeaderValue>, etag: &str) -> bool {
    value
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
            })
        })
}

/// The upstream is a loopback VS Code server, but on a cold start it is busy
/// loading the workbench and its extensions, so a large asset (the 25 MB
/// workbench bundle, the 6 MB TypeScript worker script) can need more than a
/// few seconds to answer. The old five second deadline turned that into a
/// hard failure, so give the upstream room.
const UPSTREAM_BUDGET: Duration = Duration::from_secs(30);

pub async fn serve(io: TcpStream, upstream: SocketAddr, authority: &str) -> Result<(), ErrorBox> {
    serve_with_upgrade(
        io,
        upstream,
        authority,
        None,
        None,
        None,
        None,
        None,
        |_| async {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_upgrade<F, Fut>(
    io: TcpStream,
    upstream: SocketAddr,
    authority: &str,
    extension: Option<&str>,
    product: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
    resource_root: Option<&Path>,
    gallery: Option<&crate::gallery::Gallery>,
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
                        req,
                        upstream,
                        authority,
                        extension,
                        product,
                        workspace,
                        resource_root,
                        gallery,
                    )
                    .await
                    {
                        Ok(response) => response,
                        Err(error) => {
                            eprintln!("Workbench upstream/rewrite: {error}");
                            reply(StatusCode::BAD_GATEWAY, "Workbench upstream unavailable")
                        }
                    };
                    Ok::<_, Infallible>(response)
                }
            }),
        )
        .with_upgrades()
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn proxy(
    mut req: Request<Incoming>,
    upstream: SocketAddr,
    authority: &str,
    extension: Option<&str>,
    product: Option<&serde_json::Value>,
    workspace: Option<&std::path::Path>,
    resource_root: Option<&Path>,
    gallery: Option<&crate::gallery::Gallery>,
) -> Result<Response<Body>, ErrorBox> {
    let public_host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing Host"))?;
    let resource_host = format!(
        "vscode-remote+{}.vscode-resource.vscode-cdn.net",
        authority.replace(':', "-003a")
    );
    if !valid_public_host(&public_host, authority) && public_host != resource_host {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            "Unexpected Workbench authority",
        ));
    }
    if let Some(gallery) = gallery.filter(|_| public_host == authority) {
        let path = req.uri().path().to_owned();
        if *req.method() == Method::POST && path == "/gallery/extensionquery" {
            let (_parts, body) = req.into_parts();
            let collected = Limited::new(body, 1024 * 1024).collect().await;
            let bytes = match collected {
                Ok(collected) => collected.to_bytes(),
                Err(_) => {
                    return Ok(reply(StatusCode::BAD_REQUEST, "Invalid gallery query"));
                }
            };
            let query = match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(query) => query,
                Err(_) => {
                    return Ok(reply(StatusCode::BAD_REQUEST, "Invalid gallery query"));
                }
            };
            let mut response = Response::new(full(
                serde_json::to_string(&gallery.query(&query, authority)).unwrap_or_default(),
            ));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json; charset=utf-8"),
            );
            return Ok(response);
        }
        if *req.method() == Method::GET || *req.method() == Method::HEAD {
            if let Some(rest) = path.strip_prefix("/gallery/vscode/") {
                if let Some((publisher, name)) = rest
                    .strip_suffix("/latest")
                    .and_then(|rest| rest.split_once('/'))
                {
                    return Ok(match gallery.latest(publisher, name, authority) {
                        Some(value) => {
                            let mut response = Response::new(full(
                                serde_json::to_string(&value).unwrap_or_default(),
                            ));
                            response.headers_mut().insert(
                                header::CONTENT_TYPE,
                                header::HeaderValue::from_static("application/json; charset=utf-8"),
                            );
                            response
                        }
                        None => reply(StatusCode::NOT_FOUND, "Gallery extension not found"),
                    });
                }
            }
            if let Some(rest) = path.strip_prefix("/gallery/vsix/") {
                let mut segments = rest.split('/');
                if let (Some(publisher), Some(name), Some(version)) =
                    (segments.next(), segments.next(), segments.next())
                {
                    return Ok(serve_gallery_vsix(
                        gallery,
                        publisher,
                        name,
                        version,
                        *req.method() == Method::HEAD,
                    )
                    .await);
                }
            }
        }
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            "Workbench HTTP is read-only",
        ));
    }
    if let Some(root) = resource_root.filter(|_| {
        (public_host == authority || public_host == resource_host)
            && is_remote_resource_path(req.uri().path())
    }) {
        return Ok(serve_remote_resource(&req, root).await);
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
    let manifest = extension.is_some()
        && req.uri().path() == "/static/extensions/fs/package.json"
        && public_host == authority;
    // The built-in fs extension has no localized strings, so the browser asks for an
    // empty nls bundle; serve it instead of letting the upstream server answer 404.
    let fs_nls = extension.is_some()
        && req.uri().path() == "/static/extensions/fs/package.nls.json"
        && public_host == authority;
    let rewrite =
        bundle || manifest || !head && req.uri().path() == "/" && public_host == authority;
    // The request body is forwarded below, so keep the validator here.
    let if_none_match = req.headers().get(header::IF_NONE_MATCH).cloned();
    if bundle {
        let cached = bundle_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&upstream)
            .cloned();
        if let Some(cached) = cached {
            // The browser may revalidate instead of refetching the whole bundle.
            let not_modified = etag_matches(if_none_match.as_ref(), &cached.etag);
            let mut response = Response::new(if not_modified || head {
                full(Bytes::new())
            } else {
                full(cached.body.clone())
            });
            if not_modified {
                *response.status_mut() = StatusCode::NOT_MODIFIED;
            }
            let headers = response.headers_mut();
            if !not_modified {
                headers.insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/javascript; charset=utf-8"),
                );
                if head {
                    headers.insert(
                        header::CONTENT_LENGTH,
                        header::HeaderValue::from_str(&cached.body.len().to_string())
                            .unwrap_or_else(|_| header::HeaderValue::from_static("0")),
                    );
                }
            }
            if let Ok(etag) = header::HeaderValue::from_str(&cached.etag) {
                headers.insert(header::ETAG, etag);
            }
            headers.insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            );
            return Ok(response);
        }
    }
    if fs_nls {
        let mut response = Response::new(if head {
            full(Bytes::new())
        } else {
            full(Bytes::from_static(b"{}"))
        });
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        return Ok(response);
    }
    // The pooled client routes by URI authority; the original Host header is
    // kept so the upstream still sees the Workbench authority.
    *req.uri_mut() = format!("http://{upstream}{target}").parse::<Uri>()?;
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
    let response = timeout(UPSTREAM_BUDGET, upstream_client().request(req)).await??;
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
        UPSTREAM_BUDGET,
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
        let script = crate::workbench_html::rewrite_native_bundle(std::str::from_utf8(&html)?)?;
        let script = crate::workbench_html::rewrite_native_profile_copy(&script)?;
        let script = crate::workbench_html::rewrite_native_file_dialog(&script)?;
        let script = crate::workbench_html::rewrite_native_folder_pick(&script)?;
        let script = crate::workbench_html::rewrite_native_open_file(&script)?;
        let script = crate::workbench_html::rewrite_native_save_dialog(&script)?;
        let script = crate::workbench_html::rewrite_native_save_pick(&script)?;
        let script = crate::workbench_html::rewrite_native_sign(&script)?;
        let script = crate::workbench_html::rewrite_native_vsda(&script)?;
        crate::workbench_html::rewrite_native_copilot_plugins(&script)?
    } else if manifest {
        rewrite_fs_manifest(std::str::from_utf8(&html)?)?
    } else {
        crate::workbench_html::rewrite_native(
            std::str::from_utf8(&html)?,
            &format!("localhost:{}", upstream.port()),
            authority,
            product,
            workspace,
        )?
    };
    let body = Bytes::from(text);
    if bundle {
        let etag = format!("\"{:x}\"", Sha256::digest(&body));
        // A revalidation can also arrive on a cold cache (for example after a
        // folder switch); answer it with the freshly computed tag.
        let not_modified = etag_matches(if_none_match.as_ref(), &etag);
        // A folder switch starts a new backend on a new upstream port; bound
        // the map instead of accumulating one bundle per switch.
        let mut cache = bundle_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !cache.contains_key(&upstream) && cache.len() >= 4 {
            cache.clear();
        }
        cache.insert(
            upstream,
            CachedBundle {
                body: body.clone(),
                etag: etag.clone(),
            },
        );
        if let Ok(value) = header::HeaderValue::from_str(&etag) {
            parts.headers.insert(header::ETAG, value);
        }
        parts.headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
        if not_modified {
            parts.status = StatusCode::NOT_MODIFIED;
            return Ok(Response::from_parts(parts, full(Bytes::new())));
        }
    }
    Ok(Response::from_parts(parts, full(body)))
}

fn rewrite_fs_manifest(text: &str) -> Result<String, ErrorBox> {
    let mut manifest: serde_json::Value = serde_json::from_str(text)?;
    let events = manifest["activationEvents"]
        .as_array_mut()
        .ok_or_else(|| std::io::Error::other("invalid fs extension activationEvents"))?;
    crate::extensions::native_drop_activation(events);
    crate::extensions::native_reveal_contribution(&mut manifest);
    Ok(serde_json::to_string(&manifest)?)
}

fn is_remote_resource_path(path: &str) -> bool {
    const RESOURCE_PATH: &str = "vscode-remote-resource";
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    if path == RESOURCE_PATH {
        return true;
    }
    // The workbench prefixes the request with its server product segment,
    // `<product>-<commit>`: `stable-…` for a release build, `oss-…` for the
    // open-source build this host serves.
    let Some((segment, rest)) = path.split_once('/') else {
        return false;
    };
    let Some((product, commit)) = segment.split_once('-') else {
        return false;
    };
    !product.is_empty()
        && rest == RESOURCE_PATH
        && commit.len() == 40
        && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn resource_relative_path(root: &Path, requested: &str) -> Option<PathBuf> {
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.strip_prefix("//?/").unwrap_or(&root);
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return None;
    }
    let requested = requested.replace('\\', "/");
    let requested = requested
        .strip_prefix('/')
        .filter(|path| {
            let bytes = path.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes.get(1) == Some(&b':')
                && bytes.get(2) == Some(&b'/')
        })
        .unwrap_or(&requested);
    if !requested
        .get(..root.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(root))
    {
        return None;
    }
    let suffix = requested.get(root.len()..)?.strip_prefix('/')?;
    if suffix.is_empty() {
        return None;
    }
    let relative = Path::new(suffix);
    relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
        .then(|| relative.to_owned())
}

async fn serve_gallery_vsix(
    gallery: &crate::gallery::Gallery,
    publisher: &str,
    name: &str,
    version: &str,
    head: bool,
) -> Response<Body> {
    let Some(path) = gallery.vsix_path(publisher, name, version) else {
        return reply(StatusCode::NOT_FOUND, "Gallery VSIX not found");
    };
    const MAX_VSIX_BYTES: u64 = 64 * 1024 * 1024;
    let metadata = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || fs::metadata(path)).await
    };
    let Ok(Ok(metadata)) = metadata else {
        return reply(StatusCode::NOT_FOUND, "Gallery VSIX not found");
    };
    if !metadata.is_file() || metadata.len() > MAX_VSIX_BYTES {
        return reply(StatusCode::NOT_FOUND, "Gallery VSIX not found");
    }
    if head {
        return Response::new(full(Bytes::new()));
    }
    match tokio::task::spawn_blocking(move || fs::read(path)).await {
        Ok(Ok(bytes)) => {
            let mut response = Response::new(full(Bytes::from(bytes)));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/octet-stream"),
            );
            response
        }
        _ => reply(StatusCode::NOT_FOUND, "Gallery VSIX not found"),
    }
}

async fn serve_remote_resource(req: &Request<Incoming>, root: &Path) -> Response<Body> {
    let Some(path) = req.uri().query().and_then(query_path) else {
        return reply(
            StatusCode::BAD_REQUEST,
            "Missing or invalid remote resource path",
        );
    };
    let Some(relative) = resource_relative_path(root, &path) else {
        return reply(StatusCode::FORBIDDEN, "Remote resource outside state");
    };
    let target = root.join(relative);
    let Ok(_locked) = crate::native_io::LockedPath::new(&target, false) else {
        return reply(StatusCode::NOT_FOUND, "Remote resource not found");
    };
    let Ok(file) = crate::native_io::open_no_follow(&target, fs::OpenOptions::new().read(true))
    else {
        return reply(StatusCode::NOT_FOUND, "Remote resource not found");
    };
    let Ok(metadata) = file.metadata() else {
        return reply(StatusCode::NOT_FOUND, "Remote resource not found");
    };
    if !metadata.is_file() {
        return reply(StatusCode::NOT_FOUND, "Remote resource not found");
    }
    const MAX_RESOURCE_BYTES: u64 = 32 * 1024 * 1024;
    if metadata.len() > MAX_RESOURCE_BYTES {
        return reply(StatusCode::PAYLOAD_TOO_LARGE, "Remote resource too large");
    }
    let bytes = if req.method() == Method::HEAD {
        Bytes::new()
    } else {
        let capacity = metadata.len() as usize;
        let limit = MAX_RESOURCE_BYTES + 1;
        // A resource can be tens of megabytes; keep it off the async runtime.
        match tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::with_capacity(capacity);
            let read = file.take(limit).read_to_end(&mut bytes);
            (read, bytes)
        })
        .await
        {
            Ok((Ok(_), bytes)) => {
                if bytes.len() as u64 > MAX_RESOURCE_BYTES {
                    return reply(StatusCode::PAYLOAD_TOO_LARGE, "Remote resource too large");
                }
                Bytes::from(bytes)
            }
            _ => return reply(StatusCode::NOT_FOUND, "Remote resource not found"),
        }
    };
    let length = if req.method() == Method::HEAD {
        metadata.len()
    } else {
        bytes.len() as u64
    };
    let mut response = Response::new(full(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type(&target)),
    );
    if let Ok(value) = header::HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    response
}

// The tests stay next to the helpers they cover.
#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::{
        etag_matches, is_remote_resource_path, resource_relative_path, rewrite_fs_manifest,
    };
    use hyper::header;
    use std::path::{Path, PathBuf};

    #[test]
    fn etag_revalidation_accepts_wildcard_and_weak_tags() {
        let value = |text: &'static str| header::HeaderValue::from_static(text);
        assert!(etag_matches(Some(&value("\"abc\"")), "\"abc\""));
        assert!(etag_matches(Some(&value("W/\"abc\"")), "\"abc\""));
        assert!(etag_matches(Some(&value("*")), "\"abc\""));
        assert!(etag_matches(Some(&value("\"x\", \"abc\"")), "\"abc\""));
        assert!(!etag_matches(Some(&value("\"other\"")), "\"abc\""));
        assert!(!etag_matches(None, "\"abc\""));
    }

    #[test]
    fn fs_manifest_activates_native_drop_relay() {
        let source = r#"{"activationEvents":["onFileSystem:vscode-test-web"],"browser":"./dist/fsExtensionMain.js"}"#;
        let rewritten = rewrite_fs_manifest(source).unwrap();
        let value: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            value["activationEvents"],
            serde_json::json!(["onFileSystem:vscode-test-web", "*"])
        );
        assert_eq!(value["browser"], "./dist/fsExtensionMain.js");
        assert_eq!(rewrite_fs_manifest(&rewritten).unwrap(), rewritten);
        let manifest: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            manifest["contributes"]["commands"][0]["command"],
            "native-vscode.revealFileInOS"
        );
        assert_eq!(
            manifest["contributes"]["commands"][1]["command"],
            "native-vscode.checkForUpdate"
        );
        assert_eq!(
            manifest["contributes"]["menus"]["explorer/context"][0]["command"],
            "native-vscode.revealFileInOS"
        );
    }

    #[test]
    fn remote_resource_paths_accept_any_product_segment() {
        let commit = "fd90a6deb021003d28f232fd2199a70348aa3d28";
        assert!(is_remote_resource_path("/vscode-remote-resource"));
        assert!(is_remote_resource_path(&format!(
            "/stable-{commit}/vscode-remote-resource"
        )));
        assert!(is_remote_resource_path(&format!(
            "/oss-{commit}/vscode-remote-resource"
        )));
        for path in [
            "/oss-/vscode-remote-resource".to_owned(),
            format!("/oss-{commit}/vscode-remote-resource/extra"),
            format!("/oss-{commit}/other"),
            format!("/{commit}/vscode-remote-resource"),
            "/oss-fd90a6deb021003d28f232fd2199a70348aa3d2/vscode-remote-resource".to_owned(),
            "/oss-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/vscode-remote-resource".to_owned(),
        ] {
            assert!(!is_remote_resource_path(&path), "{path}");
        }
    }

    #[test]
    fn resource_paths_are_confined_before_filesystem_access() {
        let root = Path::new(r"D:\extensions");
        assert_eq!(
            resource_relative_path(root, r"/d:/extensions/publisher/welcome.webp"),
            Some(PathBuf::from("publisher/welcome.webp"))
        );
        assert_eq!(
            resource_relative_path(
                Path::new(r"\\?\D:\extensions"),
                r"/d:/extensions/publisher/welcome.webp"
            ),
            Some(PathBuf::from("publisher/welcome.webp"))
        );
        for path in [
            r"\\server\share\secret",
            r"\\?\C:\secret",
            r"D:\outside\secret",
            r"D:\extensions\..\secret",
            "é:/extensions/secret",
        ] {
            assert!(resource_relative_path(root, path).is_none(), "{path:?}");
        }
    }
}

fn query_path(query: &str) -> Option<String> {
    let mut path = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == "path" {
            if path.is_some() {
                return None;
            }
            path = Some(percent_decode(value)?);
        }
    }
    path
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex(*bytes.get(index + 1)?)?;
            let low = hex(*bytes.get(index + 2)?)?;
            decoded.push(high << 4 | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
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
