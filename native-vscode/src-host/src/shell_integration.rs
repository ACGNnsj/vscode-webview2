//! Optional Explorer integration under HKCU.
//!
//! Only `--register-shell` / `--unregister-shell` touch the registry: a
//! portable copy must never modify the machine just by starting. Everything is
//! per-user and namespaced under our own ProgIDs, so an installed official
//! VS Code keeps its associations.

use std::{io, path::Path};

use windows_sys::Win32::{
    System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ,
        KEY_WRITE, REG_EXPAND_SZ, REG_SZ,
    },
    UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST},
};

pub const FILE_PROGID: &str = "NativeVSCode.File";
pub const WORKSPACE_PROGID: &str = "NativeVSCode.Workspace";
pub const PROTOCOL_SCHEME: &str = "native-vscode";
const MENU: &str = "native-vscode";

/// Extensions offered through "Open with" only; the user's default stays.
pub const EXTENSIONS: &[&str] = &[
    ".rs", ".ts", ".js", ".json", ".md", ".txt", ".py", ".c", ".h", ".cpp", ".go", ".java", ".cs",
    ".toml", ".yml", ".yaml", ".html", ".css", ".sh", ".ps1", ".sql", ".xml", ".ini", ".log",
];

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open(parent: HKEY, path: &str) -> io::Result<HKEY> {
    let path = wide(path);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: path is a live NUL-terminated string; on success the returned
    // handle is owned by the caller and closed with RegCloseKey.
    let status = unsafe {
        RegCreateKeyExW(
            parent,
            path.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(key)
}

fn close(key: HKEY) {
    // SAFETY: key came from RegCreateKeyExW/RegOpenKeyExW and is closed once.
    unsafe { RegCloseKey(key) };
}

fn set(key: HKEY, name: &str, value: &str) -> io::Result<()> {
    set_typed(key, name, REG_SZ, value)
}

/// Writes a string value with its original registry type: a `REG_EXPAND_SZ`
/// PATH downgraded to `REG_SZ` would stop expanding `%USERPROFILE%` and the
/// like for every program the user starts.
fn set_typed(key: HKEY, name: &str, kind: u32, value: &str) -> io::Result<()> {
    let name = wide(name);
    let data = wide(value);
    // SAFETY: both buffers live for the call; a string type takes a byte length.
    let status = unsafe {
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            kind,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

/// Reads a string value together with its registry type.
fn query_string(root: HKEY, subkey: &str, name: &str) -> io::Result<Option<(u32, String)>> {
    let subkey = wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: subkey is a live NUL-terminated string; the opened handle is
    // closed below.
    let status = unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &mut key) };
    if status == 2 || status == 3 {
        return Ok(None);
    }
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let result = query_open_string(key, name);
    close(key);
    result
}

fn query_open_string(key: HKEY, name: &str) -> io::Result<Option<(u32, String)>> {
    let name = wide(name);
    let mut kind: u32 = 0;
    let mut bytes: u32 = 0;
    // SAFETY: name is live; a null buffer and length zero asks for the size.
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if status == 2 {
        return Ok(None);
    }
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        // The caller decides whether an unsupported type is an error (PATH)
        // or just an unclaimed value (the .code-workspace default).
        return Ok(Some((kind, String::new())));
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: buffer has room for the reported byte count.
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    buffer.truncate(bytes as usize / 2);
    while buffer.last() == Some(&0) {
        buffer.pop();
    }
    Ok(Some((kind, String::from_utf16_lossy(&buffer))))
}

/// One PATH entry in the form used for comparisons: trimmed, unquoted, without
/// a trailing separator and case-folded (Windows paths are case-insensitive).
fn normalize_path_entry(entry: &str) -> String {
    entry
        .trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/'])
        // Unicode folding, not ASCII: Windows path comparison ignores the
        // case of non-ASCII letters too.
        .to_lowercase()
}

/// Appends `dir` to a `;`-separated PATH unless an equivalent entry exists.
pub fn add_path_entry(current: &str, dir: &str) -> Option<String> {
    let target = normalize_path_entry(dir);
    if target.is_empty() {
        return None;
    }
    let mut entries: Vec<&str> = current
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .collect();
    if entries
        .iter()
        .any(|entry| normalize_path_entry(entry) == target)
    {
        return None;
    }
    entries.push(dir);
    Some(entries.join(";"))
}

/// Removes the matching PATH entry; `None` when nothing changed.
pub fn remove_path_entry(current: &str, dir: &str) -> Option<String> {
    let target = normalize_path_entry(dir);
    let mut changed = false;
    let kept: Vec<&str> = current
        .split(';')
        .filter(|part| !part.trim().is_empty())
        .filter(|entry| {
            let matches = normalize_path_entry(entry) == target;
            changed |= matches;
            !matches
        })
        .collect();
    changed.then(|| kept.join(";"))
}

/// New shells only pick up a PATH change when the environment is re-broadcast.
fn broadcast_environment_change() {
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{
            SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
        },
    };
    let environment = wide("Environment");
    let mut result = 0usize;
    // SAFETY: the string lives for the call; the timeout keeps a hung window
    // from blocking us.
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(environment.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut result),
        );
    }
}

