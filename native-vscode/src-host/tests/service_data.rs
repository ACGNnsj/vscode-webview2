#[path = "../src/service_data.rs"]
mod service_data;

#[test]
#[ignore = "requires VSCODE_VENDOR"]
fn exposes_real_prettier_manifest_and_consistent_remote_locations() {
    let vendor = std::path::PathBuf::from(std::env::var_os("VSCODE_VENDOR").unwrap());
    let data = service_data::Data::load(&vendor, "localhost:8015").unwrap();
    let env = data
        .route("remoteextensionsenvironment", "getEnvironmentData")
        .unwrap()
        .unwrap();
    assert_eq!(env["os"], 1);
    assert_eq!(
        env["profiles"]["all"][0]["location"]["authority"],
        "localhost:8015"
    );
    let scan = data
        .route("remoteextensionsenvironment", "scanExtensions")
        .unwrap()
        .unwrap();
    assert_eq!(scan[0]["identifier"]["value"], "esbenp.prettier-vscode");
    assert_eq!(scan[0]["main"], "./dist/extension.js");
    assert!(scan[0]["extensionLocation"]["path"]
        .as_str()
        .unwrap()
        .ends_with("/prettier-vscode/extension"));
    assert!(data.route("unknown", "install").is_err());
}
