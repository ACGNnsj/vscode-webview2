use super::*;
use super::{dialogs::*, filesystem::*, registration::*, webview::*};

// The system temp directory can be unwritable under a sandbox, so fall back
// to a scratch directory inside the build tree.
pub(super) fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(name);
    match fs::create_dir(&dir) {
        Ok(()) => dir,
        Err(_) => {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/tmp")
                .join(name);
            fs::create_dir_all(&dir).expect("scratch directory");
            dir
        }
    }
}

#[test]
fn wsl_open_requests_map_onto_the_open_folder_payload() {
    let seen = std::sync::Mutex::new(None);
    NativeIo::open_wsl_message(
        &|request, options| {
            assert!(request.is_empty());
            *seen.lock().unwrap() = Some(options);
        },
        serde_json::json!({"distro": "Ubuntu-26.04", "folder": "/home/me/app"}),
    )
    .unwrap();
    let options = seen.into_inner().unwrap().unwrap();
    assert_eq!(options["wslDistro"], "Ubuntu-26.04");
    assert_eq!(options["wslFolder"], "/home/me/app");
}

#[test]
fn set_roots_rejects_empty_and_out_of_bounds() {
    let root = scratch_root(&format!("native-roots-{}", rand::random::<u64>()));
    let io = NativeIo::new(&root, "http://localhost:12345/").unwrap();
    let many: Vec<PathBuf> = (0..33).map(|index| root.join(index.to_string())).collect();
    assert!(io.set_roots(&many).is_err());
    // A valid list swaps in and keeps serving the first root.
    io.set_roots(std::slice::from_ref(&root)).unwrap();
    assert_eq!(
        io.read("missing.txt", 16).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    // Removing every folder clears the jail instead of keeping it stale.
    io.set_roots(&[]).unwrap();
    assert!(io.read("missing.txt", 16).is_err());
    drop(io);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn root_updates_stay_within_allowed_roots() {
    let base = scratch_root(&format!("native-allowed-{}", rand::random::<u64>()));
    let allowed = base.join("allowed");
    let other = base.join("other");
    fs::create_dir(&allowed).unwrap();
    fs::create_dir(&other).unwrap();
    let io = NativeIo::with_roots([allowed.clone()], "http://localhost:12345/").unwrap();
    io.set_roots(&[allowed]).unwrap();
    // The page cannot point the jail somewhere it was not given.
    let error = io.set_roots(std::slice::from_ref(&other)).unwrap_err();
    assert_eq!(error.to_string(), "workspace root is not authorized");
    // A folder the user picked is authorized explicitly.
    io.allow_roots(std::slice::from_ref(&other)).unwrap();
    io.set_roots(&[other]).unwrap();
    drop(io);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn windows_keep_separate_roots() {
    let base = scratch_root(&format!("native-windows-{}", rand::random::<u64>()));
    let (first, second) = (base.join("first"), base.join("second"));
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(first.join("a.txt"), b"first").unwrap();
    fs::write(second.join("b.txt"), b"second").unwrap();
    // One process service, two windows, each with its own jail.
    let backend = NativeIo::with_roots([], "http://localhost:12345/").unwrap();
    let one = backend.window([first]).unwrap();
    let two = backend.window([second]).unwrap();
    assert_eq!(
        one.read("a.txt", 16).unwrap().as_deref(),
        Some(&b"first"[..])
    );
    // The other window's folder is outside this window's jail.
    assert!(one.read("../second/b.txt", 16).is_err());
    assert_eq!(
        two.read("b.txt", 16).unwrap().as_deref(),
        Some(&b"second"[..])
    );
    drop((one, two, backend));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn strips_the_extended_length_prefix_for_explorer() {
    assert_eq!(
        explorer_path(Path::new(r"\\?\D:\work app\a.txt")),
        PathBuf::from(r"D:\work app\a.txt")
    );
    assert_eq!(
        explorer_path(Path::new(r"\\?\UNC\server\share\a.txt")),
        PathBuf::from(r"\\server\share\a.txt")
    );
    assert_eq!(
        explorer_path(Path::new(r"D:\plain.txt")),
        PathBuf::from(r"D:\plain.txt")
    );
}

#[test]
fn registers_only_exact_regular_files() -> io::Result<()> {
    let root = scratch_root(&format!("native-grant-{}", rand::random::<u64>()));
    let external = root.with_extension("external");
    let result = (|| {
        fs::create_dir(&external)?;
        let selected = external.join("selected.txt");
        fs::write(&selected, b"selected")?;
        fs::create_dir(external.join("directory"))?;
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let resource = io.register_external_file(&selected, "localhost:12345")?;
        assert_eq!(resource["scheme"], "vscode-remote");
        assert_eq!(resource["authority"], "localhost:12345");
        assert!(resource["path"]
            .as_str()
            .unwrap()
            .ends_with("/selected.txt"));
        assert_eq!(io.external.lock().unwrap().len(), 1);
        io.register_external_file(&selected, "localhost:12345")?;
        assert_eq!(io.external.lock().unwrap().len(), 1, "duplicate grant");
        assert!(io
            .register_external_file(&external, "localhost:12345")
            .is_err());
        assert!(io
            .register_external_file(&external.join("directory"), "localhost:12345")
            .is_err());
        assert!(io
            .register_external_file(&external.join("missing.txt"), "localhost:12345")
            .is_err());
        assert_eq!(io.external.lock().unwrap().len(), 1);
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(&root).and_then(|_| fs::remove_dir_all(&external));
    result.and(cleanup)
}

#[test]
fn keeps_literal_percent_sequences_in_shell_paths() {
    let path = NativeIo::local_path("/d:/work/report%20final.txt").expect("path");
    assert_eq!(path, Path::new("d:\\work\\report%20final.txt"));
    assert!(NativeIo::local_path("relative.txt").is_none());
}

#[test]
fn maps_page_filters_to_native_file_types() {
    let options = json!({"filters": [
        {"name": "All Files", "extensions": ["*"]},
        {"name": "Text", "extensions": [".txt", "md"]},
        {"name": "No Extension", "extensions": [""]}
    ]});
    let filters = dialog_filters(&options);
    let text = |pair: &(Vec<u16>, Vec<u16>)| String::from_utf16_lossy(&pair.1[..pair.1.len() - 1]);
    assert_eq!(filters.len(), 2);
    assert_eq!(text(&filters[0]), "*.*");
    assert_eq!(text(&filters[1]), "*.txt;*.md");
    assert!(dialog_filters(&json!({})).is_empty());
}

#[test]
fn grants_a_save_target_next_to_a_drive_root() -> io::Result<()> {
    let root = scratch_root(&format!("native-drive-root-{}", rand::random::<u64>()));
    let result = (|| {
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        // A target directly under the drive root has no parent directory of
        // its own, so the grant must lock the target instead of its parent.
        let target = Path::new("D:\\native-grant-probe.txt");
        if leaf_metadata(target).is_ok() {
            return Ok(());
        }
        let resource = io.register_external_target(target, "localhost:12345")?;
        assert!(resource["path"]
            .as_str()
            .unwrap()
            .ends_with("/native-grant-probe.txt"));
        assert_eq!(io.external.lock().unwrap().len(), 1);
        io.external.lock().unwrap().clear();
        Ok(())
    })();
    result.and(fs::remove_dir_all(&root))
}

#[test]
fn recognizes_only_picker_cancellation() {
    assert!(picker_cancelled(&windows::core::Error::new(
        windows::core::HRESULT(0x800704C7u32 as i32),
        "cancelled",
    )));
    assert!(!picker_cancelled(&windows::core::Error::new(
        windows::core::HRESULT(0x80004005u32 as i32),
        "failure",
    )));
}

#[test]
fn parses_object_and_string_web_message_envelopes() {
    for raw in [
        r#"{"kind":"native-io-open-files"}"#,
        r#""{\"kind\":\"native-io-open-files\"}""#,
    ] {
        assert_eq!(
            parse_web_message(raw).unwrap()["kind"],
            "native-io-open-files"
        );
    }
    assert!(parse_web_message("\"not json\"").is_none());
}

#[test]
fn separates_workspace_and_external_drops() -> io::Result<()> {
    let root = scratch_root(&format!("native-drop-{}", rand::random::<u64>()));
    let external = root.with_extension("external");
    let result = (|| {
        fs::create_dir(&external)?;
        let inside = root.join("inside.txt");
        let selected = external.join("selected.txt");
        fs::write(&inside, b"inside")?;
        fs::write(&selected, b"selected")?;
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let (path, resource) = io.drop_path(&inside, "localhost:12345")?;
        assert_eq!(path.as_deref(), Some("inside.txt"));
        assert!(resource.is_none());
        let (path, resource) = io.drop_path(&selected, "localhost:12345")?;
        assert!(path.is_none());
        assert!(resource.unwrap()["path"]
            .as_str()
            .unwrap()
            .ends_with("/selected.txt"));
        let (path, resource) = io.drop_path(&external, "localhost:12345")?;
        assert!(path.is_none() && resource.is_none());
        assert!(io
            .drop_path(&external.join("missing.txt"), "localhost:12345")
            .is_err());
        assert_eq!(io.external.lock().unwrap().len(), 1);
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(&root).and_then(|_| fs::remove_dir_all(&external));
    result.and(cleanup)
}

#[test]
fn external_url_whitelist() {
    for ok in [
        "https://example.com/x",
        "http://a.b",
        "mailto:a@b.com",
        "HTTPS://EXAMPLE.COM",
    ] {
        assert!(NativeIo::external_url_ok(ok), "{ok}");
    }
    for no in [
        "javascript:alert(1)",
        "data:text/html,x",
        "file:///C:/x",
        "vbscript:x",
        "https:example.com",
        "https://",
        "mailto:",
        " https://example.com",
        "https://exa mple.com",
        "",
    ] {
        assert!(!NativeIo::external_url_ok(no), "{no}");
    }
}

#[test]
fn reads_writes_and_bounds_workspace_protocol() -> io::Result<()> {
    let root = scratch_root(&format!("native-io-{}", rand::random::<u64>()));
    let result = (|| {
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let request = |origin: &str, channel: &str, metadata: Value, payload: Option<&[u8]>| {
            let metadata = serde_json::to_vec(&metadata).unwrap();
            let (ty, body) = match payload {
                Some(bytes) => (
                    "application/octet-stream",
                    [
                        (metadata.len() as u32).to_le_bytes().as_slice(),
                        &metadata,
                        bytes,
                    ]
                    .concat(),
                ),
                None => ("application/json", metadata),
            };
            io.protocol(
                Request::post(format!("/io/{channel}"))
                    .header("origin", origin)
                    .header("content-type", ty)
                    .body(body)
                    .unwrap(),
            )
        };
        let call = |value, bytes| request(&io.origin, &io.channel, value, bytes);
        let empty = call(json!({"op":"readdir","path":""}), None);
        assert_eq!(empty.body().as_ref(), b"[]");
        let write = |path, create, overwrite| json!({"op":"write","path":path,"create":create,"overwrite":overwrite});
        let bytes: &[u8] = &[0, 0xff, 0x80];
        for op in ["read", "stat"] {
            let missing = call(json!({"op":op,"path":"missing.txt"}), None);
            assert_eq!(missing.status(), StatusCode::OK);
            assert_eq!(
                missing
                    .headers()
                    .get("native-io-status")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "404"
            );
        }
        let missing_write = call(write("test.bin", false, true), Some(bytes));
        assert_eq!(missing_write.status(), StatusCode::OK);
        assert_eq!(
            missing_write
                .headers()
                .get("native-io-status")
                .unwrap()
                .to_str()
                .unwrap(),
            "404"
        );
        assert_eq!(
            call(write("test.bin", true, false), Some(bytes))
                .body()
                .as_ref(),
            b"true"
        );
        assert_eq!(
            call(write("test.bin", true, false), Some(bytes)).status(),
            StatusCode::CONFLICT
        );
        let read = || call(json!({"op":"read","path":"test.bin"}), None);
        assert_eq!(read().body().as_ref(), bytes);
        fs::write(root.join("large.bin"), vec![0; SMALL as usize + 1])?;
        let large = call(json!({"op":"read","path":"large.bin"}), None);
        assert_eq!(large.status(), StatusCode::NO_CONTENT);
        assert!(large.body().is_empty());
        assert_eq!(
            call(write("test.bin", false, true), Some(&[8]))
                .body()
                .as_ref(),
            b"false"
        );
        assert_eq!(read().body().as_ref(), &[8]);
        assert_eq!(
            call(json!({"op":"mkdir","path":"d"}), None).status(),
            StatusCode::OK
        );
        assert_eq!(
            call(
                json!({"op":"rename","path":"test.bin","to":"d/moved.bin","overwrite":false}),
                None
            )
            .status(),
            StatusCode::OK
        );
        assert!(root.join("d/moved.bin").is_file());
        assert_eq!(
            call(json!({"op":"delete","path":"d","recursive":true}), None).status(),
            StatusCode::OK
        );
        assert!(!root.join("d").exists());
        for path in [
            "../other",
            "/other",
            "C:/other",
            "a\\b",
            "test.bin:stream",
            "d/..",
            "aux.txt",
        ] {
            assert_eq!(
                call(write(path, true, true), Some(bytes)).status(),
                StatusCode::FORBIDDEN,
                "{path}"
            );
        }
        assert_eq!(
            request(
                "http://v--abc.localhost:12345",
                &io.channel,
                write("test.bin", true, true),
                Some(bytes)
            )
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(
                &io.origin,
                "wrong",
                write("test.bin", true, true),
                Some(bytes)
            )
            .status(),
            StatusCode::FORBIDDEN
        );
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(root);
    result.and(cleanup)
}

#[test]
fn chunks_at_transfer_boundaries_without_an_empty_terminator() -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let root = scratch_root(&format!("native-chunks-{}", rand::random::<u64>()));
    let result = (|| {
        for (name, size) in [
            ("under.bin", MAX_TRANSFER - 1),
            ("exact.bin", MAX_TRANSFER),
            ("over.bin", MAX_TRANSFER + 1),
            ("two.bin", 2 * MAX_TRANSFER),
        ] {
            let file = File::create(root.join(name))?;
            file.set_len(size)?;
            file.seek_write(b"first", 0)?;
            if size >= MAX_TRANSFER {
                file.seek_write(b"d", MAX_TRANSFER - 1)?;
            }
            file.seek_write(b"t", size - 1)?;
        }
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let mut under = io.read_session("under.bin")?;
        let only = under.read_chunk()?;
        assert_eq!(only.size, MAX_TRANSFER - 1);
        assert_eq!(only.bytes.len(), MAX_TRANSFER as usize - 1);
        assert!(only.done);
        let mut exact = io.read_session("exact.bin")?;
        let first = exact.read_chunk()?;
        assert_eq!(first.offset, 0);
        assert_eq!(first.size, MAX_TRANSFER);
        assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
        assert!(first.done);
        assert_eq!(&first.bytes[..5], b"first");
        assert_eq!(&first.bytes[MAX_TRANSFER as usize - 1..], b"t");
        let mut over = io.read_session("over.bin")?;
        let first = over.read_chunk()?;
        assert_eq!(first.offset, 0);
        assert_eq!(first.size, MAX_TRANSFER + 1);
        assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
        assert!(!first.done);
        assert_eq!(&first.bytes[MAX_TRANSFER as usize - 1..], b"d");
        let second = over.read_chunk()?;
        assert_eq!(second.offset, MAX_TRANSFER);
        assert_eq!(second.size, MAX_TRANSFER + 1);
        assert_eq!(second.bytes, b"t");
        assert!(second.done);
        let mut two = io.read_session("two.bin")?;
        let first = two.read_chunk()?;
        assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
        assert!(!first.done);
        let second = two.read_chunk()?;
        assert_eq!(second.offset, MAX_TRANSFER);
        assert_eq!(second.size, 2 * MAX_TRANSFER);
        assert_eq!(second.bytes.len(), MAX_TRANSFER as usize);
        assert!(second.done);
        assert_eq!(&second.bytes[MAX_TRANSFER as usize - 1..], b"t");
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(root);
    result.and(cleanup)
}

#[test]
fn enforces_the_logical_read_limit_before_allocating() -> io::Result<()> {
    let root = scratch_root(&format!("native-limit-{}", rand::random::<u64>()));
    let result = (|| {
        for (name, size) in [("max.bin", MAX_READ), ("too-large.bin", MAX_READ + 1)] {
            File::create(root.join(name))?.set_len(size)?;
        }
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let mut session = io.read_session("max.bin")?;
        let first = session.read_chunk()?;
        assert_eq!(first.size, MAX_READ);
        assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
        assert!(!first.done);
        let error = match io.read_session("too-large.bin") {
            Err(error) => error,
            Ok(_) => panic!("read above MAX_READ unexpectedly opened"),
        };
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(root);
    result.and(cleanup)
}

#[test]
fn acknowledges_only_the_expected_offset_and_cancels_a_waiter() {
    let control = ReadControl::default();
    control.delivered(Some(MAX_TRANSFER));
    assert!(!control.acknowledge(MAX_TRANSFER - 1));
    assert!(control.acknowledge(MAX_TRANSFER));
    assert!(!control.acknowledge(MAX_TRANSFER));
    assert!(control.wait_for_next());

    let waiting = Arc::new(ReadControl::default());
    waiting.delivered(Some(MAX_TRANSFER));
    let cancelled = waiting.clone();
    let thread = thread::spawn(move || cancelled.wait_for_next());
    waiting.cancel();
    assert!(!thread.join().unwrap());
}

#[test]
fn queues_the_seventeenth_transfer_until_a_permit_is_released() {
    let limiter = Limiter::new(16);
    let mut permits: Vec<_> = (0..16).map(|_| limiter.acquire()).collect();
    let queued = limiter.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        started_tx.send(()).unwrap();
        let _permit = queued.acquire();
        acquired_tx.send(()).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(acquired_rx.try_recv().is_err());
    drop(permits.pop());
    acquired_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn keeps_the_existing_transfer_body_limit() {
    let metadata = serde_json::to_vec(&json!({"op":"write","path":"large.bin"})).unwrap();
    let mut body = Vec::with_capacity(MAX_PROTOCOL_BODY + 1);
    body.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    body.extend_from_slice(&metadata);
    body.resize(4 + metadata.len() + MAX_TRANSFER as usize, 0);
    assert!(split_body(&body, true).is_some());
    body.push(0);
    assert!(split_body(&body, true).is_none());
}

#[test]
fn missing_ack_times_out_and_releases_the_permit() {
    let control = Arc::new(ReadControl::default());
    control.delivered(Some(MAX_TRANSFER));
    let limiter = Limiter::new(1);
    let permit = limiter.acquire();
    let queued = limiter.clone();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let queued_worker = thread::spawn(move || {
        let _permit = queued.acquire();
        acquired_tx.send(()).unwrap();
    });
    let waiting = control.clone();
    let worker = thread::spawn(move || {
        let _permit = permit;
        waiting.wait_for_next_timeout(std::time::Duration::from_millis(20))
    });

    assert!(!worker.join().unwrap());
    assert!(control.is_cancelled());
    acquired_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    queued_worker.join().unwrap();
}

#[test]
fn dropping_an_undelivered_chunk_cancels_the_waiter_and_releases_the_permit() {
    let control = Arc::new(ReadControl::default());
    control.delivered(Some(MAX_TRANSFER));
    let waiting = control.clone();
    let waiter = thread::spawn(move || waiting.wait_for_next());

    let limiter = Limiter::new(1);
    let permit = Arc::new(limiter.acquire());
    let queued = limiter.clone();
    let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
    let queued_worker = thread::spawn(move || {
        let _permit = queued.acquire();
        acquired_tx.send(()).unwrap();
    });
    let read = LargeRead {
        id: "read".to_owned(),
        result: Ok(vec![0]),
        offset: 0,
        size: MAX_TRANSFER + 1,
        done: false,
        _permit: permit,
        cancel_on_drop: Some(control),
    };
    assert!(acquired_rx.try_recv().is_err());

    drop(read);

    assert!(!waiter.join().unwrap());
    acquired_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    queued_worker.join().unwrap();
}

#[test]
fn accepts_only_local_remote_uris() -> io::Result<()> {
    let root = scratch_root(&format!("native-uri-{}", rand::random::<u64>()));
    let io = NativeIo::new(&root, "http://localhost:12345/")?;
    let path = io
        .drop_uri_path(
            "vscode-remote://localhost:12345/d%3A/workspace/a.txt",
            "localhost:12345",
        )
        .expect("local remote uri");
    assert_eq!(
        path.to_string_lossy().replace(char::from(92), "/"),
        "d:/workspace/a.txt"
    );
    assert!(io
        .drop_uri_path("file:///C:/a.txt", "localhost:12345")
        .is_err());
    assert!(io
        .drop_uri_path("vscode-remote://other:1/d%3A/a.txt", "localhost:12345")
        .is_err());
    assert!(io
        .drop_uri_path(
            "vscode-remote://localhost:12345/d%3A/workspace/../a.txt",
            "localhost:12345"
        )
        .is_err());
    Ok(())
}

#[test]
fn strip_verbatim_prefix_handles_dos_unc_and_plain_paths() {
    assert_eq!(
        filesystem::strip_verbatim_prefix(Path::new(r"\\?\C:\Users\demo\file.txt")),
        OsString::from(r"C:\Users\demo\file.txt")
    );
    assert_eq!(
        filesystem::strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.txt")),
        OsString::from(r"\\server\share\file.txt")
    );
    assert_eq!(
        filesystem::strip_verbatim_prefix(Path::new(r"C:\plain\path.txt")),
        OsString::from(r"C:\plain\path.txt")
    );
}

#[test]
fn trash_locked_rejects_non_empty_dir_without_recursive() -> io::Result<()> {
    let root = scratch_root(&format!("native-trash-{}", rand::random::<u64>()));
    let dir = root.join("folder");
    fs::create_dir(&dir)?;
    fs::write(dir.join("child.txt"), b"hi")?;
    let err = filesystem::trash_locked(&dir, false).expect_err("non-empty dir must fail");
    assert_eq!(err.kind(), io::ErrorKind::DirectoryNotEmpty);
    Ok(())
}

#[test]
fn trash_locked_returns_not_found_for_missing_path() {
    let root = scratch_root(&format!("native-trash-missing-{}", rand::random::<u64>()));
    let missing = root.join("does-not-exist.txt");
    let err = filesystem::trash_locked(&missing, true).expect_err("missing path must fail");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn open_wsl_and_ssh_messages_allow_empty_folder_for_connect_only() {
    let captured = std::sync::Mutex::new(Vec::new());
    let sink = |id: String, payload: Value| {
        captured.lock().unwrap().push((id, payload));
    };
    NativeIo::open_wsl_message(&sink, json!({"distro": "Ubuntu-24.04", "folder": ""})).unwrap();
    NativeIo::open_ssh_message(&sink, json!({"host": "devbox", "folder": ""})).unwrap();
    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1["wslDistro"], "Ubuntu-24.04");
    assert_eq!(calls[0].1["wslFolder"], "");
    assert_eq!(calls[1].1["sshHost"], "devbox");
    assert_eq!(calls[1].1["sshFolder"], "");
}

#[test]
fn shared_protocol_pool_caps_worker_threads_across_windows() -> io::Result<()> {
    let base = scratch_root(&format!("native-pool-{}", rand::random::<u64>()));
    let result = (|| {
        let backend = NativeIo::with_roots([], "http://localhost:12345/")?;
        let window_count = 4usize;
        let tasks_per_window = 16usize;
        let mut windows = Vec::with_capacity(window_count);
        for index in 0..window_count {
            let root = base.join(format!("win-{index}"));
            fs::create_dir_all(&root)?;
            fs::write(root.join("own.txt"), format!("window-{index}"))?;
            windows.push(backend.window([root])?);
        }

        let threads = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let total = window_count * tasks_per_window;
        for (win_index, io) in windows.iter().enumerate() {
            let other_index = (win_index + 1) % window_count;
            for _ in 0..tasks_per_window {
                let io = io.clone();
                let threads = threads.clone();
                let done_tx = done_tx.clone();
                protocol_pool().spawn(move || {
                    threads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(thread::current().id());
                    let call = |metadata: Value| {
                        let body = serde_json::to_vec(&metadata).unwrap();
                        io.protocol(
                            Request::post(format!("/io/{}", io.channel))
                                .header("origin", &io.origin)
                                .header("content-type", "application/json")
                                .body(body)
                                .unwrap(),
                        )
                    };
                    let ok = call(json!({"op":"read","path":"own.txt"}));
                    let denied = call(json!({
                        "op": "read",
                        "path": format!("../win-{other_index}/own.txt")
                    }));
                    done_tx
                        .send((
                            ok.status(),
                            ok.body().as_ref().to_vec(),
                            win_index,
                            denied.status(),
                        ))
                        .unwrap();
                });
            }
        }
        drop(done_tx);

        for _ in 0..total {
            let (ok_status, body, win_index, denied_status) = done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("protocol pool task timed out");
            assert_eq!(ok_status, StatusCode::OK);
            assert_eq!(body, format!("window-{win_index}").into_bytes());
            assert_eq!(denied_status, StatusCode::FORBIDDEN);
        }

        let unique = threads.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(unique >= 1);
        assert!(
            unique <= PROTOCOL_POOL_WORKERS,
            "expected at most {PROTOCOL_POOL_WORKERS} worker threads, got {unique}"
        );
        Ok(())
    })();
    drop(fs::remove_dir_all(&base));
    result
}

#[test]
fn large_read_pool_is_bounded_and_does_not_starve_protocol_pool() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let read_threads = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let (read_done_tx, read_done_rx) = std::sync::mpsc::channel();

    for _ in 0..LARGE_READ_POOL_WORKERS {
        let entered_tx = entered_tx.clone();
        let release_rx = release_rx.clone();
        let read_threads = read_threads.clone();
        let read_done_tx = read_done_tx.clone();
        large_read_pool().spawn(move || {
            read_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(thread::current().id());
            entered_tx.send(()).unwrap();
            let _ = release_rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
            read_done_tx.send(()).unwrap();
        });
    }
    drop(entered_tx);

    for _ in 0..LARGE_READ_POOL_WORKERS {
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("large read workers did not start");
    }

    // With every large-read slot occupied, protocol tasks must still complete.
    let (proto_done_tx, proto_done_rx) = std::sync::mpsc::channel();
    for _ in 0..PROTOCOL_POOL_WORKERS {
        let proto_done_tx = proto_done_tx.clone();
        protocol_pool().spawn(move || {
            proto_done_tx.send(()).unwrap();
        });
    }
    drop(proto_done_tx);
    for _ in 0..PROTOCOL_POOL_WORKERS {
        proto_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("protocol pool was starved by blocked large reads");
    }

    // Release the blockers and queue extra large reads to verify thread reuse.
    for _ in 0..LARGE_READ_POOL_WORKERS {
        release_tx.send(()).unwrap();
    }
    drop(release_tx);
    let extra = LARGE_READ_POOL_WORKERS * 4;
    for _ in 0..extra {
        let read_threads = read_threads.clone();
        let read_done_tx = read_done_tx.clone();
        large_read_pool().spawn(move || {
            read_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(thread::current().id());
            read_done_tx.send(()).unwrap();
        });
    }
    drop(read_done_tx);
    for _ in 0..(LARGE_READ_POOL_WORKERS + extra) {
        read_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("large read pool task timed out");
    }

    let unique = read_threads.lock().unwrap_or_else(|e| e.into_inner()).len();
    assert!(unique >= 1);
    assert!(
        unique <= LARGE_READ_POOL_WORKERS,
        "expected at most {LARGE_READ_POOL_WORKERS} large-read threads, got {unique}"
    );
}
