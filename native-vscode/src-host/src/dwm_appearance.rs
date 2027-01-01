//! Windows 11 DWM appearance attributes (immersive dark mode, rounded corners)
//! and pure cross-monitor DPI synchronization state. Keeping the policy pure
//! lets every attribute mapping and scaling guard be unit-tested on any platform.

/// `DWMWA_USE_IMMERSIVE_DARK_MODE` (Windows 10 20H1+ / Windows 11).
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

/// `DWMWA_WINDOW_CORNER_PREFERENCE` (Windows 11 Build 22000+).
pub const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;

/// `DWMWCP_ROUND`: round window corners if appropriate.
pub const DWMWCP_ROUND: i32 = 2;

/// Pure policy describing which DWM window attributes to apply to a top-level HWND.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DwmAppearanceSpec {
    pub dark_mode: bool,
    pub corner_preference: i32,
}

impl Default for DwmAppearanceSpec {
    fn default() -> Self {
        Self::for_theme(true)
    }
}

impl DwmAppearanceSpec {
    /// Builds an appearance spec for a dark or light window theme using rounded corners.
    pub fn for_theme(is_dark: bool) -> Self {
        Self {
            dark_mode: is_dark,
            corner_preference: DWMWCP_ROUND,
        }
    }

    /// Returns `(dwAttribute, value)` for `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    pub fn dark_mode_attribute(self) -> (u32, i32) {
        (DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(self.dark_mode))
    }

    /// Returns `(dwAttribute, value)` for `DWMWA_WINDOW_CORNER_PREFERENCE`.
    pub fn corner_preference_attribute(self) -> (u32, i32) {
        (DWMWA_WINDOW_CORNER_PREFERENCE, self.corner_preference)
    }

    /// Returns all DWM attributes to apply in order.
    pub fn attributes(self) -> [(u32, i32); 2] {
        [
            self.dark_mode_attribute(),
            self.corner_preference_attribute(),
        ]
    }
}

/// Returns whether a monitor or window scale factor is finite and strictly positive.
pub fn is_valid_scale_factor(scale_factor: f64) -> bool {
    scale_factor.is_finite() && scale_factor > 0.0
}

/// Converts a physical pixel size into a rounded logical pixel size.
/// Returns `None` when `scale_factor` is NaN, infinite, zero, or negative.
pub fn scale_logical_size(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
) -> Option<(u32, u32)> {
    if !is_valid_scale_factor(scale_factor) {
        return None;
    }
    let width = (f64::from(physical_width) / scale_factor)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32;
    let height = (f64::from(physical_height) / scale_factor)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32;
    Some((width, height))
}

/// Synchronized window geometry emitted when scale factor or size meaningfully changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DpiSyncUpdate {
    pub scale_factor: f64,
    pub physical_size: (u32, u32),
    pub logical_size: (u32, u32),
}

/// Tracks a window's last applied DPI scale factor and physical inner size to
/// filter invalid values and suppress redundant WebView2 bounds refreshes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DpiSyncState {
    scale_factor: f64,
    last_size: (u32, u32),
}

impl DpiSyncState {
    /// Creates a new tracker, falling back to `1.0` when `initial_scale_factor` is invalid.
    pub fn new(initial_scale_factor: f64, initial_size: (u32, u32)) -> Self {
        let scale_factor = if is_valid_scale_factor(initial_scale_factor) {
            initial_scale_factor
        } else {
            1.0
        };
        Self {
            scale_factor,
            last_size: initial_size,
        }
    }

    pub fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    pub fn last_size(&self) -> (u32, u32) {
        self.last_size
    }

    /// Processes a `ScaleFactorChanged` event. Returns `None` for invalid scale
    /// factors or redundant `(scale_factor, physical_size)` pairs.
    pub fn on_scale_factor_changed(
        &mut self,
        scale_factor: f64,
        physical_size: (u32, u32),
    ) -> Option<DpiSyncUpdate> {
        let logical_size = scale_logical_size(physical_size.0, physical_size.1, scale_factor)?;
        if (scale_factor - self.scale_factor).abs() <= f64::EPSILON
            && physical_size == self.last_size
        {
            return None;
        }
        self.scale_factor = scale_factor;
        self.last_size = physical_size;
        Some(DpiSyncUpdate {
            scale_factor,
            physical_size,
            logical_size,
        })
    }
}

