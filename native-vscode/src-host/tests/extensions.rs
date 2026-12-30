#![cfg(windows)]
#![allow(dead_code)] // host modules are included by path; this target exercises only part of them
#[path = "../src/conpty.rs"]
mod conpty;
#[path = "../src/data_root.rs"]
mod data_root;
#[path = "../src/docker.rs"]
mod docker;
#[path = "../src/extensions.rs"]
mod extensions;
#[path = "../src/host_log.rs"]
mod host_log;
#[path = "../src/native_io.rs"]
mod native_io;
use native_vscode_host::{jump_list, workspace_state};
#[path = "../src/remote_proxy.rs"]
mod remote_proxy;
#[path = "../src/remote_server.rs"]
mod remote_server;
#[path = "../src/ssh.rs"]
mod ssh;
#[path = "../src/uninstall_metadata.rs"]
mod uninstall_metadata;
#[path = "../src/update.rs"]
mod update;
#[path = "../src/wsl.rs"]
mod wsl;

use extensions::Extensions;
use serde_json::{json, Value};
use std::{fs, path::PathBuf};

fn scratch(prefix: &str) -> PathBuf {
    let candidate = std::env::temp_dir();
    let dir = if fs::write(candidate.join(".native-vscode-probe"), b"").is_ok() {
        let _ = fs::remove_file(candidate.join(".native-vscode-probe"));
        candidate
    } else {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        fs::create_dir_all(&dir).unwrap();
        dir
    };
    dir.join(format!("{prefix}-{}", rand::random::<u64>()))
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn inventory_follows_the_live_profile_index() -> std::io::Result<()> {
    // The system temp directory can be unwritable under a sandbox; fall back to
    // a scratch directory inside the build tree.
    let root = Fixture(scratch("extensions"));
    let vendor = root.0.join("vendor");
    let state = root.0.join("state");
    let directory = state.join("extensions");
    fs::create_dir_all(&vendor)?;
    fs::create_dir_all(&directory)?;
    let inventory = Extensions::new(&vendor, &state, "localhost:8015")?;
    assert_eq!(inventory.installed()?, json!([]));
    assert_eq!(inventory.scanned()?, json!([]));

    let package = |path: PathBuf, manifest: Value| -> std::io::Result<()> {
        fs::create_dir_all(&path)?;
        fs::write(path.join("package.json"), manifest.to_string())
    };
    let prettier = |version| json!({"publisher":"esbenp","name":"prettier-vscode","version":version,"activationEvents":["onLanguage:json"]});
    package(
        vendor.join("extensions/prettier-vscode/extension"),
        prettier("3.0.0"),
    )?;
    assert_eq!(
        inventory.scanned()?,
        json!([]),
        "legacy vendor slot must be ignored"
    );
    package(
        vendor.join("vscode-server/extensions/example.builtin"),
        json!({"publisher":"example","name":"builtin","displayName":"%builtin.displayName%","version":"1.0.0","activationEvents":["*"]}),
    )?;
    fs::write(
        vendor.join("vscode-server/extensions/example.builtin/package.nls.json"),
        br#"{"builtin.displayName":"Example Builtin"}"#,
    )?;
    let builtins = inventory.scanned()?;
    assert_eq!(builtins.as_array().unwrap().len(), 1);
    assert_eq!(builtins[0]["identifier"]["id"], "example.builtin");
    assert_eq!(builtins[0]["isBuiltin"], true);
    package(
        directory.join("esbenp.prettier-vscode-2.0.0"),
        prettier("2.0.0"),
    )?;
    package(
        directory.join("esbenp.prettier-vscode-1.0.0"),
        prettier("1.0.0"),
    )?;
    package(
        directory.join("example.other-1.0.0-win32-x64"),
        json!({"publisher":"Example","name":"other","version":"1.0.0","__metadata":{"id":"gallery-id","targetPlatform":"win32-x64","installedTimestamp":20,"size":30}}),
    )?;
    let localized = directory.join("example.other-1.0.0-win32-x64");
    let manifest_path = localized.join("package.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    manifest["contributes"]["walkthroughs"] = json!([{
        "title": "%welcome.title%", "description": "%unknown%",
        "steps": [{"title": "%welcome.step%", "id": "literal"}]
    }]);
    fs::write(manifest_path, manifest.to_string())?;
    fs::write(
        localized.join("package.nls.json"),
        br#"{
        "welcome.title": "Welcome", "welcome.step": {"message": "Get started", "comment": []}
    }"#,
    )?;
    let first = json!({"identifier":{"id":"esbenp.prettier-vscode"},"relativeLocation":"esbenp.prettier-vscode-1.0.0","version":"1.0.0"});
    let other = json!({"identifier":{"id":"example.other","uuid":"gallery-id"},"relativeLocation":"example.other-1.0.0-win32-x64","version":"1.0.0","metadata":{"id":"gallery-id","isApplicationScoped":true,"isMachineScoped":true,"isPreReleaseVersion":true,"preRelease":true,"pinned":true,"installedTimestamp":10}});
    let write_index =
        |entries: Value| fs::write(directory.join("extensions.json"), entries.to_string());
    write_index(json!([first, other]))?;
    let installed = inventory.installed()?;
    assert_eq!(installed.as_array().unwrap().len(), 2);
    assert_eq!(installed[0]["manifest"]["version"], "1.0.0");
    // The built-in payload extension stays out of the user inventory;
    // installed() is the user-only answer install checks rely on.
    let system = inventory.system()?;
    assert_eq!(system.as_array().unwrap().len(), 1);
    assert_eq!(system[0]["identifier"]["id"], "example.builtin");
    assert_eq!(system[0]["type"], 0);
    assert_eq!(system[0]["isBuiltin"], true);
    assert_eq!(system[0]["manifest"]["displayName"], "Example Builtin");
    let all = inventory.installed_all_in(&directory)?;
    assert_eq!(
        all.as_array().unwrap().len(),
        installed.as_array().unwrap().len() + 1
    );
    assert_eq!(all[2]["identifier"]["id"], "example.builtin");
    assert_eq!(all[2]["type"], 0);
    assert_eq!(all[2]["isBuiltin"], true);
    assert_eq!(all[2]["manifest"]["displayName"], "Example Builtin");
    assert_eq!(installed[1]["identifier"]["uuid"], "gallery-id");
    assert_eq!(installed[1]["targetPlatform"], "win32-x64");
    assert_eq!(installed[1]["installedTimestamp"], 10);
    assert_eq!(installed[1]["metadata"]["size"], 30);
    for field in [
        "isApplicationScoped",
        "isMachineScoped",
        "isPreReleaseVersion",
        "preRelease",
        "pinned",
        "isValid",
    ] {
        assert_eq!(installed[1][field], true, "{field}");
    }
    assert_eq!(installed[1]["validations"], json!([]));
    assert!(installed[1]["manifest"].get("__metadata").is_none());
    let scanned = inventory.scanned()?;
    assert_eq!(scanned[0]["activationEvents"], json!(["onLanguage:json"]));
    assert!(scanned[1].get("activationEvents").is_none());
    let walkthroughs = json!([{
        "title": "Welcome", "description": "%unknown%",
        "steps": [{"title": "Get started", "id": "literal"}]
    }]);
    assert_eq!(scanned[1]["contributes"]["walkthroughs"], walkthroughs);
    assert_eq!(
        installed[1]["manifest"]["contributes"]["walkthroughs"],
        walkthroughs
    );
    let uri = scanned[1]["extensionLocation"]["path"].as_str().unwrap();
    assert!(uri.as_bytes()[1].is_ascii_lowercase());
    assert!(uri.ends_with("/state/extensions/example.other-1.0.0-win32-x64"));

    let mut updated = first.clone();
    updated["relativeLocation"] = json!("esbenp.prettier-vscode-2.0.0");
    updated["version"] = json!("2.0.0");
    write_index(json!([updated]))?;
    assert_eq!(inventory.scanned()?[0]["version"], "2.0.0");
    assert_eq!(inventory.installed()?.as_array().unwrap().len(), 1);
    write_index(json!([]))?;
    assert_eq!(
        inventory.installed()?,
        json!([]),
        "uninstall must not resurrect legacy packages"
    );
    let mut bad = updated.clone();
    bad["version"] = json!("1.0.0");
    write_index(json!([bad]))?;
    assert_eq!(
        inventory.scanned().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    write_index(json!([updated, first]))?;
    assert_eq!(
        inventory.installed().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    let mut wrong_uuid = other.clone();
    wrong_uuid["identifier"]["uuid"] = json!("different-id");
    write_index(json!([first, wrong_uuid]))?;
    assert!(inventory
        .installed()
        .unwrap_err()
        .to_string()
        .contains("UUID"));

    for path in [
        "../outside",
        "sub/directory",
        "sub\\directory",
        "X:stream",
        "CON",
        "trailing.",
    ] {
        bad = updated.clone();
        bad["relativeLocation"] = json!(path);
        write_index(json!([bad]))?;
        assert!(inventory.installed().is_err(), "{path}");
    }

    let junction = directory.join("redirected");
    let target = directory.join("esbenp.prettier-vscode-2.0.0");
    let windows_path = |path: &std::path::Path| path.to_string_lossy().replace('/', "\\");
    let link = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(windows_path(&junction))
        .arg(windows_path(&target))
        .output()?;
    assert!(
        link.status.success(),
        "{}",
        String::from_utf8_lossy(&link.stderr)
    );
    updated["relativeLocation"] = json!("redirected");
    write_index(json!([updated]))?;
    let redirected = inventory.scanned();
    fs::remove_dir(junction)?;
    assert_eq!(
        redirected.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    Ok(())
}

#[test]
fn scanned_native_fs_activates_drop_relay() -> std::io::Result<()> {
    let root = Fixture(scratch("native-fs-extension"));
    let state = root.0.join("state");
    let directory = state.join("extensions");
    let package = directory.join("vscode.vscode-test-web-fs-0.0.1");
    fs::create_dir_all(&package)?;
    fs::write(
        package.join("package.json"),
        json!({"publisher":"vscode","name":"vscode-test-web-fs","version":"0.0.1","activationEvents":["onFileSystem:vscode-test-web"]}).to_string(),
    )?;
    fs::write(
        directory.join("extensions.json"),
        json!([{"identifier":{"id":"vscode.vscode-test-web-fs"},"relativeLocation":"vscode.vscode-test-web-fs-0.0.1","version":"0.0.1"}]).to_string(),
    )?;
    let inventory = Extensions::new(&root.0.join("vendor"), &state, "localhost:8015")?;
    assert_eq!(
        inventory.scanned()?[0]["activationEvents"],
        json!(["onFileSystem:vscode-test-web", "*"])
    );
    Ok(())
}
