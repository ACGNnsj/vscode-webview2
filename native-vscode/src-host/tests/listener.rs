#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{net::TcpListener, process::Command};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

fn control(body: Value) -> Message {
    let body = serde_json::to_vec(&body).unwrap();
    let mut wire = vec![2, 0, 0, 0, 0, 0, 0, 0, 0];
    wire.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
    wire.extend(body);
    Message::Binary(wire.into())
}

#[tokio::test]
#[ignore = "requires VSCODE_VENDOR"]
async fn tcp_listener_authenticates_then_returns_remote_environment() {
    tokio::time::timeout(std::time::Duration::from_secs(8),async {
        let vendor=std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
        let script=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/vsda-stdio.cjs");
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address=listener.local_addr().unwrap();
        let authority=format!("localhost:{}",address.port());
        let (tx,rx)=tokio::sync::oneshot::channel();
        let service=tokio::spawn(native_vscode_host::bridge::run(listener, "127.0.0.1:8012".parse().unwrap(), authority.clone(), "test-native-connection-token".into(), vendor.clone(),script,None,None,Default::default(),rx));
        let mut req=format!("ws://{authority}/").into_client_request().unwrap();
        req.headers_mut().insert("origin",format!("http://{authority}").parse().unwrap());
        let (mut socket,_) =connect_async(req).await.unwrap();
        socket.send(control(json!({"type":"auth","data":"listener-test"}))).await.unwrap();
        let bytes=socket.next().await.unwrap().unwrap().into_data();
        let sign:Value=serde_json::from_slice(&bytes[13..]).unwrap();
        let signed=Command::new(vendor.join("vscode-server/node.exe")).env_remove("NODE_OPTIONS").arg("-e")
            .arg("process.stdout.write(new (require(process.argv[1]).signer)().sign(process.argv[2]));")
            .arg(vendor.join("vscode-server/node_modules/vsda")).arg(sign["data"].as_str().unwrap()).output().await.unwrap();
        assert!(signed.status.success());
        socket.send(control(json!({"type":"connectionType","desiredConnectionType":1,"signedData":String::from_utf8(signed.stdout).unwrap()}))).await.unwrap();
        assert_eq!(socket.next().await.unwrap().unwrap().into_data()[0],2);
        assert_eq!(socket.next().await.unwrap().unwrap().into_data()[0],1);
        let mut call=vec![4,4,6,100,6,7,1,27];call.extend(b"remoteextensionsenvironment");call.extend([1,18]);call.extend(b"getEnvironmentData");call.extend([4,0]);
        let mut wire=vec![1,0,0,0,1,0,0,0,1];wire.extend(u32::try_from(call.len()).unwrap().to_be_bytes());wire.extend(call);
        socket.send(Message::Binary(wire.into())).await.unwrap();
        assert_eq!(socket.next().await.unwrap().unwrap().into_data()[0],3);
        let data=socket.next().await.unwrap().unwrap().into_data();
        assert_eq!(&data[13..20],&[4,2,6,201,1,6,7]);
        assert!(data.windows(b"workspaceStorageHome".len()).any(|part| part == b"workspaceStorageHome"));
        tx.send(()).unwrap();service.await.unwrap().unwrap();
            assert!(socket.next().await.is_none_or(|m| m.is_err() || m.is_ok_and(|v| v.is_close())));
    }).await.unwrap();
}
