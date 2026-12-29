use super::*;

impl NativeIo {
    // Hold every directory in the absolute walk without delete sharing.
    // Newly created leaves use CREATE_NEW; existing leaves open without following
    // reparse points and are checked by handle, not by a separate canonicalize.
    #[cfg(test)]
    pub(super) fn locked(&self, relative: &str, allow_root: bool) -> io::Result<LockedPath> {
        self.locked_at(0, relative, allow_root)
    }

    pub(super) fn locked_at(
        &self,
        root_index: usize,
        relative: &str,
        allow_root: bool,
    ) -> io::Result<LockedPath> {
        let root = self.root(root_index)?;
        let mut path = root.path.clone();
        if relative.is_empty() {
            if !allow_root {
                return Err(denied("cannot mutate the workspace root"));
            }
        } else {
            for name in relative.split('/') {
                validate_name(name)?;
                path.push(name);
            }
        }
        let parent = if relative.is_empty() {
            path.as_path()
        } else {
            path.parent().unwrap()
        };
        let mut ancestors: Vec<_> = parent.ancestors().filter(|p| p.has_root()).collect();
        let mut dirs = Vec::with_capacity(ancestors.len());
        // ponytail: reuse the cached root-chain handles (try_clone) instead of
        // reopening every ancestor on every request; sub-root dirs still open fresh.
        let prefix_len = root.dirs.len();
        let mut index = 0usize;
        while let Some(dir) = ancestors.pop() {
            let handle = if index < prefix_len {
                match root.dirs[index].try_clone() {
                    Ok(file) => file,
                    Err(_) => open_dir(dir)?,
                }
            } else {
                open_dir(dir)?
            };
            dirs.push(handle);
            index += 1;
        }
        if final_path(&root.handle)? != root.path {
            return Err(denied("selected workspace moved"));
        }
        Ok(LockedPath { path, dirs })
    }

    pub(super) fn open_leaf(&self, path: &Path, options: &mut OpenOptions) -> io::Result<File> {
        let file = open_no_follow(path, options.share_mode(FILE_SHARE_READ.0))?;
        let opened = final_path(&file)?;
        if !self
            .roots()
            .iter()
            .any(|root| opened.starts_with(&root.path))
        {
            return Err(denied("opened path is outside selected workspace"));
        }
        Ok(file)
    }

    #[cfg(test)]
    pub(super) fn open_read(&self, relative: &str) -> io::Result<ReadSession> {
        self.open_read_at(0, relative)
    }

    pub(super) fn open_read_at(
        &self,
        root_index: usize,
        relative: &str,
    ) -> io::Result<ReadSession> {
        let entry = self.locked_at(root_index, relative, true)?;
        let file = self.open_leaf(&entry.path, OpenOptions::new().read(true))?;
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        Ok(ReadSession {
            file,
            offset: 0,
            size: metadata.len(),
        })
    }

    #[cfg(test)]
    pub(super) fn read(&self, relative: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        self.read_at(0, relative, max)
    }

