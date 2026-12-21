use serde_json::json;
use std::{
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
            .arg("--require")
            .arg(vendor.join("../scripts/jupyter-zeromq.cjs"))
            .arg(out.join("bootstrap-fork.js"))
            .args(["--type=extensionHost", "--transformURIs", "--logsPath"])
            .arg(logs)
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
