#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/process_tree.rs"]
mod process_tree;
#[path = "../src/vsda.rs"]
mod vsda;

use std::{io::ErrorKind, path::Path, time::Duration};
use tokio::{process::Command, runtime::Builder};
use vsda::Session;

#[test]
fn rejects_oversized_input_before_starting_child() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let error = Session::begin(
                Command::new("intentionally-missing-node-executable"),
                &"x".repeat(16_385),
                Duration::from_secs(1),
            )
            .await
            .err()
            .unwrap();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        });
}

#[test]
#[ignore = "requires pinned vendor node.exe; set VSCODE_VENDOR"]
fn official_adapter_accepts_current_signature_and_rejects_unrelated_one() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let node = vendor.join("vscode-server/node.exe");
    let addon = vendor.join("vscode-server/node_modules/vsda");
    if !addon.exists() {
        // OSS-only build ships no vsda addon, so the official adapter cannot run.
        eprintln!(
            "SKIP official vsda adapter: no addon at {}",
            addon.display()
        );
        return;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/vsda-stdio.cjs");
    Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        for valid in [true, false] {
            let mut cmd = Command::new(&node);
            cmd.arg(&script).arg(&addon);
            let (session, reply) = Session::begin(cmd, "test-peer", Duration::from_secs(3)).await.unwrap();
            assert!(!reply.signature.is_empty());
            let signed = Command::new(&node).env_remove("NODE_OPTIONS").arg("-e")
                .arg("process.stdout.write(new (require(process.argv[1]).signer)().sign(process.argv[2]));")
                .arg(&addon).arg(if valid { &reply.challenge } else { "unrelated-challenge" })
                .output().await.unwrap();
            assert!(signed.status.success());
            assert_eq!(session.verify(std::str::from_utf8(&signed.stdout).unwrap()).await.unwrap(), valid);
        }
    });
}

#[test]
#[ignore = "requires pinned vendor node.exe; set VSCODE_VENDOR"]
fn silent_helper_cannot_hold_the_signing_session_open() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let mut command = Command::new(vendor.join("vscode-server/node.exe"));
    command.args(["-e", "setInterval(() => {}, 1000)"]);
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let error = Session::begin(command, "peer", Duration::from_millis(150))
                .await
                .err()
                .unwrap();
            assert_eq!(error.kind(), ErrorKind::TimedOut);
        });
}
