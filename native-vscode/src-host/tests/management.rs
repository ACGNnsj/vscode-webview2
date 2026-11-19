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
