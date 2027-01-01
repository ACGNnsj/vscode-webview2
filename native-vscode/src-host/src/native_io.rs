//! Native workspace I/O. Register before building Wry and retain Registration on the UI thread.
// Sibling-directory layout: the entry stays `native_io.rs`, so the
// `#[path = "../src/native_io.rs"]` includes in tests keep working.
// Explicit paths: a module included through `#[path]` (the tests do that)
// resolves its children from the file's directory, not a `native_io/` folder.
#[path = "native_io/dialogs.rs"]
mod dialogs;
#[path = "native_io/filesystem.rs"]
mod filesystem;
#[path = "native_watch.rs"]
mod native_watch;
#[path = "native_io/registration.rs"]
mod registration;
#[cfg(test)]
#[path = "native_io/tests.rs"]
mod tests;
#[path = "native_io/webview.rs"]
mod webview;
pub(crate) use native_watch::Watch;
// The split keeps this module's surface unchanged: submodule items used here
// or by the rest of the crate are re-exported with their original visibility.
use filesystem::final_path;
// The re-exports restore the surface the rest of the crate imports from this
// module. When a test includes this file through `#[path]`, some of them have
// no user in that test crate, which is not a mistake.
#[allow(unused_imports)]
pub(crate) use filesystem::{
    decode_percent, delete_locked, leaf_metadata, open_dir, open_for_change, open_no_follow,
    rename_handle, trash_locked, validate_name, LockedPath,
};
#[allow(unused_imports)]
pub use registration::{LargeRead, Registration};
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
#[allow(unused_imports)]
pub use webview::{
    disable_browser_accelerators, enable_non_client_region, set_memory_usage_target_level,
    watch_navigation_completed, watch_process_failed,
};
use webview2_com::{
    take_pwstr, Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler,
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
            IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, SHFileOperationW,
            ShellExecuteW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
            FOF_WANTNUKEWARNING, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
            FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FO_DELETE,
            SHFILEOPSTRUCTW, SIGDN_FILESYSPATH,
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

pub(super) const PROTOCOL_POOL_WORKERS: usize = 8;
pub(super) const LARGE_READ_POOL_WORKERS: usize = 4;

type IoJob = Box<dyn FnOnce() + Send + 'static>;

/// Fixed-size host-global worker pool shared by all windows.
pub(super) struct WorkerPool {
    jobs: std::sync::Mutex<std::sync::mpsc::Sender<IoJob>>,
}

impl WorkerPool {
    fn new(name: &'static str, workers: usize) -> Self {
        let (jobs, queue) = std::sync::mpsc::channel::<IoJob>();
        let queue = Arc::new(std::sync::Mutex::new(queue));
        for index in 0..workers {
            let queue = queue.clone();
            if let Err(error) = thread::Builder::new()
                .name(format!("{name}-{index}"))
                .spawn(move || loop {
                    let job = {
                        let lock = queue.lock().unwrap_or_else(|e| e.into_inner());
                        lock.recv()
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                })
            {
                crate::host_log!("WARN", "spawn {name}-{index} worker: {error}");
            }
        }
        Self {
            jobs: std::sync::Mutex::new(jobs),
        }
    }

    pub(super) fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        let result = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(Box::new(job));
        if let Err(error) = result {
            thread::spawn(move || error.0());
        }
    }
}

/// Host-global bounded pool for `nativeio://` custom protocol requests.
pub(super) fn protocol_pool() -> &'static WorkerPool {
    static POOL: std::sync::OnceLock<WorkerPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("native-io-proto", PROTOCOL_POOL_WORKERS))
}

/// Host-global bounded pool for streaming large-file reads. Separate from the
/// protocol pool so reads blocked on renderer ACK waits cannot starve normal
/// `nativeio://` requests.
pub(super) fn large_read_pool() -> &'static WorkerPool {
    static POOL: std::sync::OnceLock<WorkerPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new("native-io-read", LARGE_READ_POOL_WORKERS))
}

type ChangesCallback =
    dyn Fn(Vec<(u32, String, u8)>, std::sync::mpsc::Sender<()>) -> bool + Send + Sync;
type WatchCallbacks = Arc<std::sync::Mutex<Vec<(u64, Arc<ChangesCallback>)>>>;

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
    vendor: Option<PathBuf>,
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

impl NativeIo {
    /// Returns the primary (first) host filesystem root for this window, if any.
    pub fn primary_root(&self) -> Option<PathBuf> {
        self.roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .map(|root| root.path.clone())
    }

    pub fn new(workspace: impl AsRef<Path>, origin: &str) -> io::Result<Self> {
        Self::with_roots([workspace.as_ref().to_path_buf()], origin)
    }

    /// Opens several workspace roots. Every root gets its own proven path and
    /// handle chain; requests address one by index.
    pub fn with_roots(roots: impl IntoIterator<Item = PathBuf>, origin: &str) -> io::Result<Self> {
        Self::with_shared_roots(roots, origin, None, None, None)
    }

    /// Attaches the runtime vendor directory so recent-workspace operations can
    /// read and update `workspace-state.json` and refresh the taskbar Jump List.
    pub fn with_vendor(mut self, vendor: PathBuf) -> Self {
        self.vendor = Some(vendor);
        self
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
            self.vendor.clone(),
        )
    }

    fn with_shared_roots(
        roots: impl IntoIterator<Item = PathBuf>,
        origin: &str,
        channel: Option<String>,
        external: Option<ExternalFiles>,
        vendor: Option<PathBuf>,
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
            vendor,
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
                    Err(error) => {
                        crate::host_log!("WARN", "workspace watch unavailable: {error}");
                    }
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

    fn allowed_source(&self, source: &str) -> bool {
        source.parse::<wry::http::Uri>().ok().is_some_and(|u| {
            u.scheme_str() == Some("http")
                && u.authority()
                    .is_some_and(|a| format!("http://{a}") == self.origin)
        })
    }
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

fn denied(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn win_error(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr >> 16 == 0x8007 {
        io::Error::from_raw_os_error((hr & 0xffff) as i32)
    } else {
        io::Error::other(e)
    }
}
