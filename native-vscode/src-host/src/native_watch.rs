use super::{open_dir, validate_name, LockedPath};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::{ERROR_NOTIFY_ENUM_DIR, WAIT_TIMEOUT},
    Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    },
    System::{
        Threading::CreateEventW,
        IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
    },
};

pub(crate) type Changes = Vec<(String, u8)>;

pub(crate) struct Watch {
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
    // Kept open so Drop can cancel the pending directory read by handle.
    cancel: Arc<File>,
}

impl Watch {
    pub(crate) fn start(
        root: &Path,
        recursive: bool,
        deliver: impl FnMut(Changes, &AtomicBool) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            // Deletion is how editors and build tools replace files; without
            // FILE_SHARE_DELETE the handle blocks their deletes and renames.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
            )
            .open(root)?;
        let directory = Arc::new(directory);
        let cancel = directory.clone();
        // SAFETY: a successful call returns a uniquely owned event handle.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the non-null event is closed exactly once by OwnedHandle.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let root = root.to_owned();
        let task = thread::Builder::new()
            .name("workspace-watch".into())
            .spawn(move || {
                if let Err(error) = watch(&root, directory, event, recursive, &flag, deliver) {
                    crate::host_log!("WARN", "workspace watch stopped: {error}");
                }
            })?;
        Ok(Self {
            stop,
            task: Some(task),
            cancel,
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the pending ReadDirectoryChangesW now instead of waiting for
        // its 100 ms poll timeout; the handle outlives the join below.
        // SAFETY: `cancel` keeps the directory handle open until the thread ends.
        unsafe { CancelIoEx(self.cancel.as_raw_handle(), std::ptr::null_mut()) };
        let _ = self.task.take().unwrap().join();
    }
}

fn watch(
    root: &Path,
    file: Arc<File>,
    event: OwnedHandle,
    recursive: bool,
    stop: &AtomicBool,
    mut deliver: impl FnMut(Changes, &AtomicBool) -> bool,
) -> io::Result<()> {
    // ReadDirectoryChangesW requires a DWORD-aligned buffer. One operation is outstanding at a time.
    let mut buffer = [0u32; 16 * 1024];
    let handle = file.as_raw_handle();
    let mut snapshot = None;
    let mut initialize = true;
    while !stop.load(Ordering::Relaxed) {
        let mut request = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        // SAFETY: the buffer and request stay live until completion or cancellation is drained.
        let queued = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                i32::from(recursive),
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                null_mut(),
                &raw mut request,
                None,
            )
        };
        if queued == 0 {
            return Err(io::Error::last_os_error());
        }
        if initialize {
            initialize = false;
            // ponytail: only recursive watches pay for the recovery index; a
            // flat watch drops lost-change recovery and keeps live events.
            if recursive {
                snapshot = Snapshot::scan(root, stop)
                    .map_err(|error| {
                        crate::host_log!("WARN", "workspace watch recovery unavailable: {error}");
                    })
                    .ok();
            }
        }
        let mut bytes = 0;
        loop {
            // SAFETY: this is the sole outstanding request on the live directory handle.
            if unsafe { GetOverlappedResultEx(handle, &raw const request, &mut bytes, 100, 0) } != 0
            {
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR as i32) {
                bytes = 0;
                break;
            }
            if error.raw_os_error() != Some(WAIT_TIMEOUT as i32) || stop.load(Ordering::Relaxed) {
                // SAFETY: drain the request even if cancellation races with completion.
                unsafe {
                    CancelIoEx(handle, &raw const request);
                    GetOverlappedResult(handle, &raw const request, &mut bytes, 1);
                }
                return if stop.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(error)
                };
            }
        }
        let batch = if bytes == 0 {
            match snapshot.as_mut().map(|index| index.reconcile(root, stop)) {
                Some(Ok(batch)) => batch,
                result => {
                    crate::host_log!(
                        "WARN",
                        "workspace watch overflow; unable to recover changes: {:?}",
                        result.and_then(Result::err)
                    );
                    continue;
                }
            }
        } else {
            // SAFETY: the request has completed and the entire buffer is initialized.
            let data = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), size_of_val(&buffer))
            };
            let batch = changes(
                data.get(..bytes as usize)
                    .ok_or(io::ErrorKind::InvalidData)?,
            );
            if let Some(index) = snapshot.as_mut() {
                if let Err(error) = index.remember(root, stop, &batch) {
                    crate::host_log!("WARN", "workspace watch recovery unavailable: {error}");
                    snapshot = None;
                }
            }
            batch
        };
        for chunk in batch.chunks(128) {
            if stop.load(Ordering::Relaxed) || !deliver(chunk.to_vec(), stop) {
                return Ok(());
            }
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Entry {
    Directory,
    File(u64, u64, u64),
}

/// Heavy directories the Workbench watcher excludes by default.
const IGNORED_DIRECTORIES: [&str; 6] = [
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
];

fn ignored_directory(name: &str) -> bool {
    IGNORED_DIRECTORIES
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(name))
}

#[derive(Default)]
struct Snapshot(BTreeMap<String, Entry>);

impl Snapshot {
    fn scan(root: &Path, stop: &AtomicBool) -> io::Result<Self> {
        let mut index = Self::default();
        let _root = LockedPath::directory(root, false)?;
        index.scan_dir(root, "", stop)?;
        Ok(index)
    }

