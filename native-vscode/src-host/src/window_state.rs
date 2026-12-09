use std::path::{Path, PathBuf};

/// The last normal (non-maximized) geometry of a Workbench window, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub maximized: bool,
}

/// A monitor rectangle used to reject stale off-screen geometry.
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Whether a point lies on a known monitor. Geometry updates require this:
/// a maximize can report Moved before is_maximized() flips, with the
/// maximized origin (-13,-13) that must never be saved as the normal rect.
pub fn on_screen(monitors: &[Rect], x: i32, y: i32) -> bool {
    monitors.iter().any(|m| {
        x >= m.x
            && x < m.x.saturating_add(m.width as i32)
            && y >= m.y
            && y < m.y.saturating_add(m.height as i32)
    })
}

pub fn path(vendor: &Path) -> PathBuf {
    crate::data_root::state(vendor).join("window-state.json")
}

pub fn load(vendor: &Path) -> Option<WindowState> {
    let text = std::fs::read_to_string(path(vendor)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let u = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
    };
    let i = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_i64())
            .and_then(|n| i32::try_from(n).ok())
    };
    Some(WindowState {
        width: u("width")?,
        height: u("height")?,
        x: i("x")?,
        y: i("y")?,
        maximized: value.get("maximized")?.as_bool()?,
    })
}

pub fn save(vendor: &Path, state: &WindowState) {
    let file = path(vendor);
    let Some(parent) = file.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // ponytail: direct write; load() rejects a truncated file, so a crash costs
    // one restore, not a broken host. Switch to write-temp-rename if it ever matters.
    let json = serde_json::json!({
        "width": state.width,
        "height": state.height,
        "x": state.x,
        "y": state.y,
        "maximized": state.maximized,
    });
    if let Err(error) = std::fs::write(&file, json.to_string()) {
        eprintln!("save window state: {error}");
    }
}

/// ponytail: a flat clamp plus an on-screen point test; a multi-monitor-aware
pub fn sanitize(
    saved: Option<WindowState>,
    monitors: &[Rect],
    fallback: WindowState,
) -> WindowState {
    let Some(mut state) = saved else {
        return fallback;
    };
    let contains = |m: &Rect, x: i32, y: i32| {
        x >= m.x
            && x < m.x.saturating_add(m.width as i32)
            && y >= m.y
            && y < m.y.saturating_add(m.height as i32)
    };
    // Clamp against the monitor that owns the saved origin, not the widest monitor.
    if let Some(m) = monitors.iter().find(|m| contains(m, state.x, state.y)) {
        state.width = state.width.clamp(640.min(m.width), m.width);
        state.height = state.height.clamp(480.min(m.height), m.height);
        if state.x.saturating_add(state.width as i32) > m.x.saturating_add(m.width as i32) {
            state.x = m.x + (m.width as i32 - state.width as i32) / 2;
        }
        if state.y.saturating_add(state.height as i32) > m.y.saturating_add(m.height as i32) {
            state.y = m.y + (m.height as i32 - state.height as i32) / 2;
        }
        return state;
    }
    // Off-screen: center the final dimensions on the fallback monitor.
    let Some(m) = monitors
        .iter()
        .find(|m| contains(m, fallback.x, fallback.y))
        .or_else(|| monitors.first())
    else {
        return fallback;
    };
    state.width = state.width.clamp(640.min(m.width), m.width);
    state.height = state.height.clamp(480.min(m.height), m.height);
    state.x = m.x + (m.width as i32 - state.width as i32) / 2;
    state.y = m.y + (m.height as i32 - state.height as i32) / 2;
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    // ponytail: the system temp dir can be unwritable under a sandbox; fall back to the build tree.
    fn scratch() -> std::path::PathBuf {
        let name = format!("native-window-state-{}", rand::random::<u64>());
        let dir = std::env::temp_dir().join(&name);
        match std::fs::create_dir(&dir) {
            Ok(()) => dir,
            Err(_) => {
                let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/tmp")
                    .join(name);
                std::fs::create_dir_all(&dir).expect("scratch directory");
                dir
            }
        }
    }

    use crate::ENV_LOCK;

    #[test]
    fn round_trips_through_the_data_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let original = WindowState {
            width: 1440,
            height: 900,
            x: -320,
            y: 180,
            maximized: true,
        };
        save(&vendor, &original);
        assert_eq!(load(&vendor), Some(original));
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn on_screen_matches_monitor_bounds() {
        let monitors = [
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        assert!(on_screen(&monitors, 300, 200));
        assert!(on_screen(&monitors, -100, 50));
        assert!(!on_screen(&monitors, -13, -13));
        assert!(!on_screen(&monitors, 99999, 0));
        assert!(!on_screen(&[], 0, 0));
    }

    #[test]
    fn rejects_broken_or_out_of_range_state() {
        let _guard = ENV_LOCK.lock().unwrap();
        let base = scratch();
        std::env::set_var("VSCODE_DATA", &base);
        let vendor = base.join("vendor");
        let dir = crate::data_root::state(&vendor);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("window-state.json"), "{not json").unwrap();
        assert_eq!(load(&vendor), None);
        std::env::remove_var("VSCODE_DATA");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clamps_to_the_owning_monitor_and_centers_stale_geometry() {
        let fallback = WindowState {
            width: 1536,
            height: 918,
            x: 192,
            y: 81,
            maximized: false,
        };
        let monitors = [
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            },
            Rect {
                x: 3840,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        // A geometry valid on the big monitor must be clamped to the second one.
        let second = sanitize(
            Some(WindowState {
                width: 3000,
                height: 1800,
                x: 3840,
                y: 0,
                maximized: false,
            }),
            &monitors,
            fallback,
        );
        assert_eq!((second.width, second.height), (1920, 1080));
        assert_eq!((second.x, second.y), (3840, 0));
        // Off-screen geometry is centered using its own sanitized dimensions.
        let one = [Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        let stale = sanitize(
            Some(WindowState {
                width: 1800,
                height: 1000,
                x: 5000,
                y: 5000,
                maximized: true,
            }),
            &one,
            fallback,
        );
        assert_eq!((stale.width, stale.height), (1800, 1000));
        assert_eq!((stale.x, stale.y), (60, 40));
        assert!(stale.maximized);
    }
}
