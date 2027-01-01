use serde_json::json;
use std::{
    ffi::OsString,
    io::{self, Error},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    fs::OpenOptions,
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    process::Command,
    time::timeout,
};

/// Set to `1` or `true` to force-preload `scripts/jupyter-zeromq.cjs` even when
/// no Jupyter extension is detected in the user extensions directory.
pub const JUPYTER_ZEROMQ_ENV: &str = "VSCODE_JUPYTER_ZEROMQ";

/// Returns whether the user extensions directory contains a `ms-toolsai.jupyter*`
/// extension folder or an `extensions.json` index referencing Jupyter.
pub fn has_jupyter_extension(extensions_dir: &Path) -> bool {
    if let Ok(entries) = std::fs::read_dir(extensions_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("ms-toolsai.jupyter")
            {
                return true;
            }
        }
    }
    std::fs::read_to_string(extensions_dir.join("extensions.json"))
        .is_ok_and(|contents| contents.to_ascii_lowercase().contains("jupyter"))
}

/// Decides whether `scripts/jupyter-zeromq.cjs` should be preloaded for the
/// Extension Host process.
pub fn should_preload_jupyter_zeromq(extensions_dir: &Path, env_value: Option<&str>) -> bool {
    if env_value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")) {
        return true;
    }
    has_jupyter_extension(extensions_dir)
}

/// Builds the Node.js CLI arguments for launching the Extension Host.
pub fn extension_host_args(
    vendor: &Path,
    logs: &Path,
    extensions_dir: &Path,
    env_value: Option<&str>,
) -> Vec<OsString> {
    let out = vendor.join("vscode-server").join("out");
    let mut args = Vec::new();
    if should_preload_jupyter_zeromq(extensions_dir, env_value) {
        args.push(OsString::from("--require"));
        args.push(
            vendor
                .join("../scripts/jupyter-zeromq.cjs")
                .into_os_string(),
        );
    }
    args.push(out.join("bootstrap-fork.js").into_os_string());
    args.push(OsString::from("--type=extensionHost"));
    args.push(OsString::from("--transformURIs"));
    args.push(OsString::from("--logsPath"));
    args.push(logs.to_path_buf().into_os_string());
    args
}

pub struct ExtensionHost {
    pub pipe: NamedPipeServer,
    pub child: crate::process_tree::ChildTree,
}

impl ExtensionHost {
    pub async fn start(vendor: &Path, budget: Duration) -> io::Result<Self> {
        let server = vendor.join("vscode-server");
        let out = server.join("out");
        let logs = crate::data_root::eh_logs(vendor);
        std::fs::create_dir_all(&logs)?;
        let slash = char::from(92);
        let pipe_name = format!(
            "{slash}{slash}.{slash}pipe{slash}native-vscode-{:032x}",
            rand::random::<u128>()
        );
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)?;
        let nls = json!({
            "locale": "en", "availableLanguages": {}, "userLocale": "en", "osLocale": "en",
            "resolvedLanguage": "en", "defaultMessagesFile": out.join("nls.messages.json")
        });
        let output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("ext-host.log"))
            .await?
            .into_std()
            .await;
        let errors = output.try_clone()?;
        // Node's on-disk compile cache makes the second extension-host start
        // cheaper; it lives with the rest of the writable state.
        // The child runs in the server dir, so a relative data root must be
        // resolved here. A cache failure must never block the extension host.
        let compile_cache = crate::data_root::root(vendor).join("node-compile-cache");
        let compile_cache = std::path::absolute(&compile_cache).unwrap_or(compile_cache);
        let _ = tokio::fs::create_dir_all(&compile_cache).await;
        let extensions_dir = crate::data_root::extensions_dir(&crate::data_root::state(vendor));
        let jupyter_env = std::env::var(JUPYTER_ZEROMQ_ENV).ok();
        let args = extension_host_args(vendor, &logs, &extensions_dir, jupyter_env.as_deref());
        let mut command = Command::new(server.join("node.exe"));
        command.env("NODE_COMPILE_CACHE", &compile_cache);
        for name in [
            "NODE_OPTIONS",
            "NODE_CHANNEL_FD",
            "ELECTRON_RUN_AS_NODE",
            "VSCODE_EXTHOST_IPC_SOCKET",
            "VSCODE_EXTHOST_WILL_SEND_SOCKET",
            "VSCODE_WILL_SEND_MESSAGE_PORT",
        ] {
            command.env_remove(name);
        }
        command
            .current_dir(&out)
            .args(args)
            .env(
                "VSCODE_ESM_ENTRYPOINT",
                "vs/workbench/api/node/extensionHostProcess",
            )
            .env("VSCODE_EXTHOST_IPC_HOOK", &pipe_name)
            .env("VSCODE_NLS_CONFIG", nls.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors))
            .kill_on_drop(true);
        let mut child = crate::process_tree::spawn(&mut command)?;
        timeout(budget, async {
            tokio::select! {
                result = pipe.connect() => result,
                status = child.wait() => Err(Error::other(format!("Extension Host exited before pipe connect: {}", status?))),
            }
        }).await??;
        Ok(Self { pipe, child })
    }
}