/// Adds the CLI shim directory to the user's PATH (a separate opt-in from the
/// Explorer menu registration). Returns whether this call added the entry, so
/// the installer only claims ownership of what it created.
pub fn register_path(bin_dir: &Path) -> io::Result<bool> {
    let bin_dir = std::path::absolute(bin_dir)?;
    let dir = bin_dir.to_string_lossy();
    let (kind, current) = match query_string(HKEY_CURRENT_USER, "Environment", "Path")? {
        Some((kind, value)) if kind == REG_SZ || kind == REG_EXPAND_SZ => (kind, value),
        // Never replace a value of another type with just our entry.
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported PATH registry type",
            ))
        }
        None => (REG_EXPAND_SZ, String::new()),
    };
    let Some(updated) = add_path_entry(&current, &dir) else {
        return Ok(false);
    };
    write_path(kind, &updated)?;
    broadcast_environment_change();
    Ok(true)
}

/// Removes the CLI shim directory from the user's PATH again.
pub fn unregister_path(bin_dir: &Path) -> io::Result<()> {
    let bin_dir = std::path::absolute(bin_dir)?;
    let dir = bin_dir.to_string_lossy();
    let Some((kind, current)) = query_string(HKEY_CURRENT_USER, "Environment", "Path")? else {
        return Ok(());
    };
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return Ok(());
    }
    let Some(updated) = remove_path_entry(&current, &dir) else {
        return Ok(());
    };
    write_path(kind, &updated)?;
    broadcast_environment_change();
    Ok(())
}

fn write_path(kind: u32, value: &str) -> io::Result<()> {
    let key = open(HKEY_CURRENT_USER, "Environment")?;
    let result = set_typed(key, "Path", kind, value);
    close(key);
    result
}

fn command(parent: HKEY, command_line: &str) -> io::Result<()> {
    let key = open(parent, "command")?;
    let result = set(key, "", command_line);
    close(key);
    result
}

fn menu(path: &str, label: &str, command_line: &str, icon: &str) -> io::Result<()> {
    let key = open(HKEY_CURRENT_USER, path)?;
    let result = set(key, "", label)
        .and_then(|()| set(key, "Icon", icon))
        .and_then(|()| command(key, command_line));
    close(key);
    result
}

fn write_open_handler(root: HKEY, command_line: &str, icon: &str) -> io::Result<()> {
    let icon_key = open(root, "DefaultIcon")?;
    let icon_result = set(icon_key, "", icon);
    close(icon_key);
    icon_result?;
    let shell = open(root, "shell")?;
    let open_key = open(shell, "open");
    close(shell);
    let open_key = open_key?;
    let result = command(open_key, command_line);
    close(open_key);
    result
}

fn progid(name: &str, label: &str, command_line: &str, icon: &str) -> io::Result<()> {
    // A ProgID's handler lives at shell\open\command.
    let root = open(HKEY_CURRENT_USER, &format!("Software\\Classes\\{name}"))?;
    let result = (|| {
        set(root, "", label)?;
        write_open_handler(root, command_line, icon)
    })();
    close(root);
    result
}

fn open_with(extension: &str, progid: &str) -> io::Result<()> {
    // Only adds a choice to the "Open with" list; the default handler is
    // never read or written.
    let key = open(
        HKEY_CURRENT_USER,
        &format!("Software\\Classes\\{extension}\\OpenWithProgids"),
    )?;
    let result = set(key, progid, "");
    close(key);
    result
}

fn quote(path: &Path) -> String {
    // Backslashes are literal except right before the closing quote, where
    // each must be doubled so a data root like `D:\` does not escape it.
    let value = path.to_string_lossy();
    let trailing = value.chars().rev().take_while(|c| *c == '\\').count();
    let mut quoted = String::with_capacity(value.len() + trailing + 2);
    quoted.push('"');
    quoted.push_str(&value);
    quoted.extend(std::iter::repeat_n('\\', trailing));
    quoted.push('"');
    quoted
}

/// The Explorer command line: no shell, so metacharacters in either path stay
/// literal, and the data root travels with the invocation.
pub fn command_line(executable: &Path, data_root: &Path, operand: &str) -> String {
    format!(
        "{} --data-root {} {operand}",
        quote(executable),
        quote(data_root)
    )
}

