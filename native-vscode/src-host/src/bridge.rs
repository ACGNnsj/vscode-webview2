use crate::{bridge_ws, management, service_data::Data, workbench_http};
use std::{error::Error, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::TcpListener, process::Command, sync::oneshot, task::JoinSet};
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub async fn run(
    listener: TcpListener,
    upstream: SocketAddr,
    authority: String,
    vendor: PathBuf,
    signer_script: PathBuf,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    if !listener.local_addr()?.ip().is_loopback() || !upstream.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bridge is loopback only",
        )
        .into());
    }
    let data = Arc::new(Data::load(&vendor, &authority)?);
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error))=result { eprintln!("bridge task: {error}"); }
            }
            accepted=listener.accept(), if tasks.len()<16 => {
                let (io,_)=accepted?;
                let vendor=vendor.clone();let script=signer_script.clone();let data=data.clone();let authority=authority.clone();
                tasks.spawn(async move {
                    let result=workbench_http::serve_with_upgrade(io,upstream,&authority,move |mut socket| {
                        let vendor=vendor.clone();let script=script.clone();let data=data.clone();
                        async move {
                            let mut helper=Command::new(vendor.join("vscode-server/node.exe"));
                            helper.arg(script).arg(vendor.join("vscode-server/node_modules/vsda"));
                            let result:Result<()> = async {
                                match bridge_ws::authenticate(&mut socket,helper,Duration::from_secs(5)).await? {
                                    bridge_ws::Role::Management => management::serve(socket,move |channel,method| {
                                        eprintln!("management {channel}.{method}");
                                        data.route(channel,method)
                                    }).await,
                                    bridge_ws::Role::ExtensionHost => bridge_ws::serve_extension_host(socket,&vendor).await,
                                }
                            }.await;
                            if let Err(error)=result {eprintln!("bridge connection: {error}");}
                        }
                    }).await;
                    if let Err(error)=result {eprintln!("bridge HTTP: {error}");}
                });
            }
        }
    }
    tasks.shutdown().await;
    Ok(())
}
