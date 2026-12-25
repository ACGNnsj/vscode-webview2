#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them

#[test]
fn the_file_service_rejects_unc_roots() {
    for workspace in [
        r"\\server\share\workspace",
        r"\\?\UNC\server\share\workspace",
    ] {
        let error = native_vscode_host::native_io::NativeIo::with_roots(
            [std::path::PathBuf::from(workspace)],
            "http://localhost:51789",
        )
        .err()
        .expect("UNC roots must be rejected");
        assert_eq!(
            error.to_string(),
            "workspace root must be a local disk path"
        );
    }
}

#[test]
#[ignore = "requires VSCODE_VENDOR and VSCODE_REFERENCE"]
fn desktop_owns_the_static_server_and_bridge_lifetime() {
    use std::{
        io::{Read, Write},
        net::TcpStream,
        path::PathBuf,
        time::{Duration, Instant},
    };
    let vendor = PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let reference = PathBuf::from(std::env::var_os("VSCODE_REFERENCE").unwrap());
    let backend = native_vscode_host::desktop::Desktop::start(vendor, reference).unwrap();
    let authority = backend
        .url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    // The exposed handle schedules work on the one long-lived runtime; a
    // task (with a timer, which needs the enabled time driver) completes.
    let (done, received) = std::sync::mpsc::channel();
    backend.runtime.spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = done.send("done");
    });
    assert_eq!(
        received
            .recv_timeout(Duration::from_secs(5))
            .expect("task spawned on the desktop runtime must complete"),
        "done"
    );
    let mut connection = TcpStream::connect(&authority).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        connection,
        "GET / HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut html = String::new();
    connection.read_to_string(&mut html).unwrap();
    assert!(
        html.starts_with("HTTP/1.1 200"),
        "{}",
        &html[..html.len().min(200)]
    );
    assert!(html.contains("vscode-workbench-web-configuration"));
    assert!(html.contains(&format!(
        "&quot;remoteAuthority&quot;:&quot;{authority}&quot;"
    )));
    let start = Instant::now();
    drop(backend);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(TcpStream::connect(authority).is_err());
}
