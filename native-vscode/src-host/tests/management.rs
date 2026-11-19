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
        (7, "extensions", "getInstalled")
    );
    assert!(management::request(&call[..18]).is_err());
    assert_eq!(
        management::response(7, Some(&serde_json::json!({"ready":true}))).unwrap(),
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
    let task = tokio::spawn(management::serve(server, |channel, method| {
        assert_eq!((channel, method), ("extensions", "getInstalled"));
        Ok(Some(serde_json::json!([])))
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
            management::response(7, Some(&serde_json::json!([]))).unwrap()
        );
        client.close(None).await.unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}
