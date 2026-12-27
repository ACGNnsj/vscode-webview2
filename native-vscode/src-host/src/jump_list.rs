//! Windows taskbar Jump List: recent workspaces plus a "New Window" task.
//!
//! The shell talks back over COM, so every update runs on its own STA thread;
//! the window loop only records the workspace and asks for a refresh.

use std::path::{Path, PathBuf};

use windows::{
    core::{Interface, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::PROPERTYKEY,
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoUninitialize,
                StructuredStorage::{
                    PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0,
                    PROPVARIANT_0_0_0,
                },
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
            },
            Variant::VT_LPWSTR,
        },
        UI::Shell::{
            Common::{IObjectArray, IObjectCollection},
            DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
            PropertiesSystem::IPropertyStore,
            SetCurrentProcessExplicitAppUserModelID, ShellLink,
        },
    },
};

use crate::workspace_state::RecentEntry;

pub const APP_USER_MODEL_ID: &str = "NativeVSCode.Desktop";

/// The jump list shows at most this many workspaces.
pub const RECENT_LIMIT: usize = 10;

// System.Title ({F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2)
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9),
    pid: 2,
};

/// Binds the process to the identity the shortcuts carry, so the taskbar
/// groups them as one application. Call it before the first window.
pub fn set_app_id() {
    let id = HSTRING::from(APP_USER_MODEL_ID);
    // SAFETY: process-wide call with a string that lives for it.
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr())) };
}

/// One refresh at a time: two commits of the same AppUserModelID could land
/// out of order and drop the newer entry.
static SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Refreshes the jump list in the background from the latest stored state.
pub fn sync_async(exe: PathBuf, vendor: PathBuf, data_root: PathBuf) {
    std::thread::spawn(move || {
        let _guard = SYNC.lock().unwrap_or_else(|error| error.into_inner());
        // The stored list is read under the state lock inside, so a queued
        // refresh never commits an older snapshot than the one before it.
        if let Err(error) = sync(&exe, &data_root, &vendor) {
            crate::host_log!("WARN", "update taskbar jump list: {error}");
        }
    });
}

fn sync(exe: &Path, data_root: &Path, vendor: &Path) -> windows::core::Result<()> {
    // SAFETY: this dedicated thread initializes an STA COM apartment and
    // releases it exactly once on every exit path.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: pairs with the CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
    let _com = ComGuard;

    let list: ICustomDestinationList =
        unsafe { CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)? };
    let app_id = HSTRING::from(APP_USER_MODEL_ID);
    unsafe { list.SetAppID(PCWSTR(app_id.as_ptr()))? };

    let mut min_slots = 0u32;
    let removed: IObjectArray = unsafe { list.BeginList(&mut min_slots)? };
    let removed_args = collect_removed_args(&removed);

    // Entries the user removed from the taskbar list by hand also leave the
    // stored history: a successful commit clears the shell's removed list, so
    // a later refresh would otherwise add them back. The filter runs under the
    // state lock, so it never overwrites an entry recorded meanwhile.
    let kept = crate::workspace_state::retain_recent(vendor, |item| {
        let (_, _, args) = format_item(item, data_root);
        !removed_by_user(
            &removed_args,
            &args,
            matches!(
                item,
                RecentEntry::Wsl { .. }
                    | RecentEntry::Ssh { .. }
                    | RecentEntry::Container { .. }
            ),
        )
    });

    let recent_collection: IObjectCollection =
        unsafe { CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)? };
    let limit = (min_slots as usize).min(RECENT_LIMIT);
    let mut added = 0usize;
    for item in &kept {
        if added >= limit {
            break;
        }
        let (title, tooltip, args) = format_item(item, data_root);
        let link = build_shell_link(exe, &args, &title, &tooltip)?;
        unsafe { recent_collection.AddObject(&link)? };
        added += 1;
    }
    if added > 0 {
        let array: IObjectArray = recent_collection.cast()?;
        let category = HSTRING::from("Recent");
        // Privacy settings can turn recent-item tracking off; the tasks below
        // are still committed then.
        let appended = unsafe { list.AppendCategory(PCWSTR(category.as_ptr()), &array) };
        if let Err(error) = appended {
            if error.code() != windows::Win32::Foundation::E_ACCESSDENIED {
                return Err(error);
            }
        }
    }

    let tasks: IObjectCollection =
        unsafe { CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)? };
    let new_window = format!("--data-root {} --new-window", quote(data_root));
    let link = build_shell_link(
        exe,
        &new_window,
        "New Window",
        "Open a new Native VS Code window",
    )?;
    unsafe { tasks.AddObject(&link)? };
    let tasks_array: IObjectArray = tasks.cast()?;
    unsafe { list.AddUserTasks(&tasks_array)? };

    unsafe { list.CommitList()? };
    Ok(())
}

