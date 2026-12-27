use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The last normal (non-maximized) geometry of a Workbench window, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// Whether `(x, y)` lies inside the monitor rectangle (half-open bounds).
fn contains(m: &Rect, x: i32, y: i32) -> bool {
    x >= m.x
        && x < m.x.saturating_add(m.width as i32)
        && y >= m.y
        && y < m.y.saturating_add(m.height as i32)
}

/// Whether a point lies on a known monitor. Geometry updates require this:
/// a maximize can report Moved before is_maximized() flips, with the
/// maximized origin (-13,-13) that must never be saved as the normal rect.
pub fn on_screen(monitors: &[Rect], x: i32, y: i32) -> bool {
    monitors.iter().any(|m| contains(m, x, y))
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
    let json = serde_json::json!({
        "width": state.width,
        "height": state.height,
        "x": state.x,
        "y": state.y,
        "maximized": state.maximized,
    });
    if let Err(error) = crate::data_root::write_atomic(&path(vendor), &json.to_string()) {
        crate::host_log!("WARN", "save window state: {error}");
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

/// Offsets a new non-maximized window by `step` physical pixels whenever an
/// existing window origin sits within half a step of its origin (a near-equal
/// position, not only an exact match: DPI rounding and nudged windows would
/// otherwise still land almost on top). When the next offset would leave the
/// owning monitor, placement wraps back to that monitor's top-left margin,
/// one step in, instead of stacking on the existing windows again. Once that
/// diagonal orbit closes around occupied origins (its wrap ring is full), the
/// first free origin on a parallel diagonal lane is used; only a window whose
/// monitor has no free slot left anywhere (e.g. it nearly fills the screen)
/// keeps the last candidate. Maximized windows, windows on an unknown monitor
/// and non-positive steps are returned unchanged.
pub fn cascade(
    mut state: WindowState,
    existing: &[(i32, i32)],
    monitors: &[Rect],
    step: i32,
) -> WindowState {
    if state.maximized || existing.is_empty() || step <= 0 {
        return state;
    }
    let Some(m) = monitors.iter().find(|m| contains(m, state.x, state.y)) else {
        return state;
    };
    let threshold = (step / 2).max(1) as u32;
    let max_x =
        m.x.saturating_add(m.width.saturating_sub(state.width) as i32);
    let max_y =
        m.y.saturating_add(m.height.saturating_sub(state.height) as i32);
    let collides = |x: i32, y: i32| {
        existing
            .iter()
            .any(|&(ox, oy)| ox.abs_diff(x) < threshold && oy.abs_diff(y) < threshold)
    };
    // Origins rejected on the way down the diagonal, including the wrap
    // ring. The next-origin rule is deterministic over a finite set of
    // in-bounds positions, so either a free origin appears or one repeats.
    let mut tried: Vec<(i32, i32)> = Vec::new();
    loop {
        if !collides(state.x, state.y) {
            return state;
        }
        // Revisiting a rejected origin marks a closed orbit: every slot the
        // diagonal and its wrap ring can reach is occupied. Look one lane
        // over instead of spinning or returning a stacked origin.
        if tried.contains(&(state.x, state.y)) {
            if let Some((x, y)) =
                free_lattice_origin(m, state.width, state.height, existing, threshold, step)
            {
                state.x = x;
                state.y = y;
            }
            return state;
        }
        tried.push((state.x, state.y));
        let next_x = state.x.saturating_add(step);
        let next_y = state.y.saturating_add(step);
        if next_x > max_x || next_y > max_y {
            // Off the bottom or right edge: wrap to the monitor's top-left
            // margin, clamped so an oversized window never lands left of it.
            state.x = m.x.saturating_add(step).min(max_x).max(m.x);
            state.y = m.y.saturating_add(step).min(max_y).max(m.y);
        } else {
            state.x = next_x;
            state.y = next_y;
        }
    }
}

/// Fallback origins once the diagonal orbit is full: walks the lattice of
/// positions spaced `step` apart from the monitor's wrapped top-left margin
/// in diagonal lanes parallel to the cascade line. Lanes shifted right of
/// the main diagonal are tried before lanes shifted below it, so successive
/// windows keep stepping diagonally instead of stacking. Returns the first
/// origin not within `threshold` of any existing one, or `None` when every
/// lattice slot is occupied (a window nearly as large as its monitor).
fn free_lattice_origin(
    monitor: &Rect,
    width: u32,
    height: u32,
    existing: &[(i32, i32)],
    threshold: u32,
    step: i32,
) -> Option<(i32, i32)> {
    let max_x = monitor
        .x
        .saturating_add(monitor.width.saturating_sub(width) as i32);
    let max_y = monitor
        .y
        .saturating_add(monitor.height.saturating_sub(height) as i32);
    let margin_x = monitor.x.saturating_add(step).min(max_x).max(monitor.x);
    let margin_y = monitor.y.saturating_add(step).min(max_y).max(monitor.y);
    let columns = max_x.saturating_sub(margin_x) / step;
    let rows = max_y.saturating_sub(margin_y) / step;
    let collides = |x: i32, y: i32| {
        existing
            .iter()
            .any(|&(ox, oy)| ox.abs_diff(x) < threshold && oy.abs_diff(y) < threshold)
    };
    for lane in 1..=columns.max(rows) {
        // A positive lane starts `lane` steps right of the margin and runs
        // down the diagonal; a negative one starts `lane` steps below it.
        for (right, down) in [(lane, 0), (0, lane)] {
            if right > columns || down > rows {
                continue;
            }
            let (mut a, mut b) = (right, down);
            while a <= columns && b <= rows {
                let x = margin_x.saturating_add(a.saturating_mul(step));
                let y = margin_y.saturating_add(b.saturating_mul(step));
                if !collides(x, y) {
                    return Some((x, y));
                }
                a += 1;
                b += 1;
            }
        }
    }
    None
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

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn normal_window(x: i32, y: i32) -> WindowState {
        WindowState {
            width: 800,
            height: 600,
            x,
            y,
            maximized: false,
        }
    }

    #[test]
    fn cascade_leaves_non_colliding_windows_alone() {
        let monitors = [rect(0, 0, 1920, 1080)];
        let state = normal_window(100, 100);
        // First window: nothing else is alive.
        assert_eq!(cascade(state, &[], &monitors, 28), state);
        // Another window far from this origin does not push it.
        assert_eq!(cascade(state, &[(900, 400)], &monitors, 28), state);
        // Unknown monitor, non-positive step and maximized state are no-ops.
        assert_eq!(
            cascade(state, &[(100, 100)], &[rect(3840, 0, 1920, 1080)], 28),
            state
        );
        assert_eq!(cascade(state, &[(100, 100)], &monitors, 0), state);
        let mut maximized = state;
        maximized.maximized = true;
        assert_eq!(cascade(maximized, &[(100, 100)], &monitors, 28), maximized);
    }

    #[test]
    fn cascade_offsets_each_consecutive_window_by_one_step() {
        let monitors = [rect(0, 0, 1920, 1080)];
        let first = normal_window(100, 100);
        let second = cascade(first, &[(100, 100)], &monitors, 28);
        assert_eq!((second.x, second.y), (128, 128));
        let third = cascade(first, &[(100, 100), (second.x, second.y)], &monitors, 28);
        assert_eq!((third.x, third.y), (156, 156));
        assert_eq!((third.width, third.height), (800, 600));
        assert!(!third.maximized);
    }

    #[test]
    fn cascade_treats_nearby_origins_as_colliding() {
        let monitors = [rect(0, 0, 1920, 1080)];
        // A few pixels off (DPI rounding, nudged window) still collides.
        let state = cascade(normal_window(100, 100), &[(103, 97)], &monitors, 28);
        assert_eq!((state.x, state.y), (128, 128));
        // Half a step away is already a distinct slot.
        let state = cascade(normal_window(100, 100), &[(114, 100)], &monitors, 28);
        assert_eq!((state.x, state.y), (100, 100));
    }

    #[test]
    fn cascade_wraps_to_the_monitor_top_left_margin_at_the_edge() {
        let monitors = [rect(0, 0, 1920, 1080)];
        // Largest origin on this monitor is (1120, 480); one step past it
        // wraps to the top-left margin (28, 28).
        let state = cascade(normal_window(1120, 480), &[(1120, 480)], &monitors, 28);
        assert_eq!((state.x, state.y), (28, 28));
        // A secondary monitor wraps to its own origin, not the primary's.
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)];
        let state = cascade(normal_window(3040, 480), &[(3040, 480)], &monitors, 28);
        assert_eq!((state.x, state.y), (1948, 28));
    }

    #[test]
    fn cascade_keeps_advancing_when_the_wrapped_slot_is_taken() {
        let monitors = [rect(0, 0, 1920, 1080)];
        // The edge slot wraps to (28, 28), which an earlier window occupies;
        // the next try moves one more step instead of stacking there.
        let state = cascade(
            normal_window(1120, 480),
            &[(1120, 480), (28, 28)],
            &monitors,
            28,
        );
        assert_eq!((state.x, state.y), (56, 56));
    }

    #[test]
    fn cascade_keeps_finding_fresh_origins_after_the_wrap_ring_fills() {
        // The default 1536x918 window on a 1920x1080 monitor at 100% DPI:
        // base (192,81), two diagonal steps, then the wrap ring
        // (28,28)..(140,140). A fixed iteration cap would keep circling that
        // five-slot ring and return an origin on top of an earlier window.
        let monitors = [rect(0, 0, 1920, 1080)];
        let base = WindowState {
            width: 1536,
            height: 918,
            x: 192,
            y: 81,
            maximized: false,
        };
        let mut existing: Vec<(i32, i32)> = Vec::new();
        for index in 0..16 {
            let placed = cascade(base, &existing, &monitors, 28);
            assert!(
                existing
                    .iter()
                    .all(|&(ox, oy)| ox.abs_diff(placed.x) >= 14 || oy.abs_diff(placed.y) >= 14),
                "window {index} placed on top of an existing one: {placed:?} in {existing:?}"
            );
            assert!(
                placed.x >= 0
                    && placed.y >= 0
                    && placed.x + placed.width as i32 <= 1920
                    && placed.y + placed.height as i32 <= 1080,
                "window {index} left the monitor: {placed:?}"
            );
            if index == 8 {
                // Ninth window: the ring is full, so it takes the start of
                // the first parallel diagonal lane instead of stacking.
                assert_eq!((placed.x, placed.y), (56, 28));
            }
            existing.push((placed.x, placed.y));
        }
        assert_eq!(
            &existing[..8],
            &[
                (192, 81),
                (220, 109),
                (248, 137),
                (28, 28),
                (56, 56),
                (84, 84),
                (112, 112),
                (140, 140),
            ]
        );
        let mut unique = existing.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), existing.len());
    }
}
