//! Encrypted secret storage behind the Workbench's `secretStorageProvider`.
//!
//! Values are encrypted with Windows DPAPI for the current user and kept as hex
//! in `<data root>/rust-host/secrets.json`, so they survive a restart without
//! ever being written in plaintext.

use std::{
    collections::BTreeMap,
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    },
};

/// Fixed application entropy: another program under the same user cannot
/// decrypt the blobs by accident (it is not a secret).
const ENTROPY: &[u8] = b"native-vscode-dpapi-v1";
const FILE: &str = "secrets.json";
const MAX_KEY: usize = 1024;
const MAX_VALUE: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "secret key or value out of bounds",
    )
}

/// Encrypts `plaintext` for the current Windows user.
pub fn protect(plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let input = blob(plaintext);
    let entropy = blob(ENTROPY);
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: both blobs point at live slices for the call; the returned buffer
    // is owned by us and freed below.
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(io::Error::other)?;
    // SAFETY: DPAPI filled the blob with `cbData` readable bytes. A zero
    // length blob may carry a null pointer, which from_raw_parts forbids.
    let bytes = if output.pbData.is_null() || output.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec()
    };
    if !output.pbData.is_null() {
        // SAFETY: the buffer was allocated by DPAPI with LocalAlloc.
        unsafe { LocalFree(Some(HLOCAL(output.pbData.cast()))) };
    }
    Ok(bytes)
}

/// Decrypts a blob produced by [`protect`] for the current Windows user.
pub fn unprotect(ciphertext: &[u8]) -> io::Result<Vec<u8>> {
    let input = blob(ciphertext);
    let entropy = blob(ENTROPY);
    let mut output = CRYPT_INTEGER_BLOB::default();
    let mut description = windows::core::PWSTR::null();
    // SAFETY: both blobs point at live slices; description and output are freed below.
    unsafe {
        CryptUnprotectData(
            &input,
            Some(&mut description),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(io::Error::other)?;
    // SAFETY: DPAPI filled the blob with `cbData` readable bytes. A zero
    // length blob may carry a null pointer, which from_raw_parts forbids.
    let bytes = if output.pbData.is_null() || output.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec()
    };
    // SAFETY: both buffers were allocated by DPAPI with LocalAlloc.
    unsafe {
        if !output.pbData.is_null() {
            LocalFree(Some(HLOCAL(output.pbData.cast())));
        }
        if !description.is_null() {
            LocalFree(Some(HLOCAL(description.0.cast())));
        }
    }
    Ok(bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// How long a write waits for another instance's write.
const LOCK_WAIT: Duration = Duration::from_secs(1);
const LOCK_POLL: Duration = Duration::from_millis(5);

fn parse_entries(text: &str) -> io::Result<BTreeMap<String, String>> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let entries = value["entries"].as_object().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "secret storage has no entries")
    })?;
    entries
        .iter()
        .map(|(key, value)| {
            let value = value.as_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "secret entry is not a string")
            })?;
            Ok((key.clone(), value.to_owned()))
        })
        .collect()
}

fn read_entries(path: &Path) -> io::Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_entries(&text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Serializes read-modify-write with other instances sharing the data root:
/// a second instance is supported, and both would otherwise save their own
/// stale map over the other's entries.
fn lock_file(path: &Path) -> io::Result<std::fs::File> {
    let path = path.with_extension("json.lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            // An exclusive share mode makes the open itself the lock.
            .share_mode(0)
            .open(&path)
        {
            Ok(file) => return Ok(file),
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(LOCK_POLL);
            }
            Err(error) => return Err(error),
        }
    }
}

struct Snapshot {
    entries: BTreeMap<String, String>,
    modified: Option<std::time::SystemTime>,
}

/// The on-disk store: a map of key to DPAPI ciphertext.
pub struct Secrets {
    path: PathBuf,
    snapshot: Mutex<Snapshot>,
}

