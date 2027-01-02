#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/conpty.rs"]
mod conpty;
#[path = "../src/data_root.rs"]
mod data_root;
#[path = "../src/docker.rs"]
mod docker;
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/extension_cli.rs"]
mod extension_cli;
#[path = "../src/extensions.rs"]
mod extensions;
#[path = "../src/gallery.rs"]
mod gallery;
#[path = "../src/host_log.rs"]
mod host_log;
#[path = "../src/management.rs"]
mod management;
#[path = "../src/native_io.rs"]
mod native_io;
use native_vscode_host::{devcontainer, jump_list, workspace_state};
#[path = "../src/process_tree.rs"]
mod process_tree;
#[path = "../src/remote_proxy.rs"]
mod remote_proxy;
#[path = "../src/remote_server.rs"]
mod remote_server;
#[path = "../src/service_data.rs"]
mod service_data;
#[path = "../src/ssh.rs"]
mod ssh;
#[path = "../src/uninstall_metadata.rs"]
mod uninstall_metadata;
#[path = "../src/update.rs"]
mod update;
#[path = "../src/vsix.rs"]
mod vsix;
#[path = "../src/workbench_html.rs"]
mod workbench_html;
#[path = "../src/wsl.rs"]
mod wsl;

#[cfg(windows)]
mod safety {
    use super::*;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = PathBuf::from(
                std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()),
            )
            .join(format!(
                "storage-safety-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            // The file service only accepts absolute roots.
            let root = std::path::absolute(root).unwrap();
            let manifest = root.join("vendor/extensions/prettier-vscode/extension/package.json");
            fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            fs::write(
                manifest,
                br#"{"name":"prettier-vscode","publisher":"esbenp"}"#,
            )
            .unwrap();
            Self(root)
        }
        fn load(&self) -> std::io::Result<service_data::Data> {
            service_data::Data::load(&self.0.join("vendor"), "localhost:8015")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn native_mcp_discovery_is_empty_without_host_support() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        assert!(data
            .route("NativeMcpDiscoveryHelper", "load", &Value::Undefined)
            .unwrap()
            .is_none());
    }

    #[test]
    fn registered_loggers_mirror_exthost_log_files() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let exthost = data_root::state(&vendor).join("logs/exthost");

        // A fresh profile has no log files yet.
        let empty = data
            .route("logger", "getRegisteredLoggers", &Value::Undefined)
            .unwrap()
            .unwrap();
        assert_eq!(empty.json().unwrap(), &json!([]));

        fs::create_dir_all(exthost.join("vscode.git")).unwrap();
        fs::write(exthost.join("remoteexthost.log"), b"boot\n").unwrap();
        fs::write(exthost.join("vscode.git/Git.log"), b"git\n").unwrap();
        fs::write(exthost.join("vscode.git/notes.txt"), b"not a log\n").unwrap();

        let wire = data
            .route("logger", "getRegisteredLoggers", &Value::Undefined)
            .unwrap()
            .unwrap();
        let items = wire.json().unwrap().as_array().unwrap().clone();
        assert_eq!(items.len(), 2);
        let ids: Vec<&str> = items
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["remoteexthost", "vscode.git/Git"]);
        assert_eq!(items[0]["name"], "remoteexthost");
        assert_eq!(items[1]["name"], "Git");
        assert_eq!(items[1]["resource"]["scheme"], "vscode-remote");
    }

    #[test]
    fn logger_change_event_fires_for_new_log_files() {
        use management::Value;
        use std::time::{Duration, Instant};

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let mut rx = data.events();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let exthost = data_root::state(&vendor).join("logs/exthost");

        // The watcher polls every 500ms; a file appearing after load must
        // arrive as an onDidChangeLoggers event so the workbench registers
        // the channel without a restart (fresh profiles log after startup).
        fs::create_dir_all(exthost.join("vscode.git")).unwrap();
        fs::write(exthost.join("vscode.git/Git.log"), b"git\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut event = None;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(ev) => {
                    if ev.channel == "logger" && ev.name == "onDidChangeLoggers" {
                        event = Some(ev);
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        let ev = event.expect("logger change event for the new Git.log file");
        let management::Value::Json(body) = &ev.body else {
            panic!("logger event body must be JSON")
        };
        let added = body["added"].as_array().expect("added array");
        assert_eq!(added.len(), 1);
        assert_eq!(added[0]["id"], "vscode.git/Git");
        assert_eq!(added[0]["name"], "Git");
        assert_eq!(body["removed"], json!([]));

        // A later getRegisteredLoggers call refreshes the known set, so the
        // same file never produces a second event.
        let _ = data
            .route("logger", "getRegisteredLoggers", &Value::Undefined)
            .unwrap()
            .unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn read_file_honors_position_and_length() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let exthost = data_root::state(&vendor).join("logs/exthost");
        fs::create_dir_all(exthost.join("vscode.git")).unwrap();
        let target = exthost.join("vscode.git/Git.log");
        fs::write(&target, b"0123456789").unwrap();
        let resource_json = native_io::uri(&target, "localhost:8015");
        let read = |options: Value| {
            data.route(
                "remoteFilesystem",
                "readFile",
                &Value::Array(vec![resource_json.clone().into(), options]),
            )
            .unwrap()
            .unwrap()
        };

        assert_eq!(
            read(Value::Undefined),
            Value::Buffer(b"0123456789".to_vec()),
            "no options reads the whole file"
        );
        assert_eq!(
            read(json!({"position": 3}).into()),
            Value::Buffer(b"3456789".to_vec()),
            "position skips the already-consumed prefix"
        );
        assert_eq!(
            read(json!({"position": 3, "length": 2}).into()),
            Value::Buffer(b"34".to_vec()),
            "length caps the read after the position"
        );
        assert_eq!(
            read(json!({"length": 4}).into()),
            Value::Buffer(b"0123".to_vec()),
            "length alone reads from the start"
        );
        assert_eq!(
            read(json!({"position": 99}).into()),
            Value::Buffer(Vec::new()),
            "a position past EOF reads nothing"
        );
        assert_eq!(
            read(json!({"position": 3, "length": 0}).into()),
            Value::Buffer(Vec::new()),
            "a zero length reads nothing"
        );
    }

    #[test]
    fn open_read_write_close_are_served() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let file = data_root::state(&vendor).join("open-io.txt");
        fs::write(&file, b"hello world").unwrap();
        let uri = native_io::uri(&file, "localhost:8015");

        // read handle: positioned read does not move the cursor,
        // null position advances it.
        let fd = data
            .route(
                "remoteFilesystem",
                "open",
                &Value::Array(vec![uri.clone().into(), json!({"create": false}).into()]),
            )
            .unwrap()
            .unwrap();
        let fd = fd.json().unwrap().as_u64().unwrap();
        let read = |pos: serde_json::Value| {
            data.route(
                "remoteFilesystem",
                "read",
                &Value::Array(vec![json!(fd).into(), pos.into(), json!(5).into()]),
            )
            .unwrap()
            .unwrap()
        };
        let parts = |v: &Value| -> (Vec<u8>, u64) {
            match v {
                Value::Array(a) => {
                    let bytes = match &a[0] {
                        Value::Buffer(b) => b.clone(),
                        other => panic!("expected buffer: {other:?}"),
                    };
                    let count = a[1].json().unwrap().as_u64().unwrap();
                    (bytes, count)
                }
                other => panic!("expected [buffer, count]: {other:?}"),
            }
        };
        let first = read(json!(null));
        let (bytes, count) = parts(&first);
        assert_eq!(count, 5);
        assert_eq!(bytes, b"hello");
        let second = read(json!(null));
        let (bytes, _) = parts(&second);
        assert_eq!(bytes, b" worl");
        let third = read(json!(0));
        let (bytes, _) = parts(&third);
        assert_eq!(bytes, b"hello");
        let eof = read(json!(99));
        let (bytes, count) = parts(&eof);
        assert_eq!(count, 0);
        assert!(bytes.is_empty());
        data.route(
            "remoteFilesystem",
            "close",
            &Value::Array(vec![json!(fd).into()]),
        )
        .unwrap();

        // write handle: create+truncate, positioned write, append mode.
        let wfd = data
            .route(
                "remoteFilesystem",
                "open",
                &Value::Array(vec![
                    uri.clone().into(),
                    json!({"create": true, "unlock": true, "append": false}).into(),
                ]),
            )
            .unwrap()
            .unwrap();
        let wfd = wfd.json().unwrap().as_u64().unwrap();
        let written = data
            .route(
                "remoteFilesystem",
                "write",
                &Value::Array(vec![
                    json!(wfd).into(),
                    json!(0).into(),
                    Value::Buffer(b"HELLO".to_vec()),
                    json!(0).into(),
                    json!(5).into(),
                ]),
            )
            .unwrap()
            .unwrap();
        assert_eq!(written.json().unwrap(), 5);
        data.route(
            "remoteFilesystem",
            "close",
            &Value::Array(vec![json!(wfd).into()]),
        )
        .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"HELLO");
        let afd = data
            .route(
                "remoteFilesystem",
                "open",
                &Value::Array(vec![
                    uri.clone().into(),
                    json!({"create": true, "append": true}).into(),
                ]),
            )
            .unwrap()
            .unwrap();
        let afd = afd.json().unwrap().as_u64().unwrap();
        let written = data
            .route(
                "remoteFilesystem",
                "write",
                &Value::Array(vec![
                    json!(afd).into(),
                    json!(0).into(),
                    Value::Buffer(b"!".to_vec()),
                    json!(0).into(),
                    json!(1).into(),
                ]),
            )
            .unwrap()
            .unwrap();
        assert_eq!(written.json().unwrap(), 1);
        data.route(
            "remoteFilesystem",
            "close",
            &Value::Array(vec![json!(afd).into()]),
        )
        .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"HELLO!");
        // unknown handle errors, and a second close fails.
        assert!(data
            .route(
                "remoteFilesystem",
                "read",
                &Value::Array(vec![
                    json!(424242).into(),
                    json!(null).into(),
                    json!(1).into()
                ])
            )
            .is_err());
        assert!(data
            .route("remoteFilesystem", "close", &json!([wfd]).into())
            .is_err());
    }
    #[test]
    fn folder_copy_is_served_recursively() {
        use management::Value;
        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let base = data_root::state(&vendor).join("logs/exthost/treesrc");
        let nested = base.join("sub/deep");
        fs::create_dir_all(&nested).unwrap();
        fs::write(base.join("top.txt"), b"top").unwrap();
        fs::write(nested.join("deep.txt"), b"deep").unwrap();
        let dest = data_root::state(&vendor).join("logs/exthost/treedst");
        let src = native_io::uri(&base, "localhost:8015");
        let dst = native_io::uri(&dest, "localhost:8015");
        data.route(
            "remoteFilesystem",
            "copy",
            &Value::Array(vec![
                src.clone().into(),
                dst.clone().into(),
                json!({"overwrite": false}).into(),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("top.txt")).unwrap(), b"top");
        assert_eq!(fs::read(dest.join("sub/deep/deep.txt")).unwrap(), b"deep");
        // no overwrite on existing tree errors;
        let again = data.route(
            "remoteFilesystem",
            "copy",
            &Value::Array(vec![
                src.clone().into(),
                dst.clone().into(),
                json!({"overwrite": false}).into(),
            ]),
        );
        assert!(again.is_err());
        // overwrite replaces file contents.
        fs::write(dest.join("top.txt"), b"stale").unwrap();
        data.route(
            "remoteFilesystem",
            "copy",
            &Value::Array(vec![
                src.clone().into(),
                dst.clone().into(),
                json!({"overwrite": true}).into(),
            ]),
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("top.txt")).unwrap(), b"top");
    }
    #[test]
    fn clone_file_and_realpath_are_served() {
        use management::Value;
        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let exthost = data_root::state(&vendor).join("logs/exthost");
        fs::create_dir_all(exthost.join("vscode.git")).unwrap();
        let source = exthost.join("vscode.git/Git.log");
        let target = exthost.join("vscode.git/Git-clone.log");
        fs::write(&source, b"clone-me").unwrap();
        let src_json = native_io::uri(&source, "localhost:8015");
        let dst_json = native_io::uri(&target, "localhost:8015");
        data.route(
            "remoteFilesystem",
            "cloneFile",
            &Value::Array(vec![src_json.clone().into(), dst_json.clone().into()]),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"clone-me");
        let real = data
            .route(
                "remoteFilesystem",
                "realpath",
                &Value::Array(vec![src_json.clone().into(), Value::Undefined]),
            )
            .unwrap()
            .unwrap();
        let expect = source
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            real.json().unwrap().as_str().unwrap(),
            expect,
            "realpath returns canonical path"
        );
    }
    #[test]
    fn readable_file_serves_readfile_stream_end_and_error() {
        use management::Value;
        use std::io::ErrorKind;
        use std::time::{Duration, Instant};
        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let vendor = fixture.0.join("vendor").canonicalize().unwrap();
        let exthost = data_root::state(&vendor).join("logs/exthost");
        fs::create_dir_all(exthost.join("vscode.git")).unwrap();
        let target = exthost.join("vscode.git/Git.log");
        fs::write(&target, b"stream-data").unwrap();
        let resource_json = native_io::uri(&target, "localhost:8015");
        let mut rx = data.events();
        let args = Value::Array(vec![
            resource_json.clone().into(),
            json!({"position": 2, "length": 3}).into(),
        ]);
        let dest = data
            .start_listen("remoteFilesystem", "readFileStream", &args)
            .unwrap()
            .unwrap();
        let id = u32::try_from(dest.json().unwrap().as_u64().unwrap()).unwrap();
        fn next_stream(
            rx: &mut tokio::sync::broadcast::Receiver<management::Event>,
        ) -> management::Event {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match rx.try_recv() {
                    Ok(ev) if ev.name == "readFileStream" => return ev,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                        assert!(Instant::now() < deadline, "stream event timed out");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => panic!("stream receiver error: {e}"),
                }
            }
        }
        let first = next_stream(&mut rx);
        assert_eq!(first.channel, "remoteFilesystem");
        assert_eq!(first.destination, Some(id));
        assert_eq!(first.body, Value::Buffer(b"rea".to_vec()));
        let second = next_stream(&mut rx);
        assert_eq!(second.body, Value::Json(json!("end")));
        let missing = exthost.join("vscode.git/Missing.log");
        let missing_json = native_io::uri(&missing, "localhost:8015");
        let miss_args = Value::Array(vec![missing_json.into(), Value::Undefined]);
        match data.start_listen("remoteFilesystem", "readFileStream", &miss_args) {
            Err(error) => assert_eq!(error.kind(), ErrorKind::NotFound),
            Ok(_) => {
                let ev = next_stream(&mut rx);
                let Value::Json(body) = &ev.body else {
                    panic!("error event must be JSON")
                };
                assert_eq!(body["code"], "EntryNotFound");
                assert_eq!(body["name"], "EntryNotFound (FileSystemError)");
            }
        }
    }

    #[test]
    fn external_grants_allow_only_exact_file_read_save_and_watch() {
        use management::Value;
        use std::io::ErrorKind;

        let fixture = Fixture::new();
        let workspace = fixture.0.join("workspace");
        let external = fixture.0.canonicalize().unwrap().join("external");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&external).unwrap();
        let selected = external.join("selected.txt");
        let sibling = external.join("sibling.txt");
        fs::write(&selected, b"before").unwrap();
        fs::write(&sibling, b"sibling").unwrap();
        let io = native_io::NativeIo::new(&workspace, "http://localhost:8015/").unwrap();
        let resource = io
            .register_external_file(&selected, "localhost:8015")
            .unwrap();
        let call = |data: &service_data::Data, method, args| {
            data.route("remoteFilesystem", method, &Value::Array(args))
        };
        let mut data = fixture.load().unwrap();
        assert_eq!(
            call(
                &data,
                "readFile",
                vec![resource.clone().into(), Value::Undefined]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );
        data.set_external_files(io.external_files());
        let read = call(
            &data,
            "readFile",
            vec![resource.clone().into(), Value::Undefined],
        )
        .unwrap()
        .unwrap();
        assert_eq!(read, Value::Buffer(b"before".to_vec()));
        let stat = call(&data, "stat", vec![resource.clone().into()])
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(stat["type"], 1);
        let options = json!({"create":true,"overwrite":true,"atomic":false,"unlock":false});
        call(
            &data,
            "writeFile",
            vec![
                resource.clone().into(),
                Value::Buffer(b"after".to_vec()),
                options.clone().into(),
            ],
        )
        .unwrap();
        assert_eq!(fs::read(&selected).unwrap(), b"after");
        let mut file_resource = resource.clone();
        file_resource["scheme"] = json!("file");
        file_resource["authority"] = json!("foreign");
        for (method, args) in [
            (
                "readFile",
                vec![file_resource.clone().into(), Value::Undefined],
            ),
            ("stat", vec![file_resource.clone().into()]),
            (
                "writeFile",
                vec![
                    file_resource.clone().into(),
                    Value::Buffer(b"denied".to_vec()),
                    options.clone().into(),
                ],
            ),
            (
                "watch",
                vec![
                    json!("foreign-session").into(),
                    json!("foreign-request").into(),
                    file_resource.clone().into(),
                    json!({"recursive":false}).into(),
                ],
            ),
        ] {
            assert_eq!(
                call(&data, method, args).unwrap_err().kind(),
                ErrorKind::PermissionDenied,
                "file grants must reject a foreign authority for {method}"
            );
        }
        file_resource["authority"] = json!("");
        assert_eq!(
            call(
                &data,
                "readFile",
                vec![file_resource.into(), Value::Undefined]
            )
            .unwrap()
            .unwrap(),
            Value::Buffer(b"after".to_vec()),
            "an authority-less file URI retains the existing local-file behavior"
        );
        call(
            &data,
            "watch",
            vec![
                json!("session").into(),
                json!("request").into(),
                resource.clone().into(),
                json!({"recursive":false}).into(),
            ],
        )
        .unwrap();
        call(
            &data,
            "unwatch",
            vec![json!("session").into(), json!("request").into()],
        )
        .unwrap();

        let mut sibling_resource = resource.clone();
        sibling_resource["path"] = json!(resource["path"]
            .as_str()
            .unwrap()
            .replace("selected.txt", "sibling.txt"));
        let mut parent_resource = resource.clone();
        parent_resource["path"] = json!(resource["path"]
            .as_str()
            .unwrap()
            .replace("/selected.txt", ""));
        assert_eq!(
            call(
                &data,
                "readFile",
                vec![sibling_resource.clone().into(), Value::Undefined]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            call(
                &data,
                "writeFile",
                vec![
                    sibling_resource.into(),
                    Value::Buffer(b"denied".to_vec()),
                    options.into()
                ]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            call(&data, "readdir", vec![parent_resource.into()])
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            call(&data, "mkdir", vec![resource.clone().into()])
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            call(
                &data,
                "delete",
                vec![
                    resource.clone().into(),
                    json!({"recursive":false,"atomic":false,"useTrash":false}).into()
                ]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            call(
                &data,
                "rename",
                vec![
                    resource.clone().into(),
                    resource.clone().into(),
                    json!({"overwrite":false}).into()
                ]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&sibling).unwrap(), b"sibling");
        let new_data = fixture.load().unwrap();
        assert_eq!(
            call(
                &new_data,
                "readFile",
                vec![resource.into(), Value::Undefined]
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied,
            "grants must not survive a new host Data instance"
        );
    }

    #[test]
    fn replaced_external_grant_cannot_expose_a_directory() {
        use management::Value;
        use std::io::ErrorKind;

        let fixture = Fixture::new();
        let workspace = fixture.0.join("workspace");
        let external = fixture.0.canonicalize().unwrap().join("external");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&external).unwrap();
        let selected = external.join("selected.txt");
        fs::write(&selected, b"before").unwrap();
        let io = native_io::NativeIo::new(&workspace, "http://localhost:8015/").unwrap();
        let resource = io
            .register_external_file(&selected, "localhost:8015")
            .unwrap();
        let mut data = fixture.load().unwrap();
        data.set_external_files(io.external_files());
        fs::remove_file(&selected).unwrap();
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("descendant.txt"), b"not granted").unwrap();
        let call = |method, args| {
            data.route("remoteFilesystem", method, &Value::Array(args))
                .unwrap_err()
                .kind()
        };
        assert_eq!(
            call("readdir", vec![resource.clone().into()]),
            ErrorKind::PermissionDenied,
            "a file grant must not become a directory grant"
        );
        assert_eq!(
            call(
                "watch",
                vec![
                    json!("session").into(),
                    json!("request").into(),
                    resource.into(),
                    json!({"recursive":true}).into(),
                ],
            ),
            ErrorKind::PermissionDenied,
            "a file grant must not watch descendants after replacement"
        );
    }

    #[test]
    fn get_installed_selects_type_and_rejects_foreign_profiles() {
        use management::Value;
        use std::io::ErrorKind;

        let fixture = Fixture::new();
        let extensions = fixture.0.join(".srv-data/rust-host/extensions");
        fs::create_dir_all(extensions.join("esbenp.prettier-vscode-1.0.0")).unwrap();
        fs::write(
            extensions.join("esbenp.prettier-vscode-1.0.0/package.json"),
            br#"{"name":"prettier-vscode","publisher":"esbenp","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(extensions.join("extensions.json"), json!([{"identifier":{"id":"esbenp.prettier-vscode"},"version":"1.0.0","relativeLocation":"esbenp.prettier-vscode-1.0.0"}]).to_string()).unwrap();
        // A built-in payload extension, served from the vendor tree.
        let builtin = fixture
            .0
            .join("vendor/vscode-server/extensions/example.builtin");
        fs::create_dir_all(&builtin).unwrap();
        fs::write(
            builtin.join("package.json"),
            br#"{"name":"builtin","publisher":"example","version":"1.0.0"}"#,
        )
        .unwrap();
        let data = fixture.load().unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let profile = env.json().unwrap()["profiles"]["all"][0]["extensionsResource"].clone();
        let installed = |args| data.route("extensions", "getInstalled", &Value::Array(args));
        let users = installed(vec![json!(1).into(), profile.clone().into()])
            .unwrap()
            .unwrap();
        assert_eq!(users.json().unwrap().as_array().unwrap().len(), 1);
        assert_eq!(
            users.json().unwrap()[0]["identifier"]["id"],
            "esbenp.prettier-vscode"
        );
        assert_eq!(users.json().unwrap()[0]["type"], 1);
        let system = installed(vec![json!(0).into(), profile.clone().into()])
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(system.as_array().unwrap().len(), 1);
        assert_eq!(system[0]["identifier"]["id"], "example.builtin");
        assert_eq!(system[0]["type"], 0);
        assert_eq!(system[0]["isBuiltin"], true);
        for args in [vec![], vec![Value::Undefined], vec![json!(null).into()]] {
            let all = installed(args).unwrap().unwrap().json().unwrap().clone();
            assert_eq!(all.as_array().unwrap().len(), 2);
            assert_eq!(all[0]["identifier"]["id"], "esbenp.prettier-vscode");
            assert_eq!(all[0]["type"], 1);
            assert_eq!(all[1]["identifier"]["id"], "example.builtin");
            assert_eq!(all[1]["type"], 0);
            assert_eq!(all[1]["isBuiltin"], true);
        }
        for kind in [json!(2), json!(-1), json!("1")] {
            assert_eq!(
                installed(vec![kind.into()]).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
        let mut foreign = profile.clone();
        foreign["path"] = json!(format!("{}/other", profile["path"].as_str().unwrap()));
        assert_eq!(
            installed(vec![json!(1).into(), foreign.into()])
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
        let mut foreign = profile;
        foreign["authority"] = json!("foreign:8015");
        assert_eq!(
            installed(vec![Value::Undefined, foreign.into()])
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn named_profiles_advertise_nested_extension_indexes() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let profile = data
            .route(
                "userDataProfiles",
                "createNamedProfile",
                &Value::Array(vec![json!("Work").into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        let id = profile["id"].as_str().unwrap();
        assert!(profile["extensionsResource"]["path"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/profiles/{id}/extensions/extensions.json")));
    }

    #[test]
    fn profile_extension_reads_and_scans_are_isolated() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let work = data
            .route(
                "userDataProfiles",
                "createNamedProfile",
                &Value::Array(vec![json!("Work").into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        let id = work["id"].as_str().unwrap();
        let root = fixture.0.join(".srv-data/rust-host");
        let write_extension = |directory: PathBuf, publisher: &str, name: &str, version: &str| {
            let extension = format!("{publisher}.{name}");
            let relative = format!("{extension}-{version}");
            let package = directory.join(&relative);
            fs::create_dir_all(&package).unwrap();
            fs::write(
                package.join("package.json"),
                json!({"publisher":publisher,"name":name,"version":version}).to_string(),
            )
            .unwrap();
            fs::write(
                directory.join("extensions.json"),
                json!([{"identifier":{"id":extension},"version":version,"relativeLocation":relative}])
                    .to_string(),
            )
            .unwrap();
        };
        write_extension(
            root.join("extensions"),
            "esbenp",
            "prettier-vscode",
            "1.0.0",
        );
        write_extension(
            root.join(format!("profiles/{id}/extensions")),
            "example",
            "work",
            "2.0.0",
        );

        let environment = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        let default_profile = environment["profiles"]["all"][0]["extensionsResource"].clone();
        let installed = |profile: serde_json::Value| {
            data.route(
                "extensions",
                "getInstalled",
                &Value::Array(vec![json!(1).into(), profile.into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone()
        };
        let default_installed = installed(default_profile);
        assert_eq!(default_installed.as_array().unwrap().len(), 1);
        assert_eq!(
            default_installed[0]["identifier"]["id"],
            "esbenp.prettier-vscode"
        );
        let work_installed = installed(work["extensionsResource"].clone());
        assert_eq!(work_installed.as_array().unwrap().len(), 1);
        assert_eq!(work_installed[0]["identifier"]["id"], "example.work");
        assert!(work_installed[0]["location"]["path"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/profiles/{id}/extensions/example.work-2.0.0")));

        let scanned = data
            .route(
                "remoteExtensionsScanner",
                "scanExtensions",
                &Value::Array(vec![
                    json!(null).into(),
                    work["extensionsResource"].clone().into(),
                ]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(scanned.as_array().unwrap().len(), 1);
        assert_eq!(scanned[0]["id"], "example.work");
        assert_eq!(scanned[0]["version"], "2.0.0");
    }

    #[test]
    fn profile_extension_installs_and_uninstalls_are_isolated() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap(); // closed shutdown sender cancels before spawning
        let root = fixture.0.join(".srv-data/rust-host");
        // Touching Default instead of the selected profile fails before the CLI.
        fs::write(root.join("extensions/extensions.json"), b"{broken").unwrap();
        let work = data
            .route(
                "userDataProfiles",
                "createNamedProfile",
                &Value::Array(vec![json!("Work").into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        let work_extensions = root.join(format!(
            "profiles/{}/extensions",
            work["id"].as_str().unwrap()
        ));
        fs::create_dir_all(&work_extensions).unwrap();
        fs::write(work_extensions.join("extensions.json"), b"[]").unwrap();
        let profile = work["extensionsResource"].clone();
        let mut events = data.events();
        for method in [
            "installFromGallery",
            "installGalleryExtensions",
            "uninstall",
            "uninstallExtensions",
        ] {
            let extension = json!({"identifier":{"id":"example.new"},"version":"1.0.0"});
            let options = json!({"profileLocation":profile.clone()});
            let batch = method.ends_with("Extensions");
            let args = if batch {
                Value::Array(vec![Value::Array(vec![
                    json!({"extension":extension,"options":options}).into(),
                ])])
            } else {
                Value::Array(vec![extension.into(), options.into()])
            };
            let response = data.route("extensions", method, &args);
            let installing = method.starts_with("install");
            if batch && installing {
                let results = response.unwrap().unwrap().json().unwrap().clone();
                assert!(results[0]["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("cancelled"));
            } else {
                let error = response.unwrap_err();
                assert!(error.to_string().contains("cancelled"), "{error}");
            }
            let started = events.try_recv().unwrap();
            assert_eq!(
                started.name,
                if installing {
                    "onInstallExtension"
                } else {
                    "onUninstallExtension"
                }
            );
            let started_body = started.body.json().unwrap().clone();
            assert_eq!(started_body["profileLocation"], profile);
            let finished = events.try_recv().unwrap();
            assert_eq!(
                finished.name,
                if installing {
                    "onDidInstallExtensions"
                } else {
                    "onDidUninstallExtension"
                }
            );
            let finished_body = finished.body.json().unwrap().clone();
            let result = if installing {
                &finished_body[0]
            } else {
                &finished_body
            };
            assert_eq!(result["profileLocation"], profile);
            assert!(result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cancelled"));
        }
        let manifest = br#"{"publisher":"example","name":"vsix","version":"1.0.0"}"#;
        fs::write(
            root.join("profile-test.vsix"),
            vsix::tests::archive("extension/package.json", manifest, 0, manifest),
        )
        .unwrap();
        let id = work["id"].as_str().unwrap();
        let suffix = format!("/profiles/{id}/extensions/extensions.json");
        let state_path = profile["path"]
            .as_str()
            .unwrap()
            .strip_suffix(&suffix)
            .unwrap();
        let source = json!({
            "scheme":profile["scheme"],
            "authority":profile["authority"],
            "path":format!("{state_path}/profile-test.vsix")
        });
        let error = data
            .route(
                "extensions",
                "install",
                &Value::Array(vec![
                    source.into(),
                    json!({"profileLocation":profile.clone()}).into(),
                ]),
            )
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert_eq!(
            events.try_recv().unwrap().body.json().unwrap()["profileLocation"],
            profile
        );
        let finished = events.try_recv().unwrap();
        assert_eq!(finished.name, "onDidInstallExtensions");
        let finished_body2 = finished.body.json().unwrap().clone();
        assert_eq!(finished_body2[0]["profileLocation"], profile);
        assert!(finished_body2[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cancelled"));
        assert_eq!(
            fs::read(work_extensions.join("extensions.json")).unwrap(),
            b"[]"
        );
        assert_eq!(
            fs::read(root.join("extensions/extensions.json")).unwrap(),
            b"{broken"
        );
    }

    #[test]
    fn batch_uninstall_errors_are_reported_and_retry_releases_the_operation_lock() {
        let fixture = Fixture::new();
        let data = fixture.load().unwrap(); // closed shutdown sender cancels before spawning
        let mut events = data.events();
        for _ in 0..2 {
            let error = data
                .route(
                    "extensions",
                    "uninstallExtensions",
                    &management::Value::Array(vec![
                        json!([{"extension":{"identifier":{"id":"example.test"}}}]).into(),
                    ]),
                )
                .unwrap_err();
            assert!(error.to_string().contains("cancelled"), "{error}");
            assert_eq!(events.try_recv().unwrap().name, "onUninstallExtension");
            let finished = events.try_recv().unwrap();
            assert_eq!(finished.name, "onDidUninstallExtension");
            let finished_body3 = finished.body.json().unwrap().clone();
            assert!(finished_body3["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cancelled"));
        }
    }

    #[test]
    fn gallery_batches_decode_nested_items_and_validate_before_cli() {
        use management::Value;
        use std::io::ErrorKind;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let mut events = data.events();
        for (items, expected) in [
            (json!([]), ErrorKind::InvalidInput),
            (
                json!([{"extension": {"version": "1.0.0"}}]),
                ErrorKind::InvalidInput,
            ),
            (
                json!([{"extension": {"identifier": {"id": "example.test"}}}]),
                ErrorKind::InvalidInput,
            ),
            (
                json!([{"extension": {"identifier": {"id": "example.test"}, "version": "1.0.0"}, "options": {"profileLocation": {"scheme": "vscode-remote", "authority": "foreign:8015", "path": "/other/extensions.json"}}}]),
                ErrorKind::Unsupported,
            ),
        ] {
            let nested = Value::Array(
                items
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned()
                    .map(Value::from)
                    .collect(),
            );
            for source in [Value::from(items), nested] {
                let error = data
                    .route(
                        "extensions",
                        "installGalleryExtensions",
                        &Value::Array(vec![source]),
                    )
                    .unwrap_err();
                assert_eq!(error.kind(), expected, "{error}");
                assert!(
                    matches!(
                        events.try_recv(),
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                    ),
                    "invalid requests must not start a CLI operation"
                );
            }
        }
    }

    #[test]
    fn extension_metadata_update_is_merged_and_persisted() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let mut events = data.events();
        let root = fixture.0.join(".srv-data/rust-host");
        let ext_dir = root.join("extensions");
        let row_dir = ext_dir.join("example.demo-1.0.0");
        fs::create_dir_all(&row_dir).unwrap();
        fs::write(
            row_dir.join("package.json"),
            br#"{"publisher":"example","name":"demo","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            ext_dir.join("extensions.json"),
            json!([{
                "identifier": {"id": "example.demo"},
                "version": "1.0.0",
                "relativeLocation": "example.demo-1.0.0",
                "metadata": {"pinned": false, "keep": "me"}
            }])
            .to_string(),
        )
        .unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let profile_uri = env.json().unwrap()["profiles"]["all"][0]["extensionsResource"].clone();
        let local = json!({"identifier": {"id": "example.demo"}, "version": "1.0.0"});
        let updated_metadata = json!({"pinned": true, "preRelease": true});
        let args = Value::Array(vec![
            local.clone().into(),
            updated_metadata.clone().into(),
            profile_uri.clone().into(),
        ]);
        let reply = data
            .route("extensions", "updateMetadata", &args)
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(reply["identifier"]["id"], "example.demo");
        assert_eq!(reply["metadata"]["pinned"], true);
        assert_eq!(reply["metadata"]["keep"], "me");
        assert_eq!(reply["pinned"], true);
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(ext_dir.join("extensions.json")).unwrap()).unwrap();
        assert_eq!(stored[0]["metadata"]["pinned"], true);
        assert_eq!(stored[0]["metadata"]["preRelease"], true);
        assert_eq!(stored[0]["metadata"]["keep"], "me");
        assert_eq!(stored[0]["version"], "1.0.0");
        let event = events.try_recv().unwrap();
        assert_eq!(event.name, "onDidUpdateExtensionMetadata");
        let body = event.body.json().unwrap().clone();
        assert_eq!(body["local"]["identifier"]["id"], "example.demo");
        assert_eq!(body["profileLocation"], profile_uri);
        // Unknown extension ids are an error, never a silent write.
        let ghost = json!({"identifier": {"id": "example.ghost"}, "version": "1.0.0"});
        let args = Value::Array(vec![
            ghost.into(),
            updated_metadata.into(),
            profile_uri.into(),
        ]);
        let error = data
            .route("extensions", "updateMetadata", &args)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }
    #[test]
    fn profile_copy_toggle_reset_and_location_install_roundtrip() {
        use management::Value;

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let mut events = data.events();
        let root = fixture.0.join(".srv-data/rust-host");
        let ext_dir = root.join("extensions");
        let row_dir = ext_dir.join("example.demo-1.0.0");
        fs::create_dir_all(&row_dir).unwrap();
        fs::write(
            row_dir.join("package.json"),
            br#"{"publisher":"example","name":"demo","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            ext_dir.join("extensions.json"),
            json!([{
                "identifier": {"id": "example.demo"},
                "version": "1.0.0",
                "relativeLocation": "example.demo-1.0.0",
                "metadata": {"pinned": false}
            }])
            .to_string(),
        )
        .unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let default_profile =
            env.json().unwrap()["profiles"]["all"][0]["extensionsResource"].clone();
        let work = data
            .route(
                "userDataProfiles",
                "createNamedProfile",
                &Value::Array(vec![json!("Work").into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        let work_dir = root.join(format!(
            "profiles/{}/extensions",
            work["id"].as_str().unwrap()
        ));
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(work_dir.join("extensions.json"), b"[]").unwrap();
        let work_profile = work["extensionsResource"].clone();

        let copied = data
            .route(
                "extensions",
                "installExtensionsFromProfile",
                &Value::Array(vec![
                    json!([{"id": "example.demo"}]).into(),
                    default_profile.clone().into(),
                    work_profile.clone().into(),
                ]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(copied.as_array().unwrap().len(), 1);
        assert_eq!(copied[0]["identifier"]["id"], "example.demo");
        assert!(work_dir.join("example.demo-1.0.0/package.json").exists());
        let work_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(work_dir.join("extensions.json")).unwrap()).unwrap();
        assert_eq!(work_rows.as_array().unwrap().len(), 1);
        assert_eq!(work_rows[0]["metadata"]["pinned"], false);
        while events.try_recv().is_ok() {}

        let toggled = data
            .route(
                "extensions",
                "toggleApplicationScope",
                &Value::Array(vec![copied[0].clone().into(), work_profile.clone().into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(toggled["isApplicationScoped"], true);
        let default_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(ext_dir.join("extensions.json")).unwrap()).unwrap();
        assert_eq!(default_rows[0]["metadata"]["isApplicationScoped"], true);
        while events.try_recv().is_ok() {}

        let untoggled = data
            .route(
                "extensions",
                "toggleApplicationScope",
                &Value::Array(vec![toggled.into(), work_profile.clone().into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(untoggled["isApplicationScoped"], false);
        let default_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(ext_dir.join("extensions.json")).unwrap()).unwrap();
        assert_eq!(default_rows[0]["metadata"]["isApplicationScoped"], false);
        let work_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(work_dir.join("extensions.json")).unwrap()).unwrap();
        assert_eq!(work_rows[0]["metadata"]["isApplicationScoped"], false);
        while events.try_recv().is_ok() {}

        let loose = root.join("loose-ext");
        fs::create_dir_all(loose.join("sub")).unwrap();
        fs::write(
            loose.join("package.json"),
            br#"{"publisher":"example","name":"loose","version":"2.0.0"}"#,
        )
        .unwrap();
        fs::write(loose.join("sub/data.txt"), b"payload").unwrap();
        let suffix = format!(
            "/profiles/{}/extensions/extensions.json",
            work["id"].as_str().unwrap()
        );
        let state_path = work_profile["path"]
            .as_str()
            .unwrap()
            .strip_suffix(&suffix)
            .unwrap();
        let source = json!({
            "scheme": work_profile["scheme"],
            "authority": work_profile["authority"],
            "path": format!("{state_path}/loose-ext")
        });
        let installed = data
            .route(
                "extensions",
                "installFromLocation",
                &Value::Array(vec![source.into(), work_profile.clone().into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(installed["identifier"]["id"], "example.loose");
        assert_eq!(installed["source"], "resource");
        assert!(work_dir.join("example.loose-2.0.0/sub/data.txt").exists());
        while events.try_recv().is_ok() {}

        let reply = data
            .route(
                "extensions",
                "copyExtensions",
                &Value::Array(vec![
                    work_profile.clone().into(),
                    default_profile.clone().into(),
                ]),
            )
            .unwrap();
        assert!(reply.is_none());
        let default_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(ext_dir.join("extensions.json")).unwrap()).unwrap();
        assert!(default_rows
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["identifier"]["id"] == "example.loose"));
        while events.try_recv().is_ok() {}

        let reply = data
            .route(
                "extensions",
                "resetPinnedStateForAllUserExtensions",
                &Value::Array(vec![json!(true).into()]),
            )
            .unwrap();
        assert!(reply.is_none());
        let default_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(ext_dir.join("extensions.json")).unwrap()).unwrap();
        let demo = default_rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identifier"]["id"] == "example.demo")
            .unwrap();
        assert_eq!(demo["metadata"]["pinned"], true);
        let work_rows: serde_json::Value =
            serde_json::from_slice(&fs::read(work_dir.join("extensions.json")).unwrap()).unwrap();
        let demo = work_rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identifier"]["id"] == "example.demo")
            .unwrap();
        assert_eq!(demo["metadata"]["pinned"], true);
        let mut saw_metadata = false;
        while let Ok(event) = events.try_recv() {
            if event.name == "onDidUpdateExtensionMetadata" {
                saw_metadata = true;
            }
        }
        assert!(saw_metadata);

        let target_platform = native_vscode_host::service_data::host_target_platform();
        let yes = data
            .route(
                "extensions",
                "canInstall",
                &Value::Array(vec![json!({"identifier": {"id": "example.demo"}, "allTargetPlatforms": [target_platform]}).into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert_eq!(yes, true);
        let no = data
            .route(
                "extensions",
                "canInstall",
                &Value::Array(vec![json!({"identifier": {"id": "example.demo"}, "displayName": "Demo", "allTargetPlatforms": ["linux-x64"]}).into()]),
            )
            .unwrap()
            .unwrap()
            .json()
            .unwrap()
            .clone();
        assert!(
            no["value"].as_str().unwrap().contains("not available"),
            "{no}"
        );
    }

    #[test]
    fn failed_save_commit_preserves_previous_bytes() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &management::Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let resource = env.json().unwrap()["profiles"]["all"][0]["settingsResource"].clone();
        let path = fixture
            .0
            .join(".srv-data/rust-host/profiles/default/settings.json");
        fs::write(&path, b"previous state").unwrap();
        // Allow writes but deny replacement, forcing failure at the save commit.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        let result = data.route(
            "remoteFilesystem",
            "writeFile",
            &management::Value::Array(vec![
                resource.into(),
                management::Value::Buffer(b"replacement".to_vec()),
                json!({"create":true,"overwrite":true}).into(),
            ]),
        );
        assert!(
            result.is_err(),
            "save must fail if its atomic commit is denied"
        );
        assert_eq!(fs::read(&path).unwrap(), b"previous state");
        drop(held);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 5);
    }

    #[test]
    fn filesystem_serves_webview_resource_requests() {
        use management::Value;

        // Webview sub-resources arrive as path "/vscode-resource" with the real
        // path in the query, exactly as upstream normalizeResourcePath emits it.
        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let index = env.json().unwrap()["profiles"]["all"][0]["extensionsResource"]["path"]
            .as_str()
            .unwrap()
            .to_owned();
        let directory = index.strip_suffix("/extensions.json").unwrap();
        fs::write(
            fixture.0.join(".srv-data/rust-host/extensions/probe.txt"),
            b"resource-bytes\n",
        )
        .unwrap();
        let requested = format!("{directory}/probe.txt");
        let resource = json!({
            "$mid": 1,
            "scheme": "vscode-remote",
            "authority": "localhost:8015",
            "path": "/vscode-resource",
            "query": json!({"requestResourcePath": requested}).to_string(),
            "fragment": "",
        });
        let read = |resource: serde_json::Value| {
            data.route(
                "remoteFilesystem",
                "readFile",
                &Value::Array(vec![resource.into(), Value::Undefined]),
            )
        };
        match read(resource).unwrap().unwrap() {
            Value::Buffer(bytes) => assert_eq!(bytes, b"resource-bytes\n"),
            other => panic!("expected buffer, got {other:?}"),
        }
        let denied = json!({
            "$mid": 1,
            "scheme": "vscode-remote",
            "authority": "localhost:8015",
            "path": "/vscode-resource",
            "query": json!({"requestResourcePath": "/d:/elsewhere/probe.txt"}).to_string(),
            "fragment": "",
        });
        assert_eq!(
            read(denied).map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
        );
    }

    #[test]
    fn filesystem_watch_reports_changes_until_unwatched() {
        use management::Value;
        use std::time::{Duration, Instant};

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let index = env.json().unwrap()["profiles"]["all"][0]["extensionsResource"]["path"]
            .as_str()
            .unwrap()
            .to_owned();
        let directory = index.strip_suffix("/extensions.json").unwrap().to_owned();
        let resource = json!({
            "$mid": 1,
            "scheme": "vscode-remote",
            "authority": "localhost:8015",
            "path": directory,
            "query": "",
            "fragment": "",
        });
        let call = |method: &str, args: Vec<Value>| {
            data.route("remoteFilesystem", method, &Value::Array(args))
                .map(|_| ())
        };
        let mut events = data.events();
        call(
            "watch",
            vec![
                json!("session").into(),
                json!("request").into(),
                resource.into(),
                json!({"recursive": false, "excludes": []}).into(),
            ],
        )
        .unwrap();
        // The watch thread arms ReadDirectoryChangesW asynchronously, so keep
        // rewriting the probe until the notification lands.
        let probe = fixture.0.join(".srv-data/rust-host/extensions/probe.txt");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut found = false;
        let mut attempt = 0u32;
        while Instant::now() < deadline && !found {
            attempt += 1;
            fs::write(
                &probe,
                format!(
                    "watch {attempt}
"
                ),
            )
            .unwrap();
            match events.try_recv() {
                Ok(event) => {
                    assert_eq!(event.channel, "remoteFilesystem");
                    assert_eq!(event.name, "fileChange");
                    let changes = event.body.json().unwrap().clone();
                    for change in changes.as_array().unwrap() {
                        let kind = change["type"].as_u64().unwrap_or(9);
                        assert!(kind <= 1, "unexpected change kind {kind}");
                        assert!(change["resource"]["path"]
                            .as_str()
                            .unwrap()
                            .ends_with("/extensions/probe.txt"));
                        found = true;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("watch event stream failed: {error}"),
            }
        }
        assert!(found, "no file change reported for a watched directory");
        call(
            "unwatch",
            vec![json!("session").into(), json!("request").into()],
        )
        .unwrap();
    }

    #[test]
    fn load_rejects_redirected_storage_ancestor() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let junction = fixture.0.join(".srv-data");
        let windows_path = |p: &std::path::Path| {
            p.to_string_lossy()
                .replace('/', &char::from(92).to_string())
        };
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(windows_path(&junction))
            .arg(windows_path(&outside.0))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let result = fixture.load();
        fs::remove_dir(&junction).unwrap();
        assert!(result.is_err(), "storage setup must not follow a junction");
        assert!(!outside.0.join("rust-host").exists());
    }

    #[test]
    fn profiles_created_over_the_channel_survive_a_reload() {
        use management::Value;
        use serde_json::json;
        use std::io::ErrorKind;

        fn call(
            data: &service_data::Data,
            method: &str,
            args: Vec<Value>,
        ) -> std::io::Result<Option<Value>> {
            data.route("userDataProfiles", method, &Value::Array(args))
        }

        let fixture = Fixture::new();
        let data = fixture.load().unwrap();
        let mut events = data.events();
        let created = call(
            &data,
            "createNamedProfile",
            vec![json!("Work").into(), Value::Undefined, Value::Undefined],
        )
        .unwrap()
        .unwrap();
        let created = created.json().unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(created["name"], "Work");
        assert_eq!(created["isDefault"], false);
        let root = fixture.0.join(".srv-data/rust-host");
        assert!(root.join(format!("profiles/{id}/settings.json")).is_file());
        // The remote profile client asks once per consumer; a repeat must not fail.
        let again = call(
            &data,
            "createProfile",
            vec![
                json!(id).into(),
                json!("Work").into(),
                Value::Undefined,
                Value::Undefined,
            ],
        )
        .unwrap()
        .unwrap();
        assert_eq!(again.json().unwrap()["id"], id.as_str());
        let change = events.try_recv().unwrap();
        assert_eq!(change.channel, "userDataProfiles");
        assert_eq!(change.name, "onDidChangeProfiles");
        assert_eq!(
            change.body.json().unwrap()["all"].as_array().unwrap().len(),
            2
        );
        // Bad names, unknown profiles and unknown methods fail without touching disk.
        for (method, args, kind) in [
            (
                "createNamedProfile",
                vec![json!("   ").into()],
                ErrorKind::InvalidInput,
            ),
            (
                "removeProfile",
                vec![json!({"id":"missing"}).into()],
                ErrorKind::NotFound,
            ),
            (
                "updateProfile",
                vec![json!({"id":"missing"}).into(), json!({"name":"X"}).into()],
                ErrorKind::NotFound,
            ),
            ("nope", vec![], ErrorKind::Unsupported),
        ] {
            assert_eq!(
                call(&data, method, args).unwrap_err().kind(),
                kind,
                "{method}"
            );
        }
        call(
            &data,
            "updateProfile",
            vec![json!({"id":id}).into(), json!({"name":"Work 2"}).into()],
        )
        .unwrap();
        drop(data);
        // A restart reads the same list back from profiles/profiles.json.
        let data = fixture.load().unwrap();
        let env = data
            .route(
                "remoteextensionsenvironment",
                "getEnvironmentData",
                &Value::Undefined,
            )
            .unwrap()
            .unwrap();
        let all = env.json().unwrap()["profiles"]["all"].clone();
        assert_eq!(all.as_array().unwrap().len(), 2);
        assert_eq!(all[0]["id"], "__default__");
        assert_eq!(all[1]["name"], "Work 2");
        assert!(all[1]["location"]["path"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/profiles/{id}")));
        assert!(all[0]["extensionsResource"]["path"]
            .as_str()
            .unwrap()
            .ends_with("/extensions/extensions.json"));
        let removed = call(&data, "removeProfile", vec![json!({"id":id}).into()]).unwrap();
        assert!(removed.is_none());
        assert!(!root.join(format!("profiles/{id}")).exists());

        let store = root.join("profiles/profiles.json");
        fs::write(&store, b"{broken").unwrap();
        assert_eq!(
            call(&data, "createNamedProfile", vec![json!("Broken").into()])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(fs::read(store).unwrap(), b"{broken");
    }
}

/// Install Prettier through the official CLI when the extension index is empty.
/// A fresh CI runner has no marketplace extensions yet, so a build without an
/// extension gallery (the OSS self-build) reports false and the test skips.
fn ensure_prettier(vendor: &std::path::Path) -> bool {
    let state = vendor.parent().unwrap().join(".srv-data/rust-host");
    let extensions = state.join("extensions");
    let indexed = std::fs::read_to_string(extensions.join("extensions.json"))
        .map(|index| index.contains("esbenp.prettier-vscode"))
        .unwrap_or(false);
    if indexed {
        return true;
    }
    // The CLI stops when the watch sender is gone, so keep it alive for the call.
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let installed = extension_cli::run(
        vendor,
        &state,
        &extensions,
        "install",
        "esbenp.prettier-vscode",
        None,
        false,
        stopped,
    );
    if let Err(ref error) = installed {
        eprintln!("SKIP: cannot install Prettier without an extension gallery: {error}");
    }
    installed.is_ok()
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn exposes_real_prettier_manifest_and_consistent_remote_locations() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    if !ensure_prettier(&vendor) {
        return;
    }
    let data = service_data::Data::load(&vendor, "localhost:8015").unwrap();
    let env = data
        .route(
            "remoteextensionsenvironment",
            "getEnvironmentData",
            &management::Value::Undefined,
        )
        .unwrap()
        .unwrap();
    let env = env.json().unwrap();
    assert_eq!(env["os"], 1);
    assert_eq!(
        env["profiles"]["all"][0]["location"]["authority"],
        "localhost:8015"
    );
    let scan = data
        .route(
            "remoteExtensionsScanner",
            "scanExtensions",
            &management::Value::Undefined,
        )
        .unwrap()
        .unwrap();
    let scan = scan.json().unwrap();
    let prettier = scan
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["identifier"]["value"] == "esbenp.prettier-vscode")
        .expect("install Prettier into the official extension index first");
    assert_eq!(prettier["main"], "./dist/extension.js");
    assert!(prettier["extensionLocation"]["path"]
        .as_str()
        .unwrap()
        .contains("/extensions/esbenp.prettier-vscode-"));
    let manifest = data
        .route(
            "extensions",
            "getExtensionsControlManifest",
            &management::Value::Undefined,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        manifest.json().unwrap(),
        &serde_json::json!({"malicious":[],"deprecated":{},"search":[]})
    );
    assert!(data
        .route(
            "remoteextensionsenvironment",
            "scanExtensions",
            &management::Value::Undefined,
        )
        .is_err());
    assert!(data
        .route("unknown", "install", &management::Value::Undefined)
        .is_err());
}

#[tokio::test]
async fn storage_roundtrip_rejects_bad_requests_without_losing_connection() {
    use futures_util::{SinkExt, StreamExt};
    use management::Value;
    use serde_json::json;
    use tokio_tungstenite::{
        tungstenite::{protocol::Role, Message},
        WebSocketStream,
    };
    fn varint(out: &mut Vec<u8>, mut n: usize) {
        while n >= 128 {
            out.push((n as u8 & 127) | 128);
            n >>= 7;
        }
        out.push(n as u8);
    }
    fn encode(out: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Undefined => out.push(0),
            Value::Buffer(bytes) => {
                out.push(3);
                varint(out, bytes.len());
                out.extend(bytes);
            }
            Value::Array(values) => {
                out.push(4);
                varint(out, values.len());
                for v in values {
                    encode(out, v);
                }
            }
            Value::Json(value) => {
                let bytes = serde_json::to_vec(value).unwrap();
                out.push(5);
                varint(out, bytes.len());
                out.extend(bytes);
            }
        }
    }
    async fn call(
        client: &mut WebSocketStream<tokio::io::DuplexStream>,
        id: &mut u8,
        method: &str,
        args: Vec<u8>,
    ) -> Vec<u8> {
        *id += 1;
        let mut payload = vec![4, 4, 6, 100, 6, *id, 1, 16];
        payload.extend(b"remoteFilesystem");
        payload.push(1);
        varint(&mut payload, method.len());
        payload.extend(method.as_bytes());
        payload.extend(args);
        let wire = eh_frame::encode(eh_frame::Frame {
            kind: 1,
            id: u32::from(*id),
            ack: 1,
            payload: &payload,
        })
        .unwrap();
        client.send(Message::Binary(wire.into())).await.unwrap();
        let ack = client.next().await.unwrap().unwrap().into_data();
        assert_eq!(eh_frame::decode(&ack).unwrap().unwrap().0.kind, 3);
        let reply = client.next().await.unwrap().unwrap().into_data();
        eh_frame::decode(&reply)
            .unwrap()
            .unwrap()
            .0
            .payload
            .to_vec()
    }
    let args = |values: Vec<Value>| {
        let mut out = Vec::new();
        encode(&mut out, &Value::Array(values));
        out
    };
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let temp = Cleanup(
        std::path::PathBuf::from(
            std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()),
        )
        .join(format!(
            "rust-storage-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )),
    );
    let vendor = temp.0.join("vendor");
    std::fs::create_dir_all(vendor.join("extensions/prettier-vscode/extension")).unwrap();
    std::fs::write(
        vendor.join("extensions/prettier-vscode/extension/package.json"),
        br#"{"name":"prettier-vscode","publisher":"esbenp"}"#,
    )
    .unwrap();
    let data = service_data::Data::load(&vendor, "localhost:8015").unwrap();
    let env = data
        .route(
            "remoteextensionsenvironment",
            "getEnvironmentData",
            &Value::Undefined,
        )
        .unwrap()
        .unwrap();
    let mut resource = env.json().unwrap()["profiles"]["all"][0]["settingsResource"].clone();
    let dir = env.json().unwrap()["workspaceStorageHome"].clone();
    let app = env.json().unwrap()["appRoot"].clone();
    let (client, server) = tokio::io::duplex(16384);
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let task = tokio::spawn(management::serve(server, move |channel, method, args| {
        data.route(channel, method, args)
    }));
    tokio::time::timeout(std::time::Duration::from_secs(5),async {
        client.next().await.unwrap().unwrap(); client.next().await.unwrap().unwrap();
        let mut id=0;
        let content=b"{\"editor.fontSize\":17}\0\xff".to_vec();
        let options=json!({"create":true,"overwrite":true,"atomic":false,"unlock":false});
        let reply=call(&mut client,&mut id,"writeFile",args(vec![resource.clone().into(),Value::Buffer(content.clone()),options.clone().into()])).await;
        assert_eq!(reply[3],201);
        let reply=call(&mut client,&mut id,"readFile",args(vec![resource.clone().into(),Value::Undefined])).await;
        assert_eq!(reply[3],201); assert_eq!(reply[7],3); assert_eq!(&reply[9..],content);
        let reply=call(&mut client,&mut id,"stat",args(vec![resource.clone().into()])).await;
        assert_eq!(reply[3],201); assert!(String::from_utf8_lossy(&reply).contains(&format!("\"size\":{}", content.len())));
        let reply=call(&mut client,&mut id,"writeFile",args(vec![resource.clone().into(),Value::Buffer(vec![]),json!({"create":true,"overwrite":false}).into()])).await;
        assert_eq!(reply[3],202); assert!(String::from_utf8_lossy(&reply).contains("EntryExists (FileSystemError)"));
        let mut renamed=resource.clone(); renamed["path"]=json!(format!("{}.backup",resource["path"].as_str().unwrap()));
        assert_eq!(call(&mut client,&mut id,"rename",args(vec![resource.clone().into(),renamed.clone().into(),json!({"overwrite":true}).into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"readFile",args(vec![resource.clone().into(),Value::Undefined])).await[3],202);
        assert_eq!(call(&mut client,&mut id,"writeFile",args(vec![renamed.clone().into(),Value::Buffer(b"atomic".to_vec()),json!({"create":true,"overwrite":true,"atomic":{"postfix":".vsctmp"},"unlock":false}).into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"writeFile",args(vec![renamed.clone().into(),Value::Buffer(b"!".to_vec()),json!({"create":false,"overwrite":false,"append":true}).into()])).await[3],201);
        let reply=call(&mut client,&mut id,"readFile",args(vec![renamed.clone().into(),Value::Undefined])).await;
        assert_eq!(&reply[9..],b"atomic!");
        let mut moved=resource.clone(); moved["path"]=json!(format!("{}.moved",resource["path"].as_str().unwrap()));
        assert_eq!(call(&mut client,&mut id,"renameFileAtomic",args(vec![renamed.clone().into(),moved.clone().into(),json!({"overwrite":true}).into()])).await[3],201);
        let mut copied=resource.clone(); copied["path"]=json!(format!("{}.copy",resource["path"].as_str().unwrap()));
        assert_eq!(call(&mut client,&mut id,"copy",args(vec![moved.clone().into(),copied.clone().into(),json!({"overwrite":true}).into()])).await[3],201);
        let reply=call(&mut client,&mut id,"readFile",args(vec![copied.clone().into(),Value::Undefined])).await;
        assert_eq!(&reply[9..],b"atomic!");
        assert_eq!(call(&mut client,&mut id,"delete",args(vec![copied.into(),json!({"recursive":false,"atomic":{"postfix":".vscdtmp"},"useTrash":false}).into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"readFile",args(vec![moved.clone().into(),Value::Undefined])).await[3],201);
        resource["path"]=json!(format!("{}/nested",dir["path"].as_str().unwrap()));
        assert_eq!(call(&mut client,&mut id,"mkdir",args(vec![resource.clone().into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"readdir",args(vec![dir.clone().into()])).await[3],201);
        for (method,body) in [
            ("readFile",vec![4,2,5,255]),
            ("readFile",args(vec![json!({"scheme":"vscode-remote","authority":"localhost:8015","path":format!("{}/../../escape",dir["path"].as_str().unwrap())}).into(),Value::Undefined])),
            ("writeFile",args(vec![app.into(),Value::Buffer(vec![]),options.into()])),
            ("delete",args(vec![json!({"scheme":"vscode-remote","authority":"localhost:8015","path":format!("{}///",dir["path"].as_str().unwrap().strip_suffix("/workspaceStorage").unwrap())}).into(),json!({"recursive":true,"atomic":false,"useTrash":false}).into()])),
            ("open",args(vec![])),
        ] { assert_eq!(call(&mut client,&mut id,method,body).await[3],202); }
        let reply=call(&mut client,&mut id,"readFile",args(vec![moved.clone().into(),Value::Undefined])).await;
        assert_eq!(reply[3],201, "tail read reply: {}", String::from_utf8_lossy(&reply)); assert_eq!(&reply[9..],b"atomic!");
        let delete=json!({"recursive":true,"useTrash":false,"atomic":false});
        assert_eq!(call(&mut client,&mut id,"delete",args(vec![moved.into(),delete.clone().into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"delete",args(vec![resource.into(),delete.into()])).await[3],201);
        client.close(None).await.unwrap(); task.await.unwrap().unwrap();
    }).await.unwrap();
}
