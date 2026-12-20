#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/management.rs"]
mod management;

#[test]
fn reads_request_header_and_encodes_single_layer_reply() {
    let mut call = vec![4, 4, 6, 100, 6, 7, 1, 10];
    call.extend(b"extensions");
    call.extend([1, 12]);
    call.extend(b"getInstalled");
    call.extend([4, 0]);
    assert_eq!(
        management::request(&call).unwrap(),
        (
            7,
            "extensions",
            "getInstalled",
            management::Value::Array(vec![])
        )
    );
    assert!(management::request(&call[..18]).is_err());
    let mut truncated = call.clone();
    truncated.pop();
    assert!(management::request(&truncated).is_err());
    let mut nested = call[..call.len() - 2].to_vec();
    for _ in 0..34 {
        nested.extend([4, 1]);
    }
    nested.push(0);
    assert!(management::request(&nested).is_err());
    let mut trailing = call.clone();
    trailing.push(0);
    assert!(management::request(&trailing).is_err());
    assert_eq!(
        management::Value::Json(serde_json::json!(true))
            .json()
            .unwrap(),
        &serde_json::json!(true)
    );
    assert_eq!(
        management::response(7, Some(&serde_json::json!({"ready":true}).into())).unwrap(),
        b"\x04\x02\x06\xc9\x01\x06\x07\x05\x0e{\"ready\":true}"
    );
    assert_eq!(
        management::response(7, None).unwrap(),
        [4, 2, 6, 201, 1, 6, 7, 0]
    );
}