#[cfg(windows)]
#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: *mut std::ffi::c_void,
        dw_attribute: u32,
        pv_attribute: *const std::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;
}

/// Applies Windows 11 DWM appearance attributes (immersive dark mode and rounded
/// corners) to `hwnd`. Errors on older Windows builds that do not support an
/// attribute (for example attribute 33 on Windows 10) are silently ignored.
#[cfg(windows)]
pub fn apply_window_appearance(hwnd: isize, spec: DwmAppearanceSpec) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as *mut std::ffi::c_void;
    for (attribute, value) in spec.attributes() {
        // SAFETY: `hwnd` is a non-null top-level window handle on the UI thread,
        // `value` is a live 4-byte `i32` matching `BOOL`/`DWM_WINDOW_CORNER_PREFERENCE`,
        // and `DwmSetWindowAttribute` reads it synchronously.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&value as *const i32).cast::<std::ffi::c_void>(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}

#[cfg(not(windows))]
pub fn apply_window_appearance(_hwnd: isize, _spec: DwmAppearanceSpec) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_theme_spec_maps_expected_dwm_attributes() {
        let spec = DwmAppearanceSpec::for_theme(true);
        assert_eq!(spec, DwmAppearanceSpec::default());
        assert_eq!(spec.dark_mode_attribute(), (20, 1));
        assert_eq!(spec.corner_preference_attribute(), (33, 2));
        assert_eq!(spec.attributes(), [(20, 1), (33, 2)]);
    }

    #[test]
    fn light_theme_spec_maps_expected_dwm_attributes() {
        let spec = DwmAppearanceSpec::for_theme(false);
        assert_eq!(spec.dark_mode_attribute(), (20, 0));
        assert_eq!(spec.corner_preference_attribute(), (33, 2));
        assert_eq!(spec.attributes(), [(20, 0), (33, 2)]);
    }

    #[test]
    fn scale_logical_size_rounds_physical_dimensions() {
        assert_eq!(scale_logical_size(1920, 1080, 1.0), Some((1920, 1080)));
        assert_eq!(scale_logical_size(2880, 1620, 1.5), Some((1920, 1080)));
        assert_eq!(scale_logical_size(3840, 2160, 2.0), Some((1920, 1080)));
        assert_eq!(scale_logical_size(1001, 501, 1.5), Some((667, 334)));
        assert_eq!(scale_logical_size(0, 0, 1.25), Some((0, 0)));
    }

    #[test]
    fn scale_logical_size_rejects_invalid_scale_factors() {
        for invalid in [0.0, -1.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(scale_logical_size(1920, 1080, invalid), None);
        }
    }

    #[test]
    fn dpi_sync_state_sanitizes_invalid_initial_scale_factor() {
        let state = DpiSyncState::new(f64::NAN, (1280, 720));
        assert_eq!(state.scale_factor(), 1.0);
        assert_eq!(state.last_size(), (1280, 720));

        let neg = DpiSyncState::new(-2.0, (800, 600));
        assert_eq!(neg.scale_factor(), 1.0);
    }

    #[test]
    fn dpi_sync_state_ignores_invalid_updates_without_mutating_state() {
        let mut state = DpiSyncState::new(1.25, (1600, 900));
        for invalid in [0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(state.on_scale_factor_changed(invalid, (2400, 1350)), None);
        }
        assert_eq!(state.scale_factor(), 1.25);
        assert_eq!(state.last_size(), (1600, 900));
    }

    #[test]
    fn dpi_sync_state_deduplicates_redundant_events_and_emits_changes() {
        let mut state = DpiSyncState::new(1.0, (1280, 720));
        assert_eq!(state.on_scale_factor_changed(1.0, (1280, 720)), None);

        let first = state
            .on_scale_factor_changed(1.5, (1920, 1080))
            .expect("DPI change should emit an update");
        assert_eq!(
            first,
            DpiSyncUpdate {
                scale_factor: 1.5,
                physical_size: (1920, 1080),
                logical_size: (1280, 720),
            }
        );
        // Same scale and physical size should be suppressed.
        assert_eq!(state.on_scale_factor_changed(1.5, (1920, 1080)), None);

        // Same scale with a new physical size should emit a bounds sync update.
        let resized = state
            .on_scale_factor_changed(1.5, (2560, 1440))
            .expect("size change should emit an update");
        assert_eq!(resized.logical_size, (1707, 960));
        assert_eq!(state.last_size(), (2560, 1440));
    }
}
