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

/// Refreshes the jump list in the background.
pub fn sync_async(exe: PathBuf, data_root: PathBuf, recent: Vec<RecentEntry>) {
    std::thread::spawn(move || {
        if let Err(error) = sync(&exe, &data_root, &recent) {
            eprintln!("update taskbar jump list: {error}");
        }
    });
}

fn sync(exe: &Path, data_root: &Path, recent: &[RecentEntry]) -> windows::core::Result<()> {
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

    let recent_collection: IObjectCollection =
        unsafe { CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)? };
    let limit = (min_slots as usize).min(RECENT_LIMIT);
    let mut added = 0usize;
    for item in recent {
        if added >= limit {
            break;
        }
        let (title, tooltip, args) = format_item(item, data_root);
        // The user removed this entry from the taskbar list by hand; putting
        // it back on every refresh would ignore that.
        if removed_args
            .iter()
            .any(|removed| removed.eq_ignore_ascii_case(&args))
        {
            continue;
        }
        let link = build_shell_link(exe, &args, &title, &tooltip)?;
        unsafe { recent_collection.AddObject(&link)? };
        added += 1;
    }
    if added > 0 {
        let array: IObjectArray = recent_collection.cast()?;
        let category = HSTRING::from("Recent");
        unsafe { list.AppendCategory(PCWSTR(category.as_ptr()), &array)? };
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

/// The argument lines the user removed from the jump list, so a refresh does
/// not resurrect them.
fn collect_removed_args(removed: &IObjectArray) -> Vec<String> {
    let mut out = Vec::new();
    let count = unsafe { removed.GetCount().unwrap_or(0) };
    for index in 0..count {
        let Ok(link) = (unsafe { removed.GetAt::<IShellLinkW>(index) }) else {
            continue;
        };
        // GetArguments fills a NUL-terminated UTF-16 buffer.
        let mut buffer = vec![0u16; 1024];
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
    }
}

fn quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    let trailing = value.chars().rev().take_while(|c| *c == '\\').count();
    let mut quoted = String::with_capacity(value.len() + trailing + 2);
    quoted.push('"');
    quoted.push_str(&value);
    quoted.extend(std::iter::repeat_n('\\', trailing));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::{format_item, quote, RecentEntry};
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
    }

    #[test]
    fn quoting_keeps_a_trailing_backslash_escaped() {
        assert_eq!(quote(Path::new(r"D:\")), r#""D:\\""#);
        assert_eq!(quote(Path::new(r"D:\work")), r#""D:\work""#);
    }
}
