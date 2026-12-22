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
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_SZ,
    },
    UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST},
};

pub const FILE_PROGID: &str = "NativeVSCode.File";
pub const WORKSPACE_PROGID: &str = "NativeVSCode.Workspace";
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
    let name = wide(name);
    let data = wide(value);
    // SAFETY: both buffers live for the call; REG_SZ takes a byte length.
    let status = unsafe {
        RegSetValueExW(
            key,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

fn command(parent: HKEY, command_line: &str) -> io::Result<()> {
    let key = open(parent, "command")?;
    let result = set(key, "", command_line);
    close(key);
    result
}

fn menu(path: &str, label: &str, command_line: &str) -> io::Result<()> {
    let key = open(HKEY_CURRENT_USER, path)?;
    let result = set(key, "", label).and_then(|()| command(key, command_line));
    close(key);
    result
}

fn progid(name: &str, label: &str, command_line: &str) -> io::Result<()> {
    // A ProgID's handler lives at shell\open\command.
    let root = open(HKEY_CURRENT_USER, &format!("Software\\Classes\\{name}"))?;
    let result = (|| {
        set(root, "", label)?;
        let shell = open(root, "shell")?;
        let open_key = open(shell, "open");
        close(shell);
        let open_key = open_key?;
        let result = command(open_key, command_line);
        close(open_key);
        result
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
    menu(
        &format!("Software\\Classes\\*\\shell\\{MENU}"),
        "Open with Native VS Code",
        &file,
    )?;
    menu(
        &format!("Software\\Classes\\Directory\\shell\\{MENU}"),
        "Open with Native VS Code",
        &folder,
    )?;
    menu(
        &format!("Software\\Classes\\Directory\\Background\\shell\\{MENU}"),
        "Open in Native VS Code",
        &folder,
    )?;
    progid(FILE_PROGID, "Native VS Code", &file)?;
    progid(WORKSPACE_PROGID, "Native VS Code Workspace", &file)?;
    for extension in EXTENSIONS {
        open_with(extension, FILE_PROGID)?;
    }
    open_with(".code-workspace", WORKSPACE_PROGID)?;
    notify();
    Ok(())
}

pub fn unregister() -> io::Result<()> {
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
    use super::{command_line, EXTENSIONS};
    use std::path::Path;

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
