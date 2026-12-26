//! Best-effort sync of the installed copy's uninstall registry metadata.
//!
//! Only `--apply-update` calls [`sync`], and only after a successful swap.
//! Portable copies have no HKCU uninstall key: `RegOpenKeyExW` is used (never
//! `RegCreateKeyExW`) so a missing key or mismatched `InstallLocation` is a
//! silent no-op. Win32 FFI is isolated here so the update logic stays clear.

use std::path::Path;

/// Inno Setup's per-user uninstall key: `AppId` with its `{{` escape resolved,
/// plus the `_is1` suffix Inno Setup appends.
#[cfg(windows)]
const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{7B0E4A52-6C9D-4E1B-9A3F-2D8C5F1E0B64}_is1";

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Compares a registry `InstallLocation` with the install root: trims
/// whitespace and surrounding quotes, drops repeated trailing separators and
/// compares case-insensitively. Empty values never match.
#[cfg(any(windows, test))]
fn same_install_location(reg_value: &str, install_root: &Path) -> bool {
    fn normalize(text: &str) -> &str {
        text.trim()
            .trim_matches('"')
            .trim()
            .trim_start_matches(r"\\?\")
            .trim_end_matches(['\\', '/'])
    }
    let reg = normalize(reg_value);
    let root_owned = install_root.to_string_lossy();
    let root = normalize(&root_owned);
    !reg.is_empty() && !root.is_empty() && reg.to_lowercase() == root.to_lowercase()
}

/// Updates the installed copy's `DisplayVersion` and `InstallDate` after a
/// successful in-place update. Portable installs have no uninstall key; a
/// missing key or an `InstallLocation` mismatch is a silent no-op.
#[cfg(windows)]
pub fn sync(install_root: &Path, version: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE,
    };

    if version.is_empty() {
        return Ok(());
    }
    let subkey = wide(UNINSTALL_SUBKEY);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: subkey is NUL-terminated and lives for the call; RegOpenKeyExW
    // never creates a key. On success the handle is closed exactly once below.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WRITE,
            &mut key,
        )
    };
    if status == 2 || status == 3 {
        return Ok(());
    }
    if status != 0 {
        return Err(format!("open uninstall key: {status}"));
    }
    let result = sync_open_uninstall_version(key, install_root, version);
    // SAFETY: key came from RegOpenKeyExW and is closed once.
    unsafe { RegCloseKey(key) };
    result.map_err(|error| format!("sync uninstall version: {error}"))
}

#[cfg(not(windows))]
pub fn sync(_install_root: &Path, _version: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn sync_open_uninstall_version(
    key: windows_sys::Win32::System::Registry::HKEY,
    install_root: &Path,
    version: &str,
) -> std::io::Result<()> {
    let Some(location) = query_reg_sz(key, "InstallLocation")? else {
        return Ok(());
    };
    if !same_install_location(&location, install_root) {
        return Ok(());
    }
    set_reg_sz(key, "DisplayVersion", version)?;
    set_reg_sz(key, "InstallDate", &local_install_date())
}

#[cfg(windows)]
fn query_reg_sz(
    key: windows_sys::Win32::System::Registry::HKEY,
    name: &str,
) -> std::io::Result<Option<String>> {
    use windows_sys::Win32::System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ};

    let name = wide(name);
    let mut kind: u32 = 0;
    let mut bytes: u32 = 0;
    // SAFETY: name is NUL-terminated and lives for the call; a null buffer
    // with zero length asks for the value size.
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
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    if (kind != REG_SZ && kind != REG_EXPAND_SZ) || bytes == 0 || !bytes.is_multiple_of(2) {
        return Ok(None);
    }
    let mut buffer = vec![0u16; bytes as usize / 2];
    // SAFETY: buffer has room for the reported byte count; bytes is even.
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
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    buffer.truncate((bytes as usize / 2).min(buffer.len()));
    while buffer.last() == Some(&0) {
        buffer.pop();
    }
    Ok(Some(String::from_utf16_lossy(&buffer)))
}

#[cfg(windows)]
fn set_reg_sz(
    key: windows_sys::Win32::System::Registry::HKEY,
    name: &str,
    value: &str,
) -> std::io::Result<()> {
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_SZ};

    let name = wide(name);
    let data = wide(value);
    let bytes = data
        .len()
        .checked_mul(2)
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| std::io::Error::from_raw_os_error(87))?;
    // SAFETY: name and data are NUL-terminated and live for the call; string
    // values carry a byte length.
    let status =
        unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), bytes) };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

