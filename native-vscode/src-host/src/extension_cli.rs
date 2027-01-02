use std::{
    io::{self, ErrorKind},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};

const OUTPUT_LIMIT: usize = 64 * 1024;

/// Run the official extension CLI from a blocking thread.
#[allow(clippy::too_many_arguments)]
pub fn run(
    vendor: &Path,
    state: &Path,
    extensions: &Path,
    operation: &str,
    id: &str,
    version: Option<&str>,
    pre_release: bool,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let invalid = || io::Error::new(ErrorKind::InvalidInput, "invalid extension CLI arguments");
    let valid_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !id
        .split_once('.')
        .is_some_and(|(publisher, name)| valid_part(publisher) && valid_part(name))
    {
        return Err(invalid());
    }
    let flag = match operation {
        "install" => "--install-extension",
        "uninstall" if version.is_none() => "--uninstall-extension",
        _ => return Err(invalid()),
    };
    let target = match version {
        Some(version)
            if version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
                && !version.contains("..") =>
        {
            format!("{id}@{version}")
        }
        Some(_) => return Err(invalid()),
        None => id.to_owned(),
    };
    // The official CLI treats any install argument ending in .vsix as a local path.
    if target
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vsix"))
    {
        return Err(invalid());
    }
    let mut command = command(vendor, state, extensions);
    command.arg(flag).arg(target);
    if operation == "install" && pre_release {
        command.arg("--pre-release");
    }
    run_command(command, stop, Duration::from_secs(180))
}

/// Install one local VSIX. The official CLI treats an argument ending in .vsix
/// as a path, so ID validation does not apply.
pub fn install_vsix(
    vendor: &Path,
    state: &Path,
    extensions: &Path,
    vsix: &Path,
    stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let target = vsix
        .to_str()
        .filter(|path| path.to_ascii_lowercase().ends_with(".vsix"))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid VSIX path"))?;
    let mut command = command(vendor, state, extensions);
    command.arg("--install-extension").arg(target);
    run_command(command, stop, Duration::from_secs(180))
}

pub(crate) fn apply_open_vsx_env(
    command: &mut Command,
    config: &crate::workbench_html::OpenVsxConfig,
) {
    command
        .env(crate::workbench_html::OPEN_VSX_URL_ENV, &config.base_url)
        .env("VSCODE_GALLERY_SERVICE_URL", &config.service_url)
        .env("VSCODE_GALLERY_ITEM_URL", &config.item_url)
        .env(
            "VSCODE_GALLERY_RESOURCE_URL_TEMPLATE",
            &config.resource_url_template,
        )
        .env(
            "VSCODE_GALLERY_EXTENSION_URL_TEMPLATE",
            &config.extension_url_template,
        );
}

const OPEN_VSX_PRELOAD_FILE: &str = "open-vsx-mirror-preload.cjs";

/// CommonJS preload injected via `node -r` only when a custom Open VSX mirror
/// is configured. Overrides `extensionsGallery` when the bundled server CLI
/// reads `product.json` via `require()` or `fs.readFileSync()` without mutating
/// the packaged `vendor/vscode-server/product.json` on disk.
pub(crate) const OPEN_VSX_PRELOAD_SCRIPT: &str = r#"'use strict';
const fs = require('node:fs');
const Module = require('node:module');

const galleryOverrides = {
  serviceUrl: process.env.VSCODE_GALLERY_SERVICE_URL,
  itemUrl: process.env.VSCODE_GALLERY_ITEM_URL,
  resourceUrlTemplate: process.env.VSCODE_GALLERY_RESOURCE_URL_TEMPLATE,
  extensionUrlTemplate: process.env.VSCODE_GALLERY_EXTENSION_URL_TEMPLATE,
};

function isProductJsonPath(target) {
  if (typeof target !== 'string') return false;
  const normalized = target.replace(/\\/g, '/').toLowerCase();
  return normalized === 'product.json' || normalized.endsWith('/product.json');
}

function patchProductObject(obj) {
  if (!obj || typeof obj !== 'object') return obj;
  const existing = obj.extensionsGallery && typeof obj.extensionsGallery === 'object'
    ? obj.extensionsGallery
    : {};
  const next = { ...existing };
  for (const [key, value] of Object.entries(galleryOverrides)) {
    if (value) next[key] = value;
  }
  obj.extensionsGallery = next;
  return obj;
}

const origLoad = Module._load;
Module._load = function patchedLoad(request, parent, isMain) {
  const loaded = origLoad.apply(this, arguments);
  if (isProductJsonPath(request)) {
    return patchProductObject(loaded);
  }
  return loaded;
};

