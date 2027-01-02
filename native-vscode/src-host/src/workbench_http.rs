use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header, server,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    error::Error,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};

type ErrorBox = Box<dyn Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, ErrorBox>;

const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

#[derive(Clone)]
struct CachedBundle {
    body: Bytes,
    gzip_body: Bytes,
    etag: String,
    gzip_etag: String,
}

/// The vendor tree is read-only for the process lifetime, so the rewritten
/// Workbench bundle is computed once per build tree and shared by every
/// reload and window.
static BUNDLE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, CachedBundle>>,
> = std::sync::OnceLock::new();

fn bundle_cache() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, CachedBundle>> {
    BUNDLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// `If-None-Match` uses weak comparison: `*` matches any representation, and
/// a `W/` prefix does not matter for GET/HEAD revalidation.
fn etag_matches(value: Option<&header::HeaderValue>, etag: &str) -> bool {
    let etag = etag.strip_prefix("W/").unwrap_or(etag);
    value
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
            })
        })
}

pub async fn serve(io: TcpStream, authority: &str) -> Result<(), ErrorBox> {
    serve_with_upgrade(
        io,
        authority,
        None,
        None,
        None,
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
    authority: &str,
    product: Option<&serde_json::Value>,
    resource_root: Option<&Path>,
    gallery: Option<&crate::gallery::Gallery>,
    assets: Option<&crate::static_assets::Assets<'_>>,
    extension: Option<&str>,
    wsl: Option<&crate::wsl::WslManager>,
    ssh: Option<&crate::ssh::SshManager>,
    docker: Option<&crate::docker::DockerManager>,
    handler: F,
) -> Result<(), ErrorBox>
where
    F: Fn(tokio_tungstenite::WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>) -> Fut
        + Clone
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if !io.local_addr()?.ip().is_loopback() || !io.peer_addr()?.ip().is_loopback() {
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
                        #[cfg(windows)]
                        if req.uri().path() == "/terminal/ws" {
                            return Ok::<_, Infallible>(upgrade(
                                &mut req,
                                authority,
                                |socket| async move {
                                    crate::conpty::serve_terminal_ws(
                                        socket,
                                        crate::conpty::global(),
                                    )
                                    .await;
                                },
                            ));
                        }
                        return Ok::<_, Infallible>(upgrade(&mut req, authority, handler));
                    }
                    let response = match proxy(
                        req,
                        authority,
                        product,
                        resource_root,
                        gallery,
                        assets,
                        extension,
                        wsl,
                        ssh,
                        docker,
                    )
                    .await
                    {
                        Ok(response) => response,
                        Err(error) => {
                            crate::host_log!("ERROR", "Workbench HTTP: {error}");
                            reply(StatusCode::BAD_GATEWAY, "Workbench request failed")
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
    req: Request<Incoming>,
    authority: &str,
    product: Option<&serde_json::Value>,
    resource_root: Option<&Path>,
    gallery: Option<&crate::gallery::Gallery>,
    assets: Option<&crate::static_assets::Assets<'_>>,
    extension: Option<&str>,
    wsl: Option<&crate::wsl::WslManager>,
    ssh: Option<&crate::ssh::SshManager>,
    docker: Option<&crate::docker::DockerManager>,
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
    if let Some(assets) = assets {
        let path = req.uri().path();
        if matches!(*req.method(), Method::GET | Method::HEAD) {
            let head = *req.method() == Method::HEAD;
            match path {
                "/" => {
                    let remote = match remote_override(wsl, ssh, docker, req.uri().query()).await {
                        Ok(remote) => remote,
                        Err(WslPageError::Refused) => {
                            return Ok(reply(StatusCode::FORBIDDEN, "remote page request refused"));
                        }
                        Err(WslPageError::Server(error)) => {
                            crate::host_log!("ERROR", "remote server: {error}");
                            return Ok(reply_text(
                                StatusCode::BAD_GATEWAY,
                                format!("remote server unavailable: {error}"),
                            ));
                        }
                    };
                    // Rendering reads the Workbench template and bootstrap;
                    // keep those file reads off the async runtime.
                    let reference = assets.reference.to_path_buf();
                    let authority = authority.to_owned();
                    let product = product.cloned();
                    // The page is rendered purely from its URL: a remote
                    // target, a workspace file or one local folder.
                    let (workspace_uri, folder_uri) = if remote.is_some() {
                        (None, None)
                    } else {
                        let query = req.uri().query();
                        (
                            query.and_then(|query| workspace_query_path(query, &authority)),
                            query.and_then(|query| folder_query_path(query, &authority)),
                        )
                    };
                    // A remote payload carries the placeholder authority on
                    // first load, and a concrete one after the bootstrap
                    // swaps it into location.search. Validate and bind its
                    // URIs to the live proxy authority on every load, so a
                    // reload after a proxy restart does not keep a dead port.
                    let remote_payload = match remote.as_ref().map(|remote| {
                        req.uri()
                            .query()
                            .and_then(|query| crate::ssh::query_param(query, "payload"))
                            .map(|payload| rewrite_remote_payload(&payload, &remote.authority))
                            .transpose()
                    }) {
                        Some(Ok(payload)) => payload,
                        Some(Err(WslPageError::Refused)) => {
                            return Ok(reply(
                                StatusCode::FORBIDDEN,
                                "remote payload request refused",
                            ));
                        }
                        Some(Err(WslPageError::Server(error))) => {
                            crate::host_log!("ERROR", "remote payload: {error}");
                            return Ok(reply_text(
                                StatusCode::BAD_GATEWAY,
                                format!("remote payload unavailable: {error}"),
                            ));
                        }
                        None => None,
                    };
                    let page = tokio::task::spawn_blocking(move || {
                        crate::static_assets::workbench_page(
                            &reference,
                            &authority,
                            product.as_ref(),
                            folder_uri.as_deref(),
                            workspace_uri.as_deref(),
                            remote.as_ref(),
                            remote_payload.as_deref(),
                        )
                    })
                    .await;
                    return match page {
                        Ok(Ok(page)) => Ok(local_response(
                            &req,
                            &public_host,
                            StatusCode::OK,
                            "text/html; charset=utf-8",
                            Bytes::from(page),
                            head,
                        )),
                        Ok(Err(error)) => {
                            crate::host_log!("ERROR", "Workbench page: {error}");
                            Ok(reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Workbench page unavailable",
                            ))
                        }
                        Err(error) => {
                            crate::host_log!("ERROR", "Workbench page task: {error}");
                            Ok(reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Workbench page unavailable",
                            ))
                        }
                    };
                }
                "/callback" => {
                    let reference = assets.reference.to_path_buf();
                    let page = tokio::task::spawn_blocking(move || {
                        crate::static_assets::callback_page(&reference)
                    })
                    .await;
                    return match page {
                        Ok(Ok(page)) => Ok(local_response(
                            &req,
                            &public_host,
                            StatusCode::OK,
                            "text/html; charset=utf-8",
                            Bytes::from(page),
                            head,
                        )),
                        _ => Ok(reply(StatusCode::NOT_FOUND, "Callback page not found")),
                    };
                }
                _ => {}
            }
            if path.starts_with("/static/build/") {
                return Ok(
                    serve_built_asset(assets.web_root, path, &req, &public_host, head).await,
                );
            }
        }
    }
    let head = req.method() == Method::HEAD;
    if let Some(script) = extension.filter(|_| {
        public_host == authority
            && matches!(*req.method(), Method::GET | Method::HEAD)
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
        let mut response = Response::new(if head {
            full(Bytes::new())
        } else {
            full(Bytes::from(script.to_owned()))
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
    if extension.is_some()
        && public_host == authority
        && matches!(*req.method(), Method::GET | Method::HEAD)
    {
        let path = req.uri().path();
        // The built-in fs extension has no localized strings.
        if path == "/static/extensions/fs/package.nls.json" {
            return Ok(local_response(
                &req,
                &public_host,
                StatusCode::OK,
                "application/json; charset=utf-8",
                Bytes::from_static(b"{}"),
                head,
            ));
        }
        if path == "/static/extensions/fs/package.json" {
            if let Some(assets) = assets {
                let manifest = assets.reference.join("fs-provider/package.json");
                let rewritten = tokio::task::spawn_blocking(move || -> Result<String, ErrorBox> {
                    rewrite_fs_manifest(&fs::read_to_string(manifest)?)
                })
                .await;
                return Ok(match rewritten {
                    Ok(Ok(text)) => local_response(
                        &req,
                        &public_host,
                        StatusCode::OK,
                        "application/json; charset=utf-8",
                        Bytes::from(text),
                        head,
                    ),
                    _ => reply(StatusCode::NOT_FOUND, "fs extension manifest not found"),
                });
            }
        }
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
    if public_host == authority {
        if let Some(ssh) = ssh {
            if req.uri().path() == "/ssh/forwards" {
                return Ok(handle_ssh_forwards(req, ssh).await);
            }
            if req.uri().path() == "/ssh/detected-ports" {
                return Ok(handle_ssh_detected_ports(req, ssh).await);
            }
            if req.uri().path() == "/ssh/reconnect" {
                return Ok(handle_ssh_reconnect(req, ssh).await);
            }
        }
        if let Some(docker) = docker {
            if req.uri().path() == "/docker/forwards" {
                return Ok(handle_docker_forwards(req, docker).await);
            }
            if req.uri().path() == "/docker/detected-ports" {
                return Ok(handle_docker_detected_ports(req, docker).await);
            }
        }
        if let Some(wsl) = wsl {
            if req.uri().path() == "/wsl/detected-ports" {
                return Ok(handle_wsl_detected_ports(req, wsl).await);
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
    Ok(reply(StatusCode::NOT_FOUND, "Workbench route not found"))
}

/// Why a WSL page request did not render.
#[derive(Debug)]
pub(crate) enum WslPageError {
    /// The request was not one this host generated (missing or wrong key, or
    /// a malformed Linux path).
    Refused,
    /// The distro's server could not be started.
    Server(String),
}

/// Validates every Linux path a remote page request carries. Folder and
/// workspace normally arrive alone, but a hand-crafted query can carry both
/// and the renderer prefers the workspace, so validating only one of them
/// (e.g. via `.or()`) would let an invalid workspace through.
fn validate_remote_paths(
    folder: Option<&str>,
    workspace: Option<&str>,
) -> Result<(), WslPageError> {
    for path in [folder, workspace].into_iter().flatten() {
        crate::wsl::validate_linux_path(path).map_err(|_| WslPageError::Refused)?;
    }
    Ok(())
}

/// Validates and (re)binds the `vscode-remote://` URIs a remote launch
/// payload carries. Remote windows are constructed before the proxy port
/// exists, so launch payloads carry `launch::REMOTE_PAYLOAD_AUTHORITY` in
/// place of the proxy authority; after the bootstrap swaps it into
/// `location.search`, a reload after a proxy restart must still be bound to
/// the live port. Only URI-bearing payload entries are touched — `profile`
/// and other values are left verbatim. Every URI path is percent-decoded
/// and checked with `validate_linux_path`, and a malformed payload refuses
/// the page.
pub(crate) fn rewrite_remote_payload(
    payload: &str,
    authority: &str,
) -> Result<String, WslPageError> {
    const PREFIX: &str = "vscode-remote://";
    let mut entries: Vec<serde_json::Value> =
        serde_json::from_str(payload).map_err(|_| WslPageError::Refused)?;
    for entry in &mut entries {
        let Some(pair) = entry.as_array_mut() else {
            return Err(WslPageError::Refused);
        };
        if pair.len() != 2 {
            return Err(WslPageError::Refused);
        }
        let (Some(name), Some(value)) = (pair[0].as_str(), pair[1].as_str()) else {
            return Err(WslPageError::Refused);
        };
        if !matches!(name, "openFile" | "diffFileSecondary" | "diffFilePrimary") {
            continue;
        }
        let Some(rest) = value.strip_prefix(PREFIX) else {
            continue;
        };
        let Some(slash) = rest.find('/') else {
            return Err(WslPageError::Refused);
        };
        let path_and_pos = &rest[slash..];
        // The app percent-encodes colons in path segments; a literal
        // `:digits` suffix is the Workbench's goto position, not path
        // content. Strip the whole position before validating, so nothing
        // after a literal colon in a crafted path escapes the check.
        let mut path = path_and_pos;
        while let Some(colon) = path.rfind(':') {
            let suffix = &path[colon + 1..];
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                break;
            }
            path = &path[..colon];
        }
        let decoded = percent_decode(path).ok_or(WslPageError::Refused)?;
        crate::wsl::validate_linux_path(&decoded).map_err(|_| WslPageError::Refused)?;
        pair[1] = serde_json::json!(format!("{PREFIX}{authority}{path_and_pos}"));
    }
    serde_json::to_string(&entries).map_err(|_| WslPageError::Refused)
}

/// Resolves the remote override a page request asks for (`?wsl=...` or
/// `?ssh=...`), starting the backend's Linux server when needed. `None` is an
/// ordinary local window. WSL and SSH keys are checked separately so a page
/// signed for one transport cannot start a session on the other.
pub(crate) async fn remote_override(
    wsl: Option<&crate::wsl::WslManager>,
    ssh: Option<&crate::ssh::SshManager>,
    docker: Option<&crate::docker::DockerManager>,
    query: Option<&str>,
) -> Result<Option<crate::workbench_html::RemoteOverride>, WslPageError> {
    let Some(query) = query else {
        return Ok(None);
    };
    let docker_target =
        crate::docker::container_query_full(query).map_err(|_| WslPageError::Refused)?;
    if docker_target.is_some() || crate::docker::query_param(query, "containerKey").is_some() {
        let manager = docker.ok_or(WslPageError::Refused)?;
        let crate::docker::DockerQuery {
            container,
            folder,
            workspace,
        } = docker_target.ok_or(WslPageError::Refused)?;
        crate::docker::validate_container(&container).map_err(|_| WslPageError::Refused)?;
        if crate::docker::query_param(query, "containerKey").as_deref() != Some(manager.key()) {
            return Err(WslPageError::Refused);
        }
        validate_remote_paths(folder.as_deref(), workspace.as_deref())?;
        let endpoint = manager.ensure_session(&container).await.map_err(|error| {
            let formatted = crate::remote_diagnostics::classify_remote_error(
                crate::remote_diagnostics::RemoteBackend::Docker,
                &error,
            )
            .format_user_message();
            WslPageError::Server(formatted)
        })?;
        return Ok(Some(crate::workbench_html::RemoteOverride {
            authority: endpoint.proxy_authority(),
            signing_key: endpoint.signing_key,
            label: format!("$(remote) Container: {container}"),
            tooltip: format!("Editing in Docker container: {container}"),
            folder,
            workspace,
        }));
    }
    if let (Some(manager), Ok(Some(target))) = (ssh, crate::ssh::ssh_query_full(query)) {
        let crate::ssh::SshHosts {
            host,
            folder,
            workspace,
        } = target;
        crate::ssh::validate_ssh_host(&host).map_err(|_| WslPageError::Refused)?;
        if crate::ssh::query_param(query, "sshKey").as_deref() != Some(manager.key()) {
            return Err(WslPageError::Refused);
        }
        validate_remote_paths(folder.as_deref(), workspace.as_deref())?;
        let endpoint = manager.ensure_session(&host).await.map_err(|error| {
            let formatted = crate::remote_diagnostics::classify_remote_error(
                crate::remote_diagnostics::RemoteBackend::Ssh,
                &error,
            )
            .format_user_message();
            WslPageError::Server(formatted)
        })?;
        return Ok(Some(crate::workbench_html::RemoteOverride {
            authority: endpoint.proxy_authority(),
            signing_key: endpoint.signing_key,
            label: format!("$(remote) SSH: {host}"),
            tooltip: format!("Editing over SSH: {host}"),
            folder,
            workspace,
        }));
    }
    if let (
        Some(manager),
        Ok(Some(crate::wsl::WslQuery {
            distro,
            folder,
            workspace,
        })),
    ) = (wsl, crate::wsl::wsl_query_full(query))
    {
        crate::wsl::validate_distro(&distro).map_err(|_| WslPageError::Refused)?;
        if crate::wsl::query_param(query, "wslKey").as_deref() != Some(manager.key()) {
            return Err(WslPageError::Refused);
        }
        validate_remote_paths(folder.as_deref(), workspace.as_deref())?;
        let endpoint = manager.ensure_session(&distro).await.map_err(|error| {
            let formatted = crate::remote_diagnostics::classify_remote_error(
                crate::remote_diagnostics::RemoteBackend::Wsl,
                &error,
            )
            .format_user_message();
            WslPageError::Server(formatted)
        })?;
        return Ok(Some(crate::workbench_html::RemoteOverride {
            authority: endpoint.proxy_authority(),
            signing_key: endpoint.signing_key,
            label: format!("$(remote) WSL: {}", endpoint.distro),
            tooltip: format!("Editing in WSL: {}", endpoint.distro),
            folder,
            workspace,
        }));
    }
    if crate::ssh::ssh_query_full(query).is_err()
        || crate::ssh::query_param(query, "sshKey").is_some()
        || crate::wsl::wsl_query_full(query).is_err()
        || crate::wsl::query_param(query, "wslKey").is_some()
    {
        return Err(WslPageError::Refused);
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) async fn wsl_remote(
    wsl: Option<&crate::wsl::WslManager>,
    query: Option<&str>,
) -> Result<Option<crate::workbench_html::RemoteOverride>, WslPageError> {
    remote_override(wsl, None, None, query).await
}

/// A response the Rust host generated itself, carrying the headers the
/// reference server's middleware would have added.
fn local_response(
    req: &Request<Incoming>,
    public_host: &str,
    status: StatusCode,
    content_type: &'static str,
    body: Bytes,
    head: bool,
) -> Response<Body> {
    let length = body.len();
    let mut response = Response::new(if head { full(Bytes::new()) } else { full(body) });
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    if let Ok(value) = header::HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    apply_cors(headers, req, public_host);
    response
}

/// Mirror the reference server's CORS rule: echo the origin only for a
/// single-label subdomain of the requested host, or a VS Code CDN/webview
/// origin (the webview content is loaded cross-origin from those).
fn apply_cors(headers: &mut header::HeaderMap, req: &Request<Incoming>, public_host: &str) {
    headers.insert(
        "cross-origin-resource-policy",
        header::HeaderValue::from_static("cross-origin"),
    );
    let Some(origin) = req.headers().get(header::ORIGIN).filter(|origin| {
        origin
            .to_str()
            .is_ok_and(|origin| origin_allowed(origin, public_host))
    }) else {
        return;
    };
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        header::HeaderValue::from_static("true"),
    );
    append_vary(headers, "Origin");
}

fn append_vary(headers: &mut header::HeaderMap, token: &'static str) {
    match headers
        .get(header::VARY)
        .and_then(|value| value.to_str().ok())
    {
        Some(existing)
            if existing
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token)) => {}
        Some(existing) => {
            let combined = format!("{existing}, {token}");
            if let Ok(value) = header::HeaderValue::from_str(&combined) {
                headers.insert(header::VARY, value);
            }
        }
        None => {
            headers.insert(header::VARY, header::HeaderValue::from_static(token));
        }
    }
}

fn accepts_gzip(headers: &header::HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| {
            let mut parts = item.split(';');
            let encoding = parts.next().unwrap_or("").trim();
            if !encoding.eq_ignore_ascii_case("gzip") {
                return false;
            }
            !parts.any(|param| {
                let param = param.trim();
                param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                    .is_some_and(|q| q.trim().parse::<f32>().is_ok_and(|value| value == 0.0))
            })
        })
}

fn origin_allowed(origin: &str, public_host: &str) -> bool {
    // Every webview and worker URL now points at this server, so only a
    // single-label subdomain of the requested host is trusted.
    let Some(host) = origin.strip_prefix("http://") else {
        return false;
    };
    let Some((label, parent)) = host.split_once('.') else {
        return false;
    };
    parent == public_host
        && !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

async fn serve_built_asset(
    web_root: &Path,
    path: &str,
    req: &Request<Incoming>,
    public_host: &str,
    head: bool,
) -> Response<Body> {
    const BUNDLE: &str = "/static/build/out/vs/workbench/workbench.web.main.internal.js";
    let canonical_root = match crate::static_assets::lookup_cached_root(web_root) {
        Some(root) => root,
        None => {
            let root = web_root.to_path_buf();
            match tokio::task::spawn_blocking(move || {
                crate::static_assets::cached_canonical_root(&root)
            })
            .await
            {
                Ok(Some(root)) => root,
                _ => return reply(StatusCode::NOT_FOUND, "Asset not found"),
            }
        }
    };
    let Some(file) = crate::static_assets::web_file_under(&canonical_root, path) else {
        return reply(StatusCode::NOT_FOUND, "Asset not found");
    };
    if path == BUNDLE {
        let key = canonical_root;
        let cached = bundle_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .cloned();
        let cached = match cached {
            Some(cached) => cached,
            None => {
                // The bundle is 25 MB; read, verify, hash, and gzip-compress it
                // once off the async runtime and keep it cached for the process.
                let read = tokio::task::spawn_blocking(move || -> Result<CachedBundle, ErrorBox> {
                    let body = Bytes::from(fs::read(&file)?);
                    // Every native adaptation is a build-time source patch now;
                    // a vendor bundle without them would silently lose the
                    // native dialogs, profiles, signer and workspace provider.
                    if !patched_bundle(&body) {
                        return Err("vendor Workbench is not patched; run native-vscode/scripts/build-native.cjs".into());
                    }
                    let mut encoder =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                    std::io::Write::write_all(&mut encoder, &body)?;
                    let gzip_body = Bytes::from(encoder.finish()?);
                    let digest = format!("{:x}", Sha256::digest(&body));
                    let etag = format!("\"{digest}\"");
                    let gzip_etag = format!("\"{digest}-gzip\"");
                    Ok(CachedBundle {
                        body,
                        gzip_body,
                        etag,
                        gzip_etag,
                    })
                })
                .await;
                let entry = match read {
                    Ok(Ok(entry)) => entry,
                    Ok(Err(error)) => {
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
                        {
                            return reply(StatusCode::NOT_FOUND, "Asset not found");
                        }
                        crate::host_log!("ERROR", "Workbench bundle rejected: {error}");
                        return reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Workbench bundle unavailable",
                        );
                    }
                    Err(error) => {
                        crate::host_log!("ERROR", "Workbench bundle read failed: {error}");
                        return reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Workbench bundle unavailable",
                        );
                    }
                };
                let mut cache = bundle_cache()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !cache.contains_key(&key) && cache.len() >= 4 {
                    cache.clear();
                }
                cache.insert(key, entry.clone());
                entry
            }
        };
        return bundle_response(&cached, req, public_host, head);
    }
    serve_plain_asset(file, req, public_host, head).await
}

/// The markers come from `0004-native-sign.patch` and
/// `0007-native-workspace-provider.patch`; only a build that applied the
/// patches in `native-vscode/patches/vscode` carries them.
fn patched_bundle(body: &[u8]) -> bool {
    const MARKERS: &[&[u8]] = &[b"__nativeConnectionToken", b"__nativeWorkspaceProvider"];
    MARKERS
        .iter()
        .all(|marker| body.windows(marker.len()).any(|window| window == *marker))
}

fn bundle_response(
    cached: &CachedBundle,
    req: &Request<Incoming>,
    public_host: &str,
    head: bool,
) -> Response<Body> {
    let gzip = accepts_gzip(req.headers());
    let etag = if gzip {
        &cached.gzip_etag
    } else {
        &cached.etag
    };
    let not_modified = etag_matches(req.headers().get(header::IF_NONE_MATCH), etag);
    let payload = if gzip {
        &cached.gzip_body
    } else {
        &cached.body
    };
    let mut response = Response::new(if not_modified || head {
        full(Bytes::new())
    } else {
        full(payload.clone())
    });
    if not_modified {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
    }
    let headers = response.headers_mut();
    if let Ok(value) = header::HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(IMMUTABLE_CACHE_CONTROL),
    );
    if !not_modified {
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/javascript; charset=utf-8"),
        );
        if gzip {
            headers.insert(
                header::CONTENT_ENCODING,
                header::HeaderValue::from_static("gzip"),
            );
        }
        if let Ok(value) = header::HeaderValue::from_str(&payload.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
    }
    apply_cors(headers, req, public_host);
    append_vary(headers, "Accept-Encoding");
    response
}

async fn serve_plain_asset(
    file: PathBuf,
    req: &Request<Incoming>,
    public_host: &str,
    head: bool,
) -> Response<Body> {
    let Ok(metadata) = tokio::fs::metadata(&file).await else {
        return reply(StatusCode::NOT_FOUND, "Asset not found");
    };
    if !metadata.is_file() {
        return reply(StatusCode::NOT_FOUND, "Asset not found");
    }
    let etag = asset_etag(&metadata);
    if let Some(etag) = &etag {
        if etag_matches(req.headers().get(header::IF_NONE_MATCH), etag) {
            return not_modified_response(etag, req, public_host);
        }
    }
    let body = if head {
        Bytes::new()
    } else {
        match tokio::fs::read(&file).await {
            Ok(bytes) => Bytes::from(bytes),
            Err(_) => return reply(StatusCode::NOT_FOUND, "Asset not found"),
        }
    };
    let mut response = local_response(
        req,
        public_host,
        StatusCode::OK,
        crate::static_assets::mime(&file),
        body,
        head,
    );
    let headers = response.headers_mut();
    if let Some(etag) = &etag {
        if let Ok(value) = header::HeaderValue::from_str(etag) {
            headers.insert(header::ETAG, value);
        }
    }
    if head {
        // A HEAD response has no body, but its length is the file's.
        if let Ok(value) = header::HeaderValue::from_str(&metadata.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
    }
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(IMMUTABLE_CACHE_CONTROL),
    );
    response
}

/// A weak validator from size and modification time lets a reload revalidate
/// hundreds of assets without reading them again. The signed timestamp keeps
/// pre-epoch times distinct.
fn asset_etag(metadata: &std::fs::Metadata) -> Option<String> {
    let modified = metadata.modified().ok()?;
    let nanos: i128 = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Some(format!("W/\"{:x}-{nanos}\"", metadata.len()))
}

fn not_modified_response(etag: &str, req: &Request<Incoming>, public_host: &str) -> Response<Body> {
    let mut response = Response::new(full(Bytes::new()));
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    let headers = response.headers_mut();
    if let Ok(value) = header::HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(IMMUTABLE_CACHE_CONTROL),
    );
    apply_cors(headers, req, public_host);
    response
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn json_reply(status: StatusCode, body: serde_json::Value) -> Response<Body> {
    let mut response = Response::new(full(serde_json::to_string(&body).unwrap_or_default()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn authorize_remote_key(
    req: &Request<Incoming>,
    header_name: &str,
    expected_key: &str,
    error_msg: &str,
) -> Result<(), Box<Response<Body>>> {
    let provided = req
        .headers()
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if constant_time_eq(provided.as_bytes(), expected_key.as_bytes()) {
        Ok(())
    } else {
        Err(Box::new(json_reply(
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": error_msg }),
        )))
    }
}

fn parse_detected_ports_target(
    req: &Request<Incoming>,
    header_name: &str,
    expected_key: &str,
    query_name: &str,
    validate: fn(&str) -> Result<(), String>,
) -> Result<String, Box<Response<Body>>> {
    authorize_remote_key(req, header_name, expected_key, "Remote key refused")?;
    if *req.method() != Method::GET {
        return Err(Box::new(json_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({ "error": "Method not allowed" }),
        )));
    }
    let Some(target) = req
        .uri()
        .query()
        .and_then(|q| crate::ssh::query_param(q, query_name))
        .filter(|v| !v.is_empty())
    else {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": format!("Missing {query_name}") }),
        )));
    };
    if let Err(error) = validate(&target) {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": error }),
        )));
    }
    Ok(target)
}