fn build_shell_link(
    exe: &Path,
    args: &str,
    title: &str,
    tooltip: &str,
) -> windows::core::Result<IShellLinkW> {
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)? };
    let exe_text = exe.to_string_lossy();
    let exe_wide = HSTRING::from(exe_text.as_ref());
    let args_wide = HSTRING::from(args);
    let tooltip_wide = HSTRING::from(tooltip);
    // SAFETY: every string lives until its call returns; the link owns them.
    unsafe {
        link.SetPath(PCWSTR(exe_wide.as_ptr()))?;
        link.SetArguments(PCWSTR(args_wide.as_ptr()))?;
        link.SetDescription(PCWSTR(tooltip_wide.as_ptr()))?;
        link.SetIconLocation(PCWSTR(exe_wide.as_ptr()), 0)?;
        let store: IPropertyStore = link.cast()?;
        let mut value = string_prop_variant(title);
        let result = store
            .SetValue(&PKEY_TITLE, &value)
            .and_then(|()| store.Commit());
        let _ = PropVariantClear(&mut value);
        result?;
    }
    Ok(link)
}

/// A `VT_LPWSTR` PROPVARIANT; the memory is CoTaskMemAlloc'd because
/// `PropVariantClear` frees it again.
fn string_prop_variant(text: &str) -> PROPVARIANT {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the allocation is sized for `wide` and handed to the variant,
    // which owns it until PropVariantClear.
    unsafe {
        let memory = CoTaskMemAlloc(wide.len() * 2) as *mut u16;
        // A null pointer would make the copy below write through it.
        assert!(!memory.is_null(), "jump list title allocation failed");
        std::ptr::copy_nonoverlapping(wide.as_ptr(), memory, wide.len());
        let unit = PROPVARIANT_0_0 {
            vt: VT_LPWSTR,
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: PROPVARIANT_0_0_0 {
                pwszVal: PWSTR(memory),
            },
        };
        PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(unit),
            },
        }
    }
}

/// Whether the user removed this entry. Linux folder arguments compare
/// exactly (Linux paths are case-sensitive); Windows paths compare
/// case-insensitively.
fn removed_by_user(removed: &[String], args: &str, exact: bool) -> bool {
    removed.iter().any(|entry| {
        if exact {
            entry == args
        } else {
            entry.eq_ignore_ascii_case(args)
        }
    })
}

/// The argument lines the user removed from the jump list, so a refresh does
/// not resurrect them.
fn collect_removed_args(removed: &IObjectArray) -> Vec<String> {
    let mut out = Vec::new();
    let count = unsafe { removed.GetCount().unwrap_or(0) };
    for index in 0..count {
        let Ok(link) = (unsafe { removed.GetAt::<IShellLinkW>(index) }) else {
            continue;
        };
        // GetArguments fills a NUL-terminated UTF-16 buffer; 32767 is the
        // Windows command-line limit, so a valid argument string always fits.
        let mut buffer = vec![0u16; 32768];
        if unsafe { link.GetArguments(&mut buffer) }.is_err() {
            continue;
        }
        let len = buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(buffer.len());
        out.push(String::from_utf16_lossy(&buffer[..len]));
    }
    out
}

