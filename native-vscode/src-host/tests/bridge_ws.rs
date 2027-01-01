#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/bridge_ws.rs"]
mod bridge_ws;
#[path = "../src/data_root.rs"]
mod data_root;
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
const TOKEN: &str = "test-native-connection-token";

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
fn token_handshake_without_vsda() {
    Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        for (role, mode) in [(1, "token"), (2, "token"), (1, "wrong"), (2, "wrong"), (1, "unsigned"), (3, "token")] {
            let (client, server) = duplex(8192);
            let server = tokio::spawn(async move {
                let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                bridge_ws::authenticate(&mut socket, None, TOKEN, Duration::from_secs(3)).await
            });
            let mut req = "ws://localhost:8015/".into_client_request().unwrap();
            req.headers_mut().insert("origin", ORIGIN.parse().unwrap());
            let (mut socket, _) = client_async(req, client).await.unwrap();
            socket.send(control(json!({"type":"auth", "data":"test-peer"}))).await.unwrap();
            let reply = socket.next().await.unwrap().unwrap().into_data();
            let decoded = eh_frame::decode(&reply).unwrap().unwrap().0;
            let reply: Value = serde_json::from_slice(decoded.payload).unwrap();
            assert_eq!(reply["type"], "sign");
            assert_eq!(reply["data"], "test-peer");
            assert_eq!(reply["signedData"], TOKEN);
            let signature = match mode {
                "token" => TOKEN,
                "unsigned" => reply["data"].as_str().unwrap(),
                _ => "unrelated-signature",
            };
            socket.send(control(json!({"type":"connectionType", "desiredConnectionType":role, "signedData":signature}))).await.unwrap();
            let result = server.await.unwrap();
            if mode == "token" && matches!(role, 1 | 2) {
                assert_eq!(result.unwrap(), if role == 1 { bridge_ws::Role::Management } else { bridge_ws::Role::ExtensionHost });
            } else {
                assert!(result.is_err(), "role={role} mode={mode} must be rejected");
            }
        }
    });
}

#[test]
fn rejects_malformed_control_frames() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut trailing = eh_frame::encode(eh_frame::Frame {
                kind: 2,
                id: 0,
                ack: 0,
                payload: br#"{"type":"connectionType"}"#,
            })
            .unwrap();
            trailing.push(0);
            let cases: Vec<(&str, Message)> = vec![
                (
                    "wrong frame kind",
                    Message::Binary(
                        eh_frame::encode(eh_frame::Frame {
                            kind: 1,
                            id: 0,
                            ack: 0,
                            payload: br#"{"type":"connectionType"}"#,
                        })
                        .unwrap()
                        .into(),
                    ),
                ),
                (
                    "invalid json",
                    Message::Binary(
                        eh_frame::encode(eh_frame::Frame {
                            kind: 2,
                            id: 0,
                            ack: 0,
                            payload: b"not json",
                        })
                        .unwrap()
                        .into(),
                    ),
                ),
                (
                    "unexpected type",
                    control(json!({"type":"auth", "data":"again"})),
                ),
                ("trailing bytes", Message::Binary(trailing.into())),
                ("text message", Message::Text("hello".into())),
                (
                    "oversized frame",
                    Message::Binary(vec![0u8; 20 * 1024].into()),
                ),
            ];
            for (label, frame) in cases {
                let (client, server) = duplex(8192);
                let server = tokio::spawn(async move {
                    let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                    bridge_ws::authenticate(&mut socket, None, TOKEN, Duration::from_secs(3)).await
                });
                let mut req = "ws://localhost:8015/".into_client_request().unwrap();
                req.headers_mut().insert("origin", ORIGIN.parse().unwrap());
                let (mut socket, _) = client_async(req, client).await.unwrap();
                socket
                    .send(control(json!({"type":"auth", "data":"test-peer"})))
                    .await
                    .unwrap();
                let _ = socket.next().await.unwrap().unwrap();
                socket.send(frame).await.unwrap();
                assert!(server.await.unwrap().is_err(), "{label} must be rejected");
            }
        });
}

