#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/data_root.rs"]
mod data_root;
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/eh_pipe.rs"]
mod eh_pipe;
#[path = "../src/process_tree.rs"]
mod process_tree;

use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    runtime::Builder,
    time::timeout,
};

#[test]
#[ignore = "requires pinned VSCODE_VENDOR"]
fn launches_plain_node_and_reads_ready_on_rust_owned_pipe() {
    let vendor = PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut eh = eh_pipe::ExtensionHost::start(&vendor, Duration::from_secs(5))
                .await
                .unwrap();
            timeout(Duration::from_secs(5), async {
                for _ in 0..16 {
                    let mut header = [0; eh_frame::HEADER_LEN];
                    eh.pipe.read_exact(&mut header).await.unwrap();
                    let n = u32::from_be_bytes(header[9..13].try_into().unwrap()) as usize;
                    assert!(n < 16384);
                    let mut wire = header.to_vec();
                    wire.resize(header.len() + n, 0);
                    eh.pipe.read_exact(&mut wire[header.len()..]).await.unwrap();
                    let (frame, remaining) = eh_frame::decode(&wire).unwrap().unwrap();
                    assert!(remaining.is_empty());
                    if frame.kind == 1 && frame.payload == [2] {
                        eh.pipe
                            .write_all(
                                &eh_frame::encode(eh_frame::Frame {
                                    kind: 3,
                                    id: 0,
                                    ack: frame.id,
                                    payload: &[],
                                })
                                .unwrap(),
                            )
                            .await
                            .unwrap();
                        return;
                    }
                }
                panic!("no Extension Host Ready frame");
            })
            .await
            .unwrap();
            eh.child.kill().await.unwrap();
            assert!(eh.child.try_wait().unwrap().is_some());
        });
}