#[tokio::test]
async fn management_socket_acknowledges_and_replies_without_double_framing() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };
    let (client, server) = tokio::io::duplex(4096);
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let task = tokio::spawn(management::serve(server, |channel, method, _args| {
        assert_eq!((channel, method), ("extensions", "getInstalled"));
        Ok(Some(serde_json::json!([]).into()))
    }));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        for kind in [2, 1] {
            let data = client.next().await.unwrap().unwrap().into_data();
            assert_eq!(eh_frame::decode(&data).unwrap().unwrap().0.kind, kind);
        }
        let mut call = vec![4, 4, 6, 100, 6, 7, 1, 10];
        call.extend(b"extensions");
        call.extend([1, 12]);
        call.extend(b"getInstalled");
        call.extend([4, 0]);
        let wire = eh_frame::encode(eh_frame::Frame {
            kind: 1,
            id: 1,
            ack: 1,
            payload: &call,
        })
        .unwrap();
        client.send(Message::Binary(wire.into())).await.unwrap();
        let ack = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(eh_frame::decode(&ack).unwrap().unwrap().0.ack, 1);
        let bytes = client.next().await.unwrap().unwrap().into_data();
        let (frame, remaining) = eh_frame::decode(&bytes).unwrap().unwrap();
        assert!(remaining.is_empty());
        assert_eq!(
            frame.payload,
            management::response(7, Some(&serde_json::json!([]).into())).unwrap()
        );
        client.close(None).await.unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn real_client_preamble_and_rpc_error_preserve_the_connection() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };
    let (client, server) = tokio::io::duplex(4096);
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let task = tokio::spawn(management::serve(server, |channel, method, _args| {
        if channel == "extensions" && method == "getInstalled" {
            Ok(Some(serde_json::json!([]).into()))
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "unknown call",
            ))
        }
    }));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        client.next().await.unwrap().unwrap();
        client.next().await.unwrap().unwrap();
        let json = br#"{"remoteAuthority":"localhost:8012","clientId":"renderer"}"#;
        let mut context = vec![5, json.len() as u8];
        context.extend(json);
        let mut bad = vec![4, 4, 6, 100, 6, 8, 1, 7];
        bad.extend(b"missing");
        bad.extend([1, 4]);
        bad.extend(b"call");
        bad.push(0);
        let mut good = vec![4, 4, 6, 100, 6, 9, 1, 10];
        good.extend(b"extensions");
        good.extend([1, 12]);
        good.extend(b"getInstalled");
        good.push(0);
        for (i, payload) in [
            context,
            vec![4, 1, 6, 200, 1, 0],
            vec![4, 2, 6, 101, 6, 3, 0],
            bad,
            good,
        ]
        .iter()
        .enumerate()
        {
            let bytes = eh_frame::encode(eh_frame::Frame {
                kind: 1,
                id: i as u32 + 1,
                ack: 1,
                payload,
            })
            .unwrap();
            client.send(Message::Binary(bytes.into())).await.unwrap();
            let ack = client.next().await.unwrap().unwrap().into_data();
            assert_eq!(eh_frame::decode(&ack).unwrap().unwrap().0.ack, i as u32 + 1);
            if i >= 3 {
                let bytes = client.next().await.unwrap().unwrap().into_data();
                let payload = eh_frame::decode(&bytes).unwrap().unwrap().0.payload;
                assert_eq!(
                    &payload[..7],
                    if i == 3 {
                        &[4, 2, 6, 202, 1, 6, 8]
                    } else {
                        &[4, 2, 6, 201, 1, 6, 9]
                    }
                );
            }
        }
        client.close(None).await.unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn events_and_independent_calls_do_not_block_transport() {
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };
    let (client, server) = tokio::io::duplex(16384);
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (events, receiver) = tokio::sync::broadcast::channel(16);
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = std::sync::Mutex::new(blocked);
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let route_started = started.clone();
    let task = tokio::spawn(management::serve_with_events(
        server,
        move |_, name, _| {
            if name == "slow" {
                route_started.notify_one();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            Ok(Some(serde_json::json!(name).into()))
        },
        receiver,
    ));
    tokio::time::timeout(Duration::from_secs(8), async {
        client.next().await.unwrap().unwrap();
        client.next().await.unwrap().unwrap();
        let mut frame_id = 0;
        // Real IPC headers have four items; the argument is serialized after the header.
        let request = |kind: u8, id: u8, name: &str| {
            let mut bytes = vec![4, 4, 6, kind, 6, id, 1, 4];
            bytes.extend(b"test");
            bytes.extend([1, name.len() as u8]);
            bytes.extend(name.as_bytes());
            bytes.extend([4, 1, 1, 3, b'a', b'r', b'g']);
            bytes
        };
        async fn send(
            client: &mut WebSocketStream<tokio::io::DuplexStream>,
            frame_id: &mut u32,
            payload: &[u8],
        ) {
            *frame_id += 1;
            let bytes = eh_frame::encode(eh_frame::Frame {
                kind: 1,
                id: *frame_id,
                ack: 1,
                payload,
            })
            .unwrap();
            client.send(Message::Binary(bytes.into())).await.unwrap();
            let data = client.next().await.unwrap().unwrap().into_data();
            let frame = eh_frame::decode(&data).unwrap().unwrap().0;
            assert_eq!((frame.kind, frame.ack), (3, *frame_id));
        }
        send(&mut client, &mut frame_id, &request(102, 10, "changed")).await;
        events
            .send(management::Event {
                channel: "test".into(),
                name: "changed".into(),
                destination: None,
                session: None,
                body: serde_json::json!({"v":1}).into(),
            })
            .unwrap();
        let data = client.next().await.unwrap().unwrap().into_data();
        let frame = eh_frame::decode(&data).unwrap().unwrap().0;
        assert_eq!(frame.kind, 1);
        assert_eq!(&frame.payload[..7], &[4, 2, 6, 204, 1, 6, 10]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&frame.payload[9..]).unwrap(),
            serde_json::json!({"v":1})
        );
        // A retransmit must include the event in the normal reliable outbox.
        let retry = eh_frame::encode(eh_frame::Frame {
            kind: 6,
            id: 0,
            ack: 1,
            payload: &[],
        })
        .unwrap();
        client.send(Message::Binary(retry.into())).await.unwrap();
        assert_eq!(client.next().await.unwrap().unwrap().into_data(), data);
        let mut malformed = request(102, 15, "changed");
        malformed.pop();
        send(&mut client, &mut frame_id, &malformed).await;
        let error = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(
            &eh_frame::decode(&error).unwrap().unwrap().0.payload[..7],
            &[4, 2, 6, 202, 1, 6, 15]
        );
        send(&mut client, &mut frame_id, &request(102, 11, "marker")).await;
        send(&mut client, &mut frame_id, &[4, 2, 6, 103, 6, 10, 0]).await;
        events
            .send(management::Event {
                channel: "test".into(),
                name: "changed".into(),
                destination: None,
                session: None,
                body: serde_json::json!({"v":2}).into(),
            })
            .unwrap();
        // Broadcast ordering makes this marker fence the canceled event without a sleep.
        events
            .send(management::Event {
                channel: "test".into(),
                name: "marker".into(),
                destination: None,
                session: None,
                body: serde_json::json!({"v":3}).into(),
            })
            .unwrap();
        let data = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(
            &eh_frame::decode(&data).unwrap().unwrap().0.payload[..7],
            &[4, 2, 6, 204, 1, 6, 11]
        );
        send(&mut client, &mut frame_id, &request(100, 20, "slow")).await;
        started.notified().await;
        send(&mut client, &mut frame_id, &request(100, 21, "fast")).await;
        let data = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(
            eh_frame::decode(&data).unwrap().unwrap().0.payload,
            management::response(21, Some(&serde_json::json!("fast").into())).unwrap()
        );
        // The five-second timer and close must both advance while the route is blocked.
        let data = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(eh_frame::decode(&data).unwrap().unwrap().0.kind, 9);
        client.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn terminal_burst_keeps_management_connected() {
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::{broadcast, mpsc};
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };

    let (client, server) = tokio::io::duplex(16384);
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let (_events, events) = broadcast::channel(1);
    let (input, mut requests) = mpsc::channel(256);
    let (replies, output) = mpsc::channel(1);
    let task = tokio::spawn(management::serve_with_forward(
        server,
        |_, _, _| Ok(None),
        events,
        Some(management::Forward {
            input,
            output,
            _workers: tokio::task::JoinSet::new(),
        }),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        client.next().await.unwrap().unwrap();
        client.next().await.unwrap().unwrap();
        // Coalesced terminal input, before any helper reply has arrived.
        let mut burst = Vec::new();
        let mut expected = Vec::new();
        for id in 1..=80u8 {
            let mut payload = vec![4, 4, 6, 100, 6, id, 1, 14];
            payload.extend(b"remoteterminal");
            payload.extend([1, 6]);
            payload.extend(b"$input");
            payload.extend([4, 2, 6, 1, 1, 1, b'x']);
            burst.extend(
                eh_frame::encode(eh_frame::Frame {
                    kind: 1,
                    id: id.into(),
                    ack: 1,
                    payload: &payload,
                })
                .unwrap(),
            );
            expected.push(payload);
        }
        client.send(Message::Binary(burst.into())).await.unwrap();
        for (id, payload) in expected.into_iter().enumerate() {
            let ack = client.next().await.unwrap().unwrap().into_data();
            assert_eq!(
                eh_frame::decode(&ack).unwrap().unwrap().0.ack,
                id as u32 + 1
            );
            assert_eq!(requests.recv().await, Some(payload));
        }
        let reply = management::response(80, None).unwrap();
        replies.send(Ok(reply.clone())).await.unwrap();
        let wire = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(eh_frame::decode(&wire).unwrap().unwrap().0.payload, reply);
        client.close(None).await.unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}
