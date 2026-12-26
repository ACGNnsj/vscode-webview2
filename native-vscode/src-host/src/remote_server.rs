//! Shared Linux `code-server` payload download and commit-pinned cache.
//!
//! Both WSL and SSH backends install a Linux server from the same pinned
//! upstream commit into their own Linux filesystem, so one verified download
//! per architecture can serve all remote transports.

use std::path::{Path, PathBuf};

/// The Linux CPU architectures the release ships server payloads for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinuxArch {
    X64,
    Arm64,
}

impl LinuxArch {
    /// Parses the first line of `uname -s -m` from a remote Linux host.
    pub fn parse_uname(line: &str) -> Option<Self> {
        match line.trim() {
            "Linux x86_64" => Some(Self::X64),
            "Linux aarch64" | "Linux arm64" => Some(Self::Arm64),
            _ => None,
        }
    }

    /// The release manifest / payload tag for this architecture.
    pub fn tag(self) -> &'static str {
        match self {
            Self::X64 => "linux-x64",
            Self::Arm64 => "linux-arm64",
        }
    }

    /// An explicit local tarball override for this architecture, if set.
    /// Only the architecture-specific variable applies to ARM64: the shared
    /// `VSCODE_LINUX_SERVER_TAR` and legacy `VSCODE_WSL_SERVER_TAR` are x64
    /// overrides, so setting one for WSL cannot hijack an ARM64 host.
    pub fn env_override(self) -> Option<PathBuf> {
        Self::env_override_from(self, |name| std::env::var_os(name))
    }

    fn env_override_from(
        self,
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Option<PathBuf> {
        let specific = match self {
            Self::X64 => "VSCODE_LINUX_SERVER_TAR_X64",
            Self::Arm64 => "VSCODE_LINUX_SERVER_TAR_ARM64",
        };
        lookup(specific)
            .or_else(|| {
                (self == Self::X64)
                    .then(|| {
                        lookup("VSCODE_LINUX_SERVER_TAR")
                            .or_else(|| lookup("VSCODE_WSL_SERVER_TAR"))
                    })
                    .flatten()
            })
            .map(PathBuf::from)
    }
}

/// Resolves and caches the Linux server tarball matching `commit` and `arch`.
pub struct LinuxServerCache {
    state: PathBuf,
    vendor: PathBuf,
    scripts: PathBuf,
    download_x64: tokio::sync::Mutex<()>,
    download_arm64: tokio::sync::Mutex<()>,
}

impl LinuxServerCache {
    pub fn new(state: PathBuf, vendor: PathBuf, scripts: PathBuf) -> Self {
        Self {
            state,
            vendor,
            scripts,
            download_x64: tokio::sync::Mutex::new(()),
            download_arm64: tokio::sync::Mutex::new(()),
        }
    }

    fn download_lock(&self, arch: LinuxArch) -> &tokio::sync::Mutex<()> {
        match arch {
            LinuxArch::X64 => &self.download_x64,
            LinuxArch::Arm64 => &self.download_arm64,
        }
    }