impl Secrets {
    pub fn load(data_root: &Path) -> Self {
        let path = data_root.join(FILE);
        // Hold the write lock while deciding whether the file is readable, so
        // another instance cannot save between the read and the backup.
        let guard = lock_file(&path).ok();
        let (entries, stamp) = match read_entries(&path) {
            Ok(entries) => (entries, modified(&path)),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                if guard.is_some() {
                    // Malformed storage would be overwritten by the next
                    // save: keep it as a backup instead of starting empty.
                    let backup = path.with_extension("json.corrupt");
                    crate::host_log!(
                        "WARN",
                        "secret storage unreadable ({error}); moving it to {}",
                        backup.display()
                    );
                    if let Err(error) = std::fs::rename(&path, &backup) {
                        crate::host_log!("WARN", "secret storage backup failed: {error}");
                    }
                } else {
                    crate::host_log!(
                        "WARN",
                        "secret storage unreadable ({error}); leaving it in place"
                    );
                }
                (BTreeMap::new(), None)
            }
            Err(error) => {
                // A transient error (sharing violation, access denied) must
                // not hide a valid file; leave it and retry on the next read.
                crate::host_log!(
                    "WARN",
                    "secret storage unreadable ({error}); leaving it in place"
                );
                (BTreeMap::new(), None)
            }
        };
        // The stamp was taken while the lock was still held: a save between
        // the drop and a later metadata call would otherwise look applied.
        drop(guard);
        Self {
            snapshot: Mutex::new(Snapshot {
                entries,
                modified: stamp,
            }),
            path,
        }
    }

    fn snapshot(&self) -> std::sync::MutexGuard<'_, Snapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Picks up entries another instance wrote since the last read. The
    /// atomic replace makes a concurrent read consistent, so no lock is
    /// needed here.
    fn refresh(&self) {
        let mut snapshot = self.snapshot();
        let disk = modified(&self.path);
        if disk != snapshot.modified {
            if let Ok(entries) = read_entries(&self.path) {
                snapshot.entries = entries;
                snapshot.modified = disk;
            }
        }
    }

    /// Decrypts one value. A blob from another user or machine is treated as
    /// absent instead of an error, so the user can simply re-enter it.
    pub fn get(&self, key: &str) -> Option<String> {
        self.refresh();
        let hex = self.snapshot().entries.get(key)?.clone();
        let plain = unprotect(&hex_decode(&hex)?).ok()?;
        String::from_utf8(plain).ok()
    }

    pub fn keys(&self) -> Vec<String> {
        self.refresh();
        self.snapshot().entries.keys().cloned().collect()
    }

    pub fn set(&self, key: &str, value: &str) -> io::Result<()> {
        if key.is_empty() || key.len() > MAX_KEY || value.len() > MAX_VALUE {
            return Err(closed());
        }
        let ciphertext = hex_encode(&protect(value.as_bytes())?);
        self.update(|entries| {
            if !entries.contains_key(key) && entries.len() >= MAX_ENTRIES {
                return Err(closed());
            }
            entries.insert(key.to_owned(), ciphertext);
            Ok(())
        })
    }

    pub fn delete(&self, key: &str) -> io::Result<()> {
        self.update(|entries| {
            entries.remove(key);
            Ok(())
        })
    }

    /// Applies `change` to the current on-disk map under the cross-process
    /// lock, saves it, and only then updates the in-memory view. A failed
    /// save leaves both the caller's view and the file untouched.
    fn update(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, String>) -> io::Result<()>,
    ) -> io::Result<()> {
        let _guard = lock_file(&self.path)?;
        let mut entries = read_entries(&self.path)?;
        change(&mut entries)?;
        self.save(&entries)?;
        let mut snapshot = self.snapshot();
        snapshot.entries = entries;
        snapshot.modified = modified(&self.path);
        Ok(())
    }

    fn save(&self, entries: &BTreeMap<String, String>) -> io::Result<()> {
        let value = serde_json::json!({ "version": 1, "entries": entries });
        crate::data_root::write_atomic(&self.path, &value.to_string())
    }
}

/// One store per process; the data root is fixed for the process lifetime.
pub fn shared(data_root: &Path) -> &'static Secrets {
    static SHARED: OnceLock<Secrets> = OnceLock::new();
    SHARED.get_or_init(|| Secrets::load(data_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        assert_eq!(
            hex_decode(&hex_encode(b"\x00\xffnative")).unwrap(),
            b"\x00\xffnative"
        );
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn dpapi_round_trips_and_rejects_tampering() {
        let ciphertext = protect(b"top secret").expect("protect");
        assert_eq!(unprotect(&ciphertext).unwrap(), b"top secret");
        let empty = protect(b"").expect("protect");
        assert_eq!(unprotect(&empty).unwrap(), b"");
        let mut tampered = ciphertext;
        tampered[0] ^= 0xff;
        assert!(unprotect(&tampered).is_err());
    }

    #[test]
    fn stores_encrypted_values_on_disk() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let secrets = Secrets::load(&root);
        secrets.set("account", "hunter2").unwrap();
        let text = std::fs::read_to_string(root.join(FILE)).unwrap();
        assert!(
            !text.contains("hunter2"),
            "the value must not be plaintext: {text}"
        );
        // A fresh instance decrypts what the first one wrote.
        let reloaded = Secrets::load(&root);
        assert_eq!(reloaded.get("account").as_deref(), Some("hunter2"));
        assert_eq!(reloaded.keys(), vec!["account".to_owned()]);
        reloaded.delete("account").unwrap();
        assert!(Secrets::load(&root).keys().is_empty());
        assert!(reloaded.set("", "value").is_err());
        assert!(reloaded.set("key", &"x".repeat(MAX_VALUE + 1)).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn corrupt_storage_is_backed_up_instead_of_overwritten() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-secrets-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // A non-string entry is malformed storage, not an entry to drop.
        std::fs::write(
            root.join(FILE),
            r#"{"version":1,"entries":{"account":null}}"#,
        )
        .unwrap();
        let secrets = Secrets::load(&root);
        assert!(secrets.keys().is_empty());
        assert!(!root.join(FILE).exists());
        assert!(root.join("secrets.json.corrupt").exists());
        secrets.set("account", "value").unwrap();
        assert_eq!(secrets.get("account").as_deref(), Some("value"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_instances_do_not_lose_entries() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("native-secrets-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let first = std::sync::Arc::new(Secrets::load(&root));
        let second = std::sync::Arc::new(Secrets::load(&root));
        let writer = |secrets: std::sync::Arc<Secrets>, prefix: &'static str| {
            std::thread::spawn(move || {
                for index in 0..20 {
                    secrets.set(&format!("{prefix}{index}"), "value").unwrap();
                }
            })
        };
        let left = writer(first.clone(), "a");
        let right = writer(second.clone(), "b");
        left.join().unwrap();
        right.join().unwrap();
        assert_eq!(Secrets::load(&root).keys().len(), 40);
        // A reader that loaded earlier picks up the other instance's writes.
        assert_eq!(first.get("b0").as_deref(), Some("value"));
        assert_eq!(first.keys().len(), 40);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
