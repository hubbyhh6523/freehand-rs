use serde_json::{json, Value};
use std::path::PathBuf;

/// Where the window was and how big, in logical pixels, plus whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Saved {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub maximized: bool,
}

/// A screen's area, for checking that a remembered window is still on one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub const MIN_W: f32 = 640.0;
pub const MIN_H: f32 = 420.0;
/// How much of the window must be on a screen for it to count as reachable.
const VISIBLE: f32 = 120.0;

fn path() -> PathBuf {
    let home = std::env::var_os("FREEHAND_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(
                std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .unwrap_or_default(),
            )
            .join(".freehand")
        });
    home.join("desktop-window.json")
}

pub fn load() -> Option<Saved> {
    let text = std::fs::read_to_string(path()).ok()?;
    parse(&text)
}

pub fn parse(text: &str) -> Option<Saved> {
    let v: Value = serde_json::from_str(text).ok()?;
    let num = |k: &str| v.get(k).and_then(Value::as_f64).map(|n| n as f32);
    let saved = Saved {
        x: num("x")?,
        y: num("y")?,
        w: num("w")?,
        h: num("h")?,
        maximized: v.get("maximized").and_then(Value::as_bool).unwrap_or(false),
    };
    [saved.x, saved.y, saved.w, saved.h]
        .iter()
        .all(|n| n.is_finite())
        .then_some(saved)
}

pub fn save(saved: &Saved) {
    let text = json!({
        "x": saved.x, "y": saved.y, "w": saved.w, "h": saved.h, "maximized": saved.maximized,
    })
    .to_string();
    let file = path();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Written beside and renamed over, so a crash never leaves half a file.
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

/// The remembered window, made safe to open: not smaller than usable, and on a screen
/// that still exists (a monitor can be unplugged). None when it cannot be shown at all
/// and the window should be centred as for a first start.
pub fn fit(saved: Saved, screens: &[Area]) -> Option<Saved> {
    let w = saved.w.max(MIN_W);
    let h = saved.h.max(MIN_H);
    let reachable = screens.iter().any(|s| {
        let overlap_w = (saved.x + w).min(s.x + s.w) - saved.x.max(s.x);
        let overlap_h = (saved.y + h).min(s.y + s.h) - saved.y.max(s.y);
        overlap_w >= VISIBLE && overlap_h >= VISIBLE
    });
    reachable.then_some(Saved { w, h, ..saved })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    #[test]
    fn a_saved_window_reads_back() {
        let s = Saved { x: 10.0, y: 20.0, w: 900.0, h: 600.0, maximized: true };
        let text = json!({"x": 10.0, "y": 20.0, "w": 900.0, "h": 600.0, "maximized": true}).to_string();
        assert_eq!(parse(&text), Some(s));
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(r#"{"x":1,"y":2,"w":3}"#), None);
        assert_eq!(parse(r#"{"x":1,"y":2,"w":3,"h":4}"#).map(|s| s.maximized), Some(false));
    }

    #[test]
    fn a_window_on_a_missing_screen_is_not_restored() {
        let only = [screen(0.0, 0.0, 1920.0, 1080.0)];
        let on = Saved { x: 100.0, y: 100.0, w: 1000.0, h: 700.0, maximized: false };
        assert!(fit(on, &only).is_some());
        // Was on a second monitor to the right that is now gone.
        let gone = Saved { x: 2500.0, ..on };
        assert_eq!(fit(gone, &only), None);
        // Still there with the second monitor back.
        let both = [only[0], screen(1920.0, 0.0, 1920.0, 1080.0)];
        assert!(fit(gone, &both).is_some());
    }

    #[test]
    fn a_window_barely_on_screen_counts_as_lost() {
        let only = [screen(0.0, 0.0, 1920.0, 1080.0)];
        // 30 px of it shows: the title bar could not be grabbed.
        let edge = Saved { x: 1890.0, y: 100.0, w: 1000.0, h: 700.0, maximized: false };
        assert_eq!(fit(edge, &only), None);
    }

    #[test]
    fn a_tiny_saved_size_is_raised_to_the_minimum() {
        let only = [screen(0.0, 0.0, 1920.0, 1080.0)];
        let tiny = Saved { x: 0.0, y: 0.0, w: 50.0, h: 50.0, maximized: false };
        let fitted = fit(tiny, &only).unwrap();
        assert_eq!((fitted.w, fitted.h), (MIN_W, MIN_H));
    }
}
