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
fn validator_rejects_oversized_input_before_starting_child() {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let validator =
                vsda::Validator::new("intentionally-missing-node-executable", Vec::new());
            let oversized = "x".repeat(16_385);
            let sign_err = validator
                .sign(&oversized, Duration::from_secs(1))
                .await
                .err()
                .unwrap();
            assert_eq!(sign_err.kind(), ErrorKind::InvalidInput);
            let val_err = validator
                .validate("challenge", &oversized, Duration::from_secs(1))
                .await
                .err()
                .unwrap();
            assert_eq!(val_err.kind(), ErrorKind::InvalidInput);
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

#[test]
#[ignore = "requires pinned vendor node.exe; set VSCODE_VENDOR"]
fn validator_reuses_single_worker_and_restarts_after_crash() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let node = vendor.join("vscode-server/node.exe");
    let temp = std::env::temp_dir().join(format!("vsda-reuse-test-{}", std::process::id()));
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
    if (req.arg === 'crash') { process.exit(1); }
    const challenge = 'chal-' + (++seq) + '-' + req.arg;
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
    let validator = vsda::Validator::new(
        node,
        vec![mock.into_os_string(), pid_log.clone().into_os_string()],
    );
    Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let budget = Duration::from_secs(3);
            let r1 = validator.sign("peer-1", budget).await.unwrap();
            assert_eq!(r1.signature, "sig-peer-1");
            assert!(validator
                .validate(&r1.challenge, &format!("sig-{}", r1.challenge), budget)
                .await
                .unwrap());
            // Replay must be rejected.
            assert!(!validator
                .validate(&r1.challenge, &format!("sig-{}", r1.challenge), budget)
                .await
                .unwrap());

            let (ra, rb) = tokio::join!(
                validator.sign("peer-a", budget),
                validator.sign("peer-b", budget),
            );
            let ra = ra.unwrap();
            let rb = rb.unwrap();
            let sig_b = format!("sig-{}", rb.challenge);
            let sig_a = format!("sig-{}", ra.challenge);
            let (vb, va) = tokio::join!(
                validator.validate(&rb.challenge, &sig_b, budget),
                validator.validate(&ra.challenge, &sig_a, budget),
            );
            assert!(vb.unwrap());
            assert!(va.unwrap());

            let pids_before_crash: Vec<String> = std::fs::read_to_string(&pid_log)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            assert_eq!(
                pids_before_crash.len(),
                1,
                "expected single worker PID across sequential and concurrent handshakes, got {pids_before_crash:?}"
            );

            // Crash triggers automatic respawn on retry within the same call.
            let recovered = validator.sign("crash", budget).await;
            assert!(recovered.is_err());

            let r_after = validator.sign("peer-after", budget).await.unwrap();
            assert!(validator
                .validate(
                    &r_after.challenge,
                    &format!("sig-{}", r_after.challenge),
                    budget
                )
                .await
                .unwrap());
            let pids_after_crash: Vec<String> = std::fs::read_to_string(&pid_log)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            assert!(
                pids_after_crash.len() >= 2,
                "expected worker restart after crash, got {pids_after_crash:?}"
            );
            validator.shutdown().await;
        });
    let _ = std::fs::remove_dir_all(&temp);
}