    /// Returns an explicit tarball from the architecture's env override,
    /// otherwise a verified cached download of `arch`.
    pub async fn ensure(&self, commit: &str, arch: LinuxArch) -> Result<PathBuf, String> {
        if let Some(path) = arch.env_override() {
            return Ok(path);
        }
        let directory = crate::update::download_directory(&self.state);
        // Fast path: a warm cache is served without waiting for the download
        // lock another transport may currently hold.
        if let Some(cached) = self.cached(&directory, commit, arch).await? {
            return Ok(cached);
        }
        // Two remotes of the same architecture started together must not both
        // miss the cache and write the same payload; the second one re-checks
        // inside the lock and finds the first one's sidecar. Different
        // architectures use separate locks and can download in parallel.
        let _download = self.download_lock(arch).lock().await;
        if let Some(cached) = self.cached(&directory, commit, arch).await? {
            return Ok(cached);
        }
        let (_, sidecar) = crate::update::linux_server_paths(&directory, commit, arch);
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("create {}: {error}", directory.display()))?;
        let updated = crate::update::download_linux_server(
            &self.vendor,
            &self.scripts,
            &directory,
            env!("CARGO_PKG_VERSION"),
            commit,
            arch,
        )
        .await?
        .ok_or_else(|| {
            format!(
                "the {} Linux server download produced no usable file; \
                 set VSCODE_LINUX_SERVER_TAR_{} to a matching vscode-reh-{}-{commit}.tar.gz",
                arch.tag(),
                match arch {
                    LinuxArch::X64 => "X64",
                    LinuxArch::Arm64 => "ARM64",
                },
                arch.tag()
            )
        })?;
        // Pin the verified payload, so the next remote can reuse it. A cache
        // that cannot be pinned is not a reason to refuse the install.
        let entry = serde_json::json!({
            "file": updated.file.file_name().map(|name| name.to_string_lossy().into_owned()),
            "bytes": updated.update.bytes,
            "sha256": updated.update.sha256,
            "arch": arch.tag(),
        });
        if let Err(error) = crate::data_root::write_atomic(&sidecar, &entry.to_string()) {
            crate::host_log!("ERROR", "Linux server cache: {error}");
        }
        // One payload per pinned commit and architecture is useful; older
        // releases only take space. Never prune the other architecture.
        crate::update::prune_linux_server_cache(&directory, commit);
        Ok(updated.file)
    }

    async fn cached(
        &self,
        directory: &Path,
        commit: &str,
        arch: LinuxArch,
    ) -> Result<Option<PathBuf>, String> {
        let directory = directory.to_path_buf();
        let commit = commit.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::update::cached_linux_server(&directory, &commit, arch)
        })
        .await
        .map_err(|error| format!("Linux server cache check: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_arch_parses_supported_uname_lines() {
        assert_eq!(LinuxArch::parse_uname("Linux x86_64"), Some(LinuxArch::X64));
        assert_eq!(
            LinuxArch::parse_uname("Linux aarch64"),
            Some(LinuxArch::Arm64)
        );
        assert_eq!(
            LinuxArch::parse_uname("Linux arm64"),
            Some(LinuxArch::Arm64)
        );
        assert_eq!(
            LinuxArch::parse_uname("Linux x86_64\n"),
            Some(LinuxArch::X64)
        );
        assert_eq!(LinuxArch::parse_uname("Darwin arm64"), None);
        assert_eq!(LinuxArch::parse_uname("Linux armv7l"), None);
        assert_eq!(LinuxArch::parse_uname(""), None);
        assert_eq!(LinuxArch::X64.tag(), "linux-x64");
        assert_eq!(LinuxArch::Arm64.tag(), "linux-arm64");
    }

    #[test]
    fn env_override_respects_architecture_and_legacy_x64_only() {
        let lookup = |name: &str| match name {
            "VSCODE_WSL_SERVER_TAR" => Some("legacy-x64.tar.gz".into()),
            "VSCODE_LINUX_SERVER_TAR" => Some("generic.tar.gz".into()),
            _ => None,
        };
        // Legacy/shared x64 overrides must never hijack an ARM64 host.
        assert_eq!(
            LinuxArch::X64.env_override_from(lookup),
            Some(PathBuf::from("generic.tar.gz"))
        );
        assert_eq!(LinuxArch::Arm64.env_override_from(lookup), None);
        let lookup = |name: &str| match name {
            "VSCODE_WSL_SERVER_TAR" => Some("legacy-x64.tar.gz".into()),
            _ => None,
        };
        assert_eq!(
            LinuxArch::X64.env_override_from(lookup),
            Some(PathBuf::from("legacy-x64.tar.gz"))
        );
        assert_eq!(LinuxArch::Arm64.env_override_from(lookup), None);
        let lookup = |name: &str| match name {
            "VSCODE_LINUX_SERVER_TAR_X64" => Some("x64.tar.gz".into()),
            "VSCODE_LINUX_SERVER_TAR_ARM64" => Some("arm64.tar.gz".into()),
            "VSCODE_LINUX_SERVER_TAR" => Some("generic.tar.gz".into()),
            "VSCODE_WSL_SERVER_TAR" => Some("legacy-x64.tar.gz".into()),
            _ => None,
        };
        assert_eq!(
            LinuxArch::X64.env_override_from(lookup),
            Some(PathBuf::from("x64.tar.gz"))
        );
        assert_eq!(
            LinuxArch::Arm64.env_override_from(lookup),
            Some(PathBuf::from("arm64.tar.gz"))
        );
    }
}
