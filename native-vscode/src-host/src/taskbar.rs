//! Native Windows taskbar progress indicator via `ITaskbarList3`.

/// High-level progress state shown on a window's Windows taskbar button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarProgress {
    None,
    Indeterminate,
    Normal(u64, u64),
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
}

/// Updates the Windows taskbar progress indicator for `hwnd`.
/// Must be called on the UI thread where COM is already initialized.
#[cfg(windows)]
pub fn set_window_progress(hwnd: isize, progress: TaskbarProgress) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        ITaskbarList3, TaskbarList, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL,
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
            TaskbarProgress::Normal(completed, total) => {
                let _ = list.SetProgressState(hwnd, TBPF_NORMAL);
                let _ = list.SetProgressValue(hwnd, completed, total.max(1));
            }
            TaskbarProgress::Error(completed, total) => {
                let _ = list.SetProgressState(hwnd, TBPF_ERROR);
                let _ = list.SetProgressValue(hwnd, completed, total.max(1));
            }
        }
    }
}

#[cfg(not(windows))]
pub fn set_window_progress(_hwnd: isize, _progress: TaskbarProgress) {}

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
}