/// The title, tooltip and command line of one jump list entry.
pub fn format_item(item: &RecentEntry, data_root: &Path) -> (String, String, String) {
    match item {
        RecentEntry::Local { path } => {
            let title = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| path.display().to_string());
            let tooltip = path.display().to_string();
            let args = format!("--data-root {} {}", quote(data_root), quote(path));
            (title, tooltip, args)
        }
        RecentEntry::Wsl { distro, path } => {
            let base = path
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(path);
            let title = format!("{base} [WSL: {distro}]");
            let tooltip = format!("WSL ({distro}): {path}");
            let args = format!(
                "--data-root {} --remote wsl+{distro} {}",
                quote(data_root),
                quote(Path::new(path))
            );
            (title, tooltip, args)
        }
        RecentEntry::Ssh { host, path } => {
            let base = path
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(path);
            let title = format!("{base} [SSH: {host}]");
            let tooltip = format!("SSH ({host}): {path}");
            let args = format!(
                "--data-root {} --remote ssh-remote+{} {}",
                quote(data_root),
                host,
                quote(Path::new(path))
            );
            (title, tooltip, args)
        }
        RecentEntry::Container { container, path } => {
            let base = path
                .rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(path);
            let title = format!("{base} [Container: {container}]");
            let tooltip = format!("Container ({container}): {path}");
            let args = format!(
                "--data-root {} --remote attached-container+{} {}",
                quote(data_root),
                container,
                quote(Path::new(path))
            );
            (title, tooltip, args)
        }
    }
}

/// Quotes one argument the way the Windows command line parses it back:
/// backslashes are literal except before a quote, where they must be doubled.
fn quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for character in value.chars() {
        match character {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                quoted.push(character);
            }
        }
    }
    // The closing quote needs every pending backslash doubled.
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::{format_item, quote, removed_by_user, RecentEntry};
    use std::path::{Path, PathBuf};

    #[test]
    fn jump_items_name_the_workspace_and_target() {
        let root = Path::new(r"D:\data");
        let (title, tooltip, args) = format_item(
            &RecentEntry::Local {
                path: PathBuf::from(r"D:\work\app"),
            },
            root,
        );
        assert_eq!(title, "app");
        assert_eq!(tooltip, r"D:\work\app");
        assert_eq!(args, r#"--data-root "D:\data" "D:\work\app""#);

        let (title, tooltip, args) = format_item(
            &RecentEntry::Wsl {
                distro: "Ubuntu-26.04".into(),
                path: "/home/me/project".into(),
            },
            root,
        );
        assert_eq!(title, "project [WSL: Ubuntu-26.04]");
        assert_eq!(tooltip, "WSL (Ubuntu-26.04): /home/me/project");
        assert_eq!(
            args,
            r#"--data-root "D:\data" --remote wsl+Ubuntu-26.04 "/home/me/project""#
        );

        let (title, tooltip, args) = format_item(
            &RecentEntry::Ssh {
                host: "user@example.com".into(),
                path: "/home/me/project".into(),
            },
            root,
        );
        assert_eq!(title, "project [SSH: user@example.com]");
        assert_eq!(tooltip, "SSH (user@example.com): /home/me/project");
        assert_eq!(
            args,
            r#"--data-root "D:\data" --remote ssh-remote+user@example.com "/home/me/project""#
        );
    }

    #[test]
    fn quoting_keeps_a_trailing_backslash_escaped() {
        assert_eq!(quote(Path::new(r"D:\")), r#""D:\\""#);
        assert_eq!(quote(Path::new(r"D:\work")), r#""D:\work""#);
        // An embedded quote gets a backslash, and the run before it doubles.
        assert_eq!(quote(Path::new(r#"D:\a\"b"#)), r#""D:\a\\\"b""#);
    }

    #[test]
    fn removed_entries_compare_by_target() {
        assert!(removed_by_user(
            &[r#"--data-root "D:\data" "D:\Work""#.into()],
            r#"--data-root "D:\data" "D:\work""#,
            false
        ));
        // Linux folders are case-sensitive.
        assert!(!removed_by_user(
            &[r#"--remote wsl+Ubuntu "/home/me/App""#.into()],
            r#"--remote wsl+Ubuntu "/home/me/app""#,
            true
        ));
    }
}
