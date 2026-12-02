#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them

#[test]
fn desktop_rejects_unc_workspaces_before_starting_node() {
    for workspace in [
        r"\\server\share\workspace",
        r"\\?\UNC\server\share\workspace",
    ] {
        let error = native_vscode_host::desktop::Desktop::start(
            Default::default(),
            workspace.into(),
            Default::default(),
        )
        .err()
        .expect("UNC workspaces must be rejected");
        assert_eq!(error.to_string(), "UNC workspaces are not supported");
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
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../demo-workspace")
        .canonicalize()
        .unwrap();
    let backend =
        native_vscode_host::desktop::Desktop::start(vendor, workspace, reference).unwrap();
    let authority = backend
        .url
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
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