/// The `native-vscode://` URL protocol handler command line.
pub fn protocol_command_line(executable: &Path, data_root: &Path) -> String {
    command_line(executable, data_root, "--open-url \"%1\"")
}

/// Registers the `native-vscode://` custom URL protocol handler under HKCU.
pub fn register_protocol(executable: &Path, data_root: &Path) -> io::Result<()> {
    let data_root = std::path::absolute(data_root)?;
    let cmd = protocol_command_line(executable, &data_root);
    let icon = format!("{},0", quote(executable));
    let root = open(
        HKEY_CURRENT_USER,
        &format!("Software\\Classes\\{PROTOCOL_SCHEME}"),
    )?;
    let result = (|| {
        set(root, "", "URL:Native VS Code")?;
        set(root, "URL Protocol", "")?;
        write_open_handler(root, &cmd, &icon)
    })();
    close(root);
    result?;
    notify();
    Ok(())
}

/// Returns whether a registered protocol command belongs to `executable`.
pub fn protocol_owned_by(existing_command: &str, executable: &Path) -> bool {
    let trimmed = existing_command.trim();
    if trimmed.is_empty() {
        return true;
    }
    let prefix = quote(executable).to_lowercase();
    let lower = trimmed.to_lowercase();
    lower == prefix || lower.starts_with(&format!("{prefix} "))
}

/// Removes the `native-vscode://` custom URL protocol handler under HKCU when
/// it still points at `executable` (so uninstalling one copy does not wipe
/// another installation's handler).
pub fn unregister_protocol(executable: &Path) -> io::Result<()> {
    let cmd_key = format!("Software\\Classes\\{PROTOCOL_SCHEME}\\shell\\open\\command");
    if let Some((_, existing)) = query_string(HKEY_CURRENT_USER, &cmd_key, "")? {
        if !protocol_owned_by(&existing, executable) {
            return Ok(());
        }
    }
    let path = wide(&format!("Software\\Classes\\{PROTOCOL_SCHEME}"));
    // SAFETY: path is a live NUL-terminated string.
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
    if status != 0 && status != 2 && status != 3 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    notify();
    Ok(())
}

fn notify() {
    // Explorer caches associations; tell it they changed.
    // SAFETY: no data buffers are passed (SHCNF_IDLIST with null items).
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
}

pub fn register(executable: &Path, data_root: &Path) -> io::Result<()> {
    // The stored command must not depend on the process that later runs it.
    let data_root = std::path::absolute(data_root)?;
    let file = command_line(executable, &data_root, "\"%1\"");
    // A doubled trailing backslash survives the CRT parsing of a drive root
    // (`"D:\"` would parse as `D:"`); a normal directory just gains one.
    let folder = command_line(executable, &data_root, "\"%V\\\\\"");
    let icon = format!("{},0", quote(executable));
    menu(
        &format!("Software\\Classes\\*\\shell\\{MENU}"),
        "Open with Native VS Code",
        &file,
        &icon,
    )?;
    menu(
        &format!("Software\\Classes\\Directory\\shell\\{MENU}"),
        "Open with Native VS Code",
        &folder,
        &icon,
    )?;
    menu(
        &format!("Software\\Classes\\Directory\\Background\\shell\\{MENU}"),
        "Open in Native VS Code",
        &folder,
        &icon,
    )?;
    progid(FILE_PROGID, "Native VS Code", &file, &icon)?;
    progid(WORKSPACE_PROGID, "Native VS Code Workspace", &file, &icon)?;
    for extension in EXTENSIONS {
        open_with(extension, FILE_PROGID)?;
    }
    open_with(".code-workspace", WORKSPACE_PROGID)?;
    // Offer the .code-workspace default only when nobody claims it yet: an
    // official VS Code install keeps its association.
    let claimed = |root| match query_string(root, r"Software\Classes\.code-workspace", "") {
        Ok(Some((_, value))) => !value.trim().is_empty(),
        Ok(None) => false,
        // Unreadable: assume someone else owns it rather than overwrite.
        Err(_) => true,
    };
    if !claimed(HKEY_CURRENT_USER) && !claimed(HKEY_LOCAL_MACHINE) {
        let key = open(HKEY_CURRENT_USER, r"Software\Classes\.code-workspace")?;
        let result = set(key, "", WORKSPACE_PROGID);
        close(key);
        result?;
    }
    notify();
    Ok(())
}

