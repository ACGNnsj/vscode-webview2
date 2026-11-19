#![cfg(windows)]
#[path = "../src/bridge_ws.rs"]
mod bridge_ws;
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/eh_pipe.rs"]
mod eh_pipe;
#[path = "../src/process_tree.rs"]
mod process_tree;
#[path = "../src/relay.rs"]
mod relay;
#[path = "../src/vsda.rs"]
mod vsda;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{io::duplex, process::Command, runtime::Builder};
use tokio_tungstenite::{
    client_async,
    tungstenite::{client::IntoClientRequest, Message},
};

const ORIGIN: &str = "http://localhost:8015";

#[test]
fn rejects_foreign_browser_origin() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (client, server) = duplex(8192);
            let server = tokio::spawn(async move { bridge_ws::accept(server, ORIGIN).await });
            let mut req = "ws://localhost:8015/".into_client_request().unwrap();
            req.headers_mut()
                .insert("origin", "https://unrelated.example".parse().unwrap());
            assert!(client_async(req, client).await.is_err());
            assert!(server.await.unwrap().is_err());
        });
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn official_handshake_admits_both_roles_and_rejects_wrong_signature() {
    let vendor = PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let node = vendor.join("vscode-server/node.exe");
    let addon = vendor.join("vscode-server/node_modules/vsda");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/vsda-stdio.cjs");
    Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        for (role, valid) in [(1, true), (2, true), (2, false)] {
            let (client, server) = duplex(8192);
            let mut helper = Command::new(&node);
            helper.arg(&script).arg(&addon);
            let server_vendor = vendor.clone();
            let server = tokio::spawn(async move {
                let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                let role = bridge_ws::authenticate(&mut socket, helper, Duration::from_secs(3)).await?;
                if role == bridge_ws::Role::ExtensionHost {
                    bridge_ws::serve_extension_host(socket, &server_vendor).await?;
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(role)
            });
            let mut req = "ws://localhost:8015/".into_client_request().unwrap();
            req.headers_mut().insert("origin", ORIGIN.parse().unwrap());
            let (mut socket, _) = client_async(req, client).await.unwrap();
            socket.send(control(json!({"type":"auth", "data":"test-peer"}))).await.unwrap();
            let reply = socket.next().await.unwrap().unwrap().into_data();
            let decoded = eh_frame::decode(&reply).unwrap().unwrap().0;
            let reply: Value = serde_json::from_slice(decoded.payload).unwrap();
            assert_eq!(reply["type"], "sign");
            assert!(!reply["signedData"].as_str().unwrap().is_empty());
            let signed = Command::new(&node).env_remove("NODE_OPTIONS").arg("-e")
                .arg("process.stdout.write(new (require(process.argv[1]).signer)().sign(process.argv[2]));")
                .arg(&addon).arg(if valid { reply["data"].as_str().unwrap() } else { "unrelated-challenge" })
                .output().await.unwrap();
            assert!(signed.status.success());
            socket.send(control(json!({"type":"connectionType", "desiredConnectionType":role, "signedData":String::from_utf8(signed.stdout).unwrap()}))).await.unwrap();
            if valid && role == 2 {
                tokio::time::timeout(Duration::from_secs(8), async {
                    let first = socket.next().await.unwrap().unwrap().into_data();
                    let frame = eh_frame::decode(&first).unwrap().unwrap().0;
                    assert_eq!((frame.kind, frame.payload), (2, &b"{}"[..]));
                    loop {
                        let bytes = socket.next().await.unwrap().unwrap().into_data();
                        let frame = eh_frame::decode(&bytes).unwrap().unwrap().0;
                        if frame.kind == 1 && frame.payload == [2] { break; }
                    }
                    socket.close(None).await.unwrap();
                }).await.unwrap();
            }
            let result = server.await.unwrap();
            if valid { assert_eq!(result.unwrap(), if role == 1 { bridge_ws::Role::Management } else { bridge_ws::Role::ExtensionHost }); }
            else { assert!(result.is_err()); }
        }
    });
}

fn control(value: Value) -> Message {
    let payload = serde_json::to_vec(&value).unwrap();
    Message::Binary(
        eh_frame::encode(eh_frame::Frame {
            kind: 2,
            id: 0,
            ack: 0,
            payload: &payload,
        })
        .unwrap()
        .into(),
    )
}