    pub(super) fn read_at(
        &self,
        root_index: usize,
        relative: &str,
        max: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        let session = self.open_read_at(root_index, relative)?;
        if session.size > max {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        session.file.take(max + 1).read_to_end(&mut bytes)?;
        Ok((bytes.len() as u64 <= max).then_some(bytes))
    }

    #[cfg(test)]
    pub(super) fn read_session(&self, relative: &str) -> io::Result<ReadSession> {
        self.read_session_at(0, relative)
    }

    pub(super) fn read_session_at(
        &self,
        root_index: usize,
        relative: &str,
    ) -> io::Result<ReadSession> {
        let session = self.open_read_at(root_index, relative)?;
        if session.size > MAX_READ {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "file exceeds native read limit",
            ));
        }
        Ok(session)
    }

    pub(crate) fn write(
        entry: &LockedPath,
        payload: &[u8],
        create: bool,
        overwrite: bool,
    ) -> io::Result<bool> {
        let created = match leaf_metadata(&entry.path) {
            Ok(m) if m.is_dir() => return Err(io::ErrorKind::IsADirectory.into()),
            Ok(_) if !overwrite => return Err(io::ErrorKind::AlreadyExists.into()),
            Ok(_) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => true,
            Err(e) => return Err(e),
        };
        // Commit only fully written bytes; a failed save leaves the old file alone.
        // The rename never follows the destination leaf, even if another process swaps it.
        let name = format!(".native-io-{:032x}.tmp", rand::random::<u128>());
        let mut staged = create_child(
            entry.parent(),
            name.as_ref(),
            FILE_GENERIC_WRITE | DELETE,
            FILE_NON_DIRECTORY_FILE,
        )?;
        let result = (|| {
            staged.write_all(payload)?;
            staged.sync_all()?;
            rename_handle(&staged, entry, !created)
        })();
        if result.is_err() {
            if let Err(error) = mark_delete(&staged) {
                crate::host_log!("WARN", "native write cleanup: {error}");
            }
        }
        result.map(|()| created)
    }

    pub fn protocol(&self, request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
        let reply = |status, bytes, content_type| {
            Response::builder()
                .status(status)
                .header("access-control-allow-origin", &self.origin)
                .header("access-control-allow-methods", "POST, OPTIONS")
                .header("access-control-allow-headers", "content-type")
                .header("access-control-expose-headers", "native-io-status")
                .header("cache-control", "no-store")
                .header("content-type", content_type)
                .body(Cow::Owned(bytes))
                .expect("valid native response")
        };
        let error = |status: StatusCode, text: &str| {
            let mut response = reply(
                if status == StatusCode::NOT_FOUND {
                    StatusCode::OK
                } else {
                    status
                },
                text.as_bytes().to_vec(),
                "text/plain; charset=utf-8",
            );
            if status == StatusCode::NOT_FOUND {
                response
                    .headers_mut()
                    .insert("native-io-status", "404".parse().unwrap());
            }
            response
        };
        if request
            .headers()
            .get("origin")
            .and_then(|v| v.to_str().ok())
            != Some(self.origin.as_str())
            || request.uri().path().strip_prefix("/io/") != Some(self.channel.as_str())
        {
            return error(
                StatusCode::FORBIDDEN,
                "native I/O origin or capability denied",
            );
        }
        if request.method() == "OPTIONS" {
            return reply(StatusCode::NO_CONTENT, Vec::new(), "text/plain");
        }
        if request.method() != "POST" {
            return error(StatusCode::METHOD_NOT_ALLOWED, "expected POST");
        }
        let binary = request
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            == Some("application/octet-stream");
        let Some((metadata, bytes)) = split_body(request.body(), binary) else {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid or oversized native transfer",
            );
        };
        let Ok(data) = serde_json::from_slice::<Value>(metadata) else {
            return error(StatusCode::BAD_REQUEST, "invalid native I/O metadata");
        };
        let op = data["op"].as_str();
        // Listing distros needs no workspace path, and this handler already runs
        // on the protocol worker pool: wsl.exe must not block the UI thread.
        if op == Some("wsl-list") && !binary {
            return match crate::wsl::list_distros() {
                Ok(distros) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "distros": distros }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
            };
        }
        if op == Some("terminal-info") && !binary {
            let shells = crate::conpty::detect_available_shells();
            let default_shell = crate::conpty::load_default_shell();
            let key = crate::conpty::global().key();
            return reply(
                StatusCode::OK,
                serde_json::to_vec(&serde_json::json!({
                    "shells": shells,
                    "defaultShell": default_shell,
                    "key": key,
                }))
                .unwrap_or_default(),
                "application/json",
            );
        }
        if op == Some("terminal-set-default") && !binary {
            let shell = data["shell"].as_str().unwrap_or("");
            return match crate::conpty::save_default_shell(shell) {
                Ok(saved) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "defaultShell": saved }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(error) => reply(
                    StatusCode::BAD_REQUEST,
                    serde_json::to_vec(&serde_json::json!({ "error": error })).unwrap_or_default(),
                    "application/json",
                ),
            };
        }
        if op == Some("terminal-profiles-path") && !binary {
            return match crate::conpty::ensure_custom_profiles_file() {
                Ok(path) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "path": path.to_string_lossy() }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(error) => reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::to_vec(&serde_json::json!({ "error": error })).unwrap_or_default(),
                    "application/json",
                ),
            };
        }
        if op == Some("ssh-list") && !binary {
            let hosts = crate::ssh::list_config_hosts();
            return reply(
                StatusCode::OK,
                serde_json::to_vec(&serde_json::json!({ "hosts": hosts })).unwrap_or_default(),
                "application/json",
            );
        }
        if op == Some("ssh-add-host") && !binary {
            let command = data["command"].as_str().unwrap_or("");
            let alias = data["alias"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match crate::ssh::add_config_host_from_command(command, alias) {
                Ok(host) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "host": host })).unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::BAD_REQUEST, &message),
            };
        }
        if op == Some("ssh-remove-host") && !binary {
            let host = data["host"].as_str().unwrap_or("").trim();
            return match crate::ssh::remove_config_host(host) {
                Ok(removed) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "host": removed })).unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::BAD_REQUEST, &message),
            };
        }
        if op == Some("ssh-read-pubkey") && !binary {
            return match crate::ssh::read_default_ssh_public_key() {
                Ok((name, key)) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "name": name, "key": key }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::NOT_FOUND, &message),
            };
        }
        if (op == Some("container-list") || op == Some("container-list-all")) && !binary {
            let result = if op == Some("container-list-all") {
                crate::docker::list_all_containers()
            } else {
                crate::docker::list_running_containers()
            };
            return match result {
                Ok(containers) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "containers": containers }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
            };
        }
        if matches!(
            op,
            Some("container-stop" | "container-remove" | "container-start")
        ) && !binary
        {
            let container = data["container"].as_str().unwrap_or("").trim();
            let result = match op {
                Some("container-stop") => crate::docker::stop_container(container),
                Some("container-start") => crate::docker::start_container(container),
                _ => {
                    let force = data["force"].as_bool().unwrap_or(false);
                    crate::docker::remove_container(container, force)
                }
            };
            return match result {
                Ok(()) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({ "container": container }))
                        .unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::BAD_REQUEST, &message),
            };
        }
        if op == Some("container-logs") && !binary {
            let container = data["container"].as_str().unwrap_or("").trim();
            let tail = data["tail"].as_u64().unwrap_or(200).min(2000) as u32;
            return match crate::docker::container_logs(container, tail) {
                Ok(logs) => reply(
                    StatusCode::OK,
                    serde_json::to_vec(&serde_json::json!({
                        "container": container,
                        "logs": logs,
                    }))
                    .unwrap_or_default(),
                    "application/json",
                ),
                Err(message) => error(StatusCode::BAD_REQUEST, &message),
            };
        }
        if op == Some("recent-workspaces-list") && !binary {
            let entries: Vec<serde_json::Value> = self
                .vendor
                .as_deref()
                .map(crate::workspace_state::load_recent)
                .unwrap_or_default()
                .iter()
                .map(crate::workspace_state::recent_entry_summary)
                .collect();
            return reply(
                StatusCode::OK,
                serde_json::to_vec(&serde_json::json!({ "entries": entries })).unwrap_or_default(),
                "application/json",
            );
        }
        if op == Some("recent-workspaces-remove") && !binary {
            let Some(vendor) = self.vendor.as_deref() else {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "recent workspace store is unavailable",
                );
            };
            let Some(target) = crate::workspace_state::recent_entry_from_json(&data["entry"])
            else {
                return error(StatusCode::BAD_REQUEST, "invalid recent workspace entry");
            };
            let kept = crate::workspace_state::remove_recent(vendor, &target);
            if let Ok(exe) = std::env::current_exe() {
                crate::jump_list::sync_async(
                    exe,
                    vendor.to_path_buf(),
                    crate::data_root::root(vendor),
                );
            }
            let entries: Vec<serde_json::Value> = kept
                .iter()
                .map(crate::workspace_state::recent_entry_summary)
                .collect();
            return reply(
                StatusCode::OK,
                serde_json::to_vec(&serde_json::json!({ "entries": entries })).unwrap_or_default(),
                "application/json",
            );
        }
        if op == Some("recent-workspaces-clear") && !binary {
            let Some(vendor) = self.vendor.as_deref() else {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "recent workspace store is unavailable",
                );
            };
            let missing_only = data["missingOnly"].as_bool().unwrap_or(false);
            let (removed, kept) = if missing_only {
                crate::workspace_state::prune_missing_recent(vendor)
            } else {
                (crate::workspace_state::clear_recent(vendor), Vec::new())
            };
            if let Ok(exe) = std::env::current_exe() {
                crate::jump_list::sync_async(
                    exe,
                    vendor.to_path_buf(),
                    crate::data_root::root(vendor),
                );
            }
            let entries: Vec<serde_json::Value> = kept
                .iter()
                .map(crate::workspace_state::recent_entry_summary)
                .collect();
            return reply(
                StatusCode::OK,
                serde_json::to_vec(&serde_json::json!({
                    "removed": removed,
                    "entries": entries,
                }))
                .unwrap_or_default(),
                "application/json",
            );
        }
        if binary != (op == Some("write")) || data["path"].as_str().is_none() {
            return error(StatusCode::BAD_REQUEST, "invalid native operation or path");
        }
        let path = data["path"].as_str().unwrap();
        let root_index = data["rootIndex"].as_u64().unwrap_or(0) as usize;
        if op == Some("read") {
            return match self.read_at(root_index, path, SMALL) {
                Ok(Some(bytes)) => reply(StatusCode::OK, bytes, "application/octet-stream"),
                Ok(None) => reply(StatusCode::NO_CONTENT, Vec::new(), "text/plain"),
                Err(e) => error(status(&e), &e.to_string()),
            };
        }
        match self
            .operation(root_index, op, path, &data, bytes)
            .and_then(|v| Ok(serde_json::to_vec(&v)?))
        {
            Ok(bytes) => reply(StatusCode::OK, bytes, "application/json"),
            Err(e) => error(status(&e), &e.to_string()),
        }
    }

    pub(super) fn operation(
        &self,
        root_index: usize,
        op: Option<&str>,
        path: &str,
        data: &Value,
        bytes: &[u8],
    ) -> io::Result<Value> {
        let flag = |name: &str| {
            data[name]
                .as_bool()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
        };
        let entry = self.locked_at(root_index, path, matches!(op, Some("stat" | "readdir")))?;
        match op {
            Some("stat") => self.stat_entry(&entry),
            Some("readdir") => self.readdir_entry(&entry),
            Some("mkdir") => self.mkdir_entry(&entry),
            Some("write") => Ok(json!(Self::write(
                &entry,
                bytes,
                flag("create")?,
                flag("overwrite")?
            )?)),
            Some("rename") => self.rename_entry(root_index, path, &entry, data),
            Some("delete") => {
                let recursive = flag("recursive")?;
                let use_trash = data
                    .get("useTrash")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if use_trash {
                    trash_locked(&entry.path, recursive)?;
                } else {
                    delete_locked(&entry.path, recursive)?;
                }
                Ok(Value::Null)
            }
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    pub(super) fn stat_entry(&self, entry: &LockedPath) -> io::Result<Value> {
        let file = self.open_leaf(
            &entry.path,
            OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES.0),
        )?;
        let metadata = file.metadata()?;
        let millis = |time: io::Result<_>| {
            time.ok()
                .and_then(|time: std::time::SystemTime| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_millis())
        };
        Ok(json!({
            "type": if metadata.is_dir() { 2 } else { 1 },
            "ctime": millis(metadata.created()),
            "mtime": millis(metadata.modified()),
            "size": metadata.len(),
        }))
    }

    pub(super) fn readdir_entry(&self, entry: &LockedPath) -> io::Result<Value> {
        let directory = self.open_leaf(&entry.path, OpenOptions::new().read(true))?;
        if !directory.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let mut entries = Vec::new();
        for child in fs::read_dir(&entry.path)? {
            let child = child?;
            let name = child.file_name();
            let Some(name) = name.to_str().filter(|n| validate_name(n).is_ok()) else {
                continue;
            };
            match leaf_metadata(&child.path()) {
                Ok(metadata) => entries.push(json!([name, if metadata.is_dir() { 2 } else { 1 }])),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(json!(entries))
    }

    pub(super) fn mkdir_entry(&self, entry: &LockedPath) -> io::Result<Value> {
        match create_child(
            entry.parent(),
            entry.path.file_name().unwrap(),
            SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            FILE_DIRECTORY_FILE,
        ) {
            Ok(_) => Ok(json!(true)),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && leaf_metadata(&entry.path)?.is_dir() =>
            {
                Ok(json!(false))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn rename_entry(
        &self,
        root_index: usize,
        path: &str,
        entry: &LockedPath,
        data: &Value,
    ) -> io::Result<Value> {
        let to = data["to"].as_str().ok_or(io::ErrorKind::InvalidInput)?;
        let dest_root = data["toRootIndex"]
            .as_u64()
            .map_or(root_index, |index| index as usize);
        let dest = self.locked_at(dest_root, to, false)?;
        let source = self.open_leaf(
            &entry.path,
            OpenOptions::new().access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0),
        )?;
        if root_index == dest_root && path == to {
            return Ok(json!(false));
        }
        match leaf_metadata(&dest.path) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let overwrite = data["overwrite"]
            .as_bool()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        rename_handle(&source, &dest, overwrite)?;
        Ok(json!(true))
    }
}

pub(super) struct ReadSession {
    file: File,
    pub(super) offset: u64,
    pub(super) size: u64,
}

pub(super) struct ReadChunk {
    pub(super) bytes: Vec<u8>,
    pub(super) offset: u64,
    pub(super) size: u64,
    pub(super) done: bool,
}

impl ReadSession {
    pub(super) fn read_chunk(&mut self) -> io::Result<ReadChunk> {
        let length = (self.size - self.offset).min(MAX_TRANSFER);
        let mut bytes = Vec::with_capacity(length as usize);
        (&self.file).take(length).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != length {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file changed during native read",
            ));
        }
        let offset = self.offset;
        self.offset += length;
        Ok(ReadChunk {
            bytes,
            offset,
            size: self.size,
            done: self.offset == self.size,
        })
    }
}

#[derive(Default)]
pub(super) struct ReadControl {
    state: std::sync::Mutex<ReadControlState>,
    ready: std::sync::Condvar,
}

#[derive(Default)]
pub(super) struct ReadControlState {
    waiting_for: Option<u64>,
    cancelled: bool,
}

impl ReadControl {
    pub(super) fn delivered(&self, next_offset: Option<u64>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting_for = next_offset;
    }

    pub(super) fn acknowledge(&self, offset: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.waiting_for != Some(offset) {
            return false;
        }
        state.waiting_for = None;
        self.ready.notify_one();
        true
    }

    pub(super) fn cancel(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled = true;
        self.ready.notify_one();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    pub(super) fn wait_for_next(&self) -> bool {
        self.wait_for_next_timeout(READ_ACK_TIMEOUT)
    }

    pub(super) fn wait_for_next_timeout(&self, timeout: std::time::Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (mut state, elapsed) = self
            .ready
            .wait_timeout_while(state, timeout, |state| {
                state.waiting_for.is_some() && !state.cancelled
            })
            .unwrap_or_else(|e| e.into_inner());
        if elapsed.timed_out() && state.waiting_for.is_some() && !state.cancelled {
            state.cancelled = true;
        }
        !state.cancelled
    }
}

pub(super) type ReadSessions = Arc<std::sync::Mutex<HashMap<String, Arc<ReadControl>>>>;

pub(crate) struct LockedPath {
    path: PathBuf,
    dirs: Vec<File>,
}

impl LockedPath {
    pub(crate) fn new(path: &Path, create_parents: bool) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            path: path.to_owned(),
            dirs: Self::directory(parent, create_parents)?,
        })
    }

    // Keep every ancestor pinned until the operation completes, including directories
    // created relative to a checked parent. A junction is never traversed.
    pub(crate) fn directory(path: &Path, create: bool) -> io::Result<Vec<File>> {
        let mut ancestors: Vec<_> = path.ancestors().filter(|p| p.has_root()).collect();
        let mut dirs = Vec::with_capacity(ancestors.len());
        while let Some(path) = ancestors.pop() {
            let dir = match open_dir(path) {
                Ok(dir) => dir,
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    let parent = dirs.last().ok_or(io::ErrorKind::NotFound)?;
                    match create_child(
                        parent,
                        path.file_name().ok_or(io::ErrorKind::InvalidInput)?,
                        SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY,
                        FILE_DIRECTORY_FILE,
                    ) {
                        Ok(dir) => dir,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            open_dir(path)?
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            dirs.push(dir);
        }
        if dirs.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(dirs)
    }

    pub(super) fn parent(&self) -> &File {
        self.dirs.last().unwrap()
    }
}

/// Extension-host URIs arrive percent-encoded ("d%3A/..." for "d:/...");
/// decode them before matching the advertised roots. Invalid escapes stay raw.
pub(crate) fn decode_percent(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

pub(crate) fn validate_name(name: &str) -> io::Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if reserved
        || name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c < ' ' || "\\:<>|*?\"".contains(c))
    {
        Err(denied("invalid workspace-relative path"))
    } else {
        Ok(())
    }
}

pub(crate) fn open_no_follow(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    reject_reparse(&file.metadata()?)?;
    Ok(file)
}

pub(super) fn reject_reparse(m: &fs::Metadata) -> io::Result<()> {
    if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        Err(denied("workspace reparse points are not allowed"))
    } else {
        Ok(())
    }
}

