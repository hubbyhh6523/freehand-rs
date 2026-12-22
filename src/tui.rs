//! The live bottom of the interactive screen and the arrow-key pickers: the pure state and layout
//! logic of `tui.py`, with the terminal left to the caller.
//!
//! Parity port of `src/freehand/tui.py` (microsoft/FreeHand main a5e3ebe), minus everything that
//! touches a terminal: there is no event loop, no key bindings and no renderer here. The parent
//! task drives these pieces from its own loop:
//!
//! - [`ScreenLog`] is what the session prints, kept as ANSI lines; `view` hands back the rows to
//!   draw as [`Fragments`] (prompt_toolkit's `(style, text)` pairs: `"class:dim"`, `"fg:#rrggbb"`,
//!   `""`). Python's `on_change` callback is gone — poll after writes, or redraw unconditionally;
//!   `on_width` is the caller's reflow (it owns the console); `on_copy` is [`ScreenLog::release`]
//!   returning the selected text; `marks` was a callable and is now a plain `Vec<usize>` the
//!   caller refreshes before [`ScreenLog::to_mark`].
//! - [`InputBuffer`] is prompt_toolkit's `Buffer` reduced to the document: text, cursor, selection
//!   and the undo stack, with collapsed pastes/images (`[Pasted text #1 +30 lines]`, `[Image #1]`)
//!   as single editable units. Positions are **char indices**, as in Python, everywhere in this
//!   file (the one exception is [`placeholder_spans`], whose contract is byte ranges). History
//!   storage stays with the caller; the buffer only swaps documents.
//! - [`InputState`] is `InputArea`'s state without its `Application`: the suggestion menu, the
//!   shortcut help, the flash line, Ctrl-F's search state and the footer/menu/help/hints layout,
//!   fragment for fragment. File completion matches are precomputed by the caller (see
//!   [`mention_query`]); the host's `footer_parts`/`palette`/`busy` arrive as arguments.
//! - [`Picker`] is `select`'s state machine (filter, move, page, the typed row) plus
//!   [`picker_body`]'s layout; Enter/Esc and the actions dict are the caller's keys.
//!
//! Known approximations are noted where they live: `get_cwidth` ([`cwidth`]), the ANSI style
//! strings [`ScreenLog::parse_line`] produces, and undo grouping in [`InputBuffer`].

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_width::UnicodeWidthChar;

use crate::meter::{self, Palette};
use crate::usercommands;

/// prompt_toolkit formatted text: `(style, text)` pairs, e.g. `("class:dim", "…")`,
/// `("fg:#rrggbb bold", "…")`, `("", "…")`.
pub type Fragments = Vec<(String, String)>;

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];
pub const MENU_ROWS: usize = 8;
pub const BAR_MIN: usize = 8; // cells: a context bar shorter than this is a percentage instead
pub const SPIN: &str = "◜◠◝◞◡◟"; // a pen going round, for something being waited for
pub const REWIND: &str = "\u{0}rewind"; // what read() returns for Esc Esc on an empty input
pub const HISTORY: &str = "\u{0}history"; // for Ctrl-R: search what was sent (InputState::left holds the input)
pub const MODEL: &str = "\u{0}model"; // Alt-P: open the model picker
/// Marks the full screen's log carries for a copy and never shows (no cell wide): where what is
/// drawn beside the text ends (the thread, the › of your message), and the end of a line wrapped
/// to the width, whose text goes on in the next one after a space or inside a word. A copy then
/// takes the text as it was written, not as it was laid out. Single chars, not `&str`.
pub const TEXT_START: char = '\u{2064}';
pub const WRAP_SPACE: char = '\u{2063}';
pub const WRAP_JOIN: char = '\u{2062}';
pub const PICKER_ROWS: usize = 10;
pub const PICKER_SHORT: usize = 6; // rows: a list this short is shown whole, wrapped if need be
pub const PICKER_LABEL: usize = 36; // cells: beside labels longer than this, details drift too far
pub const TAIL_LINES: usize = 5; // of a running command's output, while it runs (the wait line)

/// Wall-clock seconds, Python's `time.time()`.
pub fn now_secs() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

/// prompt_toolkit's `get_cwidth`: the terminal cells *text* takes. Unicode width per char, with
/// control characters (tab included) counting 0 — prompt_toolkit counts a tab as 0 too (rich
/// expands tabs before they reach the log). Combining marks are 0 and wide CJK/emoji 2, as
/// there; the two tables can still disagree on rare code points (ambiguous-width characters,
/// newer emoji), where `unicode-width` is the approximation.
pub fn cwidth(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            if ch.is_control() {
                0
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            }
        })
        .sum()
}

/// *text* padded with spaces to *width* terminal cells: `str::len` counts bytes, and a row with
/// CJK or an emoji in it came out wider than the rest.
pub fn pad(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(cwidth(text))));
    out
}

/// Cut *text* to *width* terminal cells, ending with … when cut.
pub fn fit(text: &str, width: usize) -> String {
    if cwidth(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = cwidth(&ch.to_string());
        if used + w > width.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Cut styled *frags* to at most *width* terminal cells, stripping control characters and
/// keeping ANSI styles.
fn clip_fragments(frags: &Fragments, width: usize) -> Fragments {
    if width == 0 {
        return Vec::new();
    }
    let mut out: Fragments = Vec::new();
    let mut used = 0usize;
    for (style, text) in frags {
        for ch in text.chars() {
            if (ch as u32) < 32 || ch as u32 == 127 {
                continue;
            }
            let w = cwidth(&ch.to_string());
            if used + w > width {
                return out;
            }
            out.push((style.clone(), ch.to_string()));
            used += w;
        }
    }
    out
}

/// Python's `str.expandtabs(4)`: a tab pads to the next multiple of four columns, counting
/// characters; a newline or carriage return starts the column over.
fn py_expand_tabs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    for ch in text.chars() {
        match ch {
            '\t' => {
                let pad = 4 - column % 4;
                out.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            '\n' | '\r' => {
                out.push(ch);
                column = 0;
            }
            ch => {
                out.push(ch);
                column += 1;
            }
        }
    }
    out
}

/// The user's status line as one row above the footer: OSC sequences out, what follows the
/// last carriage return, tabs expanded, ANSI colours kept, clipped to *width* cells.
pub fn status_row_fragments(line: &str, width: usize) -> Fragments {
    let tail = line.rsplit('\r').next().unwrap_or(line);
    let text = py_expand_tabs(&strip_osc(tail));
    clip_fragments(&ansi_fragments(&text), width)
}

/// The characters of *text* that sit in terminal cells `start..end` (end not included). A wide
/// character starting inside the range is taken whole, even past `end`, as in Python.
pub fn cells(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for ch in text.chars() {
        if start <= col && col < end {
            out.push(ch);
        }
        col += cwidth(&ch.to_string());
    }
    out
}

/// *frags* with cells `start..end` shown reversed (a selection), or in the style *mark* (a
/// match). Split per character, as the original does.
pub fn highlight(frags: &Fragments, start: usize, end: usize, mark: &str) -> Fragments {
    let mut out: Fragments = Vec::new();
    let mut col = 0usize;
    for (st, text) in frags {
        for ch in text.chars() {
            let style = if start <= col && col < end {
                format!("{st}{mark}")
            } else {
                st.clone()
            };
            out.push((style, ch.to_string()));
            col += cwidth(&ch.to_string());
        }
    }
    out
}

/// *text* in lines of at most *width* cells, broken at spaces where there are some: a command the
/// person is asked about has to be readable to its end, however narrow the window.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1); // Python loops forever at 0; no caller asks for that
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word0 in text.split(' ') {
        let mut word = word0.to_string();
        while cwidth(&word) > width {
            // a word longer than the line is cut where the line ends
            let room = width as i64 - cwidth(&line) as i64 - i64::from(!line.is_empty());
            let head = if room > 0 {
                cells(&word, 0, room as usize)
            } else {
                String::new()
            };
            let joined = if !line.is_empty() && !head.is_empty() {
                format!("{line} {head}")
            } else {
                format!("{line}{head}")
            };
            lines.push(joined);
            line = String::new();
            word = word.chars().skip(head.chars().count()).collect();
        }
        if !line.is_empty() && cwidth(&line) + 1 + cwidth(&word) > width {
            lines.push(std::mem::take(&mut line));
            line = word;
        } else {
            line = if line.is_empty() {
                word
            } else {
                format!("{line} {word}")
            };
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Python's `ago`: how long before *now* (epoch seconds) *ts* was, for a list of sessions.
pub fn ago(ts: f64, now: f64) -> String {
    let s = (now - ts).max(0.0) as i64; // int() truncates, as there
    if s < 60 {
        "just now".to_string()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86400 {
        format!("{}h ago", s / 3600)
    } else if s < 2 * 86400 {
        "yesterday".to_string()
    } else if s < 30 * 86400 {
        format!("{}d ago", s / 86400)
    } else {
        let (y, m, d, ..) = local_civil(ts as i64);
        format!("{y:04}-{m:02}-{d:02}")
    }
}

pub fn duration(seconds: f64) -> String {
    let s = seconds as i64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

#[cfg(unix)]
fn local_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    // SAFETY: localtime_r writes into the caller-provided tm; tzset is implicit.
    unsafe {
        let t: i64 = secs;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t as *const i64 as *const _, &mut tm).is_null() {
            return (
                i64::from(tm.tm_year) + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
                tm.tm_sec as u32,
            );
        }
    }
    utc_civil(secs)
}

#[cfg(not(unix))]
fn local_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    utc_civil(secs) // Windows: UTC, as elsewhere in the port
}

fn utc_civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if month <= 2 { y + 1 } else { y },
        month,
        day,
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    )
}

/// The placeholder tokens in *text* — `[Pasted text #<n> +<m> lines]`, `[Image #<n>]` — as byte
/// ranges. What pasted text and images stand for in the input until it is sent: removed whole,
/// never in part.
pub fn placeholder_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(end) = placeholder_at(text, i) {
                out.push((i, end));
                i = end;
                continue;
            }
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

/// The end byte of a placeholder starting at byte *at*, if one starts there.
fn placeholder_at(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    let digits = |s: &str| -> Option<usize> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        (n > 0).then_some(n)
    };
    if let Some(s) = rest.strip_prefix("[Image #") {
        let n = digits(s)?;
        return s[n..]
            .strip_prefix(']')
            .map(|_| at + rest.len() - s.len() + n + 1);
    }
    let s = rest.strip_prefix("[Pasted text #")?;
    let n = digits(s)?;
    let s2 = s[n..].strip_prefix(" +")?;
    let m = digits(s2)?;
    s2[m..]
        .strip_prefix(" lines]")
        .map(|_| at + (rest.len() - s2.len()) + m + " lines]".len())
}

/// Placeholder spans in char indices, the units the rest of this file works in.
fn placeholder_char_spans(text: &str) -> Vec<(usize, usize)> {
    placeholder_spans(text)
        .into_iter()
        .map(|(a, b)| (text[..a].chars().count(), text[..b].chars().count()))
        .collect()
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// `text[start..end]` by char indices, clamped.
fn char_slice(text: &str, start: usize, end: usize) -> String {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

/// OSC 52: ask the terminal itself to copy *text* (also over ssh). The original first tries
/// pbcopy/wl-copy/xclip when one is there and this is not an ssh session, and only then writes
/// this string; that choice (and any tmux passthrough wrapping — the original does none) is the
/// caller's.
pub fn osc52_copy(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                TABLE[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// $VISUAL or $EDITOR (else nano or vi) on *path*, told to put the cursor at the end of *text*
/// where its command line takes a place to start at: going on from where the input left off.
pub fn editor_command(path: &str, text: &str) -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| {
            if which("nano").is_some() {
                "nano"
            } else {
                "vi"
            }
            .to_string()
        });
    let mut argv = shlex_split(&raw);
    if argv.is_empty() {
        argv.push("vi".to_string());
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let (line, col) = (lines.len(), char_len(lines[lines.len() - 1]) + 1);
    let found = which(&argv[0]);
    // by what it is: macOS's nano is pico under another name, and takes a line but no column
    let resolved = found
        .as_deref()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv[0].clone());
    let base = resolved.rsplit(['/', '\\']).next().unwrap_or(&resolved);
    let name = base.split('.').next().unwrap_or(base); // vim.basic is vim
    match name {
        "vim" | "nvim" | "gvim" | "mvim" => argv.push("+normal! G$".to_string()),
        "vi" | "nvi" | "pico" => argv.push(format!("+{line}")),
        "nano" | "rnano" => argv.push(format!("+{line},{col}")),
        "emacs" | "emacsclient" | "micro" => argv.push(format!("+{line}:{col}")),
        _ => {}
    }
    argv.push(path.to_string());
    argv
}

fn which(program: &str) -> Option<String> {
    let is_exec = |p: &std::path::Path| -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            p.is_file()
        }
    };
    if program.contains('/') {
        let p = std::path::Path::new(program);
        return is_exec(p).then(|| program.to_string());
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if is_exec(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// `shlex.split` (POSIX): quotes and backslash escapes, no comments.
fn shlex_split(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if let Some(done) = cur.take() {
                    out.push(done);
                }
            }
            '\'' => {
                let token = cur.get_or_insert_with(String::new);
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    token.push(c);
                }
            }
            '"' => {
                let token = cur.get_or_insert_with(String::new);
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(esc @ ('"' | '\\' | '$' | '`')) => token.push(esc),
                            Some(other) => {
                                token.push('\\');
                                token.push(other);
                            }
                            None => token.push('\\'),
                        },
                        _ => token.push(c),
                    }
                }
            }
            '\\' => {
                let token = cur.get_or_insert_with(String::new);
                if let Some(c) = chars.next() {
                    token.push(c);
                }
            }
            c => cur.get_or_insert_with(String::new).push(c),
        }
    }
    if let Some(done) = cur.take() {
        out.push(done);
    }
    out
}

// ---- the screen log ----------------------------------------------------------------------------------------------- #

/// (line in the log, cell in the line)
pub type Pos = (usize, usize);