async fn parse_forward_payload(
    body: Incoming,
) -> Result<(String, u16, Option<u16>), Box<Response<Body>>> {
    let Ok(collected) = Limited::new(body, 16 * 1024).collect().await else {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "Invalid forward payload" }),
        )));
    };
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&collected.to_bytes()) else {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "Invalid forward JSON" }),
        )));
    };
    let Some(target) = payload["host"].as_str().filter(|h| !h.is_empty()) else {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "Missing forward target" }),
        )));
    };
    let Some(remote_port) = payload["remotePort"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
    else {
        return Err(Box::new(json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "Invalid remote port (1-65535)" }),
        )));
    };
    let local_port = match payload.get("localPort") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match value.as_u64().and_then(|p| u16::try_from(p).ok()) {
            Some(port) if port > 0 => Some(port),
            _ => {
                return Err(Box::new(json_reply(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({ "error": "Invalid local port (1-65535)" }),
                )));
            }
        },
    };
    Ok((target.to_owned(), remote_port, local_port))
}

enum ForwardBackend<'a> {
    Ssh(&'a crate::ssh::SshManager),
    Docker(&'a crate::docker::DockerManager),
}

async fn handle_remote_forwards(
    req: Request<Incoming>,
    backend: ForwardBackend<'_>,
) -> Response<Body> {
    let (header_name, expected_key, refused_msg) = match backend {
        ForwardBackend::Ssh(ssh) => (
            "x-native-ssh-key",
            ssh.key(),
            "SSH port forward request refused",
        ),
        ForwardBackend::Docker(docker) => (
            "x-native-container-key",
            docker.key(),
            "Docker port forward request refused",
        ),
    };
    if let Err(resp) = authorize_remote_key(&req, header_name, expected_key, refused_msg) {
        return *resp;
    }
    let method = req.method().clone();
    if method == Method::GET {
        let query = req.uri().query();
        return match backend {
            ForwardBackend::Ssh(ssh) => {
                let host = query.and_then(|q| crate::ssh::query_param(q, "host"));
                json_reply(
                    StatusCode::OK,
                    serde_json::json!({ "forwards": ssh.list_forwards(host.as_deref()) }),
                )
            }
            ForwardBackend::Docker(docker) => {
                let container = query.and_then(|q| crate::docker::query_param(q, "container"));
                json_reply(
                    StatusCode::OK,
                    serde_json::json!({
                        "backend": "docker",
                        "forwards": docker.list_forwards(container.as_deref())
                    }),
                )
            }
        };
    }
    if method != Method::POST && method != Method::DELETE {
        return json_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({ "error": "Method not allowed" }),
        );
    }
    let (_parts, body) = req.into_parts();
    let (target, remote_port, local_port) = match parse_forward_payload(body).await {
        Ok(parts) => parts,
        Err(resp) => return *resp,
    };
    let validation = match backend {
        ForwardBackend::Ssh(_) => crate::ssh::validate_ssh_host(&target),
        ForwardBackend::Docker(_) => crate::docker::validate_container(&target),
    };
    if let Err(error) = validation {
        return json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": error }),
        );
    }
    if method == Method::DELETE {
        let stopped = match backend {
            ForwardBackend::Ssh(ssh) => ssh.stop_forward(&target, remote_port),
            ForwardBackend::Docker(docker) => docker.stop_forward(&target, remote_port),
        };
        return match stopped {
            Ok(stopped) => json_reply(StatusCode::OK, serde_json::json!({ "stopped": stopped })),
            Err(error) => json_reply(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": error }),
            ),
        };
    }
    let forwarded = match backend {
        ForwardBackend::Ssh(ssh) => ssh
            .forward_port(&target, remote_port, local_port)
            .await
            .map(|f| serde_json::json!(f)),
        ForwardBackend::Docker(docker) => docker
            .forward_port(&target, remote_port, local_port)
            .await
            .map(|f| serde_json::json!(f)),
    };
    match forwarded {
        Ok(payload) => json_reply(StatusCode::OK, payload),
        Err(error) => json_reply(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": error }),
        ),
    }
}

