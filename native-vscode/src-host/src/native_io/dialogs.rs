use super::filesystem::reject_reparse;
use super::*;

impl NativeIo {
    pub(super) fn select_files(
        &self,
        controller: &ICoreWebView2Controller,
        options: &Value,
    ) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
        let multiple = options["multiple"].as_bool().unwrap_or(false);
        // SAFETY: App::user_event calls this on the WebView's UI apartment.
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
        let mut mask = FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR;
        if multiple {
            mask |= FOS_ALLOWMULTISELECT;
        }
        unsafe {
            dialog.SetOptions(mask)?;
        }
        if let Some(title) = options["title"].as_str() {
            unsafe { dialog.SetTitle(&HSTRING::from(title))? };
        }
        let filters = dialog_filters(options);
        if !filters.is_empty() {
            let specs: Vec<COMDLG_FILTERSPEC> = filters
                .iter()
                .map(|(name, pattern)| COMDLG_FILTERSPEC {
                    pszName: PCWSTR(name.as_ptr()),
                    pszSpec: PCWSTR(pattern.as_ptr()),
                })
                .collect();
            // SAFETY: every name and pattern outlives the call in `filters`.
            unsafe { dialog.SetFileTypes(&specs)? };
        }
        if let Some(default) = options["defaultUri"]["path"]
            .as_str()
            .and_then(Self::local_path)
        {
            // An open dialog's defaultUri may name the directory itself.
            let folder = if default.is_dir() {
                Some(default.as_path())
            } else {
                default.parent()
            };
            if let Some(parent) = folder.filter(|dir| dir.is_dir()) {
                let folder = HSTRING::from(parent.to_string_lossy().as_ref());
                // SAFETY: the parsed shell item is owned by this UI apartment.
                if let Ok(item) =
                    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&folder, None) }
                {
                    unsafe { dialog.SetFolder(&item)? };
                }
            }
        }
        let mut owner = Default::default();
        unsafe {
            controller.ParentWindow(&mut owner)?;
            let shown = dialog.Show(Some(owner));
            if let Err(error) = shown {
                if picker_cancelled(&error) {
                    return Ok(Vec::new());
                }
                return Err(error.into());
            }
        }
        let items = unsafe {
            if multiple {
                let items = dialog.GetResults()?;
                let count = items.GetCount()?;
                (0..count)
                    .map(|index| items.GetItemAt(index))
                    .collect::<windows::core::Result<Vec<_>>>()?
            } else {
                vec![dialog.GetResult()?]
            }
        };
        items
            .iter()
            .map(|item| {
                // SAFETY: the shell returns an initialized, owned path string.
                let path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
                Ok(PathBuf::from(take_pwstr(path)))
            })
            .collect()
    }

    /// Native folder picker. Returns the chosen folder, or None when cancelled.
    pub(super) fn select_folder(
        &self,
        controller: &ICoreWebView2Controller,
        options: &Value,
    ) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
        // SAFETY: App::user_event calls this on the WebView's UI apartment.
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
        unsafe {
            dialog.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)?;
        }
        if let Some(title) = options["title"].as_str() {
            unsafe { dialog.SetTitle(&HSTRING::from(title))? };
        }
        if let Some(default) = options["defaultUri"]["path"]
            .as_str()
            .and_then(Self::local_path)
        {
            let folder = if default.is_dir() {
                default
            } else {
                default.parent().unwrap_or(&default).to_path_buf()
            };
            if folder.is_dir() {
                let path = HSTRING::from(folder.to_string_lossy().as_ref());
                // SAFETY: the parsed shell item is owned by this UI apartment.
                if let Ok(item) =
                    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&path, None) }
                {
                    unsafe { dialog.SetFolder(&item)? };
                }
            }
        }
        unsafe {
            let mut owner = Default::default();
            controller.ParentWindow(&mut owner)?;
            let shown = dialog.Show(Some(owner));
            if let Err(error) = shown {
                if picker_cancelled(&error) {
                    return Ok(None);
                }
                return Err(error.into());
            }
            // SAFETY: the shell returns an initialized, owned path string.
            let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            Ok(Some(PathBuf::from(take_pwstr(path))))
        }
    }

    /// Resolves a shell path the page sends back ("/d:/work/a.txt") to a local path.
    /// The page sends a URI path component, which is already decoded, so a literal
    /// "report%20final.txt" keeps its percent signs.
    pub(super) fn local_path(text: &str) -> Option<PathBuf> {
        let path = PathBuf::from(text.strip_prefix('/')?.replace('/', "\\"));
        path.is_absolute().then_some(path)
    }

    /// Native Save As. Returns the chosen path, or None when the user cancels.
    pub(super) fn save_file(
        &self,
        controller: &ICoreWebView2Controller,
        options: &Value,
    ) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
        // SAFETY: App::user_event calls this on the WebView's UI apartment.
        let dialog: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)? };
        let mask = FOS_OVERWRITEPROMPT | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR | FOS_FORCEFILESYSTEM;
        unsafe {
            dialog.SetOptions(mask)?;
        }
        let filters = dialog_filters(options);
        if !filters.is_empty() {
            let specs: Vec<COMDLG_FILTERSPEC> = filters
                .iter()
                .map(|(name, pattern)| COMDLG_FILTERSPEC {
                    pszName: PCWSTR(name.as_ptr()),
                    pszSpec: PCWSTR(pattern.as_ptr()),
                })
                .collect();
            // SAFETY: every name and pattern outlives the call in `filters`.
            unsafe {
                dialog.SetFileTypes(&specs)?;
            }
        }
        if let Some(default) = options["defaultUri"]["path"]
            .as_str()
            .and_then(Self::local_path)
        {
            if let Some(name) = default.file_name() {
                unsafe {
                    dialog.SetFileName(&HSTRING::from(name.to_string_lossy().as_ref()))?;
                }
            }
            if let Some(parent) = default.parent().filter(|dir| dir.is_dir()) {
                let folder = HSTRING::from(parent.to_string_lossy().as_ref());
                // SAFETY: the parsed shell item is owned by this UI apartment.
                if let Ok(item) =
                    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&folder, None) }
                {
                    unsafe {
                        dialog.SetFolder(&item)?;
                    }
                }
            }
        }
        let mut owner = Default::default();
        unsafe {
            controller.ParentWindow(&mut owner)?;
            if let Err(error) = dialog.Show(Some(owner)) {
                if picker_cancelled(&error) {
                    return Ok(None);
                }
                return Err(error.into());
            }
        }
        // SAFETY: the shell returns an initialized, owned path string.
        let path = unsafe { dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)? };
        Ok(Some(PathBuf::from(take_pwstr(path))))
    }

    /// Opens an http/https/mailto URL with the OS default handler (#155).
    /// ponytail: scheme whitelist only; file: stays on the workspace reveal path.
    pub fn open_external(url: &str) -> io::Result<()> {
        if !Self::external_url_ok(url) {
            return Err(denied("external scheme not allowed"));
        }
        let mut wide: Vec<u16> = url.encode_utf16().collect();
        wide.push(0);
        // SAFETY: the URL buffer is NUL-terminated and outlives the call; with
        // no parameters buffer there is no command line to inject into.
        let code = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                None,
                SW_SHOWNORMAL,
            )
        };
        if code.0 as isize <= 32 {
            return Err(io::Error::other(format!("open failed with {code:?}")));
        }
        Ok(())
    }

    pub fn external_url_ok(url: &str) -> bool {
        if url.is_empty() || url.len() > 2048 || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return false;
        }
        let Some((scheme, rest)) = url.split_once(':') else {
            return false;
        };
        if scheme.eq_ignore_ascii_case("mailto") {
            return !rest.is_empty();
        }
        (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && rest.strip_prefix("//").is_some_and(|host| {
                host.bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
            })
    }

    /// Opens Explorer with the file or folder selected (or opens the folder
    /// directly when revealing a workspace root). Only workspace entries and
    /// granted files qualify.
    pub(super) fn reveal(&self, text: &str) -> io::Result<()> {
        let path = Self::local_path(text).ok_or_else(|| denied("invalid reveal path"))?;
        // Open with FILE_READ_ATTRIBUTES so both files and directories resolve
        // through the same no-follow handle check without requiring read-data rights.
        let handle = open_no_follow(
            &path,
            OpenOptions::new()
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
                .access_mode(FILE_READ_ATTRIBUTES.0),
        )?;
        let meta = handle.metadata()?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let path = final_path(&handle)?;
        let roots = self.roots();
        let in_workspace = roots.iter().any(|root| path.starts_with(&root.path));
        let is_workspace_root = meta.is_dir() && roots.iter().any(|root| root.path == path);
        let granted = meta.is_file()
            && self
                .external
                .lock()
                .unwrap()
                .iter()
                .any(|grant| grant == &path);
        if !in_workspace && !granted {
            return Err(denied("reveal outside the selected workspace"));
        }
        let shown = explorer_path(&path);
        let argument = explorer_reveal_argument(&shown, is_workspace_root);
        // SAFETY: the argument buffer is NUL-terminated and outlives the call.
        let code = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("explorer.exe"),
                PCWSTR(argument.as_ptr()),
                None,
                SW_SHOWNORMAL,
            )
        };
        if code.0 as isize <= 32 {
            return Err(io::Error::other(format!(
                "explorer.exe failed with {code:?}"
            )));
        }
        Ok(())
    }

    /// Opens the host's own `host.log` file in the OS default viewer. The path
    /// comes strictly from `host_log::log_path()` rather than webview input.
    fn open_text_file_with_shell(path: &Path) -> io::Result<()> {
        let shown = explorer_path(path);
        let mut target: Vec<u16> = shown.as_os_str().encode_wide().collect();
        target.push(0);
        // SAFETY: `target` is NUL-terminated and outlives the ShellExecuteW call.
        let code = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(target.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        // SE_ERR_NOASSOC (31): fresh Windows installs often have no default
        // handler for extensionless/log files, so fall back to Notepad.
        if code.0 as isize == 31 {
            let mut quoted: Vec<u16> = vec!['"' as u16];
            quoted.extend(shown.as_os_str().encode_wide());
            quoted.push('"' as u16);
            quoted.push(0);
            // SAFETY: `quoted` is NUL-terminated and outlives the call.
            let fallback = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    w!("notepad.exe"),
                    PCWSTR(quoted.as_ptr()),
                    None,
                    SW_SHOWNORMAL,
                )
            };
            if fallback.0 as isize <= 32 {
                return Err(io::Error::other(format!(
                    "notepad.exe failed with {fallback:?}"
                )));
            }
            return Ok(());
        }
        if code.0 as isize <= 32 {
            return Err(io::Error::other(format!(
                "ShellExecuteW failed with {code:?}"
            )));
        }
        Ok(())
    }

    pub(super) fn open_host_log() -> io::Result<()> {
        let path = crate::host_log::log_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "host log not initialized"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if !path.is_file() {
            OpenOptions::new().create(true).append(true).open(&path)?;
        }
        Self::open_text_file_with_shell(&path)
    }

    /// Opens the user's `~/.ssh/config` file in the OS default text editor
    /// (falling back to Notepad when unassociated), creating it if absent.
    pub(super) fn open_ssh_config() -> io::Result<()> {
        let home = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "USERPROFILE not set"))?;
        let ssh_dir = PathBuf::from(home).join(".ssh");
        match std::fs::symlink_metadata(&ssh_dir) {
            Ok(meta) => {
                reject_reparse(&meta)?;
                if !meta.is_dir() {
                    return Err(denied("~/.ssh is not a directory"));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&ssh_dir)?;
            }
            Err(err) => return Err(err),
        }
        let path = ssh_dir.join("config");
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                reject_reparse(&meta)?;
                if !meta.is_file() {
                    return Err(denied("~/.ssh/config is not a regular file"));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)?;
            }
            Err(err) => return Err(err),
        }
        Self::open_text_file_with_shell(&path)
    }

    /// Opens the host logs directory in Explorer, selecting `host.log` when it
    /// exists so `host.log`, `host.log.1` and `ext-host.log` are immediately visible.
    pub(super) fn open_logs_folder() -> io::Result<()> {
        let log = crate::host_log::log_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "host log not initialized"))?;
        let dir = log
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "host log has no parent"))?;
        std::fs::create_dir_all(dir)?;
        let mut argument: Vec<u16> = if log.is_file() {
            let shown = explorer_path(&log);
            let mut arg: Vec<u16> = "/select,\"".encode_utf16().collect();
            arg.extend(shown.as_os_str().encode_wide());
            arg.push('"' as u16);
            arg
        } else {
            let shown = explorer_path(dir);
            let mut arg: Vec<u16> = vec!['"' as u16];
            arg.extend(shown.as_os_str().encode_wide());
            arg.push('"' as u16);
            arg
        };
        argument.push(0);
        // SAFETY: `argument` is NUL-terminated and outlives the ShellExecuteW call.
        let code = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("explorer.exe"),
                PCWSTR(argument.as_ptr()),
                None,
                SW_SHOWNORMAL,
            )
        };
        if code.0 as isize <= 32 {
            return Err(io::Error::other(format!(
                "explorer.exe failed with {code:?}"
            )));
        }
        Ok(())
    }

    pub(super) fn drop_path(
        &self,
        path: &Path,
        authority: &str,
    ) -> io::Result<(Option<String>, Option<Value>)> {
        let _locked = LockedPath::new(path, false)?;
        let file = open_no_follow(path, OpenOptions::new().read(true))?;
        if !file.metadata()?.is_file() {
            return Ok((None, None));
        }
        let absolute = final_path(&file)?;
        for (index, root) in self.roots().iter().enumerate() {
            let Ok(relative) = absolute.strip_prefix(&root.path) else {
                continue;
            };
            if index != 0 {
                // The drop protocol joins relative paths with the first
                // folder, so another root travels as a full resource URI.
                return Ok((None, Some(self.register_external_file(path, authority)?)));
            }
            let Some(relative) = relative.to_str().map(|p| p.replace(char::from(92), "/")) else {
                return Ok((None, None));
            };
            return Ok(if self.locked_at(index, &relative, false).is_ok() {
                (Some(relative), None)
            } else {
                (None, None)
            });
        }
        Ok((None, Some(self.register_external_file(path, authority)?)))
    }

    pub(super) fn drop_paths(
        &self,
        args: &ICoreWebView2WebMessageReceivedEventArgs,
    ) -> Result<(Vec<String>, Vec<Value>), Box<dyn std::error::Error>> {
        let args: ICoreWebView2WebMessageReceivedEventArgs2 = args.cast()?;
        // SAFETY: WebView2-provided collection and initialized outputs, UI apartment.
        let objects = unsafe { args.AdditionalObjects()? };
        let mut count = 0;
        unsafe {
            objects.Count(&mut count)?;
        }
        if count > 256 {
            return Err("too many dropped files".into());
        }
        let mut paths = Vec::new();
        let mut resources = Vec::new();
        let authority = self.origin.trim_start_matches("http://");
        for i in 0..count {
            // SAFETY: i is bounded by the observed collection count.
            let file: ICoreWebView2File = unsafe { objects.GetValueAtIndex(i)? }.cast()?;
            let mut path = PWSTR::null();
            // SAFETY: initialized output, freed exactly once by take_pwstr.
            unsafe {
                file.Path(&mut path)?;
            }
            let path = PathBuf::from(take_pwstr(path));
            match self.drop_path(&path, authority) {
                Ok((Some(path), None)) => paths.push(path),
                Ok((None, Some(resource))) => resources.push(resource),
                _ => {}
            }
        }
        Ok((paths, resources))
    }

    // Cross-window drops carry the resource URI instead of an OS file handle.

    // Cross-window drops carry the resource URI instead of an OS file handle.
    pub(super) fn drop_uris(&self, value: &Value) -> Result<(Vec<String>, Vec<Value>), String> {
        let Some(uris) = value.as_array() else {
            return Err("The drop payload has no file list.".to_owned());
        };
        if uris.len() > 256 {
            return Err("Too many dropped files.".to_owned());
        }
        let authority = self.origin.trim_start_matches("http://");
        let mut paths = Vec::new();
        let mut resources = Vec::new();
        for uri in uris {
            let text = uri
                .as_str()
                .ok_or_else(|| "The drop payload has a malformed file list.".to_owned())?;
            let path = self.drop_uri_path(text, authority)?;
            match self.drop_path(&path, authority) {
                Ok((Some(path), None)) => paths.push(path),
                Ok((None, Some(resource))) => resources.push(resource),
                Ok(_) => {}
                Err(error) => return Err(format!("Cannot open the dropped file: {error}")),
            }
        }
        Ok((paths, resources))
    }

    pub(super) fn drop_uri_path(&self, text: &str, authority: &str) -> Result<PathBuf, String> {
        let rest = text
            .strip_prefix("vscode-remote://")
            .ok_or_else(|| format!("Unsupported drop target: {text}"))?;
        let (uri_authority, path) = rest
            .split_once('/')
            .ok_or_else(|| format!("Unsupported drop target: {text}"))?;
        if !uri_authority.eq_ignore_ascii_case(authority) {
            return Err("Files from another server cannot be dropped here.".to_owned());
        }
        let decoded = decode_percent(path).unwrap_or_else(|| path.to_owned());
        let path = PathBuf::from(decoded);
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err("Unsupported drop target: the file path is invalid.".to_owned());
        }
        Ok(path)
    }
}

