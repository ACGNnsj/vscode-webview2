#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/process_tree.rs"]
mod process_tree;

#[tokio::test]
#[ignore = "requires VSCODE_VENDOR"]
async fn dropping_owner_stops_node_and_its_descendant() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    let node = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap())
        .join("vscode-server/node.exe");
    let mut cmd = tokio::process::Command::new(&node);
    cmd.env_remove("NODE_OPTIONS").args(["-e", "const c=require('node:child_process').spawn(process.execPath,['-e','setInterval(()=>{},1000)'],{stdio:'ignore'}); console.log(c.pid); setInterval(()=>{},1000);"])
        .stdout(std::process::Stdio::piped());
    let mut tree = process_tree::spawn(&mut cmd).unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        BufReader::new(tree.stdout.take().unwrap()).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let pid: u32 = line.trim().parse().unwrap();
    // SAFETY: own only synchronize handles for the known children; close them after waiting.
    unsafe {
        let parent = OpenProcess(PROCESS_SYNCHRONIZE, 0, tree.id().unwrap());
        let descendant = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        assert!(!parent.is_null() && !descendant.is_null());
        drop(tree);
        let started = std::time::Instant::now();
        assert_eq!(WaitForSingleObject(parent, 900), WAIT_OBJECT_0);
        assert_eq!(WaitForSingleObject(descendant, 900), WAIT_OBJECT_0);
        CloseHandle(parent);
        CloseHandle(descendant);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