async fn handle_ssh_forwards(
    req: Request<Incoming>,
    ssh: &crate::ssh::SshManager,
) -> Response<Body> {
    handle_remote_forwards(req, ForwardBackend::Ssh(ssh)).await
}

async fn handle_docker_forwards(
    req: Request<Incoming>,
    docker: &crate::docker::DockerManager,
) -> Response<Body> {
    handle_remote_forwards(req, ForwardBackend::Docker(docker)).await
}

async fn handle_ssh_reconnect(
    req: Request<Incoming>,
    ssh: &crate::ssh::SshManager,
) -> Response<Body> {
    if *req.method() != Method::POST {
        return json_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({ "error": "method not allowed" }),
        );
    }
    if let Err(resp) = authorize_remote_key(
        &req,
        "x-native-ssh-key",
        ssh.key(),
        "SSH reconnect request refused",
    ) {
        return *resp;
    }
    let collected = match req.into_body().collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return json_reply(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "failed to read request body" }),
            );
        }
    };
    if collected.len() > 8 * 1024 {
        return json_reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({ "error": "payload too large" }),
        );
    }
    let payload: serde_json::Value = match serde_json::from_slice(&collected) {
        Ok(v) => v,
        Err(_) => {
            return json_reply(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "invalid JSON payload" }),
            );
        }
    };
    let host = payload["host"].as_str().unwrap_or("").trim();
    match ssh.trigger_reconnect(host) {
        Ok(reconnected) => json_reply(
            StatusCode::OK,
            serde_json::json!({ "host": host, "reconnected": reconnected }),
        ),
        Err(error) => json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": error }),
        ),
    }
}

