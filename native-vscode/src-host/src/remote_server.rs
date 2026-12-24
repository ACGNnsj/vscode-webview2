//! Shared Linux `code-server` payload download and commit-pinned cache.
//!
//! Both WSL and SSH backends install the same `vscode-reh-linux-x64.tar.gz`
//! into their own Linux filesystem, so one verified download can serve all
//! remote transports.

use std::path::PathBuf;

/// Resolves and caches the Linux server tarball matching `commit`.
pub struct LinuxServerCache {
    state: PathBuf,
    vendor: PathBuf,
    scripts: PathBuf,
    download: tokio::sync::Mutex<()>,
}

impl LinuxServerCache {
    pub fn new(state: PathBuf, vendor: PathBuf, scripts: PathBuf) -> Self {
        Self {
            state,
            vendor,
            scripts,
            download: tokio::sync::Mutex::new(()),
        }
    }

    /// Returns an explicit tarball from `VSCODE_LINUX_SERVER_TAR` (or the
    /// legacy `VSCODE_WSL_SERVER_TAR`), otherwise a verified cached download.
    pub async fn ensure(&self, commit: &str) -> Result<PathBuf, String> {
        if let Some(path) = std::env::var_os("VSCODE_LINUX_SERVER_TAR")
            .or_else(|| std::env::var_os("VSCODE_WSL_SERVER_TAR"))
        {
            return Ok(PathBuf::from(path));
        }
        // Two remotes started together must not both miss the cache and write
        // the same payload; the second one finds the first one's sidecar.
        let _download = self.download.lock().await;
        let directory = crate::update::download_directory(&self.state);
        let (_, sidecar) = crate::update::wsl_server_paths(&directory, commit);
        let probe = {
            let directory = directory.clone();
            let commit = commit.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::update::cached_wsl_server(&directory, &commit)
            })
        };
        if let Some(cached) = probe
            .await
            .map_err(|error| format!("Linux server cache check: {error}"))?
        {
            return Ok(cached);
        }
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("create {}: {error}", directory.display()))?;
        let updated = crate::update::download_wsl_server(
            &self.vendor,
            &self.scripts,
            &directory,
            env!("CARGO_PKG_VERSION"),
            commit,
        )
        .await?
        .ok_or_else(|| {
            "the Linux server download produced no usable file; \
             set VSCODE_LINUX_SERVER_TAR (or VSCODE_WSL_SERVER_TAR) to a matching vscode-reh-linux-x64.tar.gz"
                .to_owned()
        })?;
        // Pin the verified payload, so the next remote can reuse it. A cache
        // that cannot be pinned is not a reason to refuse the install.
        let entry = serde_json::json!({
            "file": updated.file.file_name().map(|name| name.to_string_lossy().into_owned()),
            "bytes": updated.update.bytes,
            "sha256": updated.update.sha256,
        });
        if let Err(error) = crate::data_root::write_atomic(&sidecar, &entry.to_string()) {
            eprintln!("Linux server cache: {error}");
        }
        // One payload per pinned commit is useful; older releases only take
        // space.
        crate::update::prune_wsl_server_cache(&directory, commit);
        Ok(updated.file)
    }
}
