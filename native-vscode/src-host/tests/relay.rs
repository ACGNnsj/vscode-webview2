#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/relay.rs"]
mod relay;

use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::{
    io::{duplex, AsyncReadExt, AsyncWriteExt},
    runtime::Builder,
};
use tokio_tungstenite::{
    tungstenite::{protocol::Role, Message},
    WebSocketStream,
};

#[test]
fn relays_pipe_frames_and_arbitrary_websocket_chunks_until_close() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let (client, server) = duplex(4096);
                let (mut peer, pipe) = duplex(4096);
                let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
                let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
                let task = tokio::spawn(relay::run(server, pipe));
                let fixture = |id, payload| {
                    eh_frame::encode(eh_frame::Frame {
                        kind: 1,
                        id,
                        ack: 0,
                        payload,
                    })
                    .unwrap()
                };
                let first = fixture(1, b"ready");
                let second = fixture(2, b"next");
                peer.write_all(&first[..4]).await.unwrap();
                peer.write_all(&[&first[4..], &second].concat())
                    .await
                    .unwrap();
                for expected in [&first, &second] {
                    let msg = client.next().await.unwrap().unwrap().into_data();
                    assert_eq!(msg.as_ref(), expected);
                    assert!(eh_frame::decode(&msg).unwrap().unwrap().1.is_empty());
                }
                for part in [&second[..6], &second[6..]] {
                    client
                        .send(Message::Binary(part.to_vec().into()))
                        .await
                        .unwrap();
                }
                let mut bytes = vec![0; second.len()];
                peer.read_exact(&mut bytes).await.unwrap();
                assert_eq!(bytes, second);
                client.close(None).await.unwrap();
                task.await.unwrap().unwrap();
                assert_eq!(peer.read(&mut bytes).await.unwrap(), 0);
            })
            .await
            .unwrap();
        });
}