    fn scan_dir(&mut self, directory: &Path, prefix: &str, stop: &AtomicBool) -> io::Result<()> {
        for item in fs::read_dir(directory)? {
            let item = item?;
            let name = item.file_name();
            let Some(name) = name.to_str().filter(|name| validate_name(name).is_ok()) else {
                continue;
            };
            self.scan_entry(&item.path(), format!("{prefix}{name}"), stop)?;
        }
        Ok(())
    }

    fn scan_entry(&mut self, path: &Path, key: String, stop: &AtomicBool) -> io::Result<()> {
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // The Workbench excludes these from watching too; indexing them would
        // exhaust the recovery budget. The live index update goes through here
        // as well, so the filter must live here, not only in the initial scan.
        // Only an ancestor directory is certainly ignored; the final segment
        // is checked against the metadata below, since a file may share a name.
        let segments: Vec<&str> = key.split('/').collect();
        let (leaf, ancestors) = segments.split_last().expect("a key has one segment");
        if ancestors.iter().any(|segment| ignored_directory(segment)) {
            return Ok(());
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(());
        }
        // Exclusions come before the budget: an ignored directory must not
        // consume the last slot and disable recovery.
        if metadata.is_dir() && ignored_directory(leaf) {
            return Ok(());
        }
        // ponytail: bound recovery to 16K paths and 128 directory levels. Larger trees retain live events.
        if (self.0.len() >= 16_384 && !self.0.contains_key(&key))
            || key.bytes().filter(|&c| c == b'/').count() >= 128
        {
            return Err(io::Error::other(
                "workspace watch recovery index limit reached",
            ));
        }
        if metadata.is_dir() {
            if self.0.get(&key) != Some(&Entry::Directory) {
                let _dir = open_dir(path)?;
                let prefix = format!("{key}/");
                self.0.insert(key, Entry::Directory);
                self.scan_dir(path, &prefix, stop)?;
            }
        } else {
            self.0.insert(
                key,
                Entry::File(
                    metadata.creation_time(),
                    metadata.last_write_time(),
                    metadata.len(),
                ),
            );
        }
        Ok(())
    }

    fn remember(&mut self, root: &Path, stop: &AtomicBool, batch: &Changes) -> io::Result<()> {
        for (path, kind) in batch {
            if *kind == 2 {
                if self.0.remove(path) == Some(Entry::Directory) {
                    let prefix = format!("{path}/");
                    self.0.retain(|key, _| !key.starts_with(&prefix));
                }
            } else {
                let absolute: PathBuf = root.join(path);
                match LockedPath::new(&absolute, false) {
                    Ok(_parents) => self.scan_entry(&absolute, path.clone(), stop)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    fn reconcile(&mut self, root: &Path, stop: &AtomicBool) -> io::Result<Changes> {
        let current = Self::scan(root, stop)?;
        let mut changes = Vec::new();
        for key in self.0.keys().filter(|key| !current.0.contains_key(*key)) {
            changes.push((key.clone(), 2));
        }
        for (key, entry) in &current.0 {
            match self.0.get(key) {
                Some(previous) if previous == entry => (),
                Some(_) => changes.push((key.clone(), 0)),
                None => changes.push((key.clone(), 1)),
            }
        }
        *self = current;
        Ok(changes)
    }
}

fn changes(mut data: &[u8]) -> Changes {
    let mut result = Vec::new();
    while let Some(header) = data.get(..12) {
        let field = |i| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
        let next = field(0) as usize;
        let name_size = field(8) as usize;
        let record_size = if next == 0 { data.len() } else { next };
        let Some(name) = data
            .get(12..record_size)
            .and_then(|record| record.get(..name_size))
        else {
            break;
        };
        let kind = match field(4) {
            FILE_ACTION_MODIFIED => Some(0),
            FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => Some(1),
            FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => Some(2),
            _ => None,
        };
        if let Some(kind) = kind.filter(|_| name_size.is_multiple_of(2)) {
            let wide: Vec<_> = name
                .as_chunks::<2>()
                .0
                .iter()
                .map(|w| u16::from_le_bytes(*w))
                .collect();
            if let Ok(path) = String::from_utf16(&wide) {
                if !path.contains('/') && path.split('\\').all(|part| validate_name(part).is_ok()) {
                    result.push((path.replace('\\', "/"), kind));
                }
            }
        }
        if next == 0 {
            break;
        }
        data = &data[next..];
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_changes_lost_on_overflow() -> io::Result<()> {
        let root =
            super::super::tests::scratch_root(&format!("watch-overflow-{}", rand::random::<u64>()));
        let result = (|| {
            std::fs::write(root.join("deleted"), b"old")?;
            std::fs::write(root.join("updated"), b"old")?;
            let stop = AtomicBool::new(false);
            let mut index = Snapshot::scan(&root, &stop)?;
            std::fs::remove_file(root.join("deleted"))?;
            std::fs::write(root.join("updated"), b"longer")?;
            std::fs::create_dir(root.join("new"))?;
            std::fs::write(root.join("new/file"), b"created")?;
            let mut recovered = index.reconcile(&root, &stop)?;
            recovered.sort();
            assert_eq!(
                recovered,
                [
                    ("deleted".into(), 2),
                    ("new".into(), 1),
                    ("new/file".into(), 1),
                    ("updated".into(), 0)
                ]
            );
            assert!(index.reconcile(&root, &stop)?.is_empty());
            Ok(())
        })();
        result.and(std::fs::remove_dir_all(root))
    }
}
