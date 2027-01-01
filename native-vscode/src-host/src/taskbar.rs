//! Native Windows taskbar progress indicator and overlay badges via `ITaskbarList3`.

/// High-level progress state shown on a window's Windows taskbar button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarProgress {
    None,
    Indeterminate,
    Determinate { completed: u64, total: u64 },
    Normal(u64, u64),
    Paused(u64, u64),
    Error(u64, u64),
}

impl TaskbarProgress {
    /// Maps a Dev Container stage string to a taskbar progress state:
    /// non-empty stages show an indeterminate marquee; empty clears it.
    pub fn from_stage(stage: &str) -> Self {
        if stage.trim().is_empty() {
            Self::None
        } else {
            Self::Indeterminate
        }
    }

    /// Creates a determinate progress state from a percentage clamped to `0..=100`.
    pub fn from_percentage(percent: u8) -> Self {
        Self::Determinate {
            completed: u64::from(percent.min(100)),
            total: 100,
        }
    }

    /// Computes a clamped percentage in `0..=100` without overflowing on large totals.
    pub fn clamped_percent(completed: u64, total: u64) -> u64 {
        if total == 0 {
            return 0;
        }
        let clamped = completed.min(total);
        ((u128::from(clamped) * 100) / u128::from(total)) as u64
    }

    /// Returns normalized `(completed, total)` values for determinate states,
    /// ensuring `total >= 1` and `completed <= total`.
    pub fn normalized_values(self) -> Option<(u64, u64)> {
        match self {
            Self::None | Self::Indeterminate => None,
            Self::Determinate { completed, total }
            | Self::Normal(completed, total)
            | Self::Paused(completed, total)
            | Self::Error(completed, total) => {
                let safe_total = total.max(1);
                Some((completed.min(safe_total), safe_total))
            }
        }
    }

    /// Returns the clamped percentage `0..=100` for determinate states.
    pub fn percent(self) -> Option<u64> {
        self.normalized_values()
            .map(|(completed, total)| Self::clamped_percent(completed, total))
    }

    /// Maps an update workflow state string to a taskbar progress state.
    pub fn from_update_state(state: &str) -> Self {
        match state.trim() {
            "downloading" | "staging" => Self::Indeterminate,
            "failed" => Self::Error(100, 100),
            _ => Self::None,
        }
    }

    /// Logical state label corresponding to the Win32 `TBPF_*` flag.
    pub const fn state_label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Indeterminate => "indeterminate",
            Self::Determinate { .. } | Self::Normal(_, _) => "normal",
            Self::Paused(_, _) => "paused",
            Self::Error(_, _) => "error",
        }
    }
}

/// Status overlay badge shown on a window's Windows taskbar button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarOverlay {
    None,
    Building,
    Remote,
    Error,
}

impl TaskbarOverlay {
    /// Accessible description passed to `ITaskbarList3::SetOverlayIcon`.
    pub const fn description(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Building => "Building or updating",
            Self::Remote => "Connected to remote workspace",
            Self::Error => "Operation failed",
        }
    }

    /// Resolves the overlay badge from current window activity flags.
    pub const fn from_state(has_error: bool, busy: bool, is_remote: bool) -> Self {
        if has_error {
            Self::Error
        } else if busy {
            Self::Building
        } else if is_remote {
            Self::Remote
        } else {
            Self::None
        }
    }
}