const origReadFileSync = fs.readFileSync;
fs.readFileSync = function patchedReadFileSync(filePath, options) {
  const content = origReadFileSync.apply(this, arguments);
  if (!isProductJsonPath(String(filePath))) {
    return content;
  }
  try {
    const asText = Buffer.isBuffer(content) ? content.toString('utf8') : String(content);
    const patched = JSON.stringify(patchProductObject(JSON.parse(asText)));
    return Buffer.isBuffer(content) ? Buffer.from(patched, 'utf8') : patched;
  } catch {
    return content;
  }
};
"#;

pub(crate) fn ensure_open_vsx_preload(state: &Path) -> Option<std::path::PathBuf> {
    let dir = state.join("extension-server");
    std::fs::create_dir_all(&dir).ok()?;
    let script_path = dir.join(OPEN_VSX_PRELOAD_FILE);
    let needs_write = std::fs::read_to_string(&script_path)
        .ok()
        .is_none_or(|existing| existing != OPEN_VSX_PRELOAD_SCRIPT);
    if needs_write {
        std::fs::write(&script_path, OPEN_VSX_PRELOAD_SCRIPT).ok()?;
    }
    Some(script_path)
}

pub(crate) fn command(vendor: &Path, state: &Path, extensions: &Path) -> Command {
    let server = vendor.join("vscode-server");
    let open_vsx = crate::workbench_html::OpenVsxConfig::resolve(state.parent());
    let mut command = Command::new(server.join("node.exe"));
    if open_vsx.is_custom {
        if let Some(preload) = ensure_open_vsx_preload(state) {
            command.arg("-r").arg(preload);
        }
    }
    command
        .arg(server.join("out/server-main.js"))
        .arg("--server-data-dir")
        .arg(state.join("extension-server"))
        .arg("--extensions-dir")
        .arg(extensions);
    apply_open_vsx_env(&mut command, &open_vsx);
    command
}

/// The ambient runtime when this blocking helper may drive work on it: only
/// a multi-thread runtime qualifies (the host runtime, whose workers keep IO
/// and timer drivers advancing while `Handle::block_on` waits here). A
/// current-thread runtime advances its drivers only during its own
/// `Runtime::block_on`, so `rt.enter()` callers and standalone tests get a
/// private current-thread runtime instead of a stalled one.
fn reusable_runtime() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current()
        .ok()
        .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}

pub(super) fn run_command(
    mut command: Command,
    mut stop: watch::Receiver<bool>,
    budget: Duration,
) -> io::Result<()> {
    let cancelled = || io::Error::new(ErrorKind::Interrupted, "extension CLI cancelled");
    let run = async {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Err(cancelled());
        }
        command
            .env_remove("NODE_OPTIONS")
            .env_remove("ELECTRON_RUN_AS_NODE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::process_tree::spawn(&mut command)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing CLI stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing CLI stderr"))?;
        let mut out = Output::default();
        let mut err = Output::default();
        let deadline = tokio::time::sleep(budget);
        let result = tokio::select! {
            biased;
            _ = stop.changed() => Err(cancelled()),
            _ = deadline => Err(io::Error::new(ErrorKind::TimedOut, "extension CLI timed out")),
            outcome = async { tokio::try_join!(child.wait(), out.drain(stdout), err.drain(stderr)) } => {
                outcome.and_then(|(status, (), ())| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other(format!("extension CLI failed ({status})")))
                    }
                })
            }
        };
        drop(child);
        result.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "{error}\nstdout: {}\nstderr: {}",
                    out.diagnostic(),
                    err.diagnostic()
                ),
            )
        })
    };
    // Management RPCs reach this blocking call on the host runtime's blocking
    // pool; reuse that long-lived multi-thread runtime there. Standalone
    // callers and tests without such a runtime get a private current-thread
    // runtime.
    match reusable_runtime() {
        Some(handle) => handle.block_on(run),
        None => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(run);
            runtime.shutdown_background();
            result
        }
    }
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Output {
    async fn drain(&mut self, mut reader: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut chunk = [0; 4096];
        loop {
            let read = reader.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            let keep = read.min(OUTPUT_LIMIT - self.bytes.len());
            self.bytes.extend_from_slice(&chunk[..keep]);
            self.truncated |= keep < read;
        }
    }

    fn diagnostic(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.truncated {
            text.push_str("\n[truncated at 64 KiB]");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_runtime_ignores_a_current_thread_runtime() {
        assert!(reusable_runtime().is_none());
        let current = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let _entered = current.enter();
        // try_current() resolves to this runtime, but it is not driven by
        // another thread, so the blocking helper must not reuse it.
        assert!(tokio::runtime::Handle::try_current().is_ok());
        assert!(reusable_runtime().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reusable_runtime_picks_the_host_from_a_blocking_task() {
        let host = tokio::runtime::Handle::current().id();
        let picked = tokio::task::spawn_blocking(|| reusable_runtime().map(|handle| handle.id()))
            .await
            .expect("blocking task");
        assert_eq!(picked, Some(host));
    }
}