#[cfg(windows)]
const TIME_ZONE_ID_STANDARD: u32 = 1;
#[cfg(windows)]
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

#[cfg(windows)]
#[repr(C)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[repr(C)]
struct WinTimeZoneInformation {
    bias: i32,
    standard_name: [u16; 32],
    standard_start_date: WinSystemTime,
    standard_bias: i32,
    daylight_name: [u16; 32],
    daylight_start_date: WinSystemTime,
    daylight_bias: i32,
}

// SAFETY: GetTimeZoneInformation writes only into the passed
// TIME_ZONE_INFORMATION buffer and is provided by kernel32 on Windows.
#[cfg(windows)]
unsafe extern "system" {
    fn GetTimeZoneInformation(info: *mut WinTimeZoneInformation) -> u32;
}

#[cfg(windows)]
fn local_utc_offset_seconds() -> i64 {
    let mut info: WinTimeZoneInformation = unsafe { std::mem::zeroed() };
    // SAFETY: info is a writable Win32 TIME_ZONE_INFORMATION buffer.
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    let mut bias = info.bias;
    if id == TIME_ZONE_ID_DAYLIGHT {
        bias += info.daylight_bias;
    } else if id == TIME_ZONE_ID_STANDARD {
        bias += info.standard_bias;
    }
    // Windows defines UTC = local time + bias.
    -i64::from(bias) * 60
}

/// Local `YYYYMMDD` date from the UNIX epoch with pure integer calendar math.
#[cfg(windows)]
fn local_install_date() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let utc_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let local_secs = utc_secs + local_utc_offset_seconds();
    let (year, month, day) = civil_from_days(local_secs.div_euclid(86_400));
    format!("{year:04}{month:02}{day:02}")
}

/// Days since 1970-01-01 from a proleptic Gregorian calendar date.
#[cfg(all(windows, test))]
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    const EPOCH_SHIFT: i64 = 719_468;
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - EPOCH_SHIFT
}

/// Inverse of [`days_from_civil`]: Howard Hinnant's integer calendar math.
#[cfg(windows)]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    const EPOCH_SHIFT: i64 = 719_468;
    let z = days + EPOCH_SHIFT;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = era * 400 + yoe;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_install_location_compares_windows_paths() {
        let root = Path::new(r"C:\Apps\native-vscode");
        for value in [
            r"C:\Apps\native-vscode",
            r"C:\Apps\native-vscode\",
            r"C:\Apps\native-vscode\\\\",
            r"c:\apps\NATIVE-VSCODE/",
            r"  C:\Apps\native-vscode\  ",
            r#""C:\Apps\native-vscode\""#,
            r"\\?\C:\Apps\native-vscode\",
        ] {
            assert!(same_install_location(value, root), "{value}");
        }
        for value in [
            "",
            "   ",
            r#""""#,
            r"C:\Apps\native-vscode-2",
            r"C:\Apps\other",
            r"D:\Apps\native-vscode",
        ] {
            assert!(!same_install_location(value, root), "{value}");
        }
        assert!(!same_install_location("", Path::new(r"C:\")));
        assert!(same_install_location(
            r"C:\Apps\native-vscode",
            Path::new(r"\\?\C:\Apps\native-vscode")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn civil_date_conversion_round_trips() {
        for (year, month, day) in [
            (1970, 1, 1),
            (2000, 3, 1),
            (2024, 2, 29),
            (2026, 12, 26),
            (2038, 1, 19),
        ] {
            assert_eq!(
                civil_from_days(days_from_civil(year, month, day)),
                (year, month, day)
            );
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        let date = local_install_date();
        assert_eq!(date.len(), 8);
        assert!(date.bytes().all(|b| b.is_ascii_digit()));
    }

    #[cfg(windows)]
    #[test]
    fn sync_never_creates_a_missing_key() {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        };

        let subkey = wide(UNINSTALL_SUBKEY);
        let mut probe: HKEY = std::ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut probe) };
        if status == 0 {
            // An installed copy owns this key; leave it untouched.
            unsafe { RegCloseKey(probe) };
            return;
        }
        assert!(matches!(status, 2 | 3));
        assert_eq!(sync(Path::new(r"C:\Apps\native-vscode"), "9.9.9"), Ok(()));
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut probe) };
        assert_ne!(status, 0, "sync must not create the uninstall key");
    }
}
