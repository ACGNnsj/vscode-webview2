//! Native workspace I/O. Register before building Wry and retain Registration on the UI thread.
#[path = "native_watch.rs"]
mod native_watch;
pub(crate) use native_watch::Watch;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem::{offset_of, size_of, size_of_val},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
    thread,
    time::UNIX_EPOCH,
};
use webview2_com::{
    take_pwstr, Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, WebMessageReceivedEventHandler,
};
use windows::{
    core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR},
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FileRenameInformation, NtCreateFile, NtSetInformationFile, FILE_CREATE,
            FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT,
            NTCREATEFILE_CREATE_OPTIONS,
        },
    },
    Win32::{
        Foundation::{
            RtlNtStatusToDosError, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
            UNICODE_STRING,
        },
        Storage::FileSystem::{
            FileDispositionInfo, GetFinalPathNameByHandleW, SetFileInformationByHandle, DELETE,
            FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
            FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE, VOLUME_NAME_DOS,
        },
        System::{
            Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
            IO::IO_STATUS_BLOCK,
        },
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FileOpenDialog, FileSaveDialog, IFileOpenDialog,
            IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, ShellExecuteW,
            FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
            FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        },
        UI::WindowsAndMessaging::SW_SHOWNORMAL,
    },
};
use wry::{
    http::{Request, Response, StatusCode},
    WebView, WebViewBuilder, WebViewExtWindows,
};

const SMALL: u64 = 64 * 1024;
const MAX_TRANSFER: u64 = 64 * 1024 * 1024;
const MAX_READ: u64 = 1024 * 1024 * 1024;
const READ_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35);
const MAX_METADATA: usize = 16 * 1024;
pub const MAX_PROTOCOL_BODY: usize = MAX_TRANSFER as usize + MAX_METADATA + 4;
const SCRIPT: &str = include_str!("../../scripts/native-io.js");

type ChangesCallback =
    dyn Fn(Vec<(u32, String, u8)>, std::sync::mpsc::Sender<()>) -> bool + Send + Sync;
type WatchCallbacks = Arc<std::sync::Mutex<Vec<(u64, Arc<ChangesCallback>)>>>;

/// The host callbacks one web message may use.
struct HostCallbacks<'a> {
    open_files: &'a dyn Fn(String, Value),
    save_request: &'a dyn Fn(String, Value),
    open_folder: &'a dyn Fn(String, Value),
    secret: &'a dyn Fn(String, Value),
    wait: &'a dyn Fn(String),
    roots_request: &'a dyn Fn(String, Vec<PathBuf>),
    update_request: &'a dyn Fn(String),
}

#[derive(Clone)]
pub struct NativeIo {
    roots: Arc<std::sync::RwLock<Vec<Arc<Root>>>>,
    /// Folders this window may serve: its target, a folder the user picked in
    /// a native dialog, or a folder it navigated to. The page's root list is
    /// accepted only for these.
    allowed_roots: Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
    /// One watcher per window and root, restarted when either list changes.
    watches: Arc<std::sync::Mutex<Vec<native_watch::Watch>>>,
    /// Serializes root swaps, watcher restarts and window registration changes.
    update: Arc<std::sync::Mutex<()>>,
    watch_changes: WatchCallbacks,
    watch_seq: Arc<std::sync::atomic::AtomicU64>,
    origin: String,
    channel: String,
    script: String,
    transfers: Limiter,
    external: ExternalFiles,
}

/// One allowed workspace root: its finalized path, the directory handle that
/// proves it, and the cached ancestor chain used for locked opens.
struct Root {
    path: PathBuf,
    handle: File,
    dirs: Vec<File>,
}

/// The URI path form of a host path (`/d:/Work`), matching the Workbench's
/// folder URIs: forward slashes and a lowercase drive letter.
fn uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace(char::from(92), "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    if raw.as_bytes().get(1) == Some(&58) {
        format!("/{}{}", raw[..1].to_lowercase(), &raw[1..])
    } else {
        raw.to_owned()
    }
}

/// Opens every root in order. Indices are positional and must match the
/// page's own root table, so duplicates are kept rather than folded.
fn open_roots(paths: impl IntoIterator<Item = PathBuf>) -> io::Result<Vec<Arc<Root>>> {
    let mut opened: Vec<Arc<Root>> = Vec::new();
    for path in paths {
        // The page names roots as URI paths; validate before touching disk.
        let path = host_root(&path)?;
        let handle = open_dir(&path)?;
        let path = final_path(&handle)?;
        let dirs = LockedPath::directory(&path, false)?;
        opened.push(Arc::new(Root { path, handle, dirs }));
    }
    Ok(opened)
}

/// The page sends URI paths (`/d:/work`); the host needs an absolute Windows
/// path. Anything else is refused instead of resolved against a drive CWD.
fn host_root(path: &Path) -> io::Result<PathBuf> {
    let text = path.to_string_lossy();
    let converted = match text.strip_prefix('/') {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    };
    if !converted.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace root is not absolute",
        ));
    }
    // The rest of the host refuses UNC workspaces; a network share must not
    // enter through the page's root update either. Allow the local disk forms
    // instead of denying UNC kinds one by one: `\\.\UNC\...` is DeviceNS and
    // `\\?\GLOBALROOT\Device\Mup\...` is Verbatim, both network paths.
    let local = matches!(
        converted.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    if !local {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace root must be a local disk path",
        ));
    }
    Ok(converted)
}

/// The root table injected into the page script.
fn roots_json(roots: &[Arc<Root>]) -> String {
    let value: Vec<Value> = roots
        .iter()
        .enumerate()
        .map(|(index, root)| json!({"index": index, "path": uri_path(&root.path)}))
        .collect();
    serde_json::to_string(&value).unwrap_or_else(|_| "[]".to_owned())
}

pub type ExternalFiles = Arc<std::sync::Mutex<Vec<PathBuf>>>;

/// Bounds concurrent transfers without failing the surplus. The Workbench opens
/// dozens of them at once during startup, so a hard cap turned into HTTP 503.
#[derive(Clone)]
pub(crate) struct Limiter(Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>);

impl Limiter {
    fn new(permits: usize) -> Self {
        Self(Arc::new((
            std::sync::Mutex::new(permits),
            std::sync::Condvar::new(),
        )))
    }

    fn acquire(&self) -> Permit {
        let (lock, ready) = &*self.0;
        let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = ready.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        Permit(self.clone())
    }
}

pub(crate) struct Permit(Limiter);

impl Drop for Permit {
    fn drop(&mut self) {
        let (lock, ready) = &*self.0 .0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        ready.notify_one();
    }
}

struct ReadSession {
    file: File,
    offset: u64,
    size: u64,
}

struct ReadChunk {
    bytes: Vec<u8>,
    offset: u64,
    size: u64,
    done: bool,
}