#[test]
fn times_out_a_stalled_handshake() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (client, server) = duplex(8192);
            let server = tokio::spawn(async move {
                let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                bridge_ws::authenticate(&mut socket, None, TOKEN, Duration::from_millis(200)).await
            });
            let mut req = "ws://localhost:8015/".into_client_request().unwrap();
            req.headers_mut().insert("origin", ORIGIN.parse().unwrap());
            let (socket, _) = client_async(req, client).await.unwrap();
            // The client stays connected but sends nothing: only the budget can end it.
            assert!(server.await.unwrap().is_err());
            drop(socket);
        });
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn official_handshake_admits_both_roles_and_rejects_wrong_signature() {
    let vendor = PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let node = vendor.join("vscode-server/node.exe");
    let addon = vendor.join("vscode-server/node_modules/vsda");
    if !addon.exists() {
        // OSS-only build ships no vsda addon, so the official-adapter handshake cannot run.
        eprintln!(
            "SKIP official handshake: no vsda addon at {}",
            addon.display()
        );
        return;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/vsda-stdio.cjs");
    let validator = std::sync::Arc::new(vsda::Validator::new(
        &node,
        vec![script.into_os_string(), addon.clone().into_os_string()],
    ));
    Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let mut previous_signature = Vec::new();
        for (role, mode) in [
            (1, "signed"),
            (2, "signed"),
            (1, "replay"),
            (1, "token"),
            (2, "token"),
            (3, "token"),
            (1, "wrong"),
            (2, "wrong"),
            (1, "unsigned"),
            (2, "unsigned"),
        ] {
            let (client, server) = duplex(8192);
            let validator_ref = validator.clone();
            let server_vendor = vendor.clone();
            let server = tokio::spawn(async move {
                let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                let role = bridge_ws::authenticate(&mut socket, Some(validator_ref.as_ref()), TOKEN, Duration::from_secs(3)).await?;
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
            let signed = if mode == "unsigned" {
                reply["data"].as_str().unwrap().as_bytes().to_vec()
            } else if mode == "token" {
                TOKEN.as_bytes().to_vec()
            } else if mode == "replay" {
                previous_signature.clone()
            } else {
                let signed = Command::new(&node).env_remove("NODE_OPTIONS").arg("-e")
                    .arg("process.stdout.write(new (require(process.argv[1]).signer)().sign(process.argv[2]));")
                    .arg(&addon).arg(if mode == "signed" { reply["data"].as_str().unwrap() } else { "unrelated-challenge" })
                    .output().await.unwrap();
                assert!(signed.status.success());
                signed.stdout
            };
            if mode == "signed" && previous_signature.is_empty() {
                previous_signature = signed.clone();
            }
            socket.send(control(json!({"type":"connectionType", "desiredConnectionType":role, "signedData":String::from_utf8(signed).unwrap()}))).await.unwrap();
            let accepted = matches!(mode, "signed" | "token") && matches!(role, 1 | 2);
            if accepted && role == 2 {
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
            if accepted { assert_eq!(result.unwrap(), if role == 1 { bridge_ws::Role::Management } else { bridge_ws::Role::ExtensionHost }); }
            else { assert!(result.is_err(), "role={role} mode={mode} must be rejected"); }
        }
        validator.shutdown().await;
    });
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn reuses_shared_validator_across_multiple_ws_handshakes() {
    let vendor = PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let node = vendor.join("vscode-server/node.exe");
    let temp = std::env::temp_dir().join(format!("bridge-ws-vsda-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let pid_log = temp.join("pids.log");
    let mock = temp.join("mock-worker.cjs");
    std::fs::write(
        &mock,
        r#"'use strict';
const fs = require('node:fs');
const { createInterface } = require('node:readline');
fs.appendFileSync(process.argv[2], String(process.pid) + '\n');
let seq = 0;
const pending = new Map();
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.op === 'sign') {
    const challenge = 'chal-' + (++seq);
    pending.set(challenge, 'sig-' + challenge);
    process.stdout.write(JSON.stringify({ challenge, signature: 'sig-' + req.arg }) + '\n');
  } else if (req.op === 'validate') {
    const expected = pending.get(req.challenge);
    pending.delete(req.challenge);
    process.stdout.write(JSON.stringify({ ok: expected === req.response }) + '\n');
  }
});
"#,
    )
    .unwrap();
    let validator = std::sync::Arc::new(vsda::Validator::new(
        node,
        vec![mock.into_os_string(), pid_log.clone().into_os_string()],
    ));
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for role in [1u64, 2, 1] {
                let (client, server) = duplex(8192);
                let validator_ref = validator.clone();
                let server = tokio::spawn(async move {
                    let mut socket = bridge_ws::accept(server, ORIGIN).await.unwrap();
                    bridge_ws::authenticate(
                        &mut socket,
                        Some(validator_ref.as_ref()),
                        TOKEN,
                        Duration::from_secs(3),
                    )
                    .await
                });
                let mut req = "ws://localhost:8015/".into_client_request().unwrap();
                req.headers_mut().insert("origin", ORIGIN.parse().unwrap());
                let (mut socket, _) = client_async(req, client).await.unwrap();
                socket
                    .send(control(json!({"type":"auth", "data":"test-peer"})))
                    .await
                    .unwrap();
                let reply = socket.next().await.unwrap().unwrap().into_data();
                let decoded = eh_frame::decode(&reply).unwrap().unwrap().0;
                let reply: Value = serde_json::from_slice(decoded.payload).unwrap();
                let challenge = reply["data"].as_str().unwrap();
                socket
                    .send(control(json!({
                        "type": "connectionType",
                        "desiredConnectionType": role,
                        "signedData": format!("sig-{challenge}"),
                    })))
                    .await
                    .unwrap();
                let expected = if role == 1 {
                    bridge_ws::Role::Management
                } else {
                    bridge_ws::Role::ExtensionHost
                };
                assert_eq!(server.await.unwrap().unwrap(), expected);
            }
            let pids: Vec<String> = std::fs::read_to_string(&pid_log)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            assert_eq!(
                pids.len(),
                1,
                "expected single shared validator PID across WS handshakes, got {pids:?}"
            );
            validator.shutdown().await;
        });
    let _ = std::fs::remove_dir_all(&temp);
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