async fn handle_ssh_detected_ports(
    req: Request<Incoming>,
    ssh: &crate::ssh::SshManager,
) -> Response<Body> {
    let host = match parse_detected_ports_target(
        &req,
        "x-native-ssh-key",
        ssh.key(),
        "host",
        crate::ssh::validate_ssh_host,
    ) {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    detected_ports_reply(None, &host, ssh.detect_listening_ports(&host).await)
}

async fn handle_docker_detected_ports(
    req: Request<Incoming>,
    docker: &crate::docker::DockerManager,
) -> Response<Body> {
    let container = match parse_detected_ports_target(
        &req,
        "x-native-container-key",
        docker.key(),
        "container",
        crate::docker::validate_container,
    ) {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    match docker.detect_listening_ports(&container).await {
        Ok(ports) => {
            let mut attrs = docker.ports_attributes(&container);
            if let Some(default_attr) = docker.other_ports_attributes(&container) {
                for &port in &ports {
                    attrs
                        .entry(port)
                        .and_modify(|existing| {
                            if existing.label.is_none() {
                                existing.label = default_attr.label.clone();
                            }
                            if existing.on_auto_forward.is_none() {
                                existing.on_auto_forward = default_attr.on_auto_forward.clone();
                            }
                        })
                        .or_insert_with(|| default_attr.clone());
                }
            }
            let mut payload = serde_json::json!({
                "backend": "docker",
                "host": container,
                "ports": ports,
            });
            if !attrs.is_empty() {
                let serialized: serde_json::Map<String, serde_json::Value> = attrs
                    .into_iter()
                    .filter_map(|(port, attr)| {
                        serde_json::to_value(attr)
                            .ok()
                            .map(|v| (port.to_string(), v))
                    })
                    .collect();
                payload["portAttributes"] = serde_json::Value::Object(serialized);
            }
            json_reply(StatusCode::OK, payload)
        }
        Err(error) => json_reply(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": error }),
        ),
    }
}

async fn handle_wsl_detected_ports(
    req: Request<Incoming>,
    wsl: &crate::wsl::WslManager,
) -> Response<Body> {
    let distro = match parse_detected_ports_target(
        &req,
        "x-native-wsl-key",
        wsl.key(),
        "distro",
        crate::wsl::validate_distro,
    ) {
        Ok(target) => target,
        Err(resp) => return *resp,
    };
    detected_ports_reply(
        Some("wsl"),
        &distro,
        wsl.detect_listening_ports(&distro).await,
    )
}

fn detected_ports_reply(
    backend: Option<&str>,
    host: &str,
    result: Result<Vec<u16>, String>,
) -> Response<Body> {
    match result {
        Ok(ports) => {
            let payload = match backend {
                Some(name) => serde_json::json!({ "backend": name, "host": host, "ports": ports }),
                None => serde_json::json!({ "host": host, "ports": ports }),
            };
            json_reply(StatusCode::OK, payload)
        }
        Err(error) => json_reply(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({ "error": error }),
        ),
    }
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
        etag_matches, folder_query_path, is_remote_resource_path, patched_bundle,
        resource_relative_path, rewrite_fs_manifest, rewrite_remote_payload, workspace_query_path,
        WslPageError,
    };
    use hyper::header;
    use std::path::{Path, PathBuf};

    #[test]
    fn only_a_patched_bundle_is_served() {
        assert!(patched_bundle(
            b"prefix __nativeConnectionToken __nativeWorkspaceProvider suffix"
        ));
        // A vendor built before the workspace-provider patch has only 0004.
        assert!(!patched_bundle(b"prefix __nativeConnectionToken suffix"));
        assert!(!patched_bundle(b"plain upstream workbench"));
        assert!(!patched_bundle(b""));
    }

    #[test]
    fn etag_revalidation_accepts_wildcard_and_weak_tags() {
        let value = |text: &'static str| header::HeaderValue::from_static(text);
        assert!(etag_matches(Some(&value("\"abc\"")), "\"abc\""));
        assert!(etag_matches(Some(&value("W/\"abc\"")), "\"abc\""));
        assert!(etag_matches(Some(&value("W/\"abc\"")), "W/\"abc\""));
        assert!(etag_matches(Some(&value("\"abc\"")), "W/\"abc\""));
        assert!(etag_matches(Some(&value("*")), "\"abc\""));
        assert!(etag_matches(Some(&value("\"x\", \"abc\"")), "\"abc\""));
        assert!(!etag_matches(Some(&value("\"other\"")), "\"abc\""));
        assert!(!etag_matches(None, "\"abc\""));
    }

    #[test]
    fn workspace_query_paths_keep_the_uri_leading_slash() {
        let query = "workspace=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fapp.code-workspace";
        assert_eq!(
            workspace_query_path(query, "localhost:51789").as_deref(),
            Some("/d:/app.code-workspace")
        );
        assert_eq!(workspace_query_path(query, "localhost:1"), None);
    }

    #[test]
    fn folder_query_paths_keep_the_uri_leading_slash() {
        let query = "folder=vscode-remote%3A%2F%2Flocalhost%3A51789%2Fd%3A%2Fwork";
        assert_eq!(
            folder_query_path(query, "localhost:51789").as_deref(),
            Some("/d:/work")
        );
        assert_eq!(folder_query_path(query, "localhost:1"), None);
        // The two keys never read each other's value.
        assert_eq!(folder_query_path("workspace=x", "localhost:51789"), None);
    }

    #[test]
    fn remote_payloads_are_validated_and_bound_to_the_proxy_authority() {
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/me/a.rs:42"],["gotoLineMode","true"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/a.rs:42"));
        assert!(!rewritten.contains("__native_remote__"));
        // Every URI in the payload is bound, not just the first.
        let payload = r#"[["diffFileSecondary","vscode-remote://__native_remote__/home/me/a.rs"],["diffFilePrimary","vscode-remote://__native_remote__/home/me/b.rs"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/a.rs"));
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/b.rs"));
        // Percent-encoded paths are decoded for validation and kept encoded.
        let payload =
            r#"[["openFile","vscode-remote://__native_remote__/home/me/my%20project/a.rs"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/my%20project/a.rs"));
        // A path that is not a legal Linux path (here a NUL after
        // percent-decoding) refuses the page.
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/%00me/a.rs"]]"#;
        assert!(matches!(
            rewrite_remote_payload(payload, "localhost:59999"),
            Err(WslPageError::Refused)
        ));
        // Substitute the whole authority marker only: a path segment that
        // literally contains `__native_remote__` must stay untouched.
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/me/__native_remote__/a.rs:42"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(
            rewritten.contains("vscode-remote://localhost:59999/home/me/__native_remote__/a.rs:42")
        );
        // A literal colon in a crafted path must not truncate validation
        // before an encoded control byte.
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/me/a:b%00c.rs:42"]]"#;
        assert!(matches!(
            rewrite_remote_payload(payload, "localhost:59999"),
            Err(WslPageError::Refused)
        ));
        // JSON escapes are decoded before validation, so a \u0000 or an
        // escaped quote cannot smuggle a control byte past the check.
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/me/a\u0000b.rs"]]"#;
        assert!(matches!(
            rewrite_remote_payload(payload, "localhost:59999"),
            Err(WslPageError::Refused)
        ));
        let payload = r#"[["openFile","vscode-remote://__native_remote__/home/me/a\"b%00c.rs"]]"#;
        assert!(matches!(
            rewrite_remote_payload(payload, "localhost:59999"),
            Err(WslPageError::Refused)
        ));
        // Profile values and other non-URI entries are never validated or
        // rewritten, even if they mention the placeholder.
        let payload = r#"[["profile","__native_remote__"],["openFile","vscode-remote://__native_remote__/home/me/a.rs"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(rewritten.contains(r#"["profile","__native_remote__"]"#));
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/a.rs"));
        // A reload after a proxy restart carries a concrete previous
        // authority in location.search; that authority is rebound too.
        let payload = r#"[["openFile","vscode-remote://localhost:11111/home/me/a.rs:42"]]"#;
        let rewritten = rewrite_remote_payload(payload, "localhost:59999").unwrap();
        assert!(rewritten.contains("vscode-remote://localhost:59999/home/me/a.rs:42"));
        // A payload without any URI pairs is left alone.
        let payload = r#"[["profile","work"]]"#;
        assert_eq!(
            rewrite_remote_payload(payload, "localhost:59999").unwrap(),
            payload
        );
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
            manifest["contributes"]["commands"][2]["command"],
            "native-vscode.openWslFolder"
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

