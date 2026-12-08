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
    let widest = monitors.iter().map(|m| m.width).max().unwrap_or(8192);
    let tallest = monitors.iter().map(|m| m.height).max().unwrap_or(4320);
    state.width = state.width.clamp(640, widest.clamp(640, 8192));
    state.height = state.height.clamp(480, tallest.clamp(480, 4320));
    let on_screen = monitors.iter().any(|m| {
        state.x >= m.x
            && state.x < m.x.saturating_add(m.width as i32)
            && state.y >= m.y
            && state.y < m.y.saturating_add(m.height as i32)
    });
    if !monitors.is_empty() && !on_screen {
        state.x = fallback.x;
        state.y = fallback.y;
    }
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

    #[test]
    fn round_trips_through_the_data_root() {
        let base = scratch();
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
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rejects_broken_or_out_of_range_state() {
        let base = scratch();
        let vendor = base.join("vendor");
        let dir = crate::data_root::state(&vendor);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("window-state.json"), "{not json").unwrap();
        assert_eq!(load(&vendor), None);
        let fallback = WindowState {
            width: 1280,
            height: 800,
            x: 100,
            y: 100,
            maximized: false,
        };
        let monitors = [Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        let stale = WindowState {
            width: 20,
            height: 10,
            x: 5000,
            y: 5000,
            maximized: true,
        };
        let fixed = sanitize(Some(stale), &monitors, fallback);
        assert_eq!(fixed.width, 640);
        assert_eq!(fixed.height, 480);
        assert_eq!((fixed.x, fixed.y), (100, 100));
        assert!(fixed.maximized);
        std::fs::remove_dir_all(&base).ok();
    }
}