pub(crate) fn leaf_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let m = fs::symlink_metadata(path)?;
    reject_reparse(&m)?;
    Ok(m)
}

pub(crate) fn open_dir(path: &Path) -> io::Result<File> {
    let file = open_no_follow(
        path,
        OpenOptions::new()
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .access_mode(FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0),
    )?;
    if !file.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(file)
}

pub(super) fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

pub(super) fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0; 260];
    loop {
        // SAFETY: live file handle and initialized writable wide buffer.
        let len =
            unsafe { GetFinalPathNameByHandleW(handle(file), &mut buf, VOLUME_NAME_DOS) } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buf.len() {
            return Ok(OsString::from_wide(&buf[..len]).into());
        }
        buf.resize(len + 1, 0);
    }
}

pub(super) fn check_status(status: NTSTATUS) -> io::Result<()> {
    if status.0 >= 0 {
        return Ok(());
    }
    // SAFETY: conversion takes an NTSTATUS value and touches no caller memory.
    Err(io::Error::from_raw_os_error(
        unsafe { RtlNtStatusToDosError(status) } as i32,
    ))
}

pub(super) fn create_child(
    parent: &File,
    name: &std::ffi::OsStr,
    access: FILE_ACCESS_RIGHTS,
    kind: NTCREATEFILE_CREATE_OPTIONS,
) -> io::Result<File> {
    let mut name: Vec<_> = name.encode_wide().collect();
    let length = u16::try_from(size_of_val(name.as_slice())).map_err(io::Error::other)?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: PWSTR(name.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: handle(parent),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut file = HANDLE::default();
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: buffers and the checked parent handle stay live through this
    // synchronous call. CREATE cannot open an existing name or follow a reparse point.
    unsafe {
        check_status(NtCreateFile(
            &mut file,
            access,
            &attributes,
            &mut io_status,
            None,
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            FILE_CREATE,
            kind | FILE_SYNCHRONOUS_IO_NONALERT,
            None,
            0,
        ))?;
        Ok(File::from_raw_handle(file.0))
    }
}

pub(crate) fn rename_handle(file: &File, to: &LockedPath, overwrite: bool) -> io::Result<()> {
    let name: Vec<_> = to.path.file_name().unwrap().encode_wide().collect();
    let size = (offset_of!(FILE_RENAME_INFO, FileName) + size_of_val(name.as_slice()))
        .max(size_of::<FILE_RENAME_INFO>());
    // A u64 buffer provides Windows' required struct alignment and zeroed padding.
    let mut storage = vec![0u64; size.div_ceil(size_of::<u64>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: the name fits the trailing field, the checked destination directory
    // remains live, and our synchronous file handle keeps the call non-pending.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = overwrite;
        (*info).RootDirectory = handle(to.parent());
        (*info).FileNameLength = size_of_val(name.as_slice()) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            name.len(),
        );
        let status = NtSetInformationFile(
            handle(file),
            &mut io_status,
            info.cast(),
            size as u32,
            FileRenameInformation,
        );
        check_status(status)
    }
}

pub(crate) fn open_for_change(path: &Path) -> io::Result<File> {
    open_no_follow(
        path,
        OpenOptions::new()
            .share_mode(FILE_SHARE_READ.0)
            .access_mode(DELETE.0 | FILE_READ_ATTRIBUTES.0 | FILE_LIST_DIRECTORY.0),
    )
}

// The caller pins the parent; recursion holds each opened directory until done.
pub(crate) fn delete_locked(path: &Path, recursive: bool) -> io::Result<()> {
    let file = open_for_change(path)?;
    if file.metadata()?.is_dir() && recursive {
        for entry in fs::read_dir(path)? {
            delete_locked(&entry?.path(), true)?;
        }
    }
    mark_delete(&file)
}

pub(crate) fn strip_verbatim_prefix(path: &Path) -> OsString {
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    let unc_prefix: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if raw.starts_with(&unc_prefix) {
        let mut out = Vec::with_capacity(raw.len() - 6);
        out.push(b'\\' as u16);
        out.push(b'\\' as u16);
        out.extend_from_slice(&raw[8..]);
        return OsString::from_wide(&out);
    }
    let dos_prefix: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if raw.starts_with(&dos_prefix) {
        return OsString::from_wide(&raw[4..]);
    }
    path.as_os_str().to_os_string()
}

/// Moves a verified leaf file or directory into the Windows Recycle Bin.
pub(crate) fn trash_locked(path: &Path, recursive: bool) -> io::Result<()> {
    let file = open_for_change(path)?;
    let is_dir = file.metadata()?.is_dir();
    if is_dir && !recursive && fs::read_dir(path)?.next().is_some() {
        return Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty));
    }
    // Release the leaf handle before Shell moves it to the Recycle Bin.
    drop(file);
    // Re-verify the leaf is still a plain (non-reparse) entry right before Shell
    // acts on the path name. A narrow TOCTOU window remains because Shell cannot
    // recycle an open handle.
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink()
        || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Recycle Bin target is a link",
        ));
    }
    let display_path = strip_verbatim_prefix(path);
    let mut wide: Vec<u16> = display_path.encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid path for Recycle Bin",
        ));
    }
    wide.push(0);
    wide.push(0);
    // Include FOF_WANTNUKEWARNING so Windows prompts before any permanent fallback
    // when an item cannot be recycled (e.g. exceeds Recycle Bin capacity).
    let flags =
        FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING;
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: flags.0 as u16,
        ..Default::default()
    };
    // SAFETY: `wide` is double-NUL-terminated UTF-16 and lives across the synchronous call.
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(io::Error::other(format!(
            "failed to move item to Recycle Bin (code {code})"
        )));
    }
    Ok(())
}

pub(super) fn mark_delete(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: live handle with DELETE access; the call consumes info synchronously.
    unsafe {
        SetFileInformationByHandle(
            handle(file),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    }
    .map_err(win_error)
}

pub(super) fn split_body(body: &[u8], binary: bool) -> Option<(&[u8], &[u8])> {
    if !binary {
        return (body.len() <= MAX_METADATA).then_some((body, &[]));
    }
    let size = u32::from_le_bytes(body.get(..4)?.try_into().ok()?) as usize;
    if size > MAX_METADATA {
        return None;
    }
    let (metadata, bytes) = body.get(4..)?.split_at_checked(size)?;
    (bytes.len() as u64 <= MAX_TRANSFER).then_some((metadata, bytes))
}

pub(super) fn status(e: &io::Error) -> StatusCode {
    match e.kind() {
        io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        io::ErrorKind::AlreadyExists => StatusCode::CONFLICT,
        io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        io::ErrorKind::IsADirectory => StatusCode::UNPROCESSABLE_ENTITY,
        io::ErrorKind::NotADirectory => StatusCode::FAILED_DEPENDENCY,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
