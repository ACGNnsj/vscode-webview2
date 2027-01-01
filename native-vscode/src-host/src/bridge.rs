use crate::{bridge_ws, management, service_data::Data, workbench_http};
use std::{error::Error, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch, Semaphore},
    task::JoinSet,
};
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Window cap shared with the desktop shell (`main.rs`).
pub const MAX_WINDOWS: usize = 16;
/// HTTP/1.1 keep-alive sockets: several per window plus asset requests.
const MAX_CONNECTIONS: usize = 128;
/// Two long-lived WebSockets per window.
const MAX_SESSIONS: usize = MAX_WINDOWS * 2;

#[allow(clippy::too_many_arguments)]
pub async fn run(
    listener: TcpListener,
    authority: String,
    connection_token: Arc<str>,
    vendor: PathBuf,
    reference: PathBuf,
    signer_script: PathBuf,
    extension: Option<Arc<str>>,
    external: crate::native_io::ExternalFiles,
    wsl: Arc<crate::wsl::WslManager>,
    ssh: Arc<crate::ssh::SshManager>,
    docker: Arc<crate::docker::DockerManager>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bridge is loopback only",
        )
        .into());
    }
    let (stop, stopped) = watch::channel(false);
    let mut loaded = Data::load_with_shutdown(&vendor, &authority, stopped.clone())?;
    loaded.set_external_files(external);
    let data = Arc::new(loaded);
    let resource_root = crate::data_root::state(&vendor).join("extensions");
    let gallery = Arc::new(crate::gallery::Gallery::load(
        &vendor,
        &crate::data_root::state(&vendor),
    ));
    let product: serde_json::Value = serde_json::from_reader(std::fs::File::open(
        vendor.join("vscode-server/product.json"),
    )?)?;
    let product = Arc::new(product);
    let mut tasks = JoinSet::new();
    // Each window keeps two long-lived WebSockets (management and the
    // extension host) plus its HTTP connections, so the two limits differ.
    let sessions = Arc::new(Semaphore::new(MAX_SESSIONS));
    let addon = vendor.join("vscode-server/node_modules/vsda");
    let vsda_validator = addon.is_dir().then(|| {
        Arc::new(crate::vsda::Validator::new(
            vendor.join("vscode-server/node.exe"),
            vec![
                signer_script.clone().into_os_string(),
                addon.into_os_string(),
            ],
        ))
    });
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error))=result { crate::host_log!("ERROR", "bridge task: {error}"); }
            }
            accepted=listener.accept(), if tasks.len()<MAX_CONNECTIONS => {
                let (io,_)=accepted?;
                let vendor=vendor.clone();let reference=reference.clone();let script=signer_script.clone();let data=data.clone();let authority=authority.clone();
                let stopped = stopped.clone(); let sessions = sessions.clone();
                let extension = extension.clone();
                let product = product.clone();
                let gallery = gallery.clone();
                let resource_root = resource_root.clone();
                let connection_token = connection_token.clone();
                let vsda_validator = vsda_validator.clone();
                let wsl = wsl.clone();
                let ssh = ssh.clone();
                let docker = docker.clone();
                tasks.spawn(async move {
                    // The Workbench tree and its page shell are read-only for
                    // the process lifetime.
                    let web_root = vendor.join("vscode-web");
                    let assets = crate::static_assets::Assets { web_root: &web_root, reference: &reference };
                    let result=workbench_http::serve_with_upgrade(io,&authority,Some(&product),Some(&resource_root),Some(&gallery),Some(&assets),extension.as_deref(),Some(&wsl),Some(&ssh),Some(&docker),move |mut socket| {
                        let vendor=vendor.clone();let script=script.clone();let data=data.clone();
                        let connection_token = connection_token.clone();
                        let vsda_validator = vsda_validator.clone();
                        let mut stopped = stopped.clone(); let sessions = sessions.clone();
                        async move {
                            if *stopped.borrow() { return; }
                            let Ok(_permit) = sessions.try_acquire_owned() else { crate::host_log!("WARN", "bridge: WebSocket session limit reached"); return; };
                            let connection = async {
                                match bridge_ws::authenticate(&mut socket,vsda_validator.as_deref(),&connection_token,bridge_ws::BRIDGE_BUDGET).await? {
                                    bridge_ws::Role::Management => {
                                        let events = data.events();
                                        let terminal = crate::terminal::connect(&vendor, script.with_file_name("terminal-host.cjs"));
                                        let listen_data = data.clone();
                                        management::serve_with_forward_listen(socket,move |channel,method,args| {
                                        // Telemetry pings arrive every few seconds; logging them buries real failures.
                                        if method != "ping" {
                                            crate::host_log!("INFO", "management {channel}.{method}");
                                        }
                                        data.route(channel,method,args)
                                    },move |channel,name,args,_id| listen_data.start_listen(channel,name,args), events, Some(terminal)).await
                                    },
                                    bridge_ws::Role::ExtensionHost => bridge_ws::serve_extension_host(socket,&vendor).await,
                                }
                            };
                            let result: Result<()> = tokio::select! {
                                _ = stopped.changed() => Ok(()),
                                result = connection => result,
                            };
                            if let Err(error)=result {
                                if !is_client_gone(error.as_ref()) {crate::host_log!("ERROR", "bridge connection: {error}");let mut source=error.source();while let Some(cause)=source{crate::host_log!("ERROR", "  caused by: {cause}");source=cause.source();}}
                            }
                        }
                    }).await;
                    if let Err(error)=result {
                        if !is_client_gone(error.as_ref()) {crate::host_log!("ERROR", "bridge HTTP: {error}");}
                    }
                });
            }
        }
    }
    stop.send_replace(true);
    tasks.shutdown().await;
    // All upgraded sessions must drop their pipes and Job handles before returning.
    let _drained = tokio::time::timeout(
        Duration::from_secs(1),
        sessions.acquire_many_owned(MAX_SESSIONS as u32),
    )
    .await??;
    if let Some(validator) = vsda_validator {
        validator.shutdown().await;
    }
    Ok(())
}

/// Clients can vanish mid-handshake: the page reloads, or the browser opens a
/// speculative socket it never uses. Those failures are normal; protocol and
/// authentication errors stay loud.
fn is_client_gone(error: &(dyn Error + 'static)) -> bool {
    let message = error.to_string();
    if [
        "client handshake stalled",
        "client closed the connection",
        "read header from client timeout",
        "connection closed",
    ]
    .iter()
    .any(|text| message.contains(text))
    {
        return true;
    }
    if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
        if is_disconnect(io_error.kind()) {
            return true;
        }
    }
    let mut source = error.source();
    loop {
        if let Some(io_error) = source.and_then(|error| error.downcast_ref::<std::io::Error>()) {
            if is_disconnect(io_error.kind()) {
                return true;
            }
        }
        match source {
            Some(error) => source = error.source(),
            None => return false,
        }
    }
}

fn is_disconnect(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
    )
}

#[cfg(test)]
mod tests {
    use super::is_client_gone;
    use std::io;

    #[test]
    fn quiet_for_client_disconnects_and_loud_for_real_failures() {
        assert!(is_client_gone(&io::Error::new(
            io::ErrorKind::TimedOut,
            "client handshake stalled"
        )));
        assert!(is_client_gone(&io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "client closed the connection"
        )));
        assert!(is_client_gone(&io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset by peer"
        )));
        assert!(!is_client_gone(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "connection signature rejected"
        )));
        assert!(!is_client_gone(&io::Error::other(
            "VSDA helper failed: deadline has elapsed"
        )));
    }
}
