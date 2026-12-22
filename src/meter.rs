//! The context bar in the footer, and the slam it plays when the model shrinks its own context.
//!
//! Parity port of `src/freehand/meter.py` (microsoft/FreeHand main a5e3ebe). At rest the bar sits
//! in the footer, filled with the accent. When the model edits its context the bar moves up to a
//! stage between the activity line and the input, sliding to the left edge with its length
//! unchanged (TRAVEL frames). There "The model is editing its own context" shimmers behind a
//! breathing diamond for a while (WAIT), the slam plays, the result line holds (HOLD) and the bar
//! slides back down; the result line then stays in the scrollback exactly as it was on the stage.
//!
//! The slam follows a 30 fps keyframe plan (drawn at 60 fps, positions interpolated): the edge
//! pulls back a little (frames 16-30), slams back to the new level with a light trail (30-44),
//! and on impact (44) the number turns white, sparks fly above and below and the stage shakes by
//! a column, before a damped wobble settles it. Glow and scaling, which a terminal cannot draw,
//! become brighter cells and round font-dot sparks; backgrounds stay untouched so the effect
//! works on any terminal colours.
//!
//! A palette is Python's `dict[str, str]` (`style.PALETTES[...]`): role name to `#rrggbb`.
//! Python's `random.Random(seed)` is reproduced exactly (MT19937 with CPython's seeding), so the
//! sparks and the impact shake land cell for cell where the original puts them. `round()` is
//! Python's round-half-even; float formatting matches because Rust's `{:.2}`-style formatting
//! also rounds half to even on the exact binary value.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;

/// A colour palette: role name (`text`, `dim`, `accent`, `rule`, `s1`..`s8`, ...) to `#rrggbb`.
pub type Palette = HashMap<String, String>;

pub const FPS: i64 = 30;
pub const ARM: i64 = 16;
pub const GO: i64 = 30;
pub const HIT: i64 = 44;
pub const END: i64 = 90; // keyframes, in frames of a 30 fps clock
pub const TRAVEL: i64 = 10; // frames to move between the footer and the stage, each way
pub const WAIT: i64 = 60; // frames on the stage before the slam starts
pub const HOLD: i64 = 45; // ... and after it ends
pub const TOTAL: i64 = 2 * TRAVEL + WAIT + END + HOLD;
pub const BREATH: f64 = 2.6; // seconds: one pulse of the working dot
pub const SWEEP: f64 = 3.0; // seconds: the shortest light sweep
pub const PULSE: f64 = 1.2; // seconds: one breath of the diamond while the edit is under way
pub const REFRESH: i64 = 60; // redraws a second while a slam plays
pub const STAGE_ROWS: usize = 4; // sparks, the label, the bar, sparks
pub const WHITE: &str = "#ffffff";

/// Python `round(x)` with no ndigits: round half to even, as an integer.
fn py_round(x: f64) -> i64 {
    let floor = x.floor();
    let diff = x - floor;
    let f = floor as i64;
    if diff < 0.5 {
        f
    } else if diff > 0.5 {
        f + 1
    } else if f % 2 == 0 {
        f
    } else {
        f + 1
    }
}

/// Python `f"{v:02x}"` (a negative value keeps its sign, where Rust would print two's complement).
fn py_hex2(v: i64) -> String {
    if v >= 0 {
        format!("{v:02x}")
    } else {
        format!("-{:x}", -v)
    }
}

fn channels(c: &str) -> [i64; 3] {
    let bytes = c.as_bytes();
    [1, 3, 5].map(|i| {
        i64::from_str_radix(std::str::from_utf8(&bytes[i..i + 2]).unwrap_or("0"), 16).unwrap_or(0)
    })
}

pub fn blend(a: &str, b: &str, t: f64) -> String {
    let t = t.clamp(0.0, 1.0);
    let (x, y) = (channels(a), channels(b));
    let mut out = String::from("#");
    for (u, v) in x.iter().zip(y.iter()) {
        out.push_str(&py_hex2(py_round(*u as f64 + (*v - *u) as f64 * t)));
    }
    out
}