/// The `?workspace=` URI path a page URL carries, decoded twice (the query
/// value and then the URI path) and restricted to this authority.
fn workspace_query_path(query: &str, authority: &str) -> Option<String> {
    remote_query_path(query, authority, "workspace")
}

/// The `?folder=` URI path, the single-folder counterpart of `?workspace=`.
fn folder_query_path(query: &str, authority: &str) -> Option<String> {
    remote_query_path(query, authority, "folder")
}

fn remote_query_path(query: &str, authority: &str, wanted: &str) -> Option<String> {
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != wanted {
            continue;
        }
        let Some(decoded) = percent_decode(value) else {
            continue;
        };
        let Some(rest) = decoded.strip_prefix("vscode-remote://") else {
            continue;
        };
        let Some((host, path)) = rest.split_once('/') else {
            continue;
        };
        if host != authority {
            continue;
        }
        // `split_once` consumed the separator, but a URI with an authority
        // requires its path to start with `/` (the folderUri form does).
        return percent_decode(path).map(|path| {
            if path.starts_with('/') {
                path
            } else {
                format!("/{path}")
            }
        });
    }
    None
}

pub(crate) fn percent_decode(value: &str) -> Option<String> {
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

/// Like `reply`, for a body built at runtime: the explicit plain-text type
/// keeps a message that quotes a helper's stderr from being sniffed as HTML.
fn reply_text(status: StatusCode, text: impl Into<String>) -> Response<Body> {
    let mut response = Response::new(full(text.into()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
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