/// Everything the session prints, for the full screen: the Console writes here as to a terminal
/// and the pane above the input shows the newest lines, or earlier ones while scrolled back
/// (wheel, PgUp/PgDn). Dragging over it selects text, copied when the button is released
/// ([`release`](ScreenLog::release) returns it). Lines are stored with their ANSI codes, as
/// printed.
#[derive(Debug, Default)]
pub struct ScreenLog {
    pub lines: Vec<String>,
    pub offset: usize, // lines scrolled back from the newest
    pub page: usize,
    pub top: usize,              // the log line at the pane's first row, as last drawn
    pub height: usize,           // of the pane, as last drawn
    pub width: usize,            // of the pane, as last drawn (the caller reflows on a change)
    pub sel: Option<(Pos, Pos)>, // (the cell the drag started on, the cell it is on), both taken
    pub word: bool,              // a double click's word: one cell is a selection too
    pub query: String,           // Ctrl-F: what is searched for, marked wherever it is shown
    pub found: Option<Pos>,      // the match moved to last
    /// The lines your messages start on. Python's was a callable into the LogConsole; the caller
    /// refreshes this before [`to_mark`](ScreenLog::to_mark).
    pub marks: Vec<usize>,
    parsed: HashMap<String, (Fragments, usize, Option<String>)>,
    pressed: (f64, (i64, i64)), // the last press, to tell a double click
}

impl ScreenLog {
    pub fn new() -> Self {
        ScreenLog {
            lines: vec![String::new()],
            page: 10,
            pressed: (0.0, (-1, -1)),
            ..Default::default()
        }
    }

    // a file for rich's Console
    pub fn write(&mut self, text: &str) -> usize {
        let parts: Vec<&str> = text.split('\n').collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let last = self.lines.len() - 1;
        self.lines[last].push_str(parts[0]);
        self.lines.extend(parts[1..].iter().map(|s| s.to_string()));
        if self.offset > 0 {
            // reading earlier output: keep it where it is
            self.offset += parts.len() - 1;
        }
        char_len(text) // Python's len(text): a file object counts the characters it was given
    }

    pub fn flush(&mut self) {}

    pub fn isatty(&self) -> bool {
        true
    }

    /// The line the next print starts on.
    pub fn mark(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }

    /// The log from line *start* on, drawn again: all of it (*whole*: a new width, or ctrl+o),
    /// which starts at the newest lines, or its end, which keeps the view where it is while
    /// scrolled back.
    pub fn splice(&mut self, start: usize, text: &str, whole: bool) {
        let before = self.lines.len();
        let start = start.min(before);
        self.lines.truncate(start);
        self.lines.extend(text.split('\n').map(|s| s.to_string()));
        if whole {
            self.offset = 0;
            self.sel = None;
        } else if self.offset > 0 {
            self.offset =
                (self.offset as i64 + self.lines.len() as i64 - before as i64).max(0) as usize;
        }
    }

    pub fn scroll(&mut self, lines: i64) {
        self.offset = (self.offset as i64 + lines).max(0) as usize;
    }

    /// The lines there are to show: a last line still empty is where the next print goes, not a
    /// line.
    pub fn count(&self) -> usize {
        if self.lines.last().is_some_and(|l| l.is_empty()) {
            self.lines.len() - 1
        } else {
            self.lines.len()
        }
    }

    pub fn view(&mut self, height: usize) -> Vec<Fragments> {
        let count = self.count();
        self.page = height.saturating_sub(2).max(1);
        self.height = height;
        self.offset = self.offset.min(count.saturating_sub(height));
        let end = count - self.offset;
        self.top = end.saturating_sub(height);
        let shown: Vec<String> = self.lines[self.top..end].to_vec();
        let (sel, query, found) = (self.ordered(), self.query.to_lowercase(), self.found);
        let mut out: Vec<Fragments> = Vec::new();
        for (i, line) in shown.iter().enumerate() {
            let n = self.top + i;
            let mut frags = self.parse_line(line);
            if !query.is_empty() {
                let text: String = frags
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<String>()
                    .to_lowercase();
                let mut at = find_from(&text, &query, 0);
                while let Some(pos) = at {
                    let start = cwidth(&char_slice(&text, 0, pos));
                    let current = found == Some((n, start));
                    frags = highlight(
                        &frags,
                        start,
                        start + cwidth(&query),
                        if current {
                            " class:search.current"
                        } else {
                            " class:search"
                        },
                    );
                    at = find_from(&text, &query, pos + char_len(&query));
                }
            }
            if let Some(sel) = sel {
                if sel.0 .0 <= n && n <= sel.1 .0 {
                    let (lo, hi) = self.bounds(n);
                    let from = if n == sel.0 .0 { sel.0 .1 } else { 0 }.max(lo);
                    let to = if n == sel.1 .0 { sel.1 .1 } else { usize::MAX }.min(hi);
                    frags = highlight(&frags, from, to, " reverse");
                }
            }
            out.push(frags);
        }
        if self.offset > 0 {
            if let Some(last) = out.last_mut() {
                *last = vec![(
                    "class:dim".to_string(),
                    format!("  ↓ {} newer lines · scroll down, PgDn or End", self.offset),
                )];
            }
        }
        out
    }

    pub fn plain(&mut self, n: usize) -> String {
        let line = self.lines.get(n).cloned().unwrap_or_default();
        self.parse_line(&line)
            .iter()
            .map(|(_, t)| t.as_str())
            .collect()
    }

    /// Scroll so that log line *line* is on the pane's row *row* (as far as the log goes).
    pub fn show_line(&mut self, line: usize, row: usize) {
        let height = if self.height == 0 { 20 } else { self.height };
        self.offset =
            (self.count() as i64 - (line as i64 - row as i64) - height as i64).max(0) as usize;
    }

    pub fn bottom(&mut self) {
        self.offset = 0;
    }

    // ---- Ctrl-F, and moving between your messages -------------------------------------------------------------- #
    /// Mark *query* everywhere and scroll to a match: the one moved to last while it still
    /// matches (as more is typed), else the nearest above it (*step* -1, as `less` searches up a
    /// log read from its end) or below it (+1). From the newest output at first; at either end it
    /// goes round. Returns (which match, how many).
    pub fn search(&mut self, query: &str, step: i64) -> (usize, usize) {
        self.query = query.to_string();
        let q = query.to_lowercase();
        let mut hits: Vec<Pos> = Vec::new();
        if !q.is_empty() {
            for n in 0..self.count() {
                let text = self.plain(n).to_lowercase();
                let mut at = find_from(&text, &q, 0);
                while let Some(pos) = at {
                    hits.push((n, cwidth(&char_slice(&text, 0, pos))));
                    at = find_from(&text, &q, pos + char_len(&q));
                }
            }
        }
        if hits.is_empty() {
            self.found = None;
            return (0, 0);
        }
        let here = self.found.unwrap_or((self.count(), 0));
        let pick = if step == 0 && hits.contains(&here) {
            hits.iter().position(|h| *h == here).unwrap()
        } else if step <= 0 {
            hits.iter()
                .rposition(|h| *h < here)
                .unwrap_or(hits.len() - 1)
        } else {
            hits.iter().position(|h| *h > here).unwrap_or(0)
        };
        self.found = Some(hits[pick]);
        let row = ((if self.height == 0 { 20 } else { self.height }) / 2).saturating_sub(1);
        self.show_line(hits[pick].0, row);
        (pick + 1, hits.len())
    }

    pub fn end_search(&mut self) {
        self.query = String::new();
        self.found = None;
    }

    /// Scroll to the start of your message before (*step* -1) or after (+1) the one at the top of
    /// the pane; past the last one, to the newest output. False when there is none that way.
    #[allow(clippy::wrong_self_convention)] // to_mark: scroll *to* a mark, as in Python
    pub fn to_mark(&mut self, step: i64) -> bool {
        let mut marks = self.marks.clone();
        marks.sort_unstable();
        let top = self.top; // the pane's first line, as last drawn
        let ahead: Vec<usize> = if step < 0 {
            marks.into_iter().filter(|m| *m < top).collect()
        } else {
            marks.into_iter().filter(|m| *m > top).collect()
        };
        if ahead.is_empty() {
            if step > 0 && self.offset > 0 {
                self.bottom();
                return true;
            }
            return false;
        }
        self.show_line(
            if step < 0 {
                ahead[ahead.len() - 1]
            } else {
                ahead[0]
            },
            0,
        );
        true
    }

    /// *line* (with its ANSI codes) as fragments to draw, the copy marks removed. Python's
    /// `_parse`, over prompt_toolkit's ANSI reader; see [`ansi_fragments`] for the style strings.
    pub fn parse_line(&mut self, line: &str) -> Fragments {
        self.read_line(line).0
    }

    /// *line* as drawn, the cell its text starts on, and what joins it to the next line when it
    /// was wrapped there (a space, or nothing inside a word; None at the end of a line of the
    /// text).
    fn read_line(&mut self, line: &str) -> (Fragments, usize, Option<String>) {
        if let Some(hit) = self.parsed.get(line) {
            return hit.clone();
        }
        if self.parsed.len() > 5000 {
            self.parsed.clear();
        }
        // prompt_toolkit's ANSI reads no OSC: its words stay, so OSC goes first
        let tail = line.rsplit('\r').next().unwrap_or(line);
        let frags = ansi_fragments(&strip_osc(tail));
        let plain: String = frags.iter().map(|(_, t)| t.as_str()).collect();
        let end = plain.trim_end();
        let join = if end.ends_with(WRAP_SPACE) {
            Some(" ".to_string())
        } else if end.ends_with(WRAP_JOIN) {
            Some(String::new())
        } else {
            None
        };
        let start = if let Some(at) = plain.rfind(TEXT_START) {
            cwidth(&strip_marks(&plain[..at]))
        } else {
            // printed without a mark: the thread is told by its look
            gutter_len(&plain).unwrap_or(0)
        };
        let frags: Fragments = frags
            .into_iter()
            .map(|(st, t)| (st, strip_marks(&t)))
            .filter(|(_, t)| !t.is_empty())
            .collect();
        let read = (frags, start, join);
        self.parsed.insert(line.to_string(), read.clone());
        read
    }

    /// The cells of log line *n* a selection takes: its text, not what is drawn beside it or
    /// after it.
    fn bounds(&mut self, n: usize) -> (usize, usize) {
        let line = self.lines.get(n).cloned().unwrap_or_default();
        let (frags, start, _) = self.read_line(&line);
        let text: String = frags.iter().map(|(_, t)| t.as_str()).collect();
        (start, cwidth(text.trim_end()))
    }

    // ---- selection -------------------------------------------------------------------------------------------- #
    /// The selection from its first cell up to the cell after its last (a press and release on
    /// one cell, a click, selects nothing).
    fn ordered(&self) -> Option<(Pos, Pos)> {
        let sel = self.sel?;
        if sel.0 == sel.1 && !self.word {
            return None;
        }
        let (first, last) = (sel.0.min(sel.1), sel.0.max(sel.1));
        Some((first, (last.0, last.1 + 1)))
    }

    pub fn press(&mut self, row: usize, col: usize) {
        self.press_at(row, col, now_secs());
    }

    pub fn press_at(&mut self, row: usize, col: usize, now: f64) {
        let at = (self.top + row, col);
        let last = self.pressed;
        self.pressed = (now, (at.0 as i64, at.1 as i64));
        self.sel = Some((at, at));
        self.word = false;
        if now - last.0 < 0.4 && last.1 == (at.0 as i64, at.1 as i64) && at.0 < self.lines.len() {
            let text = self.plain(at.0); // a double click: the word under it
            for (mstart, mend) in word_spans(&text) {
                let start = cwidth(&char_slice(&text, 0, mstart));
                let end = start + cwidth(&char_slice(&text, mstart, mend));
                if start <= col && col < end {
                    self.sel = Some(((at.0, start), (at.0, end - 1)));
                    self.word = true;
                    break;
                }
            }
        }
    }

    pub fn drag(&mut self, row: usize, col: usize) {
        let Some(sel) = self.sel else { return };
        if row == 0 && self.top > 0 {
            // at an edge, the log scrolls under the drag
            self.offset += 1;
        } else if self.height > 0 && row >= self.height - 1 && self.offset > 0 {
            self.offset -= 1;
        }
        let row = row.min(self.height.saturating_sub(1));
        self.sel = Some((sel.0, (self.top + row, col)));
    }

    /// The button went up: the selected text to copy, if any (the selection stays shown, as in
    /// Python); a click that selected nothing clears it and returns None.
    pub fn release(&mut self) -> Option<String> {
        let text = self.selected();
        if text.is_empty() {
            self.sel = None;
            None
        } else {
            Some(text)
        }
    }

    pub fn selected(&mut self) -> String {
        let Some(sel) = self.ordered() else {
            return String::new();
        };
        let lines: Vec<String> = self
            .lines
            .iter()
            .skip(sel.0 .0)
            .take(sel.1 .0 + 1 - sel.0 .0)
            .cloned()
            .collect();
        let mut out: Vec<String> = Vec::new();
        let mut join: Option<String> = None;
        let mut lead = String::new(); // what the line that was wrapped starts with: a quote's ▌
        for (i, line) in lines.iter().enumerate() {
            let n = sel.0 .0 + i;
            let (frags, start, wrapped) = self.read_line(line);
            let start = if n == sel.0 .0 { sel.0 .1 } else { 0 }.max(start);
            let text: String = frags.iter().map(|(_, t)| t.as_str()).collect();
            let end = if n == sel.1 .0 { sel.1 .1 } else { usize::MAX };
            let text = cells(&text, start, end).trim_end().to_string();
            if join.is_some() && !out.is_empty() {
                // the line before was wrapped here: the text goes on
                let text = if !lead.trim().is_empty() && text.starts_with(&lead) {
                    text[lead.len()..].to_string()
                } else {
                    text
                };
                let last = out.len() - 1;
                out[last] = if out[last].is_empty() {
                    text.trim_start().to_string()
                } else {
                    format!(
                        "{}{}{}",
                        out[last],
                        join.as_deref().unwrap_or(""),
                        text.trim_start()
                    )
                };
            } else {
                lead = lead_of(&text);
                out.push(text);
            }
            join = wrapped;
        }
        if out.len() > 1 {
            dedent(&out.join("\n"))
        } else {
            out.join("\n")
        }
    }
}

/// Char index of *needle* in *text* at or after char index *from*.
fn find_from(text: &str, needle: &str, from: usize) -> Option<usize> {
    let byte_from = text.char_indices().nth(from).map_or(text.len(), |(b, _)| b);
    text[byte_from..]
        .find(needle)
        .map(|at| from + text[byte_from..byte_from + at].chars().count())
}

fn strip_marks(text: &str) -> String {
    text.chars()
        .filter(|c| *c != TEXT_START && *c != WRAP_SPACE && *c != WRAP_JOIN)
        .collect()
}

