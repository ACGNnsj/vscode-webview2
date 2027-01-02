#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/extension_cli.rs"]
mod extension_cli;
#[path = "../src/process_tree.rs"]
mod process_tree;
use native_vscode_host::workbench_html;

use std::{io::ErrorKind, path::Path};

#[test]
fn rejects_invalid_cli_inputs_before_spawn() {
    let absent = Path::new("intentionally-missing-extension-vendor");
    for (operation, id, version) in [
        ("--list-extensions", "publisher.name", None),
        ("install", "--force", None),
        ("install", "-publisher.name", None),
        ("install", "publisher.", None),
        ("install", "publisher.name.more", None),
        ("install", r"publisher.na\me", None),
        ("install", "publisher.name@1.0.0", None),
        ("install", "publisher.VSIX", None),
        ("install", "publisher.name", Some("1.0.0.vsix")),
        ("install", "publisher.name", Some("--force")),
        ("install", "publisher.name", Some("1/../../ext")),
        ("install", "publisher.name", Some("1.0.0@latest")),
        ("uninstall", "publisher.name", Some("1.0.0")),
    ] {
        let (_tx, stop) = tokio::sync::watch::channel(false);
        assert_eq!(
            extension_cli::run(absent, absent, absent, operation, id, version, false, stop)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput,
            "{operation} {id} {version:?}"
        );
    }
}

#[test]
fn cli_command_uses_selected_extensions_directory() {
    let selected = Path::new("profile-extensions");
    let command = extension_cli::command(Path::new("vendor"), Path::new("state"), selected);
    let args: Vec<_> = command.as_std().get_args().collect();
    let index = args
        .iter()
        .position(|argument| *argument == "--extensions-dir")
        .unwrap();
    assert_eq!(args[index + 1], selected.as_os_str());
    assert!(!args
        .iter()
        .any(|argument| *argument == Path::new("state/extensions").as_os_str()));
}

const READY_PATH: &str = "NATIVE_VSCODE_CLI_TEST_READY";
const PARENT_PID: &str = "NATIVE_VSCODE_CLI_TEST_PARENT";

#[test]
fn cli_process_fixture() {
    let Some(ready) = std::env::var_os(READY_PATH) else {
        return;
    };
    if let Ok(parent) = std::env::var(PARENT_PID) {
        std::fs::write(ready, format!("{parent} {}", std::process::id())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(10));
    } else {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_process_fixture"])
            .env(PARENT_PID, std::process::id().to_string())
            .spawn()
            .unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn cancelling_running_cli_kills_process_tree_promptly() {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };

    // The system temp directory can be unwritable under a sandbox; fall back to
    // a scratch directory inside the build tree.
    let scratch = {
        let candidate = std::env::temp_dir();
        if std::fs::write(candidate.join(".native-vscode-probe"), b"").is_ok() {
            let _ = std::fs::remove_file(candidate.join(".native-vscode-probe"));
            candidate
        } else {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }
    };
    let ready = scratch.join(format!("native-vscode-cli-{:032x}", rand::random::<u128>()));
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "cli_process_fixture"])
        .env(READY_PATH, &ready)
        .env_remove(PARENT_PID);
    let (tx, stop) = tokio::sync::watch::channel(false);
    let runner =
        thread::spawn(move || extension_cli::run_command(cmd, stop, Duration::from_secs(10)));
    let deadline = Instant::now() + Duration::from_secs(5);
    let processes = loop {
        if let Some((parent, child)) = std::fs::read_to_string(&ready).ok().and_then(|text| {
            let (parent, child) = text.split_once(' ')?;
            Some((parent.parse::<u32>().ok()?, child.parse::<u32>().ok()?))
        }) {
            break [parent, child].map(|pid| {
                // SAFETY: open a wait-only handle for each fixture PID and give it one owner.
                let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                assert!(!handle.is_null());
                unsafe { OwnedHandle::from_raw_handle(handle) }
            });
        }
        assert!(
            Instant::now() < deadline,
            "CLI fixtures did not become ready"
        );
        thread::sleep(Duration::from_millis(10));
    };
    std::fs::remove_file(ready).unwrap();
    let cancelled_at = Instant::now();
    tx.send(true).unwrap();
    assert_eq!(
        runner.join().unwrap().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    for process in processes {
        // SAFETY: the owned synchronize handle stays alive until the wait returns.
        assert_eq!(
            unsafe { WaitForSingleObject(process.as_raw_handle(), 1000) },
            WAIT_OBJECT_0
        );
    }
    assert!(cancelled_at.elapsed() < Duration::from_secs(2));
}
