#![cfg(windows)]
#[path = "../src/eh_frame.rs"]
mod eh_frame;
#[path = "../src/management.rs"]
mod management;
#[path = "../src/native_io.rs"]
mod native_io;
#[path = "../src/service_data.rs"]
mod service_data;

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
}

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn exposes_real_prettier_manifest_and_consistent_remote_locations() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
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
    assert_eq!(scan[0]["identifier"]["value"], "esbenp.prettier-vscode");
    assert_eq!(scan[0]["main"], "./dist/extension.js");
    assert!(scan[0]["extensionLocation"]["path"]
        .as_str()
        .unwrap()
        .ends_with("/prettier-vscode/extension"));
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
        let reply=call(&mut client,&mut id,"readFile",args(vec![renamed.clone().into(),Value::Undefined])).await;
        assert_eq!(reply[3],201); assert_eq!(&reply[9..],content);
        let delete=json!({"recursive":true,"useTrash":false,"atomic":false});
        assert_eq!(call(&mut client,&mut id,"delete",args(vec![renamed.into(),delete.clone().into()])).await[3],201);
        assert_eq!(call(&mut client,&mut id,"delete",args(vec![resource.into(),delete.into()])).await[3],201);
        client.close(None).await.unwrap(); task.await.unwrap().unwrap();
    }).await.unwrap();
}