/// Updates the Windows taskbar progress indicator for `hwnd`.
/// Must be called on the UI thread where COM is already initialized.
#[cfg(windows)]
pub fn set_window_progress(hwnd: isize, progress: TaskbarProgress) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        ITaskbarList3, TaskbarList, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL,
        TBPF_PAUSED,
    };

    if hwnd == 0 {
        return;
    }
    let hwnd = HWND(hwnd as *mut std::ffi::c_void);
    // SAFETY: called on the UI thread where winit/WebView2 have initialized COM.
    unsafe {
        let Ok(list): windows::core::Result<ITaskbarList3> =
            CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        else {
            return;
        };
        if list.HrInit().is_err() {
            return;
        }
        match progress {
            TaskbarProgress::None => {
                let _ = list.SetProgressState(hwnd, TBPF_NOPROGRESS);
            }
            TaskbarProgress::Indeterminate => {
                let _ = list.SetProgressState(hwnd, TBPF_INDETERMINATE);
            }
            TaskbarProgress::Determinate { completed, total }
            | TaskbarProgress::Normal(completed, total) => {
                let safe_total = total.max(1);
                let _ = list.SetProgressState(hwnd, TBPF_NORMAL);
                let _ = list.SetProgressValue(hwnd, completed.min(safe_total), safe_total);
            }
            TaskbarProgress::Paused(completed, total) => {
                let safe_total = total.max(1);
                let _ = list.SetProgressState(hwnd, TBPF_PAUSED);
                let _ = list.SetProgressValue(hwnd, completed.min(safe_total), safe_total);
            }
            TaskbarProgress::Error(completed, total) => {
                let safe_total = total.max(1);
                let _ = list.SetProgressState(hwnd, TBPF_ERROR);
                let _ = list.SetProgressValue(hwnd, completed.min(safe_total), safe_total);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn set_window_progress(_hwnd: isize, _progress: TaskbarProgress) {}

/// Updates the Windows taskbar status overlay icon for `hwnd`.
/// Uses built-in shared system icons (no extra asset dependencies) and falls
/// back safely to `HICON::default()` when clearing or if icon loading fails.
/// Must be called on the UI thread where COM is already initialized.
#[cfg(windows)]
pub fn set_overlay_icon(hwnd: isize, overlay: TaskbarOverlay) {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};
    use windows::Win32::UI::WindowsAndMessaging::{
        LoadIconW, HICON, IDI_APPLICATION, IDI_ERROR, IDI_INFORMATION,
    };

    if hwnd == 0 {
        return;
    }
    let hwnd = HWND(hwnd as *mut std::ffi::c_void);
    let description = HSTRING::from(overlay.description());
    // SAFETY: called on the UI thread where winit/WebView2 have initialized COM.
    // Shared system icons loaded with `LoadIconW(None, IDI_*)` must not be destroyed.
    unsafe {
        let Ok(list): windows::core::Result<ITaskbarList3> =
            CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)
        else {
            return;
        };
        if list.HrInit().is_err() {
            return;
        }
        let icon = match overlay {
            TaskbarOverlay::None => HICON::default(),
            TaskbarOverlay::Building => LoadIconW(None, IDI_INFORMATION).unwrap_or_default(),
            TaskbarOverlay::Remote => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            TaskbarOverlay::Error => LoadIconW(None, IDI_ERROR).unwrap_or_default(),
        };
        let _ = list.SetOverlayIcon(hwnd, icon, PCWSTR(description.as_ptr()));
    }
}

#[cfg(not(windows))]
pub fn set_overlay_icon(_hwnd: isize, _overlay: TaskbarOverlay) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_stage_toggles_indeterminate_and_none() {
        assert_eq!(TaskbarProgress::from_stage(""), TaskbarProgress::None);
        assert_eq!(TaskbarProgress::from_stage("   "), TaskbarProgress::None);
        assert_eq!(
            TaskbarProgress::from_stage("Building Dev Container..."),
            TaskbarProgress::Indeterminate
        );
    }

    #[test]
    fn percentage_and_normalized_values_clamp_safely() {
        assert_eq!(
            TaskbarProgress::from_percentage(0),
            TaskbarProgress::Determinate {
                completed: 0,
                total: 100
            }
        );
        assert_eq!(TaskbarProgress::from_percentage(42).percent(), Some(42));
        assert_eq!(
            TaskbarProgress::from_percentage(150),
            TaskbarProgress::Determinate {
                completed: 100,
                total: 100
            }
        );
        assert_eq!(TaskbarProgress::clamped_percent(50, 0), 0);
        assert_eq!(TaskbarProgress::clamped_percent(150, 100), 100);
        assert_eq!(TaskbarProgress::clamped_percent(u64::MAX, u64::MAX), 100);
        assert_eq!(
            TaskbarProgress::Paused(15, 0).normalized_values(),
            Some((1, 1))
        );
        assert_eq!(
            TaskbarProgress::Error(25, 100).normalized_values(),
            Some((25, 100))
        );
        assert_eq!(TaskbarProgress::None.normalized_values(), None);
        assert_eq!(TaskbarProgress::Indeterminate.percent(), None);
    }

    #[test]
    fn state_labels_and_update_state_mapping() {
        assert_eq!(TaskbarProgress::None.state_label(), "none");
        assert_eq!(
            TaskbarProgress::Indeterminate.state_label(),
            "indeterminate"
        );
        assert_eq!(TaskbarProgress::from_percentage(50).state_label(), "normal");
        assert_eq!(TaskbarProgress::Normal(1, 2).state_label(), "normal");
        assert_eq!(TaskbarProgress::Paused(1, 2).state_label(), "paused");
        assert_eq!(TaskbarProgress::Error(1, 2).state_label(), "error");

        assert_eq!(
            TaskbarProgress::from_update_state("downloading"),
            TaskbarProgress::Indeterminate
        );
        assert_eq!(
            TaskbarProgress::from_update_state("staging"),
            TaskbarProgress::Indeterminate
        );
        assert_eq!(
            TaskbarProgress::from_update_state("failed"),
            TaskbarProgress::Error(100, 100)
        );
        assert_eq!(
            TaskbarProgress::from_update_state("downloaded"),
            TaskbarProgress::None
        );
    }

    #[test]
    fn overlay_descriptions_and_priority_mapping() {
        assert_eq!(TaskbarOverlay::None.description(), "");
        assert_eq!(
            TaskbarOverlay::Building.description(),
            "Building or updating"
        );
        assert_eq!(
            TaskbarOverlay::Remote.description(),
            "Connected to remote workspace"
        );
        assert_eq!(TaskbarOverlay::Error.description(), "Operation failed");

        assert_eq!(
            TaskbarOverlay::from_state(true, true, true),
            TaskbarOverlay::Error
        );
        assert_eq!(
            TaskbarOverlay::from_state(false, true, true),
            TaskbarOverlay::Building
        );
        assert_eq!(
            TaskbarOverlay::from_state(false, false, true),
            TaskbarOverlay::Remote
        );
        assert_eq!(
            TaskbarOverlay::from_state(false, false, false),
            TaskbarOverlay::None
        );
    }
}