/// The gutter regex `^ (?:[├╰]─ |│ {0,2}|› )`, as a char count.
fn gutter_len(plain: &str) -> Option<usize> {
    let chars: Vec<char> = plain.chars().collect();
    if chars.first() != Some(&' ') {
        return None;
    }
    match chars.get(1) {
        Some('├' | '╰') if chars.get(2) == Some(&'─') && chars.get(3) == Some(&' ') => {
            Some(4)
        }
        Some('›') if chars.get(2) == Some(&' ') => Some(3),
        Some('│') => {
            let mut n = 2;
            while n < 4 && chars.get(n) == Some(&' ') {
                n += 1;
            }
            Some(n)
        }
        _ => None,
    }
}

/// The WORD regex `[\w./~:@%+=-]+` — what a double click selects — as char spans.
fn word_spans(text: &str) -> Vec<(usize, usize)> {
    let is_word = |c: char| c.is_alphanumeric() || "_./~:@%+=-".contains(c);
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text.chars().enumerate() {
        if is_word(c) {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            out.push((s, i));
        }
    }
    if let Some(s) = start {
        out.push((s, char_len(text)));
    }
    out
}

/// The LEAD regex `\s*[^\w\s]*\s*` at the start of *text*: a wrapped line drawn again before each
/// part.
fn lead_of(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    while i < chars.len()
        && !chars[i].is_alphanumeric()
        && chars[i] != '_'
        && !chars[i].is_whitespace()
    {
        i += 1;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    chars[..i].iter().collect()
}

/// `textwrap.dedent`: the common leading whitespace of the non-empty lines comes off every line.
fn dedent(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut margin: Option<String> = None;
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
        margin = Some(match margin {
            None => indent,
            Some(m) => {
                let common: String = m
                    .chars()
                    .zip(indent.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(a, _)| a)
                    .collect();
                // textwrap compares whole indents: a margin that is not a prefix of this
                // indent (tabs against spaces) shrinks to nothing rather than to a part
                if indent.starts_with(&common) && m.starts_with(&common) {
                    common
                } else {
                    String::new()
                }
            }
        });
    }
    let margin = margin.unwrap_or_default();
    if margin.is_empty() {
        return text.to_string();
    }
    lines
        .iter()
        .map(|line| line.strip_prefix(&margin).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// OSC sequences out: `ESC ] … BEL` or `ESC ] … ESC \`.
fn strip_osc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&']') {
            chars.next();
            let mut prev = '\0';
            for c in chars.by_ref() {
                if c == '\x07' || (prev == '\x1b' && c == '\\') {
                    break;
                }
                prev = c;
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// One ANSI line as fragments, prompt_toolkit's `to_formatted_text(ANSI(...))`: SGR codes become
/// a style string (`fg:#rrggbb bg:#rrggbb bold dim italic underline strike blink reverse
/// hidden`, each part only when set), other escape sequences are dropped. Where prompt_toolkit
/// names the sixteen basic colours (`fg:ansired`) this writes the xterm hex for the same colour,
/// so a renderer only ever sees hex; 256-colour and truecolour codes are hex in both.
pub fn ansi_fragments(text: &str) -> Fragments {
    #[derive(Default, Clone, PartialEq)]
    struct Sgr {
        fg: Option<String>,
        bg: Option<String>,
        bold: bool,
        dim: bool,
        italic: bool,
        underline: bool,
        strike: bool,
        blink: bool,
        reverse: bool,
        hidden: bool,
    }
    impl Sgr {
        fn style(&self) -> String {
            let mut parts: Vec<String> = Vec::new();
            if let Some(fg) = &self.fg {
                parts.push(format!("fg:{fg}"));
            }
            if let Some(bg) = &self.bg {
                parts.push(format!("bg:{bg}"));
            }
            for (on, name) in [
                (self.bold, "bold"),
                (self.dim, "dim"),
                (self.italic, "italic"),
                (self.underline, "underline"),
                (self.strike, "strike"),
                (self.blink, "blink"),
                (self.reverse, "reverse"),
                (self.hidden, "hidden"),
            ] {
                if on {
                    parts.push(name.to_string());
                }
            }
            parts.join(" ")
        }
        fn apply(&mut self, codes: &[i64]) {
            let mut i = 0;
            while i < codes.len() {
                match codes[i] {
                    0 => *self = Sgr::default(),
                    1 => self.bold = true,
                    2 => self.dim = true,
                    3 => self.italic = true,
                    4 => self.underline = true,
                    5 | 6 => self.blink = true,
                    7 => self.reverse = true,
                    8 => self.hidden = true,
                    9 => self.strike = true,
                    21 | 22 => {
                        self.bold = false;
                        self.dim = false;
                    }
                    23 => self.italic = false,
                    24 => self.underline = false,
                    25 => self.blink = false,
                    27 => self.reverse = false,
                    28 => self.hidden = false,
                    29 => self.strike = false,
                    30..=37 => self.fg = Some(ansi16((codes[i] - 30) as usize).to_string()),
                    38 => {
                        if let Some((color, used)) = extended_color(&codes[i + 1..]) {
                            self.fg = Some(color);
                            i += used;
                        }
                    }
                    39 => self.fg = None,
                    40..=47 => self.bg = Some(ansi16((codes[i] - 40) as usize).to_string()),
                    48 => {
                        if let Some((color, used)) = extended_color(&codes[i + 1..]) {
                            self.bg = Some(color);
                            i += used;
                        }
                    }
                    49 => self.bg = None,
                    58 => {
                        // underline colour: consumed, not shown (prompt_toolkit drops it too)
                        if let Some((_, used)) = extended_color(&codes[i + 1..]) {
                            i += used;
                        }
                    }
                    90..=97 => self.fg = Some(ansi16((codes[i] - 90 + 8) as usize).to_string()),
                    100..=107 => self.bg = Some(ansi16((codes[i] - 100 + 8) as usize).to_string()),
                    _ => {}
                }
                i += 1;
            }
        }
    }
    fn ansi16(n: usize) -> &'static str {
        [
            "#000000", "#cd0000", "#00cd00", "#cdcd00", "#0000ee", "#cd00cd", "#00cdcd", "#e5e5e5",
            "#7f7f7f", "#ff0000", "#00ff00", "#ffff00", "#5c5cff", "#ff00ff", "#00ffff", "#ffffff",
        ][n.min(15)]
    }
    fn extended_color(rest: &[i64]) -> Option<(String, usize)> {
        match rest.first() {
            Some(5) if rest.len() >= 2 => Some((ansi256(rest[1].clamp(0, 255) as usize), 2)),
            Some(2) if rest.len() >= 4 => Some((
                format!(
                    "#{:02x}{:02x}{:02x}",
                    rest[1].clamp(0, 255),
                    rest[2].clamp(0, 255),
                    rest[3].clamp(0, 255)
                ),
                4,
            )),
            _ => None,
        }
    }
    fn ansi256(n: usize) -> String {
        if n < 16 {
            return ansi16(n).to_string();
        }
        if n >= 232 {
            let v = 8 + 10 * (n - 232);
            return format!("#{v:02x}{v:02x}{v:02x}");
        }
        let n = n - 16;
        let level = |c: usize| if c == 0 { 0 } else { 55 + 40 * c };
        format!(
            "#{:02x}{:02x}{:02x}",
            level(n / 36),
            level(n / 6 % 6),
            level(n % 6)
        )
    }

    let mut out: Fragments = Vec::new();
    let mut state = Sgr::default();
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    let flush = |out: &mut Fragments, state: &Sgr, buf: &mut String| {
        if !buf.is_empty() {
            out.push((state.style(), std::mem::take(buf)));
        }
    };
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            buf.push(ch);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                let mut params = String::new();
                let mut final_byte = '\0';
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        final_byte = c;
                        break;
                    }
                    params.push(c);
                }
                if final_byte == 'm' {
                    flush(&mut out, &state, &mut buf);
                    // colon sub-parameters (38:2::r:g:b) read as semicolons, near enough
                    let codes: Vec<i64> = if params.is_empty() {
                        vec![0]
                    } else {
                        params
                            .split([';', ':'])
                            .map(|p| {
                                if p.is_empty() {
                                    0
                                } else {
                                    p.parse().unwrap_or(0)
                                }
                            })
                            .collect()
                    };
                    state.apply(&codes);
                }
            }
            Some(']') => {
                // OSC that strip_osc left (unterminated): drop to BEL or ST
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if c == '\x07' || (prev == '\x1b' && c == '\\') {
                        break;
                    }
                    prev = c;
                }
            }
            Some(_) => {
                chars.next(); // a two-character escape: dropped
            }
            None => {}
        }
    }
    flush(&mut out, &state, &mut buf);
    out
}

/// In shell mode the `!` (or `!!`) the input starts with is the prompt: coloured, and set off
/// from the command by a space where the `› ` was. *frags* is the input's first line as drawn;
/// on any other line, or without a leading `!`, it comes back unchanged. Drawn after a mark of
/// its own as well, it read "! !ls".
pub fn shell_mark(text: &str, frags: &Fragments, lineno: usize) -> Fragments {
    if lineno != 0 || !text.starts_with('!') {
        return frags.clone();
    }
    let n = if text.starts_with("!!") { 2 } else { 1 };
    // explode to one fragment per character, then drop the bangs
    let mut rest: Fragments = Vec::new();
    let mut seen = 0usize;
    for (st, t) in frags {
        for ch in t.chars() {
            if seen >= n {
                rest.push((st.clone(), ch.to_string()));
            }
            seen += 1;
        }
    }
    let mut out = vec![(
        "class:prompt.shell".to_string(),
        format!("{} ", "!".repeat(n)),
    )];
    out.extend(rest);
    out
}

/// Where char index *i* of the input is drawn under [`shell_mark`] (one cell later, past the
/// space the mark adds), and back.
pub fn shell_source_to_display(text: &str, i: usize) -> usize {
    let n = if text.starts_with("!!") { 2 } else { 1 };
    if !text.starts_with('!') || i < n {
        i
    } else {
        i + 1
    }
}

pub fn shell_display_to_source(text: &str, i: usize) -> usize {
    let n = if text.starts_with("!!") { 2 } else { 1 };
    if !text.starts_with('!') {
        i
    } else if i <= n {
        i.min(n)
    } else {
        i - 1
    }
}

// ---- the input buffer --------------------------------------------------------------------------------------------- #

/// Collapsed pastes and images are single editable units, including vi edits and the kill ring.
///
/// prompt_toolkit's `Buffer`/`Document` reduced to the document itself. All positions are char
/// indices. Editing operations push the prior document onto the undo stack themselves
/// (prompt_toolkit's key bindings call `save_to_undo_stack` first; [`save_to_undo_stack`] is here
/// for the same use, and an extra entry is harmless). Consecutive single-character inserts at a
/// moving cursor coalesce into one undo step, as emacs groups typing; prompt_toolkit groups by
/// its own rules, so undo granularity for mixed edits can differ in detail. Document replacement
/// ([`set_text`], [`restore_document`]) does not push: history recall is not an edit.
///
/// [`save_to_undo_stack`]: InputBuffer::save_to_undo_stack
/// [`set_text`]: InputBuffer::set_text
/// [`restore_document`]: InputBuffer::restore_document
#[derive(Debug, Clone, Default)]
pub struct InputBuffer {
    text: String,
    cursor: usize,                    // char index
    selection: Option<usize>,         // the anchor char index; the cursor is the other end
    undo_stack: Vec<(String, usize)>, // (text, cursor) before each edit
    redo_stack: Vec<(String, usize)>,
    typing: bool, // the last edit was an insert the next insert can join
}

impl InputBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(text: &str, cursor: usize) -> Self {
        let mut buffer = Self::new();
        buffer.restore_document(text, cursor);
        buffer
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn text_before_cursor(&self) -> String {
        char_slice(&self.text, 0, self.cursor)
    }

    pub fn text_after_cursor(&self) -> String {
        char_slice(&self.text, self.cursor, char_len(&self.text))
    }

    /// The span an edit of `start..end` really takes: a placeholder it touches goes whole. A
    /// point strictly inside a token (typing there) moves to the token's end, so the token and
    /// the new text both survive.
    pub fn span(&self, start: usize, end: usize) -> (usize, usize) {
        span_in(&self.text, start, end)
    }

    /// Replace the document, as an edit would: a change that cuts into a placeholder removes the
    /// whole token instead (the diff against the old text is widened by [`span`](Self::span)).
    /// This is Python's `buffer.document = …` / `buffer.text = …`.
    pub fn set_text(&mut self, text: &str, cursor: usize) {
        let (old, new) = (self.text.clone(), text.to_string());
        let (mut text, mut cursor) = (new.clone(), cursor);
        if old != new && !placeholder_char_spans(&old).is_empty() {
            let (old_chars, new_chars): (Vec<char>, Vec<char>) =
                (old.chars().collect(), new.chars().collect());
            let mut start = 0;
            while start < old_chars.len().min(new_chars.len())
                && old_chars[start] == new_chars[start]
            {
                start += 1;
            }
            let (mut end, mut tail) = (old_chars.len(), new_chars.len());
            while end > start && tail > start && old_chars[end - 1] == new_chars[tail - 1] {
                end -= 1;
                tail -= 1;
            }
            let (left, right) = span_in(&old, start, end);
            if (left, right) != (start, end) {
                let replacement = char_slice(&new, start, tail);
                text = format!(
                    "{}{}{}",
                    char_slice(&old, 0, left),
                    replacement,
                    char_slice(&old, right, char_len(&old))
                );
                cursor = if cursor > tail {
                    (cursor as i64 + char_len(&text) as i64 - char_len(&new) as i64).max(0) as usize
                } else if cursor >= start {
                    left + char_len(&replacement)
                } else {
                    cursor.min(left)
                };
            }
        }
        self.restore_document(&text, cursor);
    }

    /// Known complete input (history, an editor or a returned message) is not a partial token
    /// edit: it goes in exactly as given.
    pub fn restore_document(&mut self, text: &str, cursor: usize) {
        self.text = text.to_string();
        self.cursor = cursor.min(char_len(&self.text));
        self.selection = None;
        self.typing = false;
    }