pub(super) fn picker_cancelled(error: &windows::core::Error) -> bool {
    error.code().0 == 0x800704C7u32 as i32
}

/// Turns the page's `filters` into native file-type pairs. A filter with no
/// usable extension is dropped, so a missing `filters` leaves the dialog open.
pub(super) fn dialog_filters(options: &Value) -> Vec<(Vec<u16>, Vec<u16>)> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    options["filters"]
        .as_array()
        .map(|filters| {
            filters
                .iter()
                .filter_map(|filter| {
                    let patterns: Vec<String> = filter["extensions"]
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|ext| ext.trim_start_matches('.'))
                        .filter(|ext| !ext.is_empty())
                        .map(|ext| {
                            if ext == "*" {
                                "*.*".to_owned()
                            } else {
                                format!("*.{ext}")
                            }
                        })
                        .collect();
                    if patterns.is_empty() {
                        return None;
                    }
                    let name = filter["name"].as_str().unwrap_or("Files");
                    Some((wide(name), wide(&patterns.join(";"))))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Explorer does not accept the extended-length prefix that
/// `GetFinalPathNameByHandleW` returns for local and UNC paths.
pub(super) fn explorer_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

/// Formats a NUL-terminated UTF-16 argument string for `explorer.exe`.
/// Selects files and subdirectories in their parent folder; opens workspace
/// roots directly (including drive roots like `C:\`).
pub(super) fn explorer_reveal_argument(shown: &Path, open_directly: bool) -> Vec<u16> {
    let mut argument: Vec<u16> = if open_directly {
        "\"".encode_utf16().collect()
    } else {
        "/select,\"".encode_utf16().collect()
    };
    argument.extend(shown.as_os_str().encode_wide());
    argument.push('"' as u16);
    argument.push(0);
    argument
}

#[cfg(test)]
mod reveal_tests {
    use super::*;

    #[test]
    fn explorer_reveal_argument_selects_children_and_opens_roots() {
        let select_arg = explorer_reveal_argument(Path::new(r"C:\work\my dir\file.rs"), false);
        assert_eq!(
            String::from_utf16_lossy(&select_arg[..select_arg.len() - 1]),
            r#"/select,"C:\work\my dir\file.rs""#
        );
        let open_arg = explorer_reveal_argument(Path::new(r"C:\work\my dir"), true);
        assert_eq!(
            String::from_utf16_lossy(&open_arg[..open_arg.len() - 1]),
            r#""C:\work\my dir""#
        );
    }
}
