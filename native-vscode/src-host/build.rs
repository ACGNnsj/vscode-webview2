fn main() {
    println!("cargo:rerun-if-changed=../assets/native-vscode.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../assets/native-vscode.ico")
        .set("ProductName", "Native VS Code")
        .set("FileDescription", "Native VS Code Host")
        .set("CompanyName", "ACGNnsj")
        .set("LegalCopyright", "Copyright © ACGNnsj")
        .set("OriginalFilename", "native-vscode.exe")
        .set("FileVersion", &version)
        .set("ProductVersion", &version);
    if let Err(err) = res.compile() {
        panic!("failed to embed Windows resources: {err}");
    }
}