    /// Back to empty, undo stack and all (prompt_toolkit's `Buffer.reset`).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn save_to_undo_stack(&mut self) {
        self.undo_stack.push((self.text.clone(), self.cursor));
        self.redo_stack.clear();
        self.typing = false;
    }

    fn push_undo(&mut self, coalesce: bool) {
        if !(coalesce && self.typing) {
            self.undo_stack.push((self.text.clone(), self.cursor));
        }
        self.redo_stack.clear();
        self.typing = coalesce;
    }

    pub fn undo(&mut self) {
        if let Some((text, cursor)) = self.undo_stack.pop() {
            self.redo_stack.push((self.text.clone(), self.cursor));
            self.text = text;
            self.cursor = cursor.min(char_len(&self.text));
            self.selection = None;
        }
        self.typing = false;
    }

    pub fn redo(&mut self) {
        if let Some((text, cursor)) = self.redo_stack.pop() {
            self.undo_stack.push((self.text.clone(), self.cursor));
            self.text = text;
            self.cursor = cursor.min(char_len(&self.text));
            self.selection = None;
        }
        self.typing = false;
    }

    pub fn insert_text(&mut self, data: &str) {
        if data.is_empty() {
            return;
        }
        let (pos, _) = self.span(self.cursor, self.cursor);
        self.push_undo(char_len(data) == 1 && !data.contains('\n'));
        self.text = format!(
            "{}{}{}",
            char_slice(&self.text, 0, pos),
            data,
            char_slice(&self.text, pos, char_len(&self.text))
        );
        self.cursor = pos + char_len(data);
        self.selection = None;
    }

    /// Yank (Ctrl-Y): the killed text back in at the cursor, whole token and all.
    pub fn yank(&mut self, text: &str) {
        self.insert_text(text);
    }

    /// Delete *count* characters before the cursor; a placeholder in the way goes whole.
    /// Returns what was deleted (for the kill ring).
    pub fn delete_before_cursor(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let (start, end) = self.span(self.cursor.saturating_sub(count), self.cursor);
        self.delete_range(start, end)
    }

    /// Delete *count* characters at the cursor; a placeholder in the way goes whole.
    pub fn delete(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let (start, end) = self.span(self.cursor, (self.cursor + count).min(char_len(&self.text)));
        self.delete_range(start, end)
    }

    fn delete_range(&mut self, start: usize, end: usize) -> String {
        if start >= end {
            return String::new();
        }
        let deleted = char_slice(&self.text, start, end);
        self.push_undo(false);
        self.text = format!(
            "{}{}",
            char_slice(&self.text, 0, start),
            char_slice(&self.text, end, char_len(&self.text))
        );
        self.cursor = start;
        self.selection = None;
        deleted
    }

    // ---- selection -------------------------------------------------------------------------------------------- #
    /// Start (or move) a selection: anchor at *start*, cursor at *end*. The cursor may then move
    /// with the `move_*` methods, carrying the selection with it.
    pub fn select(&mut self, start: usize, end: usize) {
        let len = char_len(&self.text);
        self.selection = Some(start.min(len));
        self.cursor = end.min(len);
        self.typing = false;
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// The selected range, ordered, or None. Not widened to placeholders: that happens when it is
    /// cut or copied.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.selection
            .map(|anchor| (anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    /// Cut the selection: a placeholder it only partly covers is cut (and returned) whole.
    pub fn cut_selection(&mut self) -> String {
        let Some((start, end)) = self.selection() else {
            return String::new();
        };
        self.selection = None;
        if start == end {
            return String::new();
        }
        let (start, end) = self.span(start, end);
        self.delete_range(start, end)
    }

    /// Copy the selection (whole placeholders, as cut would take them); the selection clears, as
    /// prompt_toolkit's `copy_selection` leaves it.
    pub fn copy_selection(&mut self) -> String {
        let Some((start, end)) = self.selection() else {
            return String::new();
        };
        self.selection = None;
        if start == end {
            return String::new();
        }
        let (start, end) = self.span(start, end);
        char_slice(&self.text, start, end)
    }

    // ---- movement (emacs defaults; vi motions are the caller's) ----------------------------------------------- #
    pub fn move_left(&mut self, count: usize) {
        self.cursor = self.cursor.saturating_sub(count);
        self.typing = false;
    }

    pub fn move_right(&mut self, count: usize) {
        self.cursor = (self.cursor + count).min(char_len(&self.text));
        self.typing = false;
    }

    pub fn set_cursor(&mut self, cursor: usize) {
        self.cursor = cursor.min(char_len(&self.text));
        self.typing = false;
    }

    /// Start of the line the cursor is on (Ctrl-A).
    pub fn move_home(&mut self) {
        self.cursor = self.line_start(self.cursor);
        self.typing = false;
    }

    /// End of the line the cursor is on (Ctrl-E).
    pub fn move_end(&mut self) {
        self.cursor = self.line_end(self.cursor);
        self.typing = false;
    }

    pub fn move_document_start(&mut self) {
        self.cursor = 0;
        self.typing = false;
    }

    pub fn move_document_end(&mut self) {
        self.cursor = char_len(&self.text);
        self.typing = false;
    }

    fn line_start(&self, pos: usize) -> usize {
        char_slice(&self.text, 0, pos)
            .rfind('\n')
            .map_or(0, |at| char_len(&self.text[..at]) + 1)
    }

    fn line_end(&self, pos: usize) -> usize {
        let rest = char_slice(&self.text, pos, char_len(&self.text));
        rest.find('\n')
            .map_or(char_len(&self.text), |at| pos + char_len(&rest[..at]))
    }

    /// One word back (Alt-B): over anything that is not a word, then over the word.
    pub fn word_left(&mut self) {
        self.cursor = self.word_before(self.cursor);
        self.typing = false;
    }

    /// One word forward (Alt-F): to the end of the next word.
    pub fn word_right(&mut self) {
        self.cursor = self.word_after(self.cursor);
        self.typing = false;
    }

    fn word_before(&self, pos: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = pos.min(chars.len());
        while i > 0 && !is_word_char(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word_char(chars[i - 1]) {
            i -= 1;
        }
        i
    }

    fn word_after(&self, pos: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = pos.min(chars.len());
        while i < chars.len() && !is_word_char(chars[i]) {
            i += 1;
        }
        while i < chars.len() && is_word_char(chars[i]) {
            i += 1;
        }
        i
    }

    /// Alt-Backspace: kill the word before the cursor (a placeholder it touches goes whole).
    pub fn delete_word_before(&mut self) -> String {
        let start = self.word_before(self.cursor);
        let (start, end) = self.span(start, self.cursor);
        self.delete_range(start, end)
    }

    /// Alt-D: kill the word after the cursor.
    pub fn delete_word_after(&mut self) -> String {
        let end = self.word_after(self.cursor);
        let (start, end) = self.span(self.cursor, end);
        self.delete_range(start, end)
    }

    /// Ctrl-W: kill back over whitespace, then over the run of non-whitespace before it
    /// (unix-word-rubout; a placeholder in the run goes whole).
    pub fn unix_word_rubout(&mut self) -> String {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let (start, mut end) = self.span(i, self.cursor);
        if start < i {
            // a placeholder went whole: the whitespace after it is not part of the kill
            while end > start && chars[end - 1].is_whitespace() {
                end -= 1;
            }
        }
        self.delete_range(start, end)
    }

    /// Ctrl-U: kill from the start of the line to the cursor.
    pub fn kill_line_before(&mut self) -> String {
        let start = self.line_start(self.cursor);
        let (start, end) = self.span(start, self.cursor);
        self.delete_range(start, end)
    }

    /// Ctrl-K: kill to the end of the line, or the newline itself when already there.
    pub fn kill_line_after(&mut self) -> String {
        let end = self.line_end(self.cursor);
        let end = if end == self.cursor && end < char_len(&self.text) {
            end + 1
        } else {
            end
        };
        let (start, end) = self.span(self.cursor, end);
        self.delete_range(start, end)
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// [`InputBuffer::span`] over a given text.
fn span_in(text: &str, start: usize, end: usize) -> (usize, usize) {
    let (mut start, mut end) = (start, end);
    for (token_start, token_end) in placeholder_char_spans(text) {
        if start == end && token_start < start && start < token_end {
            return (token_end, token_end);
        }
        if start < token_end && end > token_start {
            start = start.min(token_start);
            end = end.max(token_end);
        }
    }
    (start, end)
}

// ---- pickers ------------------------------------------------------------------------------------------------------ #

/// Python's `str.splitlines` for `\n` text: no trailing empty piece, none at all when empty.
fn splitlines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// What a picker draws: the question, what it is about, the rows (the chosen one marked, in the
/// accent, on a band) and the keys. A short list is read whole: its labels wrap, and details that
/// do not fit beside them (or would sit far from a short label) go under them. A long list keeps
/// a row each and cuts what does not fit. Widths are in terminal cells, so rows with CJK or emoji
/// in them line up with the rest.
#[allow(clippy::too_many_arguments)]
pub fn picker_body(
    title: &str,
    rows: &[(String, String)],
    shown: &[usize],
    at: usize,
    width: usize,
    subtitle: &str,
    hint: &str,
    height: Option<usize>,
) -> Fragments {
    let mut out: Fragments = vec![(
        "class:title".into(),
        format!(" {}\n", fit(title, (width.saturating_sub(2)).max(8))),
    )];
    for para in splitlines(subtitle) {
        for line in wrap(para.trim(), (width.saturating_sub(2)).max(8)) {
            out.push(("class:dim".into(), format!(" {line}\n")));
        }
    }
    out.push(("".into(), "\n".into()));
    if shown.is_empty() {
        out.push(("class:dim".into(), "   nothing matches\n".into()));
    }
    let pos = shown.iter().position(|i| *i == at).unwrap_or(0);
    let start = (pos as i64 - (PICKER_ROWS / 2) as i64)
        .max(0)
        .min(shown.len() as i64 - PICKER_ROWS as i64)
        .max(0) as usize;
    let room = (width.saturating_sub(4)).max(12); // after the mark, and a cell free at the right edge
    let label_max = shown.iter().map(|i| cwidth(&rows[*i].0)).max().unwrap_or(0);
    let detail_max = shown.iter().map(|i| cwidth(&rows[*i].1)).max().unwrap_or(0);
    let short = rows.len() <= PICKER_SHORT;
    let stacked =
        detail_max > 0 && short && (label_max + 2 + detail_max > room || label_max > PICKER_LABEL);
    let label_w = label_max.min(if stacked || detail_max == 0 {
        room
    } else {
        (room.saturating_sub(14)).max(10)
    });
    let detail_w = if stacked {
        0
    } else {
        detail_max.min(room.saturating_sub(label_w + 2))
    };
    for &i in &shown[start..(start + PICKER_ROWS).min(shown.len())] {
        let sel = i == at;
        let (label, detail) = &rows[i];
        let band = if sel { " class:band" } else { "" };
        let desc = format!(
            "{}{band}",
            if sel {
                "class:suggest.desc.selected"
            } else {
                "class:suggest.desc"
            }
        );
        let wrapped = if short {
            wrap(label, label_w.max(1))
        } else {
            vec![fit(label, label_w)]
        };
        let (first, more) = wrapped
            .split_first()
            .map_or(("", &[][..]), |(f, m)| (f.as_str(), m));
        let mut line: Fragments = vec![
            (
                if sel {
                    format!("class:suggest.mark{band}")
                } else {
                    String::new()
                },
                if sel { " ❯ ".into() } else { "   ".into() },
            ),
            (
                format!(
                    "{}{band}",
                    if sel {
                        "class:suggest.selected"
                    } else {
                        "class:suggest"
                    }
                ),
                pad(first, label_w),
            ),
        ];
        if detail_w > 0 {
            line.push((
                desc.clone(),
                format!("  {}", pad(&fit(detail, detail_w), detail_w)),
            ));
        }
        let used: usize = line.iter().map(|(_, t)| cwidth(t)).sum();
        out.extend(line);
        out.push((
            band.trim().to_string(),
            if sel {
                " ".repeat(width.saturating_sub(used))
            } else {
                String::new()
            },
        ));
        out.push(("".into(), "\n".into()));
        for extra in more {
            out.push((
                format!(
                    "{}{band}",
                    if sel {
                        "class:suggest.selected"
                    } else {
                        "class:suggest"
                    }
                ),
                pad(&format!("   {extra}"), if sel { width } else { 0 }),
            ));
            out.push(("".into(), "\n".into()));
        }
        if stacked && !detail.is_empty() {
            for extra in wrap(detail, (room.saturating_sub(2)).max(1)) {
                out.push((
                    desc.clone(),
                    pad(&format!("     {extra}"), if sel { width } else { 0 }),
                ));
                out.push(("".into(), "\n".into()));
            }
        }
    }
    if shown.len() > PICKER_ROWS {
        out.push((
            "class:dim".into(),
            format!("   {} of {}\n", pos + 1, shown.len()),
        ));
    }
    out.push((
        "class:dim".into(),
        format!("\n {}", fit(hint, (width.saturating_sub(2)).max(8))),
    ));
    if let Some(height) = height {
        if out
            .iter()
            .map(|(_, t)| t.matches('\n').count())
            .sum::<usize>()
            + 1
            > height
        {
            // A compact page keeps the selected choice and cancel key visible even in a split terminal.
            let mut compact: Fragments = vec![(
                "class:title".into(),
                format!(" {}\n", fit(title, (width.saturating_sub(2)).max(1))),
            )];
            if !subtitle.is_empty() && height >= 6 {
                let joined = subtitle.split_whitespace().collect::<Vec<_>>().join(" ");
                compact.push((
                    "class:dim".into(),
                    format!(" {}\n", fit(&joined, (width.saturating_sub(2)).max(1))),
                ));
            }
            let count = height.saturating_sub(compact.len() + 2).max(1);
            let start = (pos as i64 - (count / 2) as i64)
                .max(0)
                .min(shown.len() as i64 - count as i64)
                .max(0) as usize;
            for &i in &shown[start..(start + count).min(shown.len())] {
                let selected = i == at;
                compact.push((
                    if selected {
                        "class:suggest.mark".into()
                    } else {
                        String::new()
                    },
                    if selected {
                        " ❯ ".into()
                    } else {
                        "   ".into()
                    },
                ));
                compact.push((
                    if selected {
                        "class:suggest.selected".into()
                    } else {
                        "class:suggest".into()
                    },
                    fit(&rows[i].0, (width.saturating_sub(4)).max(1)),
                ));
                compact.push(("".into(), "\n".into()));
            }
            if shown.is_empty() {
                compact.push(("class:dim".into(), "   nothing matches\n".into()));
            }
            compact.push((
                "class:dim".into(),
                format!(
                    " {} of {}\n",
                    if shown.is_empty() { 0 } else { pos + 1 },
                    shown.len()
                ),
            ));
            compact.push((
                "class:dim".into(),
                format!(" {}", fit(hint, (width.saturating_sub(2)).max(1))),
            ));
            return compact;
        }
    }
    out
}

/// `select`'s state machine: an arrow-key list where ↑/↓ move, typing filters, and what was typed
/// can be offered as a row of its own. Enter/Esc (and any action keys) are the caller's: on Enter
/// it reads [`selected`](Picker::selected) — an index into `rows`, or `rows.len()` for the typed
/// row, whose text is then [`typed_pick`](Picker::typed_pick).
#[derive(Debug, Clone)]
pub struct Picker {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<(String, String)>, // (label, detail)
    pub at: usize,
    pub filter: String,
    pub filterable: bool,
    /// ("Use “{}”", detail): what was typed is offered as a row of its own when no label is
    /// exactly it.
    pub typed: Option<(String, String)>,
    /// Extra keys said in the hint (the actions dict's wording).
    pub keys: String,
}

impl Picker {
    pub fn new(
        title: &str,
        rows: Vec<(String, String)>,
        subtitle: &str,
        initial: usize,
        filterable: bool,
    ) -> Self {
        let at = initial.min(rows.len().saturating_sub(1));
        Picker {
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            rows,
            at,
            filter: String::new(),
            filterable,
            typed: None,
            keys: String::new(),
        }
    }

    fn offered(&self) -> bool {
        let q = self.filter.trim();
        self.typed.is_some() && !q.is_empty() && !self.rows.iter().any(|(label, _)| label == q)
    }

    /// Every row there is to draw, the typed row last when it is offered.
    pub fn every(&self) -> Vec<(String, String)> {
        let mut rows = self.rows.clone();
        if self.offered() {
            if let Some((template, detail)) = &self.typed {
                rows.push((template.replace("{}", self.filter.trim()), detail.clone()));
            }
        }
        rows
    }

    /// The indices (into [`every`](Picker::every)) the filter lets through.
    pub fn shown(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        let mut found: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, (label, detail))| {
                label.to_lowercase().contains(&q) || detail.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        if self.offered() {
            found.push(self.rows.len()); // the typed row
        }
        found
    }

    pub fn move_step(&mut self, step: i64) {
        let idx = self.shown();
        if idx.is_empty() {
            return;
        }
        let pos = idx.iter().position(|i| *i == self.at).unwrap_or(0) as i64;
        self.at = idx[(pos + step).clamp(0, idx.len() as i64 - 1) as usize];
    }

    /// PgUp/PgDn: a page of [`PICKER_ROWS`], in the sign of *step*.
    pub fn page(&mut self, step: i64) {
        self.move_step(step.signum() * PICKER_ROWS as i64);
    }

    pub fn type_char(&mut self, ch: char) {
        if self.filterable && !ch.is_control() {
            self.filter.push(ch);
            let idx = self.shown();
            if !idx.is_empty() && !idx.contains(&self.at) {
                self.at = idx[0];
            }
        }
    }

    pub fn backspace(&mut self) {
        self.filter.pop();
    }

    /// What Enter picks: the row the cursor is on, the first shown when it is filtered out, or
    /// None when nothing matches. `rows.len()` is the typed row.
    pub fn selected(&self) -> Option<usize> {
        let idx = self.shown();
        if idx.contains(&self.at) {
            Some(self.at)
        } else {
            idx.first().copied()
        }
    }

    /// The typed text, when Enter would pick the typed row.
    pub fn typed_pick(&self) -> Option<String> {
        (self.selected() == Some(self.rows.len()) && self.offered())
            .then(|| self.filter.trim().to_string())
    }

    pub fn hint(&self) -> String {
        let mut hint = "↑↓ move · enter select · esc cancel".to_string();
        if !self.keys.is_empty() {
            hint += &format!(" · {}", self.keys);
        }
        if self.filterable {
            hint += &if self.filter.is_empty() {
                " · type to filter".to_string()
            } else {
                format!(" · filter: {}", self.filter)
            };
        }
        hint
    }

    pub fn body_fragments(&self, width: usize, height: Option<usize>) -> Fragments {
        picker_body(
            &self.title,
            &self.every(),
            &self.shown(),
            self.at,
            width,
            &self.subtitle,
            &self.hint(),
            height,
        )
    }
}

// ---- the input area's state --------------------------------------------------------------------------------------- #

/// The `@` word the cursor is in, if any: what the caller looks file matches up for before
/// [`InputState::suggest`]. None when the text before the cursor ends in whitespace or the last
/// word does not start with `@`.
pub fn mention_query(before: &str) -> Option<String> {
    let word = last_word(before);
    word.strip_prefix('@').map(|q| q.to_string())
}

fn last_word(before: &str) -> &str {
    if before.is_empty() || before.chars().last().is_some_and(char::is_whitespace) {
        return "";
    }
    before.split_whitespace().last().unwrap_or("")
}

/// `InputArea` without its Application: the input and the Ctrl-F query, the suggestion menu, the
/// shortcut help, the flash line, and the footer's bar. The caller owns the keys, the host
/// (busy, palette, footer parts, queued messages) and the log; this owns what is drawn under the
/// input and the state the keys move.
#[derive(Default)]
pub struct InputState {
    pub buffer: InputBuffer,
    pub find: InputBuffer, // Ctrl-F's query (single line; the caller keeps it so)
    pub finding: Option<String>, // Ctrl-F: "typing" the query, or "moving" between its matches
    pub found: (usize, usize), // (which match, how many)
    pub left: String,      // what was in the input when Ctrl-R left it
    pub menu: Vec<(String, String, String)>, // (text to insert, label, description)
    pub skills: Vec<String>, // "/name" of each skill, offered in the middle of a message
    pub menu_at: usize,
    pub menu_closed: bool,
    pub help: bool,
    pub help_page: usize,
    pub flash_text: String,
    pub flash_until: f64,
    pub last_esc: f64,
    pub last_ctrl_c: f64,
    pub last_ctrl_d: f64,
    pub bar_kind: String,           // meter::KINDS
    pub bar_origin: (usize, usize), // where the footer's bar is: (column, cells)
    pub slam: Option<meter::Slam>,
    pub vim_normal: bool, // vi normal mode, for the hints (the caller's editing mode)
}

/// What Enter did with an open menu; see [`InputState::accept_menu_enter`].
#[derive(Debug, PartialEq)]
pub enum MenuEnter {
    /// Completed in place; the message is not sent.
    Completed,
    /// A command at the start: accepted, send it now.
    Submit,
    /// A file mention: accepted (the insert), the input stays open.
    Accepted(String),
}

impl InputState {
    pub fn new() -> Self {
        InputState {
            bar_kind: "wide".to_string(),
            bar_origin: (0, 12),
            ..Default::default()
        }
    }

    /// A message read starts here: the prefill in, menu and help shut, any search ended (the
    /// caller also ends the log's), the menu recomputed. The log's offset is the caller's.
    pub fn reset_for_read(
        &mut self,
        prefill: &str,
        commands: &[(String, String)],
        file_matches: &[String],
    ) {
        self.buffer.reset();
        self.buffer.restore_document(prefill, char_len(prefill));
        self.menu_closed = false;
        self.help = false;
        self.suggest(commands, file_matches);
        self.finding = None;
    }

    pub fn flash(&mut self, text: &str, seconds: f64) {
        self.flash_text = text.to_string();
        self.flash_until = now_secs() + seconds;
    }

    pub fn shell_mode(&self) -> bool {
        self.buffer.text().starts_with('!')
    }

    /// The menu for what is typed, recomputed (Python's `_text_changed`, which every text change
    /// runs): the menu reopens and the help shuts. *commands* is the `/` table in menu order;
    /// *file_matches* is what the caller's file index made of [`mention_query`] (30 at most, as
    /// there). Call after every change to the buffer's text — except right after
    /// [`accept_menu`](InputState::accept_menu), which sets `menu_closed` itself; after accepting
    /// a folder (the insert ends in `/`) call this again so the menu shows what is inside it.
    pub fn suggest(&mut self, commands: &[(String, String)], file_matches: &[String]) {
        self.menu_closed = false;
        self.help = false;
        self.menu = suggest_for(
            &self.buffer.text_before_cursor(),
            commands,
            &self.skills,
            file_matches,
        );
        self.menu_at = 0;
    }

    pub fn menu_visible(&self) -> bool {
        !self.menu.is_empty() && !self.menu_closed
    }

    /// ↑/↓ in the menu: round the ends, as there.
    pub fn menu_move(&mut self, step: i64) {
        if !self.menu.is_empty() {
            let n = self.menu.len() as i64;
            self.menu_at = (self.menu_at as i64 + step).rem_euclid(n) as usize;
        }
    }

    /// Take the menu row Enter/Tab lands on: the typed token is replaced by its insert text.
    /// Returns the insert, or None when the menu is shut. A folder keeps the menu open (the
    /// caller re-runs [`suggest`](InputState::suggest) for its contents); anything else closes it.
    pub fn accept_menu(&mut self) -> Option<String> {
        if !self.menu_visible() {
            return None;
        }
        let insert = self.menu[self.menu_at.min(self.menu.len() - 1)].0.clone();
        let before = self.buffer.text_before_cursor();
        let token = last_word(&before).to_string();
        self.buffer.delete_before_cursor(char_len(&token));
        self.buffer.insert_text(&insert);
        self.menu_closed = !insert.ends_with('/');
        Some(insert)
    }

    /// Enter with the menu open: take the row it lands on. A command that needs its argument,
    /// and a skill completed in the middle of a message, only complete — the message stays
    /// editable, a space added unless one already follows — and Enter does not send it. A
    /// command at the start is accepted and sent; anything else (a file mention) is accepted
    /// and stays in the input. None when the menu is shut.
    pub fn accept_menu_enter(&mut self, needs_arg: &[&str]) -> Option<MenuEnter> {
        if !self.menu_visible() {
            return None;
        }
        let insert = self.menu[self.menu_at.min(self.menu.len() - 1)].0.clone();
        if insert.starts_with('/') {
            let before = self.buffer.text_before_cursor();
            if needs_arg.contains(&insert.as_str()) || before.len() > last_word(&before).len() {
                self.accept_menu();
                if !self
                    .buffer
                    .text_after_cursor()
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
                {
                    self.buffer.insert_text(" ");
                }
                return Some(MenuEnter::Completed);
            }
            self.accept_menu();
            return Some(MenuEnter::Submit);
        }
        self.accept_menu().map(MenuEnter::Accepted)
    }

    /// Enter: the text to send, and the text to append to the history, if any. *kept* is the
    /// host's `for_history` of the text (what a placeholder stands for: recalled later,
    /// "[Pasted text #1 +60 lines]" pointed at nothing), or None to keep the text itself;
    /// *last_history* is the newest history entry, for the no-duplicate rule.
    pub fn submit_text(
        &self,
        kept: Option<String>,
        last_history: Option<&str>,
    ) -> (String, Option<String>) {
        let text = self.buffer.text().to_string();
        let mut append = None;
        if !text.trim().is_empty() {
            let kept = kept.unwrap_or_else(|| text.clone());
            if !kept.trim().is_empty() && last_history != Some(kept.as_str()) {
                append = Some(kept);
            }
        }
        (text, append)
    }

    /// The span of the paste or image placeholder that Backspace (*before* the cursor) or Delete
    /// would cut, in char indices.
    pub fn placeholder_span(&self, before: bool) -> Option<(usize, usize)> {
        let pos = self.buffer.cursor();
        placeholder_char_spans(self.buffer.text())
            .into_iter()
            .find(|(start, end)| {
                if before {
                    *start < pos && pos <= *end
                } else {
                    *start <= pos && pos < *end
                }
            })
    }

    /// Esc Esc or Ctrl-C on what is typed: cleared, not lost. Returns the text for the caller to
    /// append to the history (↑ brings it back, as it does a sent message).
    pub fn clear_input_text(&mut self) -> String {
        let text = self.buffer.text().to_string();
        self.buffer.reset();
        self.flash("Cleared · ↑ brings it back", 2.0);
        text
    }

    /// Put *text* in the input, before whatever is being typed there (a queued message given
    /// back).
    pub fn give_back(&mut self, text: &str) {
        let typed = self.buffer.text().to_string();
        let joined = format!(
            "{text}{}",
            if typed.trim().is_empty() {
                String::new()
            } else {
                format!("\n\n{typed}")
            }
        );
        self.buffer.restore_document(&joined, char_len(text));
    }

    // ---- Ctrl-F ------------------------------------------------------------------------------------------------- #
    /// Start searching the full screen. Without a log there is nothing to search: said in a flash,
    /// and false.
    pub fn start_find(&mut self, has_log: bool) -> bool {
        if !has_log {
            self.flash(
                "Search works on the full screen; scroll the terminal back instead",
                2.0,
            );
            return false;
        }
        self.finding = Some("typing".to_string());
        self.find.reset();
        self.found = (0, 0);
        true
    }

    /// The query changed: search again from the match it was on.
    pub fn find_changed(&mut self, log: &mut ScreenLog) {
        if self.finding.is_some() {
            self.finding = Some("typing".to_string());
            self.found = log.search(self.find.text(), 0);
        }
    }

    pub fn step_find(&mut self, log: &mut ScreenLog, step: i64) {
        if !self.find.text().is_empty() {
            self.found = log.search(self.find.text(), step);
        }
    }

    /// Esc: the marks go; the log stays where the search left it (End or PgDn goes back to the
    /// newest). The caller ends the log's search too ([`ScreenLog::end_search`]).
    pub fn end_find(&mut self) {
        self.finding = None;
    }

    // ---- what is drawn under the input -------------------------------------------------------------------------- #
    /// The line prefix of the input: `› ` on its first line (in shell mode the typed `!` is the
    /// mark, so none), two spaces on the rest.
    pub fn input_prefix(&self, line: usize, wrap_count: usize) -> Fragments {
        if line == 0 && wrap_count == 0 {
            if self.shell_mode() {
                Vec::new()
            } else {
                vec![("class:accent.bold".into(), "› ".into())]
            }
        } else {
            vec![("".into(), "  ".into())]
        }
    }

    /// What an empty input says.
    pub fn input_placeholder(&self, busy: bool) -> Fragments {
        vec![(
            "class:placeholder".into(),
            if busy {
                "Write to the model; it reads this before its next step".into()
            } else {
                "Ask anything · / commands · @ files".into()
            },
        )]
    }

    /// The commands or files that match what is typed: the row Enter takes is marked and in the
    /// accent.
    pub fn menu_fragments(&self, width: usize) -> Fragments {
        if self.menu.is_empty() {
            return Vec::new();
        }
        let start = (self.menu_at as i64 - (MENU_ROWS / 2) as i64)
            .max(0)
            .min(self.menu.len() as i64 - MENU_ROWS as i64)
            .max(0) as usize;
        let rows = &self.menu[start..(start + MENU_ROWS).min(self.menu.len())];
        // as wide as the longest label of the whole list, so the descriptions do not shift while it scrolls
        let label_w = (self.menu.iter().map(|r| cwidth(&r.1)).max().unwrap_or(0) + 3)
            .min(40)
            .min((width.saturating_sub(4)).max(10));
        let mut out: Fragments = Vec::new();
        for (i, (_, label, desc)) in rows.iter().enumerate() {
            let i = start + i;
            let sel = i == self.menu_at;
            out.push(if sel {
                ("class:suggest.mark".into(), " ❯ ".into())
            } else {
                ("".into(), "   ".into())
            });
            out.push((
                if sel {
                    "class:suggest.selected".into()
                } else {
                    "class:suggest".into()
                },
                pad(&fit(label, label_w - 1), label_w),
            ));
            if !desc.is_empty() && width as i64 - label_w as i64 - 4 >= 12 {
                out.push((
                    if sel {
                        "class:suggest.desc.selected".into()
                    } else {
                        "class:suggest.desc".into()
                    },
                    fit(desc, width - label_w - 4),
                ));
            }
            out.push(("".into(), "\n".into()));
        }
        if self.menu.len() > MENU_ROWS {
            out.push((
                "class:dim".into(),
                format!(
                    "   {} of {} · ↑↓ for more",
                    self.menu_at + 1,
                    self.menu.len()
                ),
            ));
            out
        } else {
            out.pop();
            out
        }
    }

    /// The shortcuts in as many columns as fit, each key in its own column so the eye can run
    /// down them. *rows* is the terminal's height; *busy* reserves the activity line's rows.
    /// Paging clamps `help_page`, as there.
    pub fn help_fragments(&mut self, width: usize, rows: usize, busy: bool) -> Fragments {
        let key_w = SHORTCUTS.iter().map(|(k, _)| cwidth(k)).max().unwrap_or(0) + 1;
        let what_w = SHORTCUTS.iter().map(|(_, w)| cwidth(w)).max().unwrap_or(0) + 1;
        let cols = ((width as i64 - 1) / (2 + key_w + what_w) as i64).clamp(1, 3) as usize;
        let nrows = SHORTCUTS.len().div_ceil(cols);
        let mut lines: Vec<Fragments> = Vec::new();
        for r in 0..nrows {
            // filled down the columns: related keys stay together
            let mut line: Fragments = Vec::new();
            for c in 0..cols {
                let i = c * nrows + r;
                if i < SHORTCUTS.len() {
                    let (key, what) = SHORTCUTS[i];
                    line.push(("class:key".into(), format!("  {}", pad(key, key_w))));
                    line.push(("class:dim".into(), pad(what, what_w)));
                }
            }
            lines.push(line);
        }
        let available = (rows as i64 - 5 - if busy { 2 } else { 0 }).max(2) as usize;
        let paged = lines.len() > available;
        let count = if paged { available - 1 } else { available };
        let pages = lines.len().div_ceil(count).max(1);
        self.help_page = self.help_page.min(pages - 1);
        let shown = &lines[self.help_page * count..((self.help_page + 1) * count).min(lines.len())];
        let mut out: Fragments = Vec::new();
        for line in shown {
            out.extend(line.iter().cloned());
            out.push(("".into(), "\n".into()));
        }
        if paged {
            out.push((
                "class:dim".into(),
                format!(" {}/{} · ↑↓ more · esc close", self.help_page + 1, pages),
            ));
        } else if !out.is_empty() {
            out.pop();
        }
        out
    }

    pub fn hints(&self, busy: bool, vim_normal: bool, finding: bool) -> Fragments {
        if finding {
            let (which, count) = self.found;
            let got = if self.find.text().is_empty() {
                "type to search".to_string()
            } else if count > 0 {
                format!("{which} of {count}")
            } else {
                "no match".to_string()
            };
            return vec![
                ("class:accent".into(), got),
                (
                    "class:dim".into(),
                    " · enter/n older · N newer · esc close".into(),
                ),
            ];
        }
        if vim_normal {
            return vec![
                ("class:accent".into(), "-- NORMAL --".into()),
                ("class:dim".into(), " · i or a to type".into()),
            ];
        }
        if self.shell_mode() {
            return vec![
                ("class:prompt.shell".into(), "! shell".into()),
                (
                    "class:dim".into(),
                    " · the model sees the output · !! keeps it private".into(),
                ),
            ];
        }
        if busy {
            return vec![("class:dim".into(), "enter queues a message".into())];
        }
        vec![("class:dim".into(), "? for shortcuts".into())]
    }

    /// The model and a hint on the left; context and cost on the right. A row too short for all
    /// of it first shortens the bar, then gives things up in this order: the bar (a percentage
    /// stays), the cost, the hint, the rest of the right side. Something just said (a flash)
    /// takes the hint's place and is never given up. While a slam plays the bar is up on the
    /// stage, so its place here stays empty. *model*/*level*/*tail* are the host's
    /// `footer_parts`; sets `bar_origin` for the stage.
    pub fn footer_fragments(
        &mut self,
        width: usize,
        model: &str,
        level: Option<f64>,
        tail: &str,
        palette: &Palette,
        busy: bool,
    ) -> Fragments {
        self.footer_fragments_at(width, model, level, tail, palette, busy, now_secs())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn footer_fragments_at(
        &mut self,
        width: usize,
        model: &str,
        level: Option<f64>,
        tail: &str,
        palette: &Palette,
        busy: bool,
        now: f64,
    ) -> Fragments {
        let mut flash = now < self.flash_until;
        let hint: Fragments = if flash && self.finding.is_none() {
            vec![("class:flash".into(), self.flash_text.clone())]
        } else {
            self.hints(busy, self.vim_normal, self.finding.is_some())
        };
        flash = flash || self.finding.is_some(); // the search's count is never given up either
        let pieces: Vec<&str> = tail.split(" · ").filter(|t| !t.is_empty()).collect();
        let cost: Vec<&str> = pieces.iter().copied().filter(|t| t.contains('$')).collect();
        let boxed: Vec<&str> = pieces
            .iter()
            .copied()
            .filter(|t| !t.contains('$'))
            .collect();
        let size = |frags: &Fragments| frags.iter().map(|(_, t)| cwidth(t)).sum::<usize>();
        let nominal = if level.is_some() {
            meter::bar_width(width as i64, &self.bar_kind)
        } else {
            0
        };
        let build = |n: usize,
                     with_cost: bool,
                     with_hint: bool,
                     with_box: bool|
         -> (Fragments, Fragments, usize, String) {
            let label = if n > 0 {
                "context ".to_string()
            } else if let Some(level) = level {
                format!("{}% context", py_round(level * 100.0))
            } else {
                String::new()
            };
            let mut right: Fragments = if label.is_empty() {
                Vec::new()
            } else {
                vec![("class:dim".into(), label.clone())]
            };
            if n > 0 {
                let cells = meter::footer(level.unwrap_or(0.0), n, palette, &self.bar_kind);
                if self.slam.is_some() {
                    right.push(("".into(), " ".repeat(cells.len())));
                } else {
                    right.extend(cells.iter().map(|c| (c.style(), c.ch.clone())));
                }
            }
            let texts: Vec<&str> = (if with_cost { &cost[..] } else { &[] })
                .iter()
                .chain(if with_box { &boxed[..] } else { &[] })
                .copied()
                .collect();
            for text in texts {
                right.push((
                    "class:dim".into(),
                    format!("{}{text}", if right.is_empty() { "" } else { "   " }),
                ));
            }
            right.push(("".into(), "  ".into()));
            let mut left: Fragments = vec![("class:dim".into(), format!("  {model}"))];
            if with_hint {
                left.push(("".into(), "   ".into()));
                left.extend(hint.iter().cloned());
            }
            (left, right, n, label)
        };
        let mut built = None;
        for (bar, with_cost, with_hint, with_box) in [
            (true, true, true, true),
            (false, true, true, true),
            (false, false, true, true),
            (false, false, flash, true),
            (false, false, flash, false),
        ] {
            let (left, right, n, label) = build(
                if bar { nominal } else { 0 },
                with_cost,
                with_hint,
                with_box,
            );
            let mut over = size(&left) as i64 + size(&right) as i64 + 2 - width as i64;
            let (left, right, n, label) = if over > 0 && n as i64 - over >= BAR_MIN as i64 {
                let rebuilt = build((n as i64 - over) as usize, with_cost, with_hint, with_box);
                over = 0;
                rebuilt
            } else {
                (left, right, n, label)
            };
            if over <= 0 {
                built = Some((left, right, n, label));
                break;
            }
            built = Some((left, right, n, label));
        }
        let (built_n, built_label) = built
            .as_ref()
            .map(|(_, _, n, label)| (*n, label.clone()))
            .unwrap_or((0, String::new()));
        let (left, right, n, label) = match built {
            Some((left, right, n, label))
                if size(&left) as i64 + size(&right) as i64 + 2 - width as i64 <= 0 =>
            {
                (left, right, n, label)
            }
            // narrower still: what was just said, or the model
            _ => {
                let left = if flash {
                    let mut left: Fragments = vec![("".into(), "  ".into())];
                    left.extend(hint.iter().cloned());
                    left
                } else {
                    vec![(
                        "class:dim".into(),
                        format!("  {}", fit(model, (width.saturating_sub(4)).max(1))),
                    )]
                };
                (left, Vec::new(), built_n, built_label)
            }
        };
        self.bar_origin = (
            (width as i64 - size(&right) as i64).max(0) as usize + cwidth(&label),
            if n == 0 { 12 } else { n },
        );
        let gap = width.saturating_sub(size(&left) + size(&right));
        let mut out = left;
        out.push(("".into(), " ".repeat(gap)));
        out.extend(right);
        out
    }

    /// The stage above the input while a slam plays (empty when none does).
    pub fn stage_fragments(&self, width: usize, palette: &Palette) -> Fragments {
        let Some(slam) = &self.slam else {
            return Vec::new();
        };
        let rows = meter::stage(
            slam,
            width,
            palette,
            (self.bar_origin.0 as i64, self.bar_origin.1),
            None,
            &self.bar_kind,
        );
        let mut out: Fragments = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                out.push(("".into(), "\n".into()));
            }
            out.extend(row.iter().map(|c| (c.style(), c.ch.clone())));
        }
        out
    }
}

fn suggest_for(
    before: &str,
    commands: &[(String, String)],
    skills: &[String],
    file_matches: &[String],
) -> Vec<(String, String, String)> {
    if before.starts_with('/') && !before.contains(' ') && !before.contains('\n') {
        let starts: Vec<&(String, String)> = commands
            .iter()
            .filter(|(c, _)| c.starts_with(before))
            .collect();
        let inside: Vec<&(String, String)> = commands
            .iter()
            .filter(|(c, _)| {
                !before[1..].is_empty()
                    && c[1..].contains(&before[1..])
                    && !starts.iter().any(|s| s.0 == *c)
            })
            .collect();
        return starts
            .into_iter()
            .chain(inside)
            .map(|(c, desc)| (c.clone(), c.clone(), desc.clone()))
            .collect();
    }
    let word = last_word(before);
    if word.starts_with('/') && before.len() > word.len() && !before.starts_with('!') {
        let visible = usercommands::prose(before);
        if !visible.ends_with(word) {
            return Vec::new();
        }
        // In the middle of a message only skills complete, and one already named is not
        // offered again; prefix matches first, substring matches after.
        let named: Vec<String> = usercommands::inline_scan(&visible[..visible.len() - word.len()])
            .iter()
            .map(|n| format!("/{n}"))
            .collect();
        let starts: Vec<&String> = skills
            .iter()
            .filter(|c| c.starts_with(&word.to_lowercase()) && !named.contains(c))
            .collect();
        let inside: Vec<&String> = skills
            .iter()
            .filter(|c| {
                word.len() > 1
                    && c[1..].contains(&word[1..].to_lowercase())
                    && !starts.contains(c)
                    && !named.contains(c)
            })
            .collect();
        return starts
            .into_iter()
            .chain(inside)
            .map(|c| {
                let desc = commands
                    .iter()
                    .find(|(name, _)| name == c)
                    .map(|(_, desc)| desc.clone())
                    .unwrap_or_default();
                (c.clone(), c.clone(), desc)
            })
            .collect();
    }
    if word.starts_with('@') {
        // a folder goes in without the space after it, and the menu stays open on what is inside it
        return file_matches
            .iter()
            .map(|p| {
                (
                    format!("@{p}{}", if p.ends_with('/') { "" } else { " " }),
                    p.clone(),
                    if p.ends_with('/') {
                        "folder".to_string()
                    } else {
                        String::new()
                    },
                )
            })
            .collect();
    }
    Vec::new()
}

/// Python's `round()` to an integer: half to even.
fn py_round(x: f64) -> i64 {
    let floor = x.floor();
    let diff = x - floor;
    if diff < 0.5 {
        floor as i64
    } else if diff > 0.5 {
        floor as i64 + 1
    } else if (floor as i64) % 2 == 0 {
        floor as i64
    } else {
        floor as i64 + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(frags: &Fragments) -> String {
        frags.iter().map(|(_, t)| t.as_str()).collect()
    }

    fn palette() -> Palette {
        // style.PALETTES["dark"], as in meter.rs's tests
        let mut p = Palette::new();
        for (k, v) in [
            ("accent", "#A48BFF"),
            ("text", "#F5F5F2"),
            ("dim", "#9C9CA1"),
            ("rule", "#55555C"),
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

    #[test]
    fn widths_are_cells_not_characters() {
        assert_eq!(cwidth("中文"), 4);
        assert_eq!(cwidth("a🎉b"), 4);
        assert_eq!(cwidth("\t\x00"), 0);
        assert_eq!(pad("中文", 6), "中文  ");
        assert_eq!(pad("abcdef", 3), "abcdef");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("中文中文", 5), "中文…");
        assert_eq!(fit("abc", 3), "abc");
        assert_eq!(cells("a中文b", 1, 5), "中文");
        assert_eq!(cells("a中文b", 0, 2), "a中"); // a wide char starting inside is taken whole
        let lit = highlight(&vec![("".into(), "abcd".into())], 1, 3, " reverse");
        assert_eq!(plain(&lit), "abcd");
        assert_eq!(
            lit.iter()
                .filter(|(st, _)| st.contains("reverse"))
                .map(|(_, t)| t.as_str())
                .collect::<String>(),
            "bc"
        );
    }

    #[test]
    fn wrap_breaks_at_spaces_and_cuts_long_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(
            wrap("averyverylongword", 5),
            ["avery", "veryl", "ongwo", "rd"]
        );
        assert_eq!(wrap("中文中文中文", 4), ["中文", "中文", "中文"]);
        assert_eq!(wrap("", 10), [""]);
        assert_eq!(wrap("a  b", 10), ["a  b"]);
    }

    #[test]
    fn ago_and_duration_read_as_the_original() {
        let now = 1_700_000_000.0;
        assert_eq!(ago(now - 30.0, now), "just now");
        assert_eq!(ago(now + 30.0, now), "just now");
        assert_eq!(ago(now - 5.0 * 60.0, now), "5m ago");
        assert_eq!(ago(now - 3.0 * 3600.0, now), "3h ago");
        assert_eq!(ago(now - 90000.0, now), "yesterday");
        assert_eq!(ago(now - 12.0 * 86400.0, now), "12d ago");
        // 2023-01-01 UTC; the local date may be the day before, but the shape holds
        let old = ago(1_672_531_200.0, now);
        assert_eq!(old.len(), 10);
        assert!(old.starts_with("202"));
        assert_eq!(duration(5.0), "5s");
        assert_eq!(duration(65.0), "1m 05s");
        assert_eq!(duration(3661.0), "1h 01m");
    }

    #[test]
    fn osc52_and_the_editor_command() {
        assert_eq!(osc52_copy("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(osc52_copy(""), "\x1b]52;c;\x07");
        // one test owns VISUAL: nothing else here reads the environment
        for (name, arg) in [("nano", "+2,6"), ("vim", "+normal! G$"), ("emacs", "+2:6")] {
            std::env::set_var("VISUAL", name);
            assert_eq!(
                editor_command("/tmp/x.md", "first\nabcde"),
                [name, arg, "/tmp/x.md"]
            );
        }
        std::env::set_var("VISUAL", "code --wait");
        assert_eq!(
            editor_command("/tmp/x.md", "a"),
            ["code", "--wait", "/tmp/x.md"]
        );
        std::env::set_var("VISUAL", "'my editor' -x");
        assert_eq!(
            editor_command("/tmp/x.md", "a"),
            ["my editor", "-x", "/tmp/x.md"]
        );
        std::env::remove_var("VISUAL");
    }

    #[test]
    fn placeholder_spans_are_byte_ranges() {
        let text = "看 [Image #12] 和 [Pasted text #1 +30 lines]!";
        let spans = placeholder_spans(text);
        assert_eq!(spans.len(), 2);
        assert_eq!(&text[spans[0].0..spans[0].1], "[Image #12]");
        assert_eq!(&text[spans[1].0..spans[1].1], "[Pasted text #1 +30 lines]");
        assert!(placeholder_spans("[Image #] [Pasted text #1 lines]").is_empty());
    }

    #[test]
    fn image_tokens_and_multiple_pastes_stay_whole_under_document_edits() {
        // test_tui_audit.py, verbatim
        let text = "[Pasted text #1 +30 lines] [Image #1] [Pasted text #2 +40 lines]";
        let mut buffer = InputBuffer::with_text(text, char_len(text));
        assert_eq!(buffer.delete_before_cursor(4), "[Pasted text #2 +40 lines]");
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines] [Image #1] ");
        let start = buffer.text().find("Image").unwrap();
        let cut = format!("{}{}", &buffer.text()[..start], &buffer.text()[start + 1..]);
        buffer.set_text(&cut, start);
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines]  ");
    }

    #[test]
    fn removing_the_first_token_preserves_the_next_and_undo_redo_restore_complete_documents() {
        let text = "[Image #1] [Image #2]";
        let mut buffer = InputBuffer::with_text(text, 0);
        buffer.save_to_undo_stack();
        assert_eq!(buffer.delete(1), "[Image #1]");
        assert_eq!(buffer.text(), " [Image #2]");
        buffer.undo();
        assert_eq!(buffer.text(), text);
        buffer.redo();
        assert_eq!(buffer.text(), " [Image #2]");
    }

    #[test]
    fn cutting_a_partial_selection_copies_the_whole_token_for_yank() {
        let mut buffer = InputBuffer::with_text("[Image #1] [Image #2]", 5);
        buffer.select(1, 5);
        assert_eq!(buffer.cut_selection(), "[Image #1]");
        assert_eq!(buffer.text(), " [Image #2]");
        buffer.yank("[Image #1]");
        assert_eq!(buffer.text(), "[Image #1] [Image #2]");
        // copy widens the same way and leaves the text alone
        buffer.select(2, 4);
        assert_eq!(buffer.copy_selection(), "[Image #1]");
        assert_eq!(buffer.text(), "[Image #1] [Image #2]");
        assert_eq!(buffer.selection(), None);
    }

    #[test]
    fn killing_part_of_a_paste_removes_the_whole_token_and_yanks_it_intact() {
        // the audit's keys: Ctrl-W, Home+Delete, and Alt-D after stepping into the token
        let token = "[Pasted text #1 +30 lines] ";
        let mut buffer = InputBuffer::with_text(token, char_len(token));
        assert_eq!(buffer.unix_word_rubout(), "[Pasted text #1 +30 lines]");
        assert!(buffer.text().trim().is_empty());
        buffer.yank("[Pasted text #1 +30 lines]");
        assert!(buffer.text().contains("[Pasted text #1 +30 lines]"));

        let mut buffer = InputBuffer::with_text(token, char_len(token));
        buffer.move_home();
        buffer.delete(1);
        assert!(buffer.text().trim().is_empty());

        let mut buffer = InputBuffer::with_text(token, char_len(token));
        buffer.move_left(10);
        buffer.delete_word_after();
        assert!(buffer.text().trim().is_empty());
    }

    #[test]
    fn typing_inside_a_collapsed_paste_preserves_the_original_and_the_new_text() {
        let mut buffer = InputBuffer::with_text("[Pasted text #1 +30 lines] ", 27);
        buffer.move_left(10);
        buffer.insert_text("additional");
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines]additional ");
    }

    #[test]
    fn emacs_movement_and_kills() {
        let mut buffer = InputBuffer::with_text("one two\nthree four", 7);
        buffer.move_home();
        assert_eq!(buffer.cursor(), 0);
        buffer.move_end();
        assert_eq!(buffer.cursor(), 7);
        buffer.word_left();
        assert_eq!(buffer.cursor(), 4);
        buffer.word_right();
        assert_eq!(buffer.cursor(), 7);
        assert_eq!(buffer.kill_line_before(), "one two");
        assert_eq!(buffer.text(), "\nthree four");
        buffer.undo();
        assert_eq!(buffer.text(), "one two\nthree four");
        buffer.set_cursor(8);
        assert_eq!(buffer.kill_line_after(), "three four");
        assert_eq!(buffer.text(), "one two\n");
        assert_eq!(buffer.kill_line_after(), ""); // at the very end there is no newline to take
        let mut buffer = InputBuffer::with_text("abc def", 7);
        assert_eq!(buffer.delete_word_before(), "def");
        buffer.undo();
        buffer.set_cursor(0);
        assert_eq!(buffer.delete_word_after(), "abc");
        // typing coalesces into one undo step
        let mut buffer = InputBuffer::new();
        for ch in "hello".chars() {
            buffer.insert_text(&ch.to_string());
        }
        buffer.undo();
        assert_eq!(buffer.text(), "");
        buffer.redo();
        assert_eq!(buffer.text(), "hello");
    }

    #[test]
    fn ansi_lines_parse_to_fragments_and_osc_is_stripped() {
        let mut log = ScreenLog::new();
        let frags = log.parse_line("\x1b[1;31mred\x1b[0m plain");
        assert_eq!(frags[0], ("fg:#cd0000 bold".to_string(), "red".to_string()));
        assert_eq!(frags[1], ("".to_string(), " plain".to_string()));
        let frags = log.parse_line("\x1b[38;2;10;20;30mx\x1b[48;5;196my\x1b[2mz");
        assert_eq!(frags[0].0, "fg:#0a141e");
        assert_eq!(frags[1].0, "fg:#0a141e bg:#ff0000");
        assert_eq!(frags[2].0, "fg:#0a141e bg:#ff0000 dim");
        // a hyperlink's OSC goes, its words stay; a carriage return restarts the line
        assert_eq!(
            plain(&log.parse_line("\x1b]8;;http://x\x07link\x1b]8;;\x07")),
            "link"
        );
        assert_eq!(plain(&log.parse_line("old\rnew")), "new");
    }

    #[test]
    fn the_log_scrolls_searches_and_marks() {
        let mut log = ScreenLog::new();
        for i in 0..30 {
            log.write(&format!(
                "row {i}{}\n",
                if [3, 12, 25].contains(&i) {
                    " needle"
                } else {
                    ""
                }
            ));
        }
        assert_eq!(log.count(), 30);
        let shown = log.view(10);
        assert_eq!(shown.len(), 10);
        assert_eq!(log.top, 20);
        // the newest match first, as less from the end; round again at the ends
        assert_eq!(log.search("needle", 0), (3, 3));
        assert_eq!(log.found.map(|f| f.0), Some(25));
        assert_eq!(log.search("needle", -1), (2, 3));
        assert_eq!(log.search("needle", -1), (1, 3));
        assert_eq!(log.search("needle", -1), (3, 3));
        assert_eq!(log.search("needle", 1), (1, 3));
        let shown = log.view(10);
        assert!(shown
            .iter()
            .flatten()
            .any(|(st, _)| st.contains("class:search")));
        log.end_search();
        assert_eq!(log.query, "");
        assert_eq!(log.search("nothing here", 0), (0, 0));
        // scrolled back, new output keeps the view where it is and says how much is below
        log.bottom();
        log.view(10);
        log.scroll(5);
        let shown = log.view(10);
        assert!(plain(shown.last().unwrap()).contains("5 newer lines"));
        log.write("more\n");
        assert_eq!(log.offset, 6);
        log.splice(0, "", true);
        assert_eq!((log.count(), log.offset), (0, 0));
    }

    #[test]
    fn alt_up_and_down_move_between_your_messages() {
        let mut log = ScreenLog::new();
        let mut marks = Vec::new();
        for i in 0..4 {
            marks.push(log.mark());
            log.write(&format!(" › question {i}\n"));
            for j in 0..12 {
                log.write(&format!("answer {i}.{j}\n"));
            }
        }
        log.marks = marks;
        log.view(10);
        assert!(log.to_mark(-1));
        log.view(10);
        assert_eq!(log.plain(log.top).trim(), "› question 3");
        assert!(log.to_mark(-1));
        log.view(10);
        assert_eq!(log.plain(log.top).trim(), "› question 2");
        assert!(log.to_mark(1));
        log.view(10);
        assert_eq!(log.plain(log.top).trim(), "› question 3");
        assert!(log.to_mark(1)); // past the last: the newest output
        assert_eq!(log.offset, 0);
        assert!(!log.to_mark(1));
    }

    #[test]
    fn a_drag_copies_the_text_not_the_thread_and_a_double_click_takes_a_word() {
        let mut log = ScreenLog::new();
        log.write(" › question\n");
        log.write(" ├─ Some reply text\n");
        log.write(" │  over two lines\n");
        log.view(40);
        log.press(1, 0);
        log.drag(2, 40);
        assert_eq!(log.selected(), "Some reply text\nover two lines");
        assert_eq!(
            log.release().as_deref(),
            Some("Some reply text\nover two lines")
        );
        log.press_at(1, 9, 100.0);
        log.press_at(1, 9, 100.2); // twice, quickly
        assert_eq!(log.selected(), "reply");
        // a click takes nothing; a backwards drag takes the cell it ends on
        log.press_at(1, 9, 200.0);
        assert_eq!(log.selected(), "");
        assert_eq!(log.release(), None);
        let at = 4; // the cell "Some" starts on
        log.press(1, at + 3);
        log.drag(1, at);
        assert_eq!(log.selected(), "Some");
    }

    #[test]
    fn a_copy_joins_what_was_wrapped_and_leaves_out_what_is_drawn_beside_it() {
        let mut log = ScreenLog::new();
        log.write(&format!(
            " › {TEXT_START}first line of a question long enough{WRAP_SPACE}\n"
        ));
        log.write(&format!(
            "   {TEXT_START}to wrap twice on a narrow screen\n"
        ));
        log.write(&format!("   {TEXT_START}second line\n"));
        log.write(&format!(
            " ├─ {TEXT_START}A reply paragraph ending in avery{WRAP_JOIN}\n"
        ));
        log.write(&format!(" │  {TEXT_START}verylongwordthatisfolded.\n"));
        log.write(" │ ▌ quoted text wraps\u{2063}\n");
        log.write(" │ ▌ on here\n");
        log.view(40);
        log.press(0, 0);
        log.drag(2, 100);
        assert_eq!(
            log.selected(),
            "first line of a question long enough to wrap twice on a narrow screen\nsecond line"
        );
        log.press(3, 0);
        log.drag(4, 100);
        assert_eq!(
            log.selected(),
            "A reply paragraph ending in averyverylongwordthatisfolded."
        );
        log.press(5, 0);
        log.drag(6, 100);
        assert_eq!(log.selected(), "▌ quoted text wraps on here");
        // the marks never show
        for n in 0..log.count() {
            assert!(!log
                .plain(n)
                .chars()
                .any(|c| [TEXT_START, WRAP_SPACE, WRAP_JOIN].contains(&c)));
        }
        // what is highlighted is what is copied: no thread characters lit
        let shown = log.view(40);
        for line in &shown {
            for (st, t) in line {
                if st.contains("reverse") {
                    assert!(!t.chars().any(|c| "│├─".contains(c)));
                }
            }
        }
    }

    #[test]
    fn select_moves_filters_pages_and_offers_the_typed_row() {
        let rows = vec![
            ("one".to_string(), "a".to_string()),
            ("two".to_string(), "b".to_string()),
            ("three".to_string(), "c".to_string()),
        ];
        let mut picker = Picker::new("Pick", rows.clone(), "", 0, true);
        picker.move_step(1);
        assert_eq!(picker.selected(), Some(1));
        picker.move_step(5); // clamped, not wrapped
        assert_eq!(picker.selected(), Some(2));
        picker.move_step(-1);
        assert_eq!(picker.selected(), Some(1));
        for ch in "thr".chars() {
            picker.type_char(ch);
        }
        assert_eq!(picker.shown(), [2]);
        assert_eq!(picker.selected(), Some(2));
        picker.backspace();
        picker.backspace();
        picker.backspace();
        assert_eq!(picker.shown(), [0, 1, 2]);
        let mut picker = Picker::new("Pick", rows, "", 2, true);
        assert_eq!(picker.selected(), Some(2));
        picker.page(-1);
        assert_eq!(picker.selected(), Some(0));
        // the typed row: offered when no label is exactly it, picked as its text
        picker.typed = Some(("Use “{}”".to_string(), "as typed".to_string()));
        for ch in "four".chars() {
            picker.type_char(ch);
        }
        assert_eq!(picker.shown(), [3]);
        assert_eq!(picker.typed_pick().as_deref(), Some("four"));
        assert!(plain(&picker.body_fragments(40, None)).contains("Use “four”"));
        // not filterable: typing does nothing
        let mut picker = Picker::new(
            "Sure?",
            vec![("Yes".into(), "".into()), ("No".into(), "".into())],
            "",
            0,
            false,
        );
        picker.type_char('n');
        assert_eq!(picker.filter, "");
        assert_eq!(picker.selected(), Some(0));
    }

    #[test]
    fn a_small_picker_keeps_the_selected_choice_and_cancel_hint_visible() {
        let rows: Vec<(String, String)> = [
            (
                "Continue with ChatGPT",
                "Open a browser and finish signing in",
            ),
            ("Paste an OpenAI API key", "Kept locally, never shown"),
            ("Paste an Anthropic API key", "Use Claude models"),
            (
                "Another service or gateway",
                "Configure the URL and credential",
            ),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        for selected in 0..rows.len() {
            let body = plain(&picker_body(
                "Set up Freehand",
                &rows,
                &[0, 1, 2, 3],
                selected,
                40,
                "Choose how to reach a model service from this terminal.",
                "↑↓ move · enter select · esc cancel",
                Some(10),
            ));
            assert!(body.lines().count() <= 10, "{body}");
            assert!(body.contains(&format!("❯ {}", rows[selected].0)), "{body}");
            assert!(body.contains("esc cancel"), "{body}");
        }
    }

    #[test]
    fn rows_with_wide_characters_line_up_in_pickers_and_the_menu() {
        let rows: Vec<(String, String)> = [
            ("中文名字的会话", "5m ago"),
            ("plain title", "1h ago"),
            ("emoji 🎉 party", "2d ago"),
            ("x", "a"),
            ("y", "b"),
            ("z", "c"),
            ("w", "d"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let text = plain(&picker_body(
            "Resume",
            &rows,
            &[0, 1, 2, 3, 4, 5, 6],
            1,
            80,
            "",
            "",
            None,
        ));
        let cols: Vec<usize> = text
            .lines()
            .filter(|line| line.contains(" ago"))
            .map(|line| cwidth(&line[..line.find(" ago").unwrap()]))
            .collect();
        assert_eq!(cols.len(), 3);
        assert!(cols.iter().all(|c| *c == cols[0]), "{cols:?}");
        let mut state = InputState::new();
        state.buffer.restore_document("/", 1);
        state.suggest(
            &[
                ("/中文".to_string(), "wide".to_string()),
                ("/ab".to_string(), "narrow".to_string()),
            ],
            &[],
        );
        let lines: Vec<String> = plain(&state.menu_fragments(60))
            .split('\n')
            .map(|s| s.to_string())
            .collect();
        let starts: Vec<usize> = lines
            .iter()
            .map(|line| {
                cwidth(
                    line.split("wide")
                        .next()
                        .unwrap()
                        .split("narrow")
                        .next()
                        .unwrap(),
                )
            })
            .collect();
        assert_eq!(starts[0], starts[1]);
    }

    #[test]
    fn suggestions_accept_and_submit() {
        let commands = vec![
            ("/model".to_string(), "switch".to_string()),
            ("/mode".to_string(), "how".to_string()),
            ("/quit".to_string(), "leave".to_string()),
        ];
        let mut state = InputState::new();
        state.buffer.restore_document("/mo", 3);
        state.suggest(&commands, &[]);
        assert_eq!(state.menu.len(), 2);
        assert!(state.menu_visible());
        state.menu_move(-1); // wraps to the last
        assert_eq!(state.menu_at, 1);
        assert_eq!(state.accept_menu().as_deref(), Some("/mode"));
        assert_eq!(state.buffer.text(), "/mode");
        assert!(!state.menu_visible());
        // a substring match comes after the prefix matches
        state.buffer.restore_document("/uit", 4);
        state.suggest(&commands, &[]);
        assert_eq!(state.menu[0].0, "/quit");
        // @ files: a folder keeps the menu open, a file takes a space after it
        state.buffer.restore_document("look at @sr", 11);
        assert_eq!(mention_query("look at @sr").as_deref(), Some("sr"));
        state.suggest(&commands, &["src/".to_string(), "src/main.rs".to_string()]);
        assert_eq!(
            state.menu[0],
            ("@src/".into(), "src/".into(), "folder".into())
        );
        assert_eq!(state.accept_menu().as_deref(), Some("@src/"));
        assert_eq!(state.buffer.text(), "look at @src/");
        assert!(!state.menu_closed);
        state.suggest(&commands, &["src/main.rs".to_string()]);
        assert_eq!(state.accept_menu().as_deref(), Some("@src/main.rs "));
        assert_eq!(state.buffer.text(), "look at @src/main.rs ");
        // submit: history keeps the expansion, never a duplicate, never blank
        state
            .buffer
            .restore_document("[Pasted text #1 +30 lines]", 26);
        let (text, append) = state.submit_text(Some("the paste".into()), None);
        assert_eq!(text, "[Pasted text #1 +30 lines]");
        assert_eq!(append.as_deref(), Some("the paste"));
        assert_eq!(
            state
                .submit_text(Some("the paste".into()), Some("the paste"))
                .1,
            None
        );
        state.buffer.restore_document("  ", 2);
        assert_eq!(state.submit_text(None, None).1, None);
    }

    #[test]
    fn menu_in_the_middle_of_a_message_offers_skills_only() {
        let commands = vec![
            ("/model".to_string(), "m".to_string()),
            ("/deploy".to_string(), "ship".to_string()),
            ("/debug".to_string(), "trace".to_string()),
        ];
        let mut state = InputState::new();
        state.skills = vec!["/deploy".to_string(), "/debug".to_string()];
        let offered = |state: &mut InputState, text: &str| -> Vec<String> {
            state.buffer.restore_document(text, text.chars().count());
            state.suggest(&commands, &[]);
            state.menu.iter().map(|m| m.0.clone()).collect()
        };
        assert_eq!(offered(&mut state, "run /de"), ["/deploy", "/debug"]);
        assert_eq!(offered(&mut state, "use /deploy then /de"), ["/debug"]);
        assert_eq!(offered(&mut state, "run /mo"), Vec::<String>::new());
        assert_eq!(offered(&mut state, "/mo"), ["/model"]);
        assert_eq!(offered(&mut state, "/deploy then /de"), ["/debug"]);
        assert_eq!(
            offered(&mut state, "example `run /de"),
            Vec::<String>::new()
        );
        assert_eq!(
            offered(&mut state, "example\n```sh\nrun /de"),
            Vec::<String>::new()
        );
        assert_eq!(
            offered(&mut state, "`run /deploy` then /de"),
            ["/deploy", "/debug"]
        );
        // Shell mode completes no skills; a substring match follows the prefix matches.
        assert_eq!(offered(&mut state, "!run /de"), Vec::<String>::new());
        assert_eq!(offered(&mut state, "run /bug"), ["/debug"]);
        assert_eq!(offered(&mut state, "run /DE"), ["/deploy", "/debug"]);
    }

    #[test]
    fn enter_completes_an_inline_skill_without_sending_the_message() {
        let commands = vec![
            ("/deploy".to_string(), "ship".to_string()),
            ("/rename".to_string(), "title".to_string()),
        ];
        let mut state = InputState::new();
        state.skills = vec!["/deploy".to_string()];
        // In the middle: Enter only completes and adds the space; nothing is sent.
        state.buffer.restore_document("Please /dep", 11);
        state.suggest(&commands, &[]);
        assert!(state.menu_visible());
        assert_eq!(
            state.accept_menu_enter(&["/rename"]),
            Some(MenuEnter::Completed)
        );
        assert_eq!(state.buffer.text(), "Please /deploy ");
        // With a space already after the cursor, no second one is added.
        state.buffer.restore_document("Please /dep staging", 11);
        state.suggest(&commands, &[]);
        assert_eq!(
            state.accept_menu_enter(&["/rename"]),
            Some(MenuEnter::Completed)
        );
        assert_eq!(state.buffer.text(), "Please /deploy staging");
        // At the start a command is accepted and sent; one needing its argument is not.
        state.buffer.restore_document("/dep", 4);
        state.suggest(&commands, &[]);
        assert_eq!(
            state.accept_menu_enter(&["/rename"]),
            Some(MenuEnter::Submit)
        );
        assert_eq!(state.buffer.text(), "/deploy");
        state.buffer.restore_document("/ren", 4);
        state.suggest(&commands, &[]);
        assert_eq!(
            state.accept_menu_enter(&["/rename"]),
            Some(MenuEnter::Completed)
        );
        assert_eq!(state.buffer.text(), "/rename ");
    }

    #[test]
    fn status_row_preserves_ansi_and_truncates_to_width() {
        let row = "\x1b]8;;https://example.com\x07link\x1b]8;;\x07\x07 \
                   \x1b[1;34m中文测试row\x1b[0m extra";
        let rendered = status_row_fragments(row, 20);
        assert!(!plain(&rendered).contains('\n'));
        assert!(cwidth(&plain(&rendered)) <= 20);
        assert_eq!(plain(&rendered), "link 中文测试row ext");
        assert!(!plain(&rendered).contains('\x07'));
        // ANSI colours are preserved in the fragments.
        assert!(
            rendered
                .iter()
                .any(|(st, t)| st.contains("bold") && st.contains("fg:") && t == "中"),
            "{rendered:?}"
        );
        // Tabs expand to four, control characters go, only what follows the last \r shows.
        assert_eq!(plain(&status_row_fragments("a\tb\x01c", 20)), "a   bc");
        assert_eq!(plain(&status_row_fragments("old\rnew", 20)), "new");
        assert_eq!(status_row_fragments("anything", 0), Vec::new());
    }

    #[test]
    fn the_footer_keeps_the_cost_and_the_hint_before_the_bar() {
        let p = palette();
        let mut state = InputState::new();
        let at_70 = plain(&state.footer_fragments(
            70,
            "gpt-6.1-sol · high",
            Some(0.42),
            "≈$1.23",
            &p,
            false,
        ));
        assert!(at_70.contains("? for shortcuts"), "{at_70}");
        assert!(at_70.contains("≈$1.23"), "{at_70}");
        assert!(at_70.contains("42% context"), "{at_70}");
        assert!(!at_70.contains('━'), "{at_70}");
        // wide enough: the bar is there, and the row is exactly the width
        let wide =
            state.footer_fragments(120, "gpt-6.1-sol · high", Some(0.42), "≈$1.23", &p, false);
        assert_eq!(cwidth(&plain(&wide)), 120);
        assert!(plain(&wide).contains("context "));
        assert!(state.bar_origin.1 > BAR_MIN);
        // a flash is never given up, however narrow
        state.flash_text = "Copied 5 characters".to_string();
        state.flash_until = now_secs() + 60.0;
        let narrow = plain(&state.footer_fragments(
            30,
            "gpt-6.1-sol · high",
            Some(0.42),
            "≈$1.23",
            &p,
            false,
        ));
        assert!(narrow.contains("Copied 5 characters"), "{narrow}");
        // shell mode has one mark: the ! itself
        state.buffer.restore_document("!ls", 3);
        assert!(state.shell_mode());
        assert!(state.input_prefix(0, 0).is_empty());
        let shown = shell_mark("!ls", &vec![("".into(), "!ls".into())], 0);
        assert_eq!(plain(&shown), "! ls");
        assert_eq!(shell_source_to_display("!ls", 3), 4);
        assert_eq!(shell_display_to_source("!ls", 4), 3);
        assert_eq!(
            plain(&shell_mark("!!ls", &vec![("".into(), "!!ls".into())], 0)),
            "!! ls"
        );
    }

    #[test]
    fn help_pages_and_hints() {
        let mut state = InputState::new();
        let help = plain(&state.help_fragments(200, 40, false));
        assert!(help.contains("commands") && help.contains("ctrl+d"));
        assert!(!help.contains("more · esc close"));
        state.help_page = 99;
        let paged = plain(&state.help_fragments(40, 7, false));
        assert!(paged.contains("more · esc close"), "{paged}");
        assert!(state.help_page < 99); // clamped to the last page
        assert_eq!(plain(&state.hints(false, false, false)), "? for shortcuts");
        assert_eq!(
            plain(&state.hints(true, false, false)),
            "enter queues a message"
        );
        assert!(plain(&state.hints(false, true, false)).contains("-- NORMAL --"));
        state.buffer.restore_document("!ls", 3);
        assert!(plain(&state.hints(false, false, false)).contains("! shell"));
        state.finding = Some("typing".to_string());
        state.found = (3, 3);
        state.find.restore_document("needle", 6);
        assert!(plain(&state.hints(false, false, true)).contains("3 of 3"));
    }

    #[test]
    fn ctrl_f_searches_through_the_state() {
        let mut log = ScreenLog::new();
        for i in 0..30 {
            log.write(&format!(
                "row {i}{}\n",
                if [3, 12, 25].contains(&i) {
                    " needle"
                } else {
                    ""
                }
            ));
        }
        log.view(10);
        let mut state = InputState::new();
        assert!(!state.start_find(false));
        assert!(state.start_find(true));
        state.find.restore_document("needle", 6);
        state.find_changed(&mut log);
        assert_eq!(state.found, (3, 3));
        let p = palette();
        assert!(plain(&state.footer_fragments(80, "m", None, "", &p, false)).contains("3 of 3"));
        state.step_find(&mut log, -1);
        assert_eq!(state.found, (2, 3));
        state.end_find();
        log.end_search();
        assert!(state.finding.is_none() && log.query.is_empty());
    }

    #[test]
    fn clear_and_give_back_keep_placeholders() {
        let mut state = InputState::new();
        state.buffer.restore_document("[Image #1] draft", 16);
        assert_eq!(state.placeholder_span(false), None);
        state.buffer.set_cursor(10);
        assert_eq!(state.placeholder_span(true), Some((0, 10)));
        assert_eq!(state.clear_input_text(), "[Image #1] draft");
        assert_eq!(state.buffer.text(), "");
        assert_eq!(state.flash_text, "Cleared · ↑ brings it back");
        state
            .buffer
            .restore_document("[Pasted text #2 +40 lines]", 26);
        state.give_back("[Pasted text #1 +30 lines]");
        assert_eq!(
            state.buffer.text(),
            "[Pasted text #1 +30 lines]\n\n[Pasted text #2 +40 lines]"
        );
        assert_eq!(state.buffer.cursor(), 26);
    }
}