impl ReadSession {
    fn read_chunk(&mut self) -> io::Result<ReadChunk> {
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
struct ReadControl {
    state: std::sync::Mutex<ReadControlState>,
    ready: std::sync::Condvar,
}

#[derive(Default)]
struct ReadControlState {
    waiting_for: Option<u64>,
    cancelled: bool,
}

impl ReadControl {
    fn delivered(&self, next_offset: Option<u64>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting_for = next_offset;
    }

    fn acknowledge(&self, offset: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.waiting_for != Some(offset) {
            return false;
        }
        state.waiting_for = None;
        self.ready.notify_one();
        true
    }

    fn cancel(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled = true;
        self.ready.notify_one();
    }

    fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    fn wait_for_next(&self) -> bool {
        self.wait_for_next_timeout(READ_ACK_TIMEOUT)
    }

    fn wait_for_next_timeout(&self, timeout: std::time::Duration) -> bool {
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

type ReadSessions = Arc<std::sync::Mutex<HashMap<String, Arc<ReadControl>>>>;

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

    fn parent(&self) -> &File {
        self.dirs.last().unwrap()
    }
}

impl NativeIo {
    pub fn new(workspace: impl AsRef<Path>, origin: &str) -> io::Result<Self> {
        Self::with_roots([workspace.as_ref().to_path_buf()], origin)
    }

    /// Opens several workspace roots. Every root gets its own proven path and
    /// handle chain; requests address one by index.
    pub fn with_roots(roots: impl IntoIterator<Item = PathBuf>, origin: &str) -> io::Result<Self> {
        Self::with_shared_roots(roots, origin, None, None)
    }

    /// A second file service for one window. It owns its roots, watches and
    /// read sessions, while sharing the process channel (one extension-host
    /// script is served to every window) and the external-file grants (one
    /// Workbench tree serves them all).
    pub fn window(&self, roots: impl IntoIterator<Item = PathBuf>) -> io::Result<Self> {
        Self::with_shared_roots(
            roots,
            &self.origin,
            Some(self.channel.clone()),
            Some(self.external.clone()),
        )
    }

    fn with_shared_roots(
        roots: impl IntoIterator<Item = PathBuf>,
        origin: &str,
        channel: Option<String>,
        external: Option<ExternalFiles>,
    ) -> io::Result<Self> {
        let uri: wry::http::Uri = origin.parse().map_err(io::Error::other)?;
        if uri.scheme_str() != Some("http")
            || uri.host() != Some("localhost")
            || uri.port_u16().is_none()
        {
            return Err(io::Error::other(
                "native I/O requires the localhost Workbench origin",
            ));
        }
        let origin = format!("http://localhost:{}", uri.port_u16().unwrap());
        let opened: Vec<Arc<Root>> = open_roots(roots)?;
        let channel =
            channel.unwrap_or_else(|| format!("native-io-{:032x}", rand::random::<u128>()));
        let script = SCRIPT
            .replace("__NATIVE_IO_CHANNEL__", &channel)
            .replace("__NATIVE_IO_ORIGIN__", &origin)
            .replace("__NATIVE_IO_ROOTS__", &roots_json(&opened));
        let allowed_roots = opened.iter().map(|root| root.path.clone()).collect();
        Ok(Self {
            roots: Arc::new(std::sync::RwLock::new(opened)),
            allowed_roots: Arc::new(std::sync::Mutex::new(allowed_roots)),
            watches: Arc::new(std::sync::Mutex::new(Vec::new())),
            update: Arc::new(std::sync::Mutex::new(())),
            watch_changes: Arc::new(std::sync::Mutex::new(Vec::new())),
            watch_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            origin,
            channel,
            script,
            transfers: Limiter::new(16),
            external: external.unwrap_or_default(),
        })
    }

    fn roots(&self) -> Vec<Arc<Root>> {
        self.roots
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn root(&self, index: usize) -> io::Result<Arc<Root>> {
        self.roots()
            .get(index)
            .cloned()
            .ok_or_else(|| denied("unknown workspace root"))
    }

    /// Records folders this window may serve. Only the window target, a folder
    /// the user picked in a native dialog, and a folder the window navigated to
    /// reach this.
    pub fn allow_roots(&self, paths: &[PathBuf]) -> io::Result<()> {
        let mut allowed = self
            .allowed_roots
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for path in paths {
            let path = host_root(path)?;
            allowed.insert(path.canonicalize()?);
        }
        Ok(())
    }

    /// Replaces the served roots (the Workbench added or removed folders).
    /// Every root is opened and proven before the old list is swapped out, so
    /// a bad entry leaves the previous handles in place.
    pub fn set_roots(&self, paths: &[PathBuf]) -> io::Result<()> {
        if paths.len() > 32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "native I/O root count out of bounds",
            ));
        }
        // The page can name any path; only folders this window was allowed to
        // serve may enter the jail. One unauthorized entry rejects the list.
        {
            let allowed = self
                .allowed_roots
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for path in paths {
                let canonical = host_root(path)
                    .and_then(|path| path.canonicalize())
                    .map_err(|_| denied("workspace root is not authorized"))?;
                if !allowed.contains(&canonical) {
                    return Err(denied("workspace root is not authorized"));
                }
            }
        }
        let opened = open_roots(paths.iter().cloned())?;
        // The swap and the watcher restart are one step: a concurrent window
        // attach or drop must not interleave with them.
        let _update = self
            .update
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *self
            .roots
            .write()
            .unwrap_or_else(|error| error.into_inner()) = opened;
        self.restart_watches();
        Ok(())
    }

    /// (Re)starts one watcher per root with the registered change callback.
    fn restart_watches(&self) {
        let callbacks = self
            .watch_changes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut watches = self
            .watches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        watches.clear();
        if callbacks.is_empty() {
            return;
        }
        for (index, root) in self.roots().iter().enumerate() {
            for (_, callback) in &callbacks {
                let callback = callback.clone();
                match Watch::start(&root.path, true, move |batch, stop| {
                    let batch: Vec<(u32, String, u8)> = batch
                        .into_iter()
                        .map(|(path, kind)| (index as u32, path, kind))
                        .collect();
                    let (ack, delivered) = std::sync::mpsc::channel();
                    if !callback(batch, ack) {
                        return false;
                    }
                    // Wait for the UI to consume the batch before posting another one.
                    loop {
                        match delivered.recv_timeout(std::time::Duration::from_millis(100)) {
                            Ok(()) => return true,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                                if !stop.load(std::sync::atomic::Ordering::Relaxed) => {}
                            Err(_) => return false,
                        }
                    }
                }) {
                    Ok(watch) => watches.push(watch),
                    Err(error) => eprintln!("workspace watch unavailable: {error}"),
                }
            }
        }
    }

    pub fn external_files(&self) -> ExternalFiles {
        self.external.clone()
    }

    /// Grants one save target so the Workbench can create it before it exists.
    pub fn register_external_target(&self, path: &Path, authority: &str) -> io::Result<Value> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        // Lock the target itself: a save target directly under a drive root has
        // no parent of its own, and LockedPath derives and pins the parent.
        let _locked = LockedPath::new(path, false)?;
        if let Ok(metadata) = leaf_metadata(path) {
            if !metadata.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let path = final_path(&open_dir(parent)?)?.join(name);
        let mut grants = self.external.lock().unwrap();
        if !grants.contains(&path) {
            grants.push(path.clone());
        }
        Ok(uri(&path, authority))
    }

    pub fn register_external_file(&self, path: &Path, authority: &str) -> io::Result<Value> {
        let _locked = LockedPath::new(path, false)?;
        let file = open_no_follow(path, OpenOptions::new().read(true))?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = final_path(&file)?;
        let mut grants = self.external.lock().unwrap();
        if !grants.contains(&path) {
            grants.push(path.clone());
        }
        Ok(uri(&path, authority))
    }

    /// The same script is also loaded as a built-in web extension, where it
    /// registers the native commands and listens for update/drop broadcasts.
    pub fn extension_script(&self) -> &str {
        &self.script
    }

    pub fn register<'a>(&self, builder: WebViewBuilder<'a>) -> WebViewBuilder<'a> {
        let state = self.clone();
        // ponytail: fixed pool of 8 protocol workers instead of a thread per
        // request; raise the count if startup queueing shows up in timing.
        let (jobs, queue) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let queue = Arc::new(std::sync::Mutex::new(queue));
        for _ in 0..8 {
            let queue = queue.clone();
            thread::spawn(move || loop {
                let job = {
                    let lock = queue.lock().unwrap_or_else(|e| e.into_inner());
                    lock.recv()
                };
                match job {
                    Ok(job) => job(),
                    Err(_) => break,
                }
            });
        }
        builder
            .with_asynchronous_custom_protocol("nativeio".into(), move |_, request, responder| {
                let state = state.clone();
                // The Workbench opens dozens of transfers at once on startup;
                // queue past the limit instead of failing the request.
                let job: Box<dyn FnOnce() + Send> = Box::new(move || {
                    let _permit = state.transfers.acquire();
                    responder.respond(state.protocol(request));
                });
                if let Err(error) = jobs.send(job) {
                    thread::spawn(move || error.0());
                }
            })
            .with_initialization_script_for_main_only(self.script.clone(), false)
    }

    fn allowed_source(&self, source: &str) -> bool {
        source.parse::<wry::http::Uri>().ok().is_some_and(|u| {
            u.scheme_str() == Some("http")
                && u.authority()
                    .is_some_and(|a| format!("http://{a}") == self.origin)
        })
    }

    // Hold every directory in the absolute walk without delete sharing.
    // Newly created leaves use CREATE_NEW; existing leaves open without following
    // reparse points and are checked by handle, not by a separate canonicalize.
    #[cfg(test)]
    fn locked(&self, relative: &str, allow_root: bool) -> io::Result<LockedPath> {
        self.locked_at(0, relative, allow_root)
    }

    fn locked_at(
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

    fn open_leaf(&self, path: &Path, options: &mut OpenOptions) -> io::Result<File> {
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
    fn open_read(&self, relative: &str) -> io::Result<ReadSession> {
        self.open_read_at(0, relative)
    }

    fn open_read_at(&self, root_index: usize, relative: &str) -> io::Result<ReadSession> {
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
    fn read(&self, relative: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        self.read_at(0, relative, max)
    }

    fn read_at(&self, root_index: usize, relative: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        let session = self.open_read_at(root_index, relative)?;
        if session.size > max {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        session.file.take(max + 1).read_to_end(&mut bytes)?;
        Ok((bytes.len() as u64 <= max).then_some(bytes))
    }

    #[cfg(test)]
    fn read_session(&self, relative: &str) -> io::Result<ReadSession> {
        self.read_session_at(0, relative)
    }

    fn read_session_at(&self, root_index: usize, relative: &str) -> io::Result<ReadSession> {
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
                eprintln!("native write cleanup: {error}");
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

    fn operation(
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
                delete_locked(&entry.path, flag("recursive")?)?;
                Ok(Value::Null)
            }
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    fn stat_entry(&self, entry: &LockedPath) -> io::Result<Value> {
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

    fn readdir_entry(&self, entry: &LockedPath) -> io::Result<Value> {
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

    fn mkdir_entry(&self, entry: &LockedPath) -> io::Result<Value> {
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

    fn rename_entry(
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

    #[allow(clippy::too_many_arguments)] // ponytail: callbacks one per host feature; a struct when a ninth arrives
    pub fn attach(
        &self,
        webview: &WebView,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        open_files: impl Fn(String, Value) + Send + 'static,
        open_folder: impl Fn(String, Value) + Send + 'static,
        secret: impl Fn(String, Value) + Send + 'static,
        wait: impl Fn(String) + Send + 'static,
        roots_request: impl Fn(String, Vec<PathBuf>) + Send + 'static,
        save_request: impl Fn(String, Value) + Send + 'static,
        changes: impl Fn(Vec<(u32, String, u8)>, std::sync::mpsc::Sender<()>) -> bool
            + Send
            + Sync
            + 'static,
        update_request: impl Fn(String) + Send + 'static,
    ) -> windows::core::Result<Registration> {
        let state = self.clone();
        let sessions = ReadSessions::default();
        let session_events = sessions.clone();
        let environment: ICoreWebView2Environment12 = webview.environment().cast()?;
        // SAFETY: Wry created the controller on this UI apartment; this method and
        // its callback remain on that apartment and retain all COM owners.
        let core = unsafe { webview.controller().CoreWebView2()? };
        let controller = webview.controller().clone();
        let mut token = 0;
        let handler = WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
            let (Some(sender), Some(args)) = (sender, args) else {
                return Ok(());
            };
            let mut source = PWSTR::null();
            // SAFETY: output is initialized, WebView2 owns the returned COM allocation.
            unsafe {
                args.Source(&mut source)?;
            }
            let source = take_pwstr(source);
            if !state.allowed_source(&source) {
                return Ok(());
            }
            let mut text = PWSTR::null();
            // SAFETY: same output allocation contract as Source.
            unsafe {
                args.WebMessageAsJson(&mut text)?;
            }
            let text = take_pwstr(text);
            let Some(data) = parse_web_message(&text) else {
                return Ok(());
            };
            if data["channel"].as_str() != Some(&state.channel) {
                return Ok(());
            }
            Self::dispatch_message(
                &HostCallbacks {
                    open_files: &open_files,
                    save_request: &save_request,
                    open_folder: &open_folder,
                    secret: &secret,
                    wait: &wait,
                    roots_request: &roots_request,
                    update_request: &update_request,
                },
                state.clone(),
                sender,
                args,
                session_events.clone(),
                deliver.clone(),
                data,
            )?;
            Ok(())
        }));
        // SAFETY: callback ownership retained by WebView2 until removal in Drop.
        unsafe {
            core.add_WebMessageReceived(&handler, &mut token)?;
        }
        let watch_id = self
            .watch_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let _update = self
                .update
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.watch_changes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((watch_id, Arc::new(changes)));
            self.restart_watches();
        }
        Ok(Registration {
            watch_id,
            core,
            controller,
            token,
            environment,
            state: self.clone(),
            sessions,
        })
    }

    /// Routes one web message from the Workbench page to its handler.
    fn dispatch_message(
        callbacks: &HostCallbacks<'_>,
        state: NativeIo,
        sender: ICoreWebView2,
        args: ICoreWebView2WebMessageReceivedEventArgs,
        session_events: ReadSessions,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        data: Value,
    ) -> windows::core::Result<()> {
        let kind = data["kind"].as_str().unwrap_or("").to_owned();
        match kind.as_str() {
            "native-io-open-files" => Self::open_files_message(callbacks.open_files, data),
            "native-io-save-file" => Self::save_file_message(callbacks.save_request, data),
            "native-io-open-folder" => Self::open_folder_message(callbacks.open_folder, data),
            "native-io-open-wsl" => Self::open_wsl_message(callbacks.open_folder, data),
            _ if kind.starts_with("native-io-secret-") => {
                Self::secret_message(callbacks.secret, data)
            }
            "native-io-wait-done" => Self::wait_done_message(callbacks.wait, data),
            "native-io-roots" => Self::roots_message(callbacks.roots_request, data),
            "native-io-update-download" | "native-io-update-check" | "native-io-update-apply" => {
                Self::update_message(callbacks.update_request, &kind)
            }
            "native-io-reveal" => Self::reveal_message(state, data),
            "native-io-drop" => Self::drop_message(state, sender, args),
            "native-io-drop-uri" => Self::drop_uri_message(state, sender, data),
            "native-io-read-next" => Self::read_next_message(session_events, data),
            "native-io-read-cancel" => Self::read_cancel_message(session_events, data),
            "native-io-read" => Self::read_message(state, session_events, deliver.clone(), data),
            _ => Ok(()),
        }
    }

    fn open_files_message(
        open_files: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived:
        // WebView2 waits for this callback before continuing its UI work.
        open_files(id.to_owned(), data.clone());

        Ok(())
    }

    fn save_file_message(
        save_request: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived.
        save_request(id.to_owned(), data.clone());

        Ok(())
    }

    fn open_folder_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // A modal shell dialog must not run inside WebMessageReceived.
        open_folder(id.to_owned(), data.clone());

        Ok(())
    }

    /// A WSL open already chose its distro and Linux folder in the Workbench,
    /// so no Windows picker runs: the request only names the remote target.
    /// The app's open-folder handler reads the `wslDistro`/`wslFolder` keys.
    fn open_wsl_message(
        open_folder: &dyn Fn(String, Value),
        data: Value,
    ) -> windows::core::Result<()> {
        open_folder(
            String::new(),
            serde_json::json!({
                "wslDistro": data["distro"],
                "wslFolder": data["folder"],
            }),
        );
        Ok(())
    }

    fn secret_message(secret: &dyn Fn(String, Value), data: Value) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        // DPAPI and the secrets file run on the app thread, not here.
        secret(id.to_owned(), data.clone());

        Ok(())
    }

    fn wait_done_message(wait: &dyn Fn(String), data: Value) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        wait(id.to_owned());

        Ok(())
    }

    fn roots_message(
        roots_request: &dyn Fn(String, Vec<PathBuf>),
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let roots: Vec<PathBuf> = data["roots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|root| root["path"].as_str())
            .map(PathBuf::from)
            .collect();
        // Opening the roots and restarting their watchers is slow disk
        // work; the roots worker answers with native-io-roots-result.
        roots_request(id.to_owned(), roots);

        Ok(())
    }

    fn update_message(update_request: &dyn Fn(String), kind: &str) -> windows::core::Result<()> {
        match kind {
            "native-io-update-download" => {
                update_request("download".to_owned());
            }
            "native-io-update-check" => {
                update_request("check".to_owned());
            }
            "native-io-update-apply" => {
                update_request("apply".to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn reveal_message(state: NativeIo, data: Value) -> windows::core::Result<()> {
        let Some(path) = data["path"].as_str() else {
            return Ok(());
        };
        if let Err(error) = state.reveal(path) {
            eprintln!("reveal in explorer: {error}");
        }

        Ok(())
    }

    fn drop_message(
        state: NativeIo,
        sender: ICoreWebView2,
        args: ICoreWebView2WebMessageReceivedEventArgs,
    ) -> windows::core::Result<()> {
        let result = state.drop_paths(&args).map(|(paths, resources)| json!({"kind": "native-io-drop", "channel": state.channel, "paths": paths, "resources": resources}));
        match result {
            Ok(value) => post(&sender, &value)?,
            Err(e) => eprintln!("native drop: {e}"),
        }

        Ok(())
    }

    fn drop_uri_message(
        state: NativeIo,
        sender: ICoreWebView2,
        data: Value,
    ) -> windows::core::Result<()> {
        let (paths, resources, error) = match state.drop_uris(&data["uris"]) {
            Ok((paths, resources)) => (paths, resources, None),
            Err(error) => (Vec::new(), Vec::new(), Some(error)),
        };
        let mut value = json!({
            "kind": "native-io-drop",
            "channel": state.channel,
            "paths": paths,
            "resources": resources
        });
        if let Some(error) = error {
            value["error"] = error.into();
        }
        post(&sender, &value)?;

        Ok(())
    }

    fn read_next_message(session_events: ReadSessions, data: Value) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let Some(offset) = data["offset"].as_u64() else {
            return Ok(());
        };
        let control = session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned();
        if let Some(control) = control {
            control.acknowledge(offset);
        }

        Ok(())
    }

    fn read_cancel_message(session_events: ReadSessions, data: Value) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let control = session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        if let Some(control) = control {
            control.cancel();
        }

        Ok(())
    }

    fn read_message(
        state: NativeIo,
        session_events: ReadSessions,
        deliver: impl Fn(LargeRead) + Clone + Send + 'static,
        data: Value,
    ) -> windows::core::Result<()> {
        let Some(id) = data["id"].as_str().filter(|id| id.len() < 128) else {
            return Ok(());
        };
        let Some(path) = data["path"].as_str() else {
            return Ok(());
        };
        let root_index = data["rootIndex"].as_u64().unwrap_or(0) as usize;
        let (id, path) = (id.to_owned(), path.to_owned());
        let control = Arc::new(ReadControl::default());
        {
            let mut active = session_events.lock().unwrap_or_else(|e| e.into_inner());
            if active.contains_key(&id) {
                return Ok(());
            }
            active.insert(id.clone(), control.clone());
        }
        let sessions = session_events.clone();
        let state = state.clone();
        let deliver = deliver.clone();
        thread::spawn(move || {
            let permit = Arc::new(state.transfers.acquire());
            if !control.is_cancelled() {
                match state.read_session_at(root_index, &path) {
                    Ok(mut session) => loop {
                        if control.is_cancelled() {
                            break;
                        }
                        match session.read_chunk() {
                            Ok(chunk) => {
                                if control.is_cancelled() {
                                    break;
                                }
                                let done = chunk.done;
                                let next =
                                    (!done).then_some(chunk.offset + chunk.bytes.len() as u64);
                                control.delivered(next);
                                deliver(LargeRead {
                                    id: id.clone(),
                                    result: Ok(chunk.bytes),
                                    offset: chunk.offset,
                                    size: chunk.size,
                                    done,
                                    _permit: permit.clone(),
                                    cancel_on_drop: Some(control.clone()),
                                });
                                if done || !control.wait_for_next() {
                                    break;
                                }
                            }
                            Err(error) => {
                                deliver(LargeRead {
                                    id: id.clone(),
                                    result: Err(error),
                                    offset: session.offset,
                                    size: session.size,
                                    done: true,
                                    _permit: permit.clone(),
                                    cancel_on_drop: Some(control.clone()),
                                });
                                break;
                            }
                        }
                    },
                    Err(error) => deliver(LargeRead {
                        id: id.clone(),
                        result: Err(error),
                        offset: 0,
                        size: 0,
                        done: true,
                        _permit: permit.clone(),
                        cancel_on_drop: Some(control.clone()),
                    }),
                }
            }
            sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        });

        Ok(())
    }
    fn select_files(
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
    fn select_folder(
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
    fn local_path(text: &str) -> Option<PathBuf> {
        let path = PathBuf::from(text.strip_prefix('/')?.replace('/', "\\"));
        path.is_absolute().then_some(path)
    }

    /// Native Save As. Returns the chosen path, or None when the user cancels.
    fn save_file(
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

    /// Opens Explorer with the file selected. Only the workspace and granted files qualify.
    fn reveal(&self, text: &str) -> io::Result<()> {
        let path = Self::local_path(text).ok_or_else(|| denied("invalid reveal path"))?;
        // The root and the grants are stored in final-path form, so resolve the
        // requested file the same way before comparing the two forms.
        let file = open_no_follow(&path, OpenOptions::new().read(true))?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let path = final_path(&file)?;
        let granted = self
            .external
            .lock()
            .unwrap()
            .iter()
            .any(|grant| grant == &path);
        if !self.roots().iter().any(|root| path.starts_with(&root.path)) && !granted {
            return Err(denied("reveal outside the selected workspace"));
        }
        // Explorer rejects the extended-length prefix, and an unquoted path
        // with a space or comma loses its tail before /select sees it.
        let shown = explorer_path(&path);
        let mut argument: Vec<u16> = "/select,\"".encode_utf16().collect();
        argument.extend(shown.as_os_str().encode_wide());
        argument.push('"' as u16);
        argument.push(0);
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

    fn drop_path(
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

    fn drop_paths(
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
    fn drop_uris(&self, value: &Value) -> Result<(Vec<String>, Vec<Value>), String> {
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

    fn drop_uri_path(&self, text: &str, authority: &str) -> Result<PathBuf, String> {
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

pub(crate) fn uri(path: &Path, authority: &str) -> Value {
    let text = path.to_string_lossy().replace(char::from(92), "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text).to_owned();
    let text = if text.as_bytes().get(1) == Some(&b':') {
        format!("/{}{}", text[..1].to_lowercase(), &text[1..])
    } else {
        text.to_owned()
    };
    json!({"$mid":1,"scheme":"vscode-remote","authority":authority,"path":text,"query":"","fragment":""})
}

fn parse_web_message(raw: &str) -> Option<Value> {
    match serde_json::from_str(raw).ok()? {
        Value::String(text) => serde_json::from_str(&text).ok(),
        value => Some(value),
    }
}

fn picker_cancelled(error: &windows::core::Error) -> bool {
    error.code().0 == 0x800704C7u32 as i32
}

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// Turns the page's `filters` into native file-type pairs. A filter with no
/// usable extension is dropped, so a missing `filters` leaves the dialog open.
fn dialog_filters(options: &Value) -> Vec<(Vec<u16>, Vec<u16>)> {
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

fn reject_reparse(m: &fs::Metadata) -> io::Result<()> {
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

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn final_path(file: &File) -> io::Result<PathBuf> {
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

/// Explorer does not accept the extended-length prefix that
/// `GetFinalPathNameByHandleW` returns for local and UNC paths.
fn explorer_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

fn win_error(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr >> 16 == 0x8007 {
        io::Error::from_raw_os_error((hr & 0xffff) as i32)
    } else {
        io::Error::other(e)
    }
}

fn check_status(status: NTSTATUS) -> io::Result<()> {
    if status.0 >= 0 {
        return Ok(());
    }
    // SAFETY: conversion takes an NTSTATUS value and touches no caller memory.
    Err(io::Error::from_raw_os_error(
        unsafe { RtlNtStatusToDosError(status) } as i32,
    ))
}

fn create_child(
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

fn mark_delete(file: &File) -> io::Result<()> {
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

fn split_body(body: &[u8], binary: bool) -> Option<(&[u8], &[u8])> {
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

fn status(e: &io::Error) -> StatusCode {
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

/// Let the Workbench own Ctrl+P, Ctrl+N, F5 and the other browser shortcuts
/// instead of Edge's built-in behavior.
pub fn disable_browser_accelerators(webview: &WebView) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let settings: ICoreWebView2Settings3 = unsafe { core.Settings()? }.cast()?;
    // SAFETY: the settings object is owned by the live core webview.
    unsafe { settings.SetAreBrowserAcceleratorKeysEnabled(false) }
}

/// Lets the page's `app-region: drag` regions act as the native window caption
/// (drag, snap layouts, double-click maximize). Older WebView2 runtimes lack
/// the setting, so a failed cast is not an error.
pub fn enable_non_client_region(webview: &WebView) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment.
    let core = unsafe { webview.controller().CoreWebView2()? };
    let settings = unsafe { core.Settings()? };
    if let Ok(settings) = settings.cast::<ICoreWebView2Settings9>() {
        // SAFETY: the settings object is owned by the live core webview.
        unsafe { settings.SetIsNonClientRegionSupportEnabled(true) }?;
    }
    Ok(())
}

/// Reports a cancelled navigation (for example a beforeunload veto), so the
/// caller can undo the closing state it set before navigating to about:blank.
pub fn watch_navigation_completed(
    webview: &WebView,
    cancelled: impl Fn() + 'static,
) -> windows::core::Result<()> {
    // SAFETY: Wry created the controller on this UI apartment; the handler runs
    // on the same apartment and only owns the callback.
    let core = unsafe { webview.controller().CoreWebView2()? };
    // A close aborts whatever navigation was in flight, and that older
    // navigation completes as cancelled after the about:blank one started.
    // Only the latest started navigation can be the close itself.
    let started = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let latest = started.clone();
    let starting = NavigationStartingEventHandler::create(Box::new(move |_, args| {
        let mut id = 0u64;
        if let Some(args) = args {
            // SAFETY: WebView2 hands a live arguments object to its callback.
            unsafe { args.NavigationId(&mut id)? };
        }
        latest.store(id, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the webview.
    unsafe { core.add_NavigationStarting(&starting, &mut token)? };
    let handler = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
        let mut success = BOOL(0);
        let mut id = 0u64;
        if let Some(args) = args {
            // SAFETY: WebView2 hands a live arguments object to its callback.
            unsafe { args.IsSuccess(&mut success)? };
            unsafe { args.NavigationId(&mut id)? };
        }
        if !success.as_bool() && id == started.load(std::sync::atomic::Ordering::Relaxed) {
            cancelled();
        }
        Ok(())
    }));
    let mut token = 0;
    // SAFETY: WebView2 keeps its own reference to the handler for the life of the webview.
    unsafe { core.add_NavigationCompleted(&handler, &mut token) }
}

fn post(core: &ICoreWebView2, value: &Value) -> windows::core::Result<()> {
    // SAFETY: serialized JSON and live apartment-bound WebView2 instance.
    unsafe { core.PostWebMessageAsJson(&HSTRING::from(value.to_string())) }
}

pub struct LargeRead {
    id: String,
    result: io::Result<Vec<u8>>,
    offset: u64,
    size: u64,
    done: bool,
    _permit: Arc<Permit>,
    // Any abandoned or failed delivery must release the native ACK waiter.
    cancel_on_drop: Option<Arc<ReadControl>>,
}

impl Drop for LargeRead {
    fn drop(&mut self) {
        if let Some(control) = &self.cancel_on_drop {
            control.cancel();
        }
    }
}

pub struct Registration {
    watch_id: u64,
    core: ICoreWebView2,
    controller: ICoreWebView2Controller,
    token: i64,
    environment: ICoreWebView2Environment12,
    state: NativeIo,
    sessions: ReadSessions,
}

impl Registration {
    pub fn open_files(&self, id: &str, options: Value) -> windows::core::Result<()> {
        let allowed = self.allowed_source()?;
        if !allowed {
            return Ok(());
        }
        let result = self
            .state
            .select_files(&self.controller, &options)
            .and_then(|paths| {
                let authority = self.state.origin.trim_start_matches("http://");
                paths
                    .iter()
                    .map(|path| self.state.register_external_file(path, authority))
                    .collect::<io::Result<Vec<_>>>()
                    .map_err(Into::into)
            });
        let value = match result {
            Ok(resources) => {
                json!({"kind":"native-io-open-files-result","channel":self.state.channel,"id":id,"resources":resources})
            }
            Err(error) => {
                json!({"kind":"native-io-open-files-result","channel":self.state.channel,"id":id,"error":error.to_string()})
            }
        };
        post(&self.core, &value)
    }

    pub fn save_file(&self, id: &str, options: &Value) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let authority = self.state.origin.trim_start_matches("http://").to_owned();
        let result = self
            .state
            .save_file(&self.controller, options)
            .and_then(|path| match path {
                Some(path) => Ok(Some(
                    self.state.register_external_target(&path, &authority)?,
                )),
                None => Ok(None),
            });
        let value = match result {
            Ok(Some(resource)) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id,"resource":resource})
            }
            Ok(None) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id})
            }
            Err(error) => {
                json!({"kind":"native-io-save-file-result","channel":self.state.channel,"id":id,"error":error.to_string()})
            }
        };
        post(&self.core, &value)
    }

    /// Shows the native folder picker on the UI thread (called from App::user_event).
    pub fn pick_folder(&self, options: &Value) -> windows::core::Result<Option<PathBuf>> {
        if !self.allowed_source()? {
            return Ok(None);
        }
        self.state
            .select_folder(&self.controller, options)
            .map_err(|error| io::Error::other(error.to_string()))
            .map_err(Into::into)
    }

    /// Answers a `native-io-open-folder` request; `path` is None on cancel.
    pub fn answer_folder(
        &self,
        id: &str,
        path: Option<&str>,
        error: Option<&str>,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let mut value =
            json!({"kind":"native-io-open-folder-result","channel":self.state.channel,"id":id});
        if let Some(path) = path {
            value["path"] = path.into();
        }
        if let Some(error) = error {
            value["error"] = error.into();
        }
        post(&self.core, &value)
    }

    /// Answers a `native-io-secret-*` request with a value, a key list or an error.
    pub fn answer_secret(
        &self,
        id: &str,
        value: Option<&str>,
        keys: Option<&[String]>,
        error: Option<&str>,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let mut reply =
            json!({"kind":"native-io-secret-result","channel":self.state.channel,"id":id});
        if let Some(value) = value {
            reply["value"] = value.into();
        }
        if let Some(keys) = keys {
            reply["keys"] = json!(keys);
        }
        if let Some(error) = error {
            reply["error"] = error.into();
        }
        post(&self.core, &reply)
    }

    /// Answers a `native-io-roots` request from the roots worker.
    pub fn answer_roots(&self, id: &str, ok: bool) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({"kind":"native-io-roots-result","channel":self.state.channel,"id":id,"ok":ok}),
        )
    }

    pub fn deliver_changes(&self, changes: Vec<(u32, String, u8)>) -> windows::core::Result<()> {
        if self.allowed_source()? {
            // Each entry names its root: a multi-root window must not resolve
            // a change against the wrong folder.
            let changes: Vec<Value> = changes
                .into_iter()
                .map(|(root, path, kind)| json!([root, path, kind]))
                .collect();
            post(
                &self.core,
                &json!({"kind": "native-io-changes", "channel": self.state.channel, "changes": changes}),
            )?;
        }
        Ok(())
    }

    /// Tells the page that a newer release exists. The hint is optional, so a
    /// refused post is not worth reporting.
    pub fn notify_update(
        &self,
        version: &str,
        sha256: &str,
        bytes: u64,
        url: &str,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-update",
                "channel": self.state.channel,
                "version": version,
                "sha256": sha256,
                "bytes": bytes,
                "url": url
            }),
        )
    }

    /// Reports an update check/download outcome. `state` is one of
    /// checking/downloading/up-to-date/downloaded/failed; the message is the
    /// human-readable detail for the last two.
    pub fn notify_update_progress(
        &self,
        state: &str,
        version: &str,
        file: &str,
        message: &str,
        can_apply: bool,
    ) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        post(
            &self.core,
            &json!({
                "kind": "native-io-update-progress",
                "channel": self.state.channel,
                "state": state,
                "version": version,
                "file": file,
                "message": message,
                "canApply": can_apply
            }),
        )
    }

    fn allowed_source(&self) -> windows::core::Result<bool> {
        let mut source = PWSTR::null();
        // SAFETY: the live view is owned by this UI apartment.
        unsafe {
            self.core.Source(&mut source)?;
        }
        Ok(self.state.allowed_source(&take_pwstr(source)))
    }

    pub fn deliver(&self, mut read: LargeRead) -> windows::core::Result<()> {
        if !self.allowed_source()? {
            return Ok(());
        }
        let id = &read.id;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let bytes = read
                .result
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
            if bytes.is_empty() {
                post(
                    &self.core,
                    &json!({"kind": "native-io-empty", "channel": self.state.channel, "id": id, "offset": read.offset, "size": read.size, "done": read.done}),
                )?;
                return Ok(());
            }
            // SAFETY: allocation size is exact, pointer checked before copy, no
            // script can see or mutate this mapping until the copy finishes.
            let buffer = unsafe { self.environment.CreateSharedBuffer(bytes.len() as u64)? };
            let result = (|| -> windows::core::Result<()> {
                let mut target = std::ptr::null_mut();
                // SAFETY: buffer remains live through the copy and post.
                unsafe {
                    buffer.Buffer(&mut target)?;
                }
                if target.is_null() {
                    return Err(windows::core::Error::new(
                        windows::core::HRESULT(0x80004003u32 as i32),
                        "null shared buffer",
                    ));
                }
                // SAFETY: distinct live allocations, target has bytes.len() bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
                }
                let metadata = HSTRING::from(
                            json!({"kind": "native-io-read", "channel": self.state.channel, "id": id, "bytes": bytes.len(), "offset": read.offset, "size": read.size, "done": read.done})
                                .to_string(),
                        );
                let view: ICoreWebView2_17 = self.core.cast()?;
                // SAFETY: read-only script access, well-formed JSON, UI apartment.
                unsafe {
                    view.PostSharedBufferToScript(
                        &buffer,
                        COREWEBVIEW2_SHARED_BUFFER_ACCESS_READ_ONLY,
                        &metadata,
                    )
                }
            })();
            // WebView2 keeps the script mapping alive until releaseBuffer.
            // SAFETY: host copy and post finished; no host pointer escapes.
            let closed = unsafe { buffer.Close() };
            result?;
            closed?;
            Ok(())
        })();

        if let Err(error) = result {
            post(
                &self.core,
                &json!({"kind": "native-io-error", "channel": self.state.channel, "id": id, "error": error.to_string(), "offset": read.offset, "size": read.size, "done": read.done}),
            )?;
        } else {
            read.cancel_on_drop = None;
        }
        Ok(())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // This window is gone; its watcher callbacks must not keep posting.
        {
            let _update = self
                .state
                .update
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.state
                .watch_changes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(id, _)| *id != self.watch_id);
            self.state.restart_watches();
        }
        for (_, control) in self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            control.cancel();
        }
        // SAFETY: registration removed on its owning UI thread before WebView drop.
        if let Err(error) = unsafe { self.core.remove_WebMessageReceived(self.token) } {
            eprintln!("native I/O detach: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The system temp directory can be unwritable under a sandbox, so fall back
    // to a scratch directory inside the build tree.
    pub(super) fn scratch_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        match fs::create_dir(&dir) {
            Ok(()) => dir,
            Err(_) => {
                let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/tmp")
                    .join(name);
                fs::create_dir_all(&dir).expect("scratch directory");
                dir
            }
        }
    }

    #[test]
    fn wsl_open_requests_map_onto_the_open_folder_payload() {
        let seen = std::sync::Mutex::new(None);
        NativeIo::open_wsl_message(
            &|request, options| {
                assert!(request.is_empty());
                *seen.lock().unwrap() = Some(options);
            },
            serde_json::json!({"distro": "Ubuntu-26.04", "folder": "/home/me/app"}),
        )
        .unwrap();
        let options = seen.into_inner().unwrap().unwrap();
        assert_eq!(options["wslDistro"], "Ubuntu-26.04");
        assert_eq!(options["wslFolder"], "/home/me/app");
    }

    #[test]
    fn set_roots_rejects_empty_and_out_of_bounds() {
        let root = scratch_root(&format!("native-roots-{}", rand::random::<u64>()));
        let io = NativeIo::new(&root, "http://localhost:12345/").unwrap();
        let many: Vec<PathBuf> = (0..33).map(|index| root.join(index.to_string())).collect();
        assert!(io.set_roots(&many).is_err());
        // A valid list swaps in and keeps serving the first root.
        io.set_roots(std::slice::from_ref(&root)).unwrap();
        assert_eq!(
            io.read("missing.txt", 16).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        // Removing every folder clears the jail instead of keeping it stale.
        io.set_roots(&[]).unwrap();
        assert!(io.read("missing.txt", 16).is_err());
        drop(io);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn root_updates_stay_within_allowed_roots() {
        let base = scratch_root(&format!("native-allowed-{}", rand::random::<u64>()));
        let allowed = base.join("allowed");
        let other = base.join("other");
        fs::create_dir(&allowed).unwrap();
        fs::create_dir(&other).unwrap();
        let io = NativeIo::with_roots([allowed.clone()], "http://localhost:12345/").unwrap();
        io.set_roots(&[allowed]).unwrap();
        // The page cannot point the jail somewhere it was not given.
        let error = io.set_roots(std::slice::from_ref(&other)).unwrap_err();
        assert_eq!(error.to_string(), "workspace root is not authorized");
        // A folder the user picked is authorized explicitly.
        io.allow_roots(std::slice::from_ref(&other)).unwrap();
        io.set_roots(&[other]).unwrap();
        drop(io);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn windows_keep_separate_roots() {
        let base = scratch_root(&format!("native-windows-{}", rand::random::<u64>()));
        let (first, second) = (base.join("first"), base.join("second"));
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("a.txt"), b"first").unwrap();
        fs::write(second.join("b.txt"), b"second").unwrap();
        // One process service, two windows, each with its own jail.
        let backend = NativeIo::with_roots([], "http://localhost:12345/").unwrap();
        let one = backend.window([first]).unwrap();
        let two = backend.window([second]).unwrap();
        assert_eq!(
            one.read("a.txt", 16).unwrap().as_deref(),
            Some(&b"first"[..])
        );
        // The other window's folder is outside this window's jail.
        assert!(one.read("../second/b.txt", 16).is_err());
        assert_eq!(
            two.read("b.txt", 16).unwrap().as_deref(),
            Some(&b"second"[..])
        );
        drop((one, two, backend));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn strips_the_extended_length_prefix_for_explorer() {
        assert_eq!(
            explorer_path(Path::new(r"\\?\D:\work app\a.txt")),
            PathBuf::from(r"D:\work app\a.txt")
        );
        assert_eq!(
            explorer_path(Path::new(r"\\?\UNC\server\share\a.txt")),
            PathBuf::from(r"\\server\share\a.txt")
        );
        assert_eq!(
            explorer_path(Path::new(r"D:\plain.txt")),
            PathBuf::from(r"D:\plain.txt")
        );
    }

    #[test]
    fn registers_only_exact_regular_files() -> io::Result<()> {
        let root = scratch_root(&format!("native-grant-{}", rand::random::<u64>()));
        let external = root.with_extension("external");
        let result = (|| {
            fs::create_dir(&external)?;
            let selected = external.join("selected.txt");
            fs::write(&selected, b"selected")?;
            fs::create_dir(external.join("directory"))?;
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            let resource = io.register_external_file(&selected, "localhost:12345")?;
            assert_eq!(resource["scheme"], "vscode-remote");
            assert_eq!(resource["authority"], "localhost:12345");
            assert!(resource["path"]
                .as_str()
                .unwrap()
                .ends_with("/selected.txt"));
            assert_eq!(io.external.lock().unwrap().len(), 1);
            io.register_external_file(&selected, "localhost:12345")?;
            assert_eq!(io.external.lock().unwrap().len(), 1, "duplicate grant");
            assert!(io
                .register_external_file(&external, "localhost:12345")
                .is_err());
            assert!(io
                .register_external_file(&external.join("directory"), "localhost:12345")
                .is_err());
            assert!(io
                .register_external_file(&external.join("missing.txt"), "localhost:12345")
                .is_err());
            assert_eq!(io.external.lock().unwrap().len(), 1);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root).and_then(|_| fs::remove_dir_all(&external));
        result.and(cleanup)
    }

    #[test]
    fn keeps_literal_percent_sequences_in_shell_paths() {
        let path = NativeIo::local_path("/d:/work/report%20final.txt").expect("path");
        assert_eq!(path, Path::new("d:\\work\\report%20final.txt"));
        assert!(NativeIo::local_path("relative.txt").is_none());
    }

    #[test]
    fn maps_page_filters_to_native_file_types() {
        let options = json!({"filters": [
            {"name": "All Files", "extensions": ["*"]},
            {"name": "Text", "extensions": [".txt", "md"]},
            {"name": "No Extension", "extensions": [""]}
        ]});
        let filters = dialog_filters(&options);
        let text =
            |pair: &(Vec<u16>, Vec<u16>)| String::from_utf16_lossy(&pair.1[..pair.1.len() - 1]);
        assert_eq!(filters.len(), 2);
        assert_eq!(text(&filters[0]), "*.*");
        assert_eq!(text(&filters[1]), "*.txt;*.md");
        assert!(dialog_filters(&json!({})).is_empty());
    }

    #[test]
    fn grants_a_save_target_next_to_a_drive_root() -> io::Result<()> {
        let root = scratch_root(&format!("native-drive-root-{}", rand::random::<u64>()));
        let result = (|| {
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            // A target directly under the drive root has no parent directory of
            // its own, so the grant must lock the target instead of its parent.
            let target = Path::new("D:\\native-grant-probe.txt");
            if leaf_metadata(target).is_ok() {
                return Ok(());
            }
            let resource = io.register_external_target(target, "localhost:12345")?;
            assert!(resource["path"]
                .as_str()
                .unwrap()
                .ends_with("/native-grant-probe.txt"));
            assert_eq!(io.external.lock().unwrap().len(), 1);
            io.external.lock().unwrap().clear();
            Ok(())
        })();
        result.and(fs::remove_dir_all(&root))
    }

    #[test]
    fn recognizes_only_picker_cancellation() {
        assert!(picker_cancelled(&windows::core::Error::new(
            windows::core::HRESULT(0x800704C7u32 as i32),
            "cancelled",
        )));
        assert!(!picker_cancelled(&windows::core::Error::new(
            windows::core::HRESULT(0x80004005u32 as i32),
            "failure",
        )));
    }

    #[test]
    fn parses_object_and_string_web_message_envelopes() {
        for raw in [
            r#"{"kind":"native-io-open-files"}"#,
            r#""{\"kind\":\"native-io-open-files\"}""#,
        ] {
            assert_eq!(
                parse_web_message(raw).unwrap()["kind"],
                "native-io-open-files"
            );
        }
        assert!(parse_web_message("\"not json\"").is_none());
    }

    #[test]
    fn separates_workspace_and_external_drops() -> io::Result<()> {
        let root = scratch_root(&format!("native-drop-{}", rand::random::<u64>()));
        let external = root.with_extension("external");
        let result = (|| {
            fs::create_dir(&external)?;
            let inside = root.join("inside.txt");
            let selected = external.join("selected.txt");
            fs::write(&inside, b"inside")?;
            fs::write(&selected, b"selected")?;
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            let (path, resource) = io.drop_path(&inside, "localhost:12345")?;
            assert_eq!(path.as_deref(), Some("inside.txt"));
            assert!(resource.is_none());
            let (path, resource) = io.drop_path(&selected, "localhost:12345")?;
            assert!(path.is_none());
            assert!(resource.unwrap()["path"]
                .as_str()
                .unwrap()
                .ends_with("/selected.txt"));
            let (path, resource) = io.drop_path(&external, "localhost:12345")?;
            assert!(path.is_none() && resource.is_none());
            assert!(io
                .drop_path(&external.join("missing.txt"), "localhost:12345")
                .is_err());
            assert_eq!(io.external.lock().unwrap().len(), 1);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root).and_then(|_| fs::remove_dir_all(&external));
        result.and(cleanup)
    }

    #[test]
    fn external_url_whitelist() {
        for ok in [
            "https://example.com/x",
            "http://a.b",
            "mailto:a@b.com",
            "HTTPS://EXAMPLE.COM",
        ] {
            assert!(NativeIo::external_url_ok(ok), "{ok}");
        }
        for no in [
            "javascript:alert(1)",
            "data:text/html,x",
            "file:///C:/x",
            "vbscript:x",
            "https:example.com",
            "https://",
            "mailto:",
            " https://example.com",
            "https://exa mple.com",
            "",
        ] {
            assert!(!NativeIo::external_url_ok(no), "{no}");
        }
    }

    #[test]
    fn reads_writes_and_bounds_workspace_protocol() -> io::Result<()> {
        let root = scratch_root(&format!("native-io-{}", rand::random::<u64>()));
        let result = (|| {
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            let request = |origin: &str, channel: &str, metadata: Value, payload: Option<&[u8]>| {
                let metadata = serde_json::to_vec(&metadata).unwrap();
                let (ty, body) = match payload {
                    Some(bytes) => (
                        "application/octet-stream",
                        [
                            (metadata.len() as u32).to_le_bytes().as_slice(),
                            &metadata,
                            bytes,
                        ]
                        .concat(),
                    ),
                    None => ("application/json", metadata),
                };
                io.protocol(
                    Request::post(format!("/io/{channel}"))
                        .header("origin", origin)
                        .header("content-type", ty)
                        .body(body)
                        .unwrap(),
                )
            };
            let call = |value, bytes| request(&io.origin, &io.channel, value, bytes);
            let empty = call(json!({"op":"readdir","path":""}), None);
            assert_eq!(empty.body().as_ref(), b"[]");
            let write = |path, create, overwrite| json!({"op":"write","path":path,"create":create,"overwrite":overwrite});
            let bytes: &[u8] = &[0, 0xff, 0x80];
            for op in ["read", "stat"] {
                let missing = call(json!({"op":op,"path":"missing.txt"}), None);
                assert_eq!(missing.status(), StatusCode::OK);
                assert_eq!(
                    missing
                        .headers()
                        .get("native-io-status")
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    "404"
                );
            }
            let missing_write = call(write("test.bin", false, true), Some(bytes));
            assert_eq!(missing_write.status(), StatusCode::OK);
            assert_eq!(
                missing_write
                    .headers()
                    .get("native-io-status")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "404"
            );
            assert_eq!(
                call(write("test.bin", true, false), Some(bytes))
                    .body()
                    .as_ref(),
                b"true"
            );
            assert_eq!(
                call(write("test.bin", true, false), Some(bytes)).status(),
                StatusCode::CONFLICT
            );
            let read = || call(json!({"op":"read","path":"test.bin"}), None);
            assert_eq!(read().body().as_ref(), bytes);
            fs::write(root.join("large.bin"), vec![0; SMALL as usize + 1])?;
            let large = call(json!({"op":"read","path":"large.bin"}), None);
            assert_eq!(large.status(), StatusCode::NO_CONTENT);
            assert!(large.body().is_empty());
            assert_eq!(
                call(write("test.bin", false, true), Some(&[8]))
                    .body()
                    .as_ref(),
                b"false"
            );
            assert_eq!(read().body().as_ref(), &[8]);
            assert_eq!(
                call(json!({"op":"mkdir","path":"d"}), None).status(),
                StatusCode::OK
            );
            assert_eq!(
                call(
                    json!({"op":"rename","path":"test.bin","to":"d/moved.bin","overwrite":false}),
                    None
                )
                .status(),
                StatusCode::OK
            );
            assert!(root.join("d/moved.bin").is_file());
            assert_eq!(
                call(json!({"op":"delete","path":"d","recursive":true}), None).status(),
                StatusCode::OK
            );
            assert!(!root.join("d").exists());
            for path in [
                "../other",
                "/other",
                "C:/other",
                "a\\b",
                "test.bin:stream",
                "d/..",
                "aux.txt",
            ] {
                assert_eq!(
                    call(write(path, true, true), Some(bytes)).status(),
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
            assert_eq!(
                request(
                    "http://v--abc.localhost:12345",
                    &io.channel,
                    write("test.bin", true, true),
                    Some(bytes)
                )
                .status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                request(
                    &io.origin,
                    "wrong",
                    write("test.bin", true, true),
                    Some(bytes)
                )
                .status(),
                StatusCode::FORBIDDEN
            );
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(root);
        result.and(cleanup)
    }

    #[test]
    fn chunks_at_transfer_boundaries_without_an_empty_terminator() -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        let root = scratch_root(&format!("native-chunks-{}", rand::random::<u64>()));
        let result = (|| {
            for (name, size) in [
                ("under.bin", MAX_TRANSFER - 1),
                ("exact.bin", MAX_TRANSFER),
                ("over.bin", MAX_TRANSFER + 1),
                ("two.bin", 2 * MAX_TRANSFER),
            ] {
                let file = File::create(root.join(name))?;
                file.set_len(size)?;
                file.seek_write(b"first", 0)?;
                if size >= MAX_TRANSFER {
                    file.seek_write(b"d", MAX_TRANSFER - 1)?;
                }
                file.seek_write(b"t", size - 1)?;
            }
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            let mut under = io.read_session("under.bin")?;
            let only = under.read_chunk()?;
            assert_eq!(only.size, MAX_TRANSFER - 1);
            assert_eq!(only.bytes.len(), MAX_TRANSFER as usize - 1);
            assert!(only.done);
            let mut exact = io.read_session("exact.bin")?;
            let first = exact.read_chunk()?;
            assert_eq!(first.offset, 0);
            assert_eq!(first.size, MAX_TRANSFER);
            assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
            assert!(first.done);
            assert_eq!(&first.bytes[..5], b"first");
            assert_eq!(&first.bytes[MAX_TRANSFER as usize - 1..], b"t");
            let mut over = io.read_session("over.bin")?;
            let first = over.read_chunk()?;
            assert_eq!(first.offset, 0);
            assert_eq!(first.size, MAX_TRANSFER + 1);
            assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
            assert!(!first.done);
            assert_eq!(&first.bytes[MAX_TRANSFER as usize - 1..], b"d");
            let second = over.read_chunk()?;
            assert_eq!(second.offset, MAX_TRANSFER);
            assert_eq!(second.size, MAX_TRANSFER + 1);
            assert_eq!(second.bytes, b"t");
            assert!(second.done);
            let mut two = io.read_session("two.bin")?;
            let first = two.read_chunk()?;
            assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
            assert!(!first.done);
            let second = two.read_chunk()?;
            assert_eq!(second.offset, MAX_TRANSFER);
            assert_eq!(second.size, 2 * MAX_TRANSFER);
            assert_eq!(second.bytes.len(), MAX_TRANSFER as usize);
            assert!(second.done);
            assert_eq!(&second.bytes[MAX_TRANSFER as usize - 1..], b"t");
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(root);
        result.and(cleanup)
    }

    #[test]
    fn enforces_the_logical_read_limit_before_allocating() -> io::Result<()> {
        let root = scratch_root(&format!("native-limit-{}", rand::random::<u64>()));
        let result = (|| {
            for (name, size) in [("max.bin", MAX_READ), ("too-large.bin", MAX_READ + 1)] {
                File::create(root.join(name))?.set_len(size)?;
            }
            let io = NativeIo::new(&root, "http://localhost:12345/")?;
            let mut session = io.read_session("max.bin")?;
            let first = session.read_chunk()?;
            assert_eq!(first.size, MAX_READ);
            assert_eq!(first.bytes.len(), MAX_TRANSFER as usize);
            assert!(!first.done);
            let error = match io.read_session("too-large.bin") {
                Err(error) => error,
                Ok(_) => panic!("read above MAX_READ unexpectedly opened"),
            };
            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(root);
        result.and(cleanup)
    }

    #[test]
    fn acknowledges_only_the_expected_offset_and_cancels_a_waiter() {
        let control = ReadControl::default();
        control.delivered(Some(MAX_TRANSFER));
        assert!(!control.acknowledge(MAX_TRANSFER - 1));
        assert!(control.acknowledge(MAX_TRANSFER));
        assert!(!control.acknowledge(MAX_TRANSFER));
        assert!(control.wait_for_next());

        let waiting = Arc::new(ReadControl::default());
        waiting.delivered(Some(MAX_TRANSFER));
        let cancelled = waiting.clone();
        let thread = thread::spawn(move || cancelled.wait_for_next());
        waiting.cancel();
        assert!(!thread.join().unwrap());
    }

    #[test]
    fn queues_the_seventeenth_transfer_until_a_permit_is_released() {
        let limiter = Limiter::new(16);
        let mut permits: Vec<_> = (0..16).map(|_| limiter.acquire()).collect();
        let queued = limiter.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _permit = queued.acquire();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(acquired_rx.try_recv().is_err());
        drop(permits.pop());
        acquired_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn keeps_the_existing_transfer_body_limit() {
        let metadata = serde_json::to_vec(&json!({"op":"write","path":"large.bin"})).unwrap();
        let mut body = Vec::with_capacity(MAX_PROTOCOL_BODY + 1);
        body.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
        body.extend_from_slice(&metadata);
        body.resize(4 + metadata.len() + MAX_TRANSFER as usize, 0);
        assert!(split_body(&body, true).is_some());
        body.push(0);
        assert!(split_body(&body, true).is_none());
    }

    #[test]
    fn missing_ack_times_out_and_releases_the_permit() {
        let control = Arc::new(ReadControl::default());
        control.delivered(Some(MAX_TRANSFER));
        let limiter = Limiter::new(1);
        let permit = limiter.acquire();
        let queued = limiter.clone();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let queued_worker = thread::spawn(move || {
            let _permit = queued.acquire();
            acquired_tx.send(()).unwrap();
        });
        let waiting = control.clone();
        let worker = thread::spawn(move || {
            let _permit = permit;
            waiting.wait_for_next_timeout(std::time::Duration::from_millis(20))
        });

        assert!(!worker.join().unwrap());
        assert!(control.is_cancelled());
        acquired_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        queued_worker.join().unwrap();
    }

    #[test]
    fn dropping_an_undelivered_chunk_cancels_the_waiter_and_releases_the_permit() {
        let control = Arc::new(ReadControl::default());
        control.delivered(Some(MAX_TRANSFER));
        let waiting = control.clone();
        let waiter = thread::spawn(move || waiting.wait_for_next());

        let limiter = Limiter::new(1);
        let permit = Arc::new(limiter.acquire());
        let queued = limiter.clone();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let queued_worker = thread::spawn(move || {
            let _permit = queued.acquire();
            acquired_tx.send(()).unwrap();
        });
        let read = LargeRead {
            id: "read".to_owned(),
            result: Ok(vec![0]),
            offset: 0,
            size: MAX_TRANSFER + 1,
            done: false,
            _permit: permit,
            cancel_on_drop: Some(control),
        };
        assert!(acquired_rx.try_recv().is_err());

        drop(read);

        assert!(!waiter.join().unwrap());
        acquired_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        queued_worker.join().unwrap();
    }

    #[test]
    fn accepts_only_local_remote_uris() -> io::Result<()> {
        let root = scratch_root(&format!("native-uri-{}", rand::random::<u64>()));
        let io = NativeIo::new(&root, "http://localhost:12345/")?;
        let path = io
            .drop_uri_path(
                "vscode-remote://localhost:12345/d%3A/workspace/a.txt",
                "localhost:12345",
            )
            .expect("local remote uri");
        assert_eq!(
            path.to_string_lossy().replace(char::from(92), "/"),
            "d:/workspace/a.txt"
        );
        assert!(io
            .drop_uri_path("file:///C:/a.txt", "localhost:12345")
            .is_err());
        assert!(io
            .drop_uri_path("vscode-remote://other:1/d%3A/a.txt", "localhost:12345")
            .is_err());
        assert!(io
            .drop_uri_path(
                "vscode-remote://localhost:12345/d%3A/workspace/../a.txt",
                "localhost:12345"
            )
            .is_err());
        Ok(())
    }
}