fn oklch(c: &str) -> (f64, f64, f64) {
    let lin = |i: usize| {
        let v = channels(c)[i] as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = (lin(0), lin(1), lin(2));
    let cube_root = |x: f64| x.powf(1.0 / 3.0);
    let l = cube_root(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
    let m = cube_root(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
    let s = cube_root(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
    let big_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    (big_l, a.hypot(bb), bb.atan2(a))
}

fn hex_of(big_l: f64, c: f64, h: f64) -> Option<String> {
    let (a, b) = (c * h.cos(), c * h.sin());
    let l = (big_l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (big_l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (big_l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let rgb = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
    if rgb.iter().any(|v| *v < -1e-4 || *v > 1.0 + 1e-4) {
        return None;
    }
    let mut out = String::from("#");
    for v in rgb {
        let v = v.clamp(0.0, 1.0);
        let encoded = if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055
        };
        out.push_str(&py_hex2(py_round(255.0 * encoded)));
    }
    Some(out)
}

pub fn tint(grey: &str, colour: &str, t: f64, lift: f64) -> String {
    // From *grey* (its lightness only) to *colour* along that colour's own hue, so every step in
    // between is the same colour, only greyer, never drifting toward yellow or blue the way a
    // plain RGB blend does. *lift* moves the far end's lightness; chroma is trimmed where the
    // terminal's sRGB cannot show it.
    let t = t.clamp(0.0, 1.0);
    let l0 = oklch(grey).0;
    let (l1, c1, h) = oklch(colour);
    let big_l = l0 + (l1 + lift - l0) * t;
    let mut c = c1 * t;
    while c > 0.0 && hex_of(big_l, c, h).is_none() {
        c -= 0.005;
    }
    hex_of(big_l, c.max(0.0), h).unwrap_or_else(|| blend(grey, colour, t))
}

pub fn shimmer(n: usize, secs: f64, p: &Palette, dark: bool) -> Vec<String> {
    // Colours for n letters with a band of light sweeping slowly along them: grey letters lit
    // toward white on a dark terminal, toward the text colour on a light one. No hue at all, so
    // nothing in between can look muddy.
    let peak = if dark { WHITE } else { &p["text"] };
    let period = SWEEP.max((n as f64 + 8.0) / 9.0); // about nine letters a second, at least SWEEP a pass
    let centre = (secs.rem_euclid(period) / period) * (n as f64 + 8.0) - 4.0;
    (0..n)
        .map(|i| {
            let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
            blend(&p["dim"], peak, 0.9 * lit)
        })
        .collect()
}

pub fn is_dark(p: &Palette) -> bool {
    oklch(&p["text"]).0 > 0.6
}

pub fn hot(p: &Palette) -> String {
    // What a flash of light heads for: white on a dark terminal; on a light one white would
    // vanish, so the text.
    if is_dark(p) {
        WHITE.to_string()
    } else {
        p["text"].clone()
    }
}

pub fn ease(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

pub const KINDS: [&str; 3] = ["line", "wide", "block"]; // thin line; longer thin line; solid bar in 1/8 cells
pub const PARTS: &str = " ▏▎▍▌▋▊▉█";

pub fn bar_width(columns: i64, kind: &str) -> usize {
    // How many cells the footer's bar gets in a footer this wide (0: no room for a bar).
    if columns < 72 {
        return 0;
    }
    if kind == "wide" {
        if columns < 90 {
            16
        } else if columns < 100 {
            24
        } else if columns < 140 {
            40
        } else {
            48
        }
    } else if columns < 90 {
        12
    } else if columns < 100 {
        16
    } else if columns < 140 {
        24
    } else {
        32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub ch: String,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
}

impl Cell {
    pub fn plain(ch: &str) -> Self {
        Cell {
            ch: ch.to_string(),
            fg: None,
            bg: None,
            bold: false,
        }
    }

    pub fn fg(ch: &str, fg: &str) -> Self {
        Cell {
            ch: ch.to_string(),
            fg: Some(fg.to_string()),
            bg: None,
            bold: false,
        }
    }

    pub fn bold(ch: &str, fg: &str) -> Self {
        Cell {
            ch: ch.to_string(),
            fg: Some(fg.to_string()),
            bg: None,
            bold: true,
        }
    }

    pub fn style(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(fg) = &self.fg {
            parts.push(format!("fg:{fg}"));
        }
        if let Some(bg) = &self.bg {
            parts.push(format!("bg:{bg}"));
        }
        if self.bold {
            parts.push("bold".to_string());
        }
        parts.join(" ")
    }
}

/// Python `random.Random(seed)` for an integer seed: MT19937 seeded by CPython's
/// `init_by_array` over the seed's little-endian 32-bit chunks, `random()` as `genrand_res53`.
struct PyRandom {
    mt: [u32; 624],
    index: usize,
}

impl PyRandom {
    fn new(seed: i64) -> Self {
        let mut key: Vec<u32> = Vec::new();
        let mut n = seed.unsigned_abs();
        while n > 0 {
            key.push((n & 0xffff_ffff) as u32);
            n >>= 32;
        }
        if key.is_empty() {
            key.push(0);
        }
        let mut rnd = PyRandom {
            mt: [0; 624],
            index: 624,
        };
        rnd.init_genrand(19650218);
        let (mut i, mut j) = (1usize, 0usize);
        let mut k = 624usize.max(key.len());
        while k > 0 {
            let prev = rnd.mt[i - 1];
            rnd.mt[i] = (rnd.mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1664525)))
                .wrapping_add(key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= 624 {
                rnd.mt[0] = rnd.mt[623];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
            k -= 1;
        }
        let mut k = 623usize;
        while k > 0 {
            let prev = rnd.mt[i - 1];
            rnd.mt[i] = (rnd.mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1566083941)))
                .wrapping_sub(i as u32);
            i += 1;
            if i >= 624 {
                rnd.mt[0] = rnd.mt[623];
                i = 1;
            }
            k -= 1;
        }
        rnd.mt[0] = 0x8000_0000;
        rnd
    }

    fn init_genrand(&mut self, seed: u32) {
        self.mt[0] = seed;
        for i in 1..624 {
            let prev = self.mt[i - 1];
            self.mt[i] = 1812433253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(i as u32);
        }
        self.index = 624;
    }

    fn genrand_int32(&mut self) -> u32 {
        if self.index >= 624 {
            for i in 0..624 {
                let y = (self.mt[i] & 0x8000_0000) | (self.mt[(i + 1) % 624] & 0x7fff_ffff);
                self.mt[i] = self.mt[(i + 397) % 624] ^ (y >> 1);
                if y % 2 == 1 {
                    self.mt[i] ^= 0x9908_b0df;
                }
            }
            self.index = 0;
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    fn random(&mut self) -> f64 {
        let a = (self.genrand_int32() >> 5) as f64;
        let b = (self.genrand_int32() >> 6) as f64;
        (a * 67108864.0 + b) / 9007199254740992.0
    }
}

/// Python `time.monotonic()`: seconds from an arbitrary origin, only differences matter.
fn monotonic() -> f64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// One context edit, from the share of the window in use before it to the share after (0..1).
/// `note` follows the label once it lands, e.g. "48.2K → ≈9.6K tokens (-80%)"; `by_model` is
/// False when the user edited it.
#[derive(Debug, Clone)]
pub struct Slam {
    pub a: f64,
    pub b: f64,
    pub note: String,
    pub doing: String,
    pub done_label: String,
    pub t0: f64,
    /// (columns per frame, rows per frame, life, delay)
    pub sparks: Vec<(f64, f64, f64, f64)>,
    pub top_speed: f64,
}

impl Slam {
    pub fn new(before: f64, after: f64, note: &str, start: Option<f64>, by_model: bool) -> Self {
        let (doing, done_label) = if by_model {
            (
                "The model is editing its own context",
                "The model edited its own context",
            )
        } else {
            ("Loading your edited context", "You edited the context")
        };
        let mut slam = Slam {
            a: before.clamp(0.0, 1.0) * 100.0,
            b: after.clamp(0.0, 1.0) * 100.0,
            note: note.to_string(),
            doing: doing.to_string(),
            done_label: done_label.to_string(),
            t0: start.unwrap_or_else(monotonic),
            sparks: Vec::new(),
            top_speed: 1.0,
        };
        let mut rnd = PyRandom::new(44);
        for _ in 0..24 {
            let ang = (rnd.random() * 360.0).to_radians();
            let v = 0.5 + rnd.random() * 1.2;
            slam.sparks.push((
                ang.cos() * v * 1.3,
                ang.sin() * v * 0.22,
                14.0 + rnd.random() * 16.0,
                rnd.random() * 3.0,
            ));
        }
        let top = (GO..=HIT)
            .map(|f| (slam.edge(f as f64) - slam.edge((f - 1) as f64)).abs())
            .fold(0.0f64, f64::max);
        slam.top_speed = if top == 0.0 { 1.0 } else { top };
        slam
    }

    /// Frames since the bar started moving up: travel, wait, slam, hold and travel back.
    pub fn clock(&self, now: Option<f64>) -> f64 {
        (now.unwrap_or_else(monotonic) - self.t0) * FPS as f64
    }

    pub fn done(&self, now: Option<f64>) -> bool {
        self.clock(now) >= TOTAL as f64
    }

    /// The result line, cell for cell as the scrollback prints it once the stage closes.
    pub fn line(&self, p: &Palette) -> Vec<Cell> {
        let mut cells = vec![
            Cell::plain(" "),
            Cell::fg("◆", &p["text"]),
            Cell::plain(" "),
        ];
        cells.extend(
            self.done_label
                .chars()
                .map(|ch| Cell::bold(&ch.to_string(), &p["text"])),
        );
        if !self.note.is_empty() {
            cells.extend(" · ".chars().map(|ch| Cell::fg(&ch.to_string(), &p["dim"])));
            cells.extend(
                self.note
                    .chars()
                    .map(|ch| Cell::fg(&ch.to_string(), &p["text"])),
            );
        }
        cells
    }

    /// Where the bar ends at slam frame f (travel excluded), in percent.
    pub fn edge(&self, f: f64) -> f64 {
        if f < ARM as f64 {
            return self.a;
        }
        let pull = 2.5f64.min((100.0 - self.a) / 2.0);
        if f < GO as f64 {
            return self.a + pull * (1.0 - (1.0 - (f - ARM as f64) / (GO - ARM) as f64).powi(3));
        }
        if f < HIT as f64 {
            return self.a
                + pull
                + (self.b - self.a - pull) * ((f - GO as f64) / (HIT - GO) as f64).powi(4);
        }
        let t = f - HIT as f64;
        (self.b + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin()).max(0.0)
    }
}

pub fn ramp(stops: &[String], t: f64) -> String {
    // The colour at t (0..1) along *stops*, which are spread evenly.
    let t = t.clamp(0.0, 1.0) * (stops.len() - 1) as f64;
    let i = (t as i64).min(stops.len() as i64 - 2).max(0) as usize;
    blend(&stops[i], &stops[i + 1], t - i as f64)
}

pub fn spectrum(p: &Palette) -> Vec<String> {
    // The logo's spectrum in this palette, from the ribbon's left tip to its right one (drawn in
    // brand.mark only).
    (1..=8).map(|i| p[&format!("s{i}")].clone()).collect()
}

pub fn gradient(p: &Palette, _k: usize, _n: usize) -> String {
    // The fill of cell k of an n-cell bar: the accent, the same in every cell. The logo's
    // spectrum is kept for the mark in the welcome; a bar that is on screen all day stays one
    // calm colour.
    p["accent"].to_lowercase() // as blend() writes colours, which is what cells hold
}

/// n cells filled to pct percent with the gradient, plus the slam's light: heat whitens the fill
/// toward its end, head the end itself, trail lights cells behind a moving edge, glint the cells
/// around it at impact. A line ends on a whole cell; a block bar ends to an eighth of a cell, its
/// edge cell split between the fill (foreground of a partial block) and the track (background).
#[allow(clippy::too_many_arguments)]
pub fn bar(
    pct: f64,
    n: usize,
    p: &Palette,
    heat: f64,
    head: f64,
    trail: f64,
    glint: f64,
    afterglow: f64,
    freed: f64,
    kind: &str,
) -> Vec<Cell> {
    if kind == "block" {
        return block_bar(pct, n, p, heat, head, trail, glint, afterglow, freed);
    }
    let ke = pct / 100.0 * n as f64;
    let ek = (n as i64 - 1).min(ke as i64);
    let fr = ke - (ke as i64) as f64;
    // any use at all shows one cell
    let last = (if fr >= 0.5 || ke >= n as f64 {
        ek
    } else {
        ek - 1
    })
    .max(if pct >= 0.5 { 0 } else { -1 });
    let mut cells: Vec<Cell> = Vec::new();
    for k in 0..n {
        if (k as i64) <= last {
            // the bar always ends on a whole cell
            let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
            let mut c = blend(
                &gradient(p, k, n),
                WHITE,
                heat * (0.2 + 0.65 * toward * toward),
            );
            if k as i64 == last && head > 0.02 {
                c = blend(&c, WHITE, head);
            }
            cells.push(Cell::fg("━", &c));
            continue;
        }
        let (mut c, d) = (p["rule"].clone(), k as f64 + 0.5 - ke);
        if trail > 0.5 && d < trail {
            c = blend(
                &c,
                &blend(&gradient(p, k, n), WHITE, 0.55 + heat * 0.4),
                (1.0 - d / trail).powf(1.1),
            );
        } else if afterglow > 0.0 && (k as f64) < freed {
            c = blend(
                &c,
                &gradient(p, k, n),
                0.4 * afterglow * (1.0 - d / (2.0f64).max((freed - ke) * 0.7)).max(0.0),
            );
        }
        cells.push(Cell::fg("━", &c));
    }
    if glint > 0.05 {
        for (k, cell) in cells.iter_mut().enumerate() {
            let g = glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
            if g > 0.05 {
                if let Some(fg) = &cell.fg {
                    cell.fg = Some(blend(fg, WHITE, g));
                }
            }
        }
    }
    cells
}

#[allow(clippy::too_many_arguments)]
fn block_bar(
    pct: f64,
    n: usize,
    p: &Palette,
    heat: f64,
    head: f64,
    trail: f64,
    glint: f64,
    afterglow: f64,
    freed: f64,
) -> Vec<Cell> {
    let ke = (pct / 100.0 * n as f64).max(if pct > 0.25 { 1.0 / 8.0 } else { 0.0 }); // any use shows a sliver
    let edge = ((ke.ceil() as i64) - 1).clamp(0, n as i64 - 1);
    const PARTS_CHARS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    let mut cells: Vec<Cell> = Vec::new();
    for k in 0..n {
        let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
        let mut fill = blend(
            &gradient(p, k, n),
            WHITE,
            heat * (0.2 + 0.65 * toward * toward),
        );
        if k as i64 == edge && head > 0.02 {
            fill = blend(&fill, WHITE, head);
        }
        let g = glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
        if g > 0.05 {
            fill = blend(&fill, WHITE, g);
        }
        let (mut track, d) = (p["rule"].clone(), k as f64 + 0.5 - ke);
        if trail > 0.5 && d > 0.0 && d < trail {
            track = blend(
                &track,
                &blend(&gradient(p, k, n), WHITE, 0.55 + heat * 0.4),
                (1.0 - d / trail).powf(1.1),
            );
        } else if afterglow > 0.0 && (k as f64) < freed && d > 0.0 {
            track = blend(
                &track,
                &gradient(p, k, n),
                0.4 * afterglow * (1.0 - d / (2.0f64).max((freed - ke) * 0.7)).max(0.0),
            );
        }
        let eighths = py_round((ke - k as f64).clamp(0.0, 1.0) * 8.0);
        cells.push(if eighths >= 8 {
            Cell::fg("█", &fill)
        } else if eighths <= 0 {
            Cell::fg("█", &track)
        } else {
            Cell {
                ch: PARTS_CHARS[eighths as usize].to_string(),
                fg: Some(fill),
                bg: Some(track),
                bold: false,
            }
        });
    }
    cells
}

/// The footer's bar at rest, then a space and the percentage.
pub fn footer(level: f64, n: usize, p: &Palette, kind: &str) -> Vec<Cell> {
    let mut cells = bar(level * 100.0, n, p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, kind);
    cells.push(Cell::plain(" "));
    let number = format!("{:>3}%", py_round(level * 100.0));
    cells.extend(
        number
            .chars()
            .map(|ch| Cell::fg(&ch.to_string(), &p["dim"])),
    );
    cells
}

/// The rows between the activity line and the input while a slam plays: sparks, the label, the
/// bar, sparks. `origin` is (column, cells) of the bar in the footer, where it travels from and
/// back to.
pub fn stage(
    slam: &Slam,
    width: usize,
    p: &Palette,
    origin: (i64, usize),
    now: Option<f64>,
    kind: &str,
) -> Vec<Vec<Cell>> {
    let g = slam.clock(now);
    let f = g - TRAVEL as f64 - WAIT as f64; // the slam's own frame; negative while it waits
    let mut rows: Vec<Vec<Cell>> = vec![vec![Cell::plain(" "); width]; STAGE_ROWS];
    let (tx, tn) = (10i64, origin.1); // slides to the left edge; its length never changes
    let (mut pct, mut heat, mut head, mut trail, mut glint, mut afterglow, mut hit) =
        (slam.a, 0.0, 0.0, 0.0, 0.0, 0.0, false);
    let (x, n);
    if g < TRAVEL as f64 {
        // rising from the footer
        let u = ease(g / TRAVEL as f64);
        x = py_round(origin.0 as f64 + (tx - origin.0) as f64 * u);
        n = (py_round(origin.1 as f64 + (tn as f64 - origin.1 as f64) * u)).max(4) as usize;
    } else if f < (END + HOLD) as f64 {
        // waiting, slamming, then holding the result
        x = tx;
        n = tn;
        hit = f >= HIT as f64;
        let ht = f - HIT as f64;
        pct = slam.edge(f);
        let span = (slam.a / slam.b.max(0.1) - 1.0).max(0.01);
        let fade = if hit {
            (1.0 - ht / (END - HIT - 6) as f64).max(0.0)
        } else {
            1.0
        };
        heat = fade
            * if hit {
                (-ht / 14.0).exp()
            } else if f < GO as f64 {
                0.12 * ((f - ARM as f64) / (GO - ARM) as f64).clamp(0.0, 1.0)
            } else {
                (0.12f64).max((slam.a / pct.max(slam.b).max(0.1) - 1.0) / span)
            };
        let speed = if hit {
            0.0
        } else {
            (slam.edge(f) - slam.edge(f - 1.0)).abs() / slam.top_speed
        };
        head = fade
            * if hit {
                (-ht / 5.0).exp()
            } else {
                0.3 * ((f - ARM as f64) / (GO - ARM) as f64).clamp(0.0, 1.0)
                    + 0.7 * (speed * 1.5).min(1.0)
            };
        trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        glint = if hit && ht < 9.0 {
            (-ht / 2.2).exp()
        } else {
            0.0
        };
        afterglow = if !hit && f >= GO as f64 { 1.0 } else { 0.0 };
    } else {
        // going back down
        let u = ease((g - TRAVEL as f64 - WAIT as f64 - END as f64 - HOLD as f64) / TRAVEL as f64);
        pct = slam.b;
        x = py_round(tx as f64 + (origin.0 - tx) as f64 * u);
        n = (py_round(tn as f64 + (origin.1 as f64 - tn as f64) * u)).max(4) as usize;
    }
    let x = x.min(width as i64 - n as i64 - 6).max(0);

    let label: Vec<Cell> = if f >= HIT as f64 {
        // the result line, the diamond flashing white as it lands
        let mut label = slam.line(p);
        label[1] = Cell {
            ch: "◆".to_string(),
            fg: Some(blend(&p["text"], &hot(p), (-(f - HIT as f64) / 4.0).exp())),
            bg: None,
            bold: f - (HIT as f64) < 12.0,
        };
        label
    } else {
        // under way: a breathing diamond, the words shimmering
        let secs = g / FPS as f64;
        let pulse = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * secs / PULSE).cos();
        let mark_ch = ["◇", "◈", "◆"][((pulse * 3.0) as usize).min(2)];
        let mark = Cell {
            ch: mark_ch.to_string(),
            fg: Some(blend(&p["dim"], &hot(p), 0.2 + 0.8 * pulse)),
            bg: None,
            bold: pulse > 0.66,
        };
        let mut label = vec![Cell::plain(" "), mark, Cell::plain(" ")];
        label.extend(
            slam.doing
                .chars()
                .zip(shimmer(slam.doing.chars().count(), secs, p, is_dark(p)))
                .map(|(ch, c)| Cell::fg(&ch.to_string(), &c)),
        );
        label
    };
    for (i, cell) in label.iter().take(width).enumerate() {
        rows[1][i] = cell.clone();
    }
    if x >= 8 {
        // the label sits where it sits in the footer
        for (i, ch) in "context".chars().enumerate() {
            let at = (x - 8) as usize + i;
            if at < width {
                rows[2][at] = Cell::fg(&ch.to_string(), &p["dim"]);
            }
        }
    }
    let bar_cells = bar(
        pct,
        n,
        p,
        heat,
        head,
        trail,
        glint,
        afterglow,
        slam.a / 100.0 * n as f64,
        kind,
    );
    for (i, cell) in bar_cells.into_iter().enumerate() {
        let at = x as usize + i;
        if at < width {
            rows[2][at] = cell;
        }
    }
    let number = format!("{:>3}%", py_round(pct));
    let ns: Vec<Cell> = number
        .chars()
        .map(|ch| Cell {
            ch: ch.to_string(),
            fg: Some(blend(&p["dim"], &hot(p), heat)),
            bg: None,
            bold: heat > 0.3,
        })
        .collect();
    for (i, cell) in ns.into_iter().enumerate() {
        let at = x as usize + n + 1 + i;
        if at < width {
            rows[2][at] = cell;
        }
    }

    if hit {
        // sparks: round font dots with a short fading tail
        let ht = f - HIT as f64;
        let tip = x as f64 + slam.b / 100.0 * n as f64;
        let mut lit_at: HashMap<(i64, i64), (f64, String)> = HashMap::new();
        for (vx, vy, life, delay) in &slam.sparks {
            let lt = ht - delay;
            if lt < 0.5 || lt > *life {
                continue;
            }
            for (back, dim) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.22)] {
                let u = lt - back;
                if u < 0.0 {
                    continue;
                }
                let k = (1.0 - 0.86f64.powf(u)) / 0.14;
                let sx = tip + vx * k;
                let sy = 2.5 + vy * k + 0.006 * u * u;
                let (cx, cy) = (sx as i64, sy.floor() as i64);
                if !(0..STAGE_ROWS as i64).contains(&cy) || !(0..width as i64).contains(&cx) {
                    continue;
                }
                let lit = (1.0 - lt / life) * dim;
                let glyph = if sy - (cy as f64) < 0.36 {
                    "˙"
                } else if sy - (cy as f64) < 0.64 {
                    "·"
                } else {
                    "."
                };
                if lit > lit_at.get(&(cx, cy)).map(|v| v.0).unwrap_or(0.0) {
                    lit_at.insert((cx, cy), (lit, glyph.to_string()));
                }
            }
        }
        let text_end = label.len() + 1;
        for ((cx, cy), (lit, glyph)) in lit_at {
            let (cxu, cyu) = (cx as usize, cy as usize);
            if rows[cyu][cxu].ch == " " && !(cyu == 1 && cxu < text_end) {
                // never between the label's words
                rows[cyu][cxu] = Cell {
                    ch: glyph,
                    fg: Some(blend(
                        &blend(&p["rule"], &p["accent"], 0.4),
                        &blend(&p["accent"], &hot(p), lit),
                        0.3 + 0.7 * lit,
                    )),
                    bg: None,
                    bold: lit > 0.7,
                };
            }
        }
        if ht < 8.0 {
            // the impact shakes the stage by a column
            let shake =
                py_round((PyRandom::new(f as i64).random() - 0.5) * 3.2 * (-ht / 3.5).exp())
                    .clamp(-1, 1);
            if shake != 0 {
                for row in rows.iter_mut() {
                    if shake > 0 {
                        row.insert(0, Cell::plain(" "));
                        row.truncate(width);
                    } else {
                        row.remove(0);
                        row.push(Cell::plain(" "));
                    }
                }
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dark() -> Palette {
        // style.PALETTES["dark"] (test_meter.py's P)
        let mut p = Palette::new();
        for (k, v) in [
            ("accent", "#A48BFF"),
            ("text", "#F5F5F2"),
            ("dim", "#9C9CA1"),
            ("rule", "#55555C"),
            ("ok", "#5CC98B"),
            ("err", "#FF6B6B"),
            ("warn", "#F2B84B"),
            ("code", "#8FB6FF"),
            ("shell", "#FF4D8D"),
            ("str", "#9AD9AE"),
            ("num", "#EDC27A"),
            ("add_bg", "#14361F"),
            ("del_bg", "#451A20"),
            ("add", "#7EE2A8"),
            ("del", "#FFA8B4"),
            ("band", "#26262B"),
        ] {
            p.insert(k.to_string(), v.to_string());
        }
        for (i, v) in "#FFC42E #FF8A2A #FF4A4A #FF4D8D #D43DD0 #7A4DFF #3A78FF #22C3F3"
            .split(' ')
            .enumerate()
        {
            p.insert(format!("s{}", i + 1), v.to_string());
        }
        p
    }

    fn text(rows: &[Vec<Cell>]) -> Vec<String> {
        rows.iter()
            .map(|r| r.iter().map(|c| c.ch.as_str()).collect())
            .collect()
    }

    #[test]
    fn py_random_matches_cpython() {
        let mut r = PyRandom::new(44);
        assert_eq!(r.random(), 0.40853587925449375);
        assert_eq!(r.random(), 0.5419720091045962);
        assert_eq!(r.random(), 0.8620366164792732);
        assert_eq!(r.random(), 0.17666564419544384);
        assert_eq!(PyRandom::new(0).random(), 0.8444218515250481);
        assert_eq!(PyRandom::new(114).random(), 0.2409355011784946);
    }

    #[test]
    fn slam_pulls_back_then_slams_to_the_new_level_and_settles() {
        let s = Slam::new(0.78, 0.16, "", Some(0.0), true);
        assert_eq!(s.edge(0.0), 78.0);
        assert!(s.edge(GO as f64) > 78.0); // the pull-back
        assert!((s.edge(HIT as f64) - 16.0).abs() < 0.01);
        assert!((s.edge(END as f64) - 16.0).abs() < 0.3);
        let total = 2 * TRAVEL + WAIT + END + HOLD;
        assert!(!s.done(Some((total - 1) as f64 / FPS as f64)));
        assert!(s.done(Some(total as f64 / FPS as f64)));
    }

    #[test]
    fn the_bar_at_rest_and_on_the_stage() {
        let p = dark();
        let rest = footer(0.25, 20, &p, "line");
        assert_eq!(rest.iter().filter(|c| c.ch == "━").count(), 20);
        assert_eq!(
            rest[rest.len() - 4..]
                .iter()
                .map(|c| c.ch.as_str())
                .collect::<String>(),
            " 25%"
        );
        let fills: Vec<Option<String>> = footer(0.27, 20, &p, "line")[..20]
            .iter()
            .map(|c| c.fg.clone())
            .collect();
        assert_eq!(
            fills[..5],
            (0..5)
                .map(|k| Some(gradient(&p, k, 20)))
                .collect::<Vec<_>>()[..]
        );
        assert!(fills[5..]
            .iter()
            .all(|f| f.as_deref() == Some(p["rule"].as_str())));
        assert_eq!(
            footer(0.01, 20, &p, "line")[0].fg,
            Some(gradient(&p, 0, 20))
        ); // any use shows a cell
        let s = Slam::new(0.78, 0.16, "48.2K → ≈9.6K tokens (-80%)", Some(0.0), true);
        let at = |f: f64| stage(&s, 80, &p, (50, 12), Some(f / FPS as f64), "line");
        let rising = text(&at(TRAVEL as f64 / 2.0));
        let first_bar = rising[2].chars().position(|c| c == '━').unwrap();
        assert!(10 < first_bar && first_bar < 50);
        assert_eq!(rising[2].matches('━').count(), 12);
        assert!(rising[1].contains("editing")); // sliding left
        let slam = (TRAVEL + WAIT) as f64; // the slam's frame 0
        let waiting = at(TRAVEL as f64 + (WAIT / 2) as f64);
        let waiting_text = text(&waiting);
        assert!(waiting_text[1].starts_with(' '));
        assert!("◇◈◆".contains(waiting_text[1].chars().nth(1).unwrap()));
        assert!(waiting_text[1].contains("is editing"));
        let shimmer_colours: std::collections::HashSet<&Option<String>> =
            waiting[1][3..].iter().map(|c| &c.fg).collect();
        assert!(shimmer_colours.len() > 3); // the words shimmer
        let lit = waiting[2]
            .iter()
            .filter(|c| {
                c.fg.is_some() && c.fg.as_deref() != Some(p["rule"].as_str()) && c.ch == "━"
            })
            .count() as i64;
        assert!((lit - py_round(0.78 * 12.0)).abs() <= 1); // not yet
        let hit = text(&at(slam + HIT as f64 + 4.0));
        assert!(hit[1].contains("edited its own context · 48.2K → ≈9.6K tokens (-80%)"));
        assert!(hit[2].contains("context"));
        assert!(hit
            .iter()
            .any(|row| row.chars().any(|ch| "˙·.".contains(ch)))); // sparks around the stage
        assert!(!at(slam + HIT as f64 + 2.0)[2]
            .iter()
            .any(|c| c.bg.is_some())); // no badge behind the number
        assert_eq!(hit[2].chars().position(|c| c == '━'), Some(10));
        assert_eq!(hit[2].matches('━').count(), 12);
        assert_eq!(
            &hit[2].chars().skip(2).take(7).collect::<String>(),
            "context"
        ); // left, same length
        let held = at(slam + END as f64 + HOLD as f64 - 1.0);
        let line = s.line(&p);
        assert_eq!(
            held[1][..line.len()]
                .iter()
                .map(|c| &c.ch)
                .collect::<Vec<_>>(),
            line.iter().map(|c| &c.ch).collect::<Vec<_>>()
        ); // the line the scrollback gets
        assert_eq!(text(&held)[2].chars().position(|c| c == '━'), Some(10)); // still up there
        assert!(!s.done(Some((TOTAL - 1) as f64 / FPS as f64)));
        assert!(s.done(Some(TOTAL as f64 / FPS as f64)));
        assert_eq!(bar_width(70, "line"), 0);
        assert_eq!(bar_width(110, "line"), 24);
        // four frames after impact, cell for cell as the Python original draws it (sparks and
        // the shake included, which is why random.Random is reproduced exactly)
        let rows = at(slam + HIT as f64 + 4.0);
        let drawn = text(&rows);
        assert!(
            drawn[2].starts_with("  context.━━━━━━━━━━━━  16%"),
            "{}",
            drawn[2]
        );
        assert!(drawn[3].starts_with("        ·˙·· ˙   ˙"), "{}", drawn[3]);
        let fills: Vec<&str> = rows[2]
            .iter()
            .filter(|c| c.ch == "━")
            .map(|c| c.fg.as_deref().unwrap())
            .collect();
        assert_eq!(
            fills,
            [
                "#bba8ff", "#e4dcff", "#6d6d73", "#66666c", "#5f5f65", "#55555C", "#55555C",
                "#55555C", "#55555C", "#55555C", "#55555C", "#55555C"
            ]
        );
    }

    #[test]
    fn the_spectrum_is_for_the_mark_and_the_bar_is_one_calm_colour() {
        let p = dark();
        assert_eq!(
            spectrum(&p),
            "#FFC42E #FF8A2A #FF4A4A #FF4D8D #D43DD0 #7A4DFF #3A78FF #22C3F3"
                .split(' ')
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        let stops: Vec<String> = spectrum(&p).iter().map(|c| c.to_lowercase()).collect();
        assert_eq!(ramp(&stops, 0.5), blend(&stops[3], &stops[4], 0.5)); // through every stop, evenly
        assert_eq!(ramp(&stops, -1.0), stops[0]);
        assert_eq!(ramp(&stops, 2.0), stops[stops.len() - 1]);
        let bar = footer(1.0, 24, &p, "line");
        assert!(bar[..24]
            .iter()
            .all(|c| c.fg.as_deref() == Some(p["accent"].to_lowercase().as_str()))); // full: every cell
        let half = footer(0.5, 24, &p, "line");
        assert!(half[..12]
            .iter()
            .all(|c| c.fg.as_deref() == Some(p["accent"].to_lowercase().as_str())));
        assert!(half[12..24]
            .iter()
            .all(|c| c.fg.as_deref() == Some(p["rule"].as_str())));
    }

    #[test]
    fn colours_blend_tint_and_shimmer() {
        assert_eq!(blend("#000000", "#ffffff", 0.5), "#808080"); // round(127.5) half-even -> 128
        assert_eq!(blend("#000000", "#ffffff", -1.0), "#000000");
        assert_eq!(blend("#000000", "#ffffff", 2.0), "#ffffff");
        assert_eq!(blend("#123456", "#fedcba", 0.37), "#69727b"); // Python oracle values below
        let p = dark();
        assert_eq!(tint(&p["dim"], &p["accent"], 0.35, 0.0), "#9e98c0");
        assert_eq!(tint(&p["dim"], &p["accent"], 1.0, 0.0), "#a48bff");
        assert_eq!(tint("#66666B", "#6B3FF2", 0.7, 0.05), "#705fd5");
        assert_eq!(shimmer(10, 0.0, &p, true)[0], "#a9a9ad");
        assert_eq!(
            shimmer(38, 1.234, &p, true)[..5],
            ["#9c9ca1", "#9c9ca1", "#9c9ca1", "#a7a7ac", "#b8b8bb"]
        );
        assert!(is_dark(&p));
        assert_eq!(hot(&p), WHITE);
        // tint at t=1 is the colour itself (within a rounding step)
        let full = tint(&p["dim"], &p["accent"], 1.0, 0.0);
        for (a, b) in channels(&full).iter().zip(channels(&p["accent"]).iter()) {
            assert!((a - b).abs() <= 1, "{full} vs {}", p["accent"]);
        }
        let colours = shimmer(10, 0.0, &p, true);
        assert_eq!(colours.len(), 10);
        assert!(colours.iter().all(|c| c.starts_with('#') && c.len() == 7));
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(0.5), 0.5);
        assert_eq!(ease(1.0), 1.0);
        assert_eq!(ease(2.0), 1.0);
    }

    #[test]
    fn bar_widths_kinds_and_block_cells() {
        assert_eq!(bar_width(71, "wide"), 0);
        assert_eq!(bar_width(72, "line"), 12);
        assert_eq!(bar_width(89, "wide"), 16);
        assert_eq!(bar_width(90, "line"), 16);
        assert_eq!(bar_width(99, "wide"), 24);
        assert_eq!(bar_width(100, "line"), 24);
        assert_eq!(bar_width(139, "wide"), 40);
        assert_eq!(bar_width(140, "line"), 32);
        assert_eq!(bar_width(500, "wide"), 48);
        assert_eq!(KINDS, ["line", "wide", "block"]);
        let p = dark();
        // a block bar ends to an eighth of a cell, the edge cell split fill/track
        let cells = bar(50.0, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "block");
        assert!(cells[..5].iter().all(|c| c.ch == "█" && c.bg.is_none()));
        assert!(cells[5..]
            .iter()
            .all(|c| c.ch == "█" && c.fg.as_deref() == Some(p["rule"].as_str())));
        let cells = bar(55.0, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "block");
        assert_eq!(cells[5].ch, "▌"); // half of the sixth cell
        assert_eq!(cells[5].bg.as_deref(), Some(p["rule"].as_str()));
        assert_eq!(
            cells[5].style(),
            format!("fg:{} bg:{}", gradient(&p, 5, 10), p["rule"])
        );
        // any use at all shows a sliver; none shows nothing
        assert_eq!(
            bar(0.1, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "block")[0].ch,
            "█"
        );
        assert_eq!(
            bar(1.0, 10, &p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, "block")[0].ch,
            "▏"
        );
        assert_eq!(Cell::plain(" ").style(), "");
        assert_eq!(Cell::bold("◆", "#ffffff").style(), "fg:#ffffff bold");
    }

    #[test]
    fn slam_labels_for_the_user_editing() {
        let p = dark();
        let s = Slam::new(1.5, -0.5, "", Some(0.0), false); // clamped to 100 -> 0
        assert_eq!((s.a, s.b), (100.0, 0.0));
        assert_eq!(s.doing, "Loading your edited context");
        let line: String = s.line(&p).iter().map(|c| c.ch.as_str()).collect();
        assert_eq!(line, " ◆ You edited the context");
        assert_eq!(s.sparks.len(), 24);
    }
}