pub fn unregister() -> io::Result<()> {
    // Only clear the .code-workspace default when this installation set it.
    let ours = match query_string(HKEY_CURRENT_USER, r"Software\Classes\.code-workspace", "") {
        Ok(Some((_, value))) => value == WORKSPACE_PROGID,
        Ok(None) => false,
        Err(error) => return Err(error),
    };
    if ours {
        let mut key: HKEY = std::ptr::null_mut();
        let path = wide(r"Software\Classes\.code-workspace");
        // SAFETY: path is live; the handle is closed below.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_WRITE, &mut key) };
        // Already gone is fine; anything else must not leave the default behind
        // silently.
        if status != 0 && status != 2 && status != 3 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        if status == 0 {
            let name = wide("");
            // SAFETY: the key is open and the value name is live.
            let deleted = unsafe { RegDeleteValueW(key, name.as_ptr()) };
            close(key);
            if deleted != 0 && deleted != 2 {
                return Err(io::Error::from_raw_os_error(deleted as i32));
            }
        }
    }
    for path in [
        format!("Software\\Classes\\*\\shell\\{MENU}"),
        format!("Software\\Classes\\Directory\\shell\\{MENU}"),
        format!("Software\\Classes\\Directory\\Background\\shell\\{MENU}"),
        format!("Software\\Classes\\{FILE_PROGID}"),
        format!("Software\\Classes\\{WORKSPACE_PROGID}"),
    ] {
        let path = wide(&path);
        // SAFETY: path is a live NUL-terminated string.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) };
        // Already gone is fine; anything else is a real failure.
        if status != 0 && status != 2 && status != 3 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    for (extension, progid) in EXTENSIONS
        .iter()
        .map(|extension| (*extension, FILE_PROGID))
        .chain(std::iter::once((".code-workspace", WORKSPACE_PROGID)))
    {
        let path = wide(&format!("Software\\Classes\\{extension}\\OpenWithProgids"));
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: path is live.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_WRITE, &mut key) };
        if status == 2 || status == 3 {
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let name = wide(progid);
        // SAFETY: key is open and name is live; only our own value is removed.
        let status = unsafe { RegDeleteValueW(key, name.as_ptr()) };
        close(key);
        if status != 0 && status != 2 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    notify();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        add_path_entry, command_line, protocol_command_line, protocol_owned_by,
        remove_path_entry, EXTENSIONS,
    };
    use std::path::Path;

    #[test]
    fn path_entries_are_added_and_removed_without_duplicates() {
        let dir = r"C:\Apps\Native VS Code\bin";
        assert_eq!(
            add_path_entry(r"C:\Windows;C:\Tools", dir),
            Some(r"C:\Windows;C:\Tools;C:\Apps\Native VS Code\bin".to_owned())
        );
        // Already present in any spelling: untouched.
        for current in [
            r"c:\apps\native vs code\bin",
            r"C:\Apps\Native VS Code\bin\",
            r#" "C:\Apps\Native VS Code\bin" ; C:\Windows"#,
        ] {
            assert_eq!(add_path_entry(current, dir), None, "{current}");
        }
        assert_eq!(
            remove_path_entry(r"C:\Windows;C:\Apps\Native VS Code\bin;", dir),
            Some(r"C:\Windows".to_owned())
        );
        assert_eq!(remove_path_entry(r"C:\Windows", dir), None);
        // An empty PATH still gets the entry, without stray separators.
        assert_eq!(add_path_entry(";;", dir), Some(dir.to_owned()));
    }

    #[test]
    fn command_lines_quote_both_paths_and_the_operand() {
        assert_eq!(
            command_line(
                Path::new(r"C:\Apps\Native VS Code\native-vscode.exe"),
                Path::new(r"D:\data"),
                "\"%1\""
            ),
            r#""C:\Apps\Native VS Code\native-vscode.exe" --data-root "D:\data" "%1""#
        );
        // A root ending in a backslash keeps it inside the quotes.
        assert!(
            command_line(Path::new("a.exe"), Path::new(r"D:\"), "\"%V\\\\\"")
                .contains(r#"--data-root "D:\\" "%V\\""#)
        );
    }

    #[test]
    fn protocol_command_line_passes_open_url_operand() {
        assert_eq!(
            protocol_command_line(
                Path::new(r"C:\Apps\Native VS Code\native-vscode.exe"),
                Path::new(r"D:\data"),
            ),
            r#""C:\Apps\Native VS Code\native-vscode.exe" --data-root "D:\data" --open-url "%1""#
        );
        let exe = Path::new(r"C:\Apps\Native VS Code\native-vscode.exe");
        let cmd = protocol_command_line(exe, Path::new(r"D:\data"));
        assert!(protocol_owned_by(&cmd, exe));
        assert!(!protocol_owned_by(
            &cmd,
            Path::new(r"D:\Other\native-vscode.exe")
        ));
    }

    #[test]
    fn extensions_are_unique_and_prefixed() {
        let mut seen = EXTENSIONS.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), EXTENSIONS.len());
        assert!(EXTENSIONS
            .iter()
            .all(|extension| extension.starts_with('.')));
    }
}
