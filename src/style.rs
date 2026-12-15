//! Colours for the terminal, shared by the scrollback and the input area.
//!
//! Parity port of `src/freehand/style.py` (microsoft/FreeHand main a5e3ebe). Two palettes: dark
//! (the default) and light. `"theme": "light"` in the config (or /theme) picks one; without a
//! setting the terminal is asked for its background colour (OSC 11), and COLORFGBG is the fallback.
//!
//! The roles follow the logo (logo/script-f-sunset), sparingly: its sunset spectrum is drawn once,
//! on the f in the welcome; what a person acts on, the context bar and the working dot are violet;
//! the shell's `$` and `!` are pink; green, red and amber mean ok, error and warning and nothing
//! else. The rest is ink on paper, in greys.
//!
//! Where Python builds a rich `Theme`, a prompt_toolkit `Style` and a pygments syntax theme, this
//! module answers with ratatui styles by role name ([`role_style`], merging the rich and
//! prompt_toolkit tables), by pygments token name ([`syntax_style`]) and by prompt_toolkit
//! fragment style string ([`frag_style`]). Python's monkey-patched rich word splitter is
//! [`cjk_words`]: every CJK character is a word of its own, with closing punctuation kept on its
//! character and opening punctuation on the next one, so a line never starts with a closing mark
//! or ends with an opening one.

use std::sync::Mutex;
use std::time::Duration;

use ratatui::style::{Color, Modifier, Style};

use crate::meter::Palette;

/// The theme settings /theme accepts: follow the terminal, or a named palette.
pub const THEMES: [&str; 3] = ["auto", "dark", "light"];

fn build(roles: &[(&str, &str)], stops: &str) -> Palette {
    // A palette with the logo's ribbon in it as s1..s8, from its left tip to its right one
    // (meter.spectrum).
    let mut p = Palette::new();
    for (role, colour) in roles {
        p.insert(role.to_string(), colour.to_string());
    }
    for (i, stop) in stops.split_whitespace().enumerate() {
        p.insert(format!("s{}", i + 1), stop.to_string());
    }
    p
}

/// `style.PALETTES[name]`; anything that is not "light" is the dark palette, the default.
pub fn palette(name: &str) -> Palette {
    if name == "light" {
        // On paper the stops are a little deeper, so that a thin stroke in the lightest of them
        // does not vanish.
        build(
            &[
                ("accent", "#6B3FF2"),
                ("text", "#0B0B0C"),
                ("dim", "#66666B"),
                ("rule", "#B4B4AE"),
                ("ok", "#1A7F37"),
                ("err", "#CF222E"),
                ("warn", "#8F5F00"),
                ("code", "#2A5FD1"),
                ("shell", "#D92A5E"),
                ("str", "#22723F"),
                ("num", "#8A5300"),
                ("add_bg", "#DCF3E0"),
                ("del_bg", "#FBE2E0"),
                ("add", "#1A7F37"),
                ("del", "#CF222E"),
                ("band", "#E9E9E4"),
            ],
            "#D49400 #E86A0C #EC3B3B #EC3A7C #C232BE #6B3FF2 #2F6BF0 #0FA3D6",
        )
    } else {
        build(
            &[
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
            ],
            "#FFC42E #FF8A2A #FF4A4A #FF4D8D #D43DD0 #7A4DFF #3A78FF #22C3F3",
        )
    }
}

/// Whether *name* is a named palette (Python's `name in style.PALETTES`), as opposed to "auto"
/// or anything else, which follows the terminal.
pub fn is_palette(name: &str) -> bool {
    matches!(name, "dark" | "light")
}

/// Decode an OSC 11 RGB reply, whether read at startup or through the interactive input parser:
/// "dark" or "light" by relative luminance. Accepts the reply with or without its OSC prefix and
/// BEL / ST terminator, and 1-4 hex digits per channel, exactly as the Python regex does.
pub fn background_theme(reply: &str) -> Option<String> {
    let body = reply.strip_prefix("\u{1b}]11;").unwrap_or(reply);
    let body = body
        .strip_suffix('\u{7}')
        .or_else(|| body.strip_suffix("\u{1b}\u{5c}"))
        .unwrap_or(body);
    let mut channels = body.strip_prefix("rgb:")?.split('/');
    let mut luminance = 0.0;
    for weight in [0.2126, 0.7152, 0.0722] {
        let part = channels.next()?;
        if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(part, 16).ok()? as f64;
        luminance += weight * value / (16f64.powi(part.len() as i32) - 1.0);
    }
    if channels.next().is_some() {
        return None;
    }
    Some(if luminance > 0.5 { "light" } else { "dark" }.to_string())
}

/// Ask the terminal for its background colour (OSC 11): "dark", "light", or None when it does not
/// answer within *timeout* (Python's default is 0.2s). Only when stdin and stdout are both
/// terminals; the terminal is put in cbreak mode for the question and restored afterwards,
/// whatever happens.
#[cfg(unix)]
pub fn ask_background(timeout: Duration) -> Option<String> {
    use std::io::Write;
    use std::time::Instant;

    // SAFETY: plain libc terminal calls on fds 0 and 1; `old` is restored on every path out.
    unsafe {
        if libc::isatty(0) == 0 || libc::isatty(1) == 0 {
            return None;
        }
        let mut old: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut old) != 0 {
            return None;
        }
        // tty.setcbreak: echo and canonical mode off, read returns as soon as a byte is there.
        // Python applies it with TCSAFLUSH and restores with TCSADRAIN; so does this.
        let mut cbreak = old;
        cbreak.c_lflag &= !(libc::ECHO | libc::ICANON);
        cbreak.c_cc[libc::VMIN] = 1;
        cbreak.c_cc[libc::VTIME] = 0;
        let mut reply: Vec<u8> = Vec::new();
        let mut answered = false;
        if libc::tcsetattr(0, libc::TCSAFLUSH, &cbreak) == 0 {
            let mut out = std::io::stdout().lock();
            if out.write_all(b"\x1b]11;?\x1b\\").is_ok() && out.flush().is_ok() {
                let deadline = Instant::now()
                    .checked_add(timeout)
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
                while Instant::now() < deadline
                    && !reply.ends_with(b"\x07")
                    && !reply.ends_with(b"\x1b\\")
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let wait_ms = remaining.as_micros().div_ceil(1000).min(i32::MAX as u128);
                    let mut pfd = libc::pollfd {
                        fd: 0,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ready = libc::poll(&mut pfd, 1, wait_ms as i32);
                    if ready == 0 {
                        break;
                    }
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    let mut buf = [0u8; 64];
                    let n = libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
                    if n > 0 {
                        reply.extend_from_slice(&buf[..n as usize]);
                        answered = true;
                    } else if n == 0 {
                        break; // EOF: Python would spin on select until the timeout; nothing more can arrive.
                    } else if std::io::Error::last_os_error().kind()
                        != std::io::ErrorKind::Interrupted
                    {
                        break;
                    }
                }
            }
        }
        libc::tcsetattr(0, libc::TCSADRAIN, &old);
        if !answered {
            return None;
        }
        // Python searches the reply for the first rgb:r/g/b (any number of hex digits) and hands
        // that match to background_theme, which rejects channels longer than 4 digits.
        let mut at = 0;
        while at + 4 <= reply.len() {
            if &reply[at..at + 4] == b"rgb:" {
                if let Some(end) = rgb_match_end(&reply[at..]) {
                    let found = std::str::from_utf8(&reply[at..at + end]).ok()?;
                    return background_theme(found);
                }
            }
            at += 1;
        }
        None
    }
}

/// The end of an `rgb:hex+/hex+/hex+` match at the start of *bytes*, if there is one.
#[cfg(unix)]
fn rgb_match_end(bytes: &[u8]) -> Option<usize> {
    let mut i = 4; // past "rgb:"
    for channel in 0..3 {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        if channel < 2 {
            if bytes.get(i) != Some(&b'/') {
                return None;
            }
            i += 1;
        }
    }
    Some(i)
}

/// Ask the terminal for its background colour (OSC 11). There is no termios off Unix, so this
/// never answers and detection falls back to COLORFGBG, then dark.
#[cfg(not(unix))]
pub fn ask_background(_timeout: Duration) -> Option<String> {
    None
}

// Python's `_asked`: empty until the terminal has been asked once, then the answer (or None).
// Here None is "not asked yet" and Some(answer) is the cached answer.
static ASKED: Mutex<Option<Option<String>>> = Mutex::new(None);

/// Record a theme the terminal reported through the interactive input stream (Python's
/// `style._asked[:] = [name]` in `terminal_appearance`), so [`detect`] answers with it instead
/// of asking again.
pub fn note_asked(name: &str) {
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    *asked = Some(Some(name.to_string()));
}

/// The palette for *setting*: dark or light as named, else ("auto", or none) by the terminal's
/// background — asked once and cached, then COLORFGBG (background 7 or 15 is light), then dark.
pub fn detect(setting: Option<&str>) -> String {
    if let Some(name) = setting {
        if is_palette(name) {
            return name.to_string();
        }
    }
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    if asked.is_none() {
        *asked = Some(ask_background(Duration::from_millis(200)));
    }
    if let Some(Some(name)) = asked.as_ref() {
        return name.clone();
    }
    drop(asked);
    let fgbg = std::env::var("COLORFGBG").unwrap_or_default();
    match fgbg.rsplit(';').next().unwrap_or("").trim().parse::<i64>() {
        Ok(7) | Ok(15) => "light".to_string(),
        _ => "dark".to_string(),
    }
}

// rich wraps at spaces, so a run of Chinese or Japanese text, which has none, is one "word": a
// sentence that does not fit the rest of a line moves to the next one whole and leaves the line
// half empty. Here every CJK character is a word of its own, with closing punctuation kept on its
// character and opening punctuation on the next one, so a line never starts with a closing mark
// or ends with an opening one. This is Python's `_WORD` regex and `_words` generator, as byte
// ranges (the regex match includes the whitespace before and after the word).
// Opening punctuation sticks to the character after it, closing punctuation to the one
// before it (style.py's _OPEN and _CLOSE, written as escapes: the glyphs are
// fullwidth brackets and quotes, CJK punctuation, ellipsis, dash, middle dot, percent).
const OPEN: &str =
    "\u{ff08}\u{300c}\u{300e}\u{3010}\u{300a}\u{3008}\u{3014}\u{ff3b}\u{ff5b}\u{201c}\u{2018}";
const CLOSE: &str = "\u{ff0c}\u{3002}\u{3001}\u{ff1b}\u{ff1a}\u{ff01}\u{ff1f}\u{ff09}\u{300d}\u{300f}\u{3011}\u{300b}\u{3009}\u{3015}\u{ff3d}\u{ff5d}\u{201d}\u{2019}\u{2026}\u{2014}\u{b7}\u{ff05}";

fn is_cjk(ch: char) -> bool {
    matches!(ch,
'\u{2e80}'..='\u{2fff}'
| '\u{3040}'..='\u{30ff}'
| '\u{3100}'..='\u{31ff}'
| '\u{3400}'..='\u{4dbf}'
| '\u{4e00}'..='\u{9fff}'
| '\u{ac00}'..='\u{d7af}'
| '\u{f900}'..='\u{faff}')
}

/// Python's regex `\s` on str: the ASCII whitespace and control separators, plus the Unicode
/// space characters.
fn is_space(ch: char) -> bool {
    matches!(ch,
'\u{9}'..='\u{d}'
| '\u{1c}'..='\u{1f}'
| ' '
| '\u{85}'
| '\u{a0}'
| '\u{1680}'
| '\u{2000}'..='\u{200a}'
| '\u{2028}'
| '\u{2029}'
| '\u{202f}'
| '\u{205f}'
| '\u{3000}')
}

/// Split *text* into words the way rich's wrapper is patched to in style.py: byte ranges, each
/// covering any whitespace before and after the word. A run of nothing but whitespace is not a
/// word, so it yields nothing (it is swallowed by the previous word's trailing whitespace, or
/// dropped at the start of a line).
pub fn cjk_words(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let at = |i: usize| chars.get(i).map(|&(_, ch)| ch);
    let byte = |i: usize| chars.get(i).map_or(text.len(), |&(b, _)| b);
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        while at(i).is_some_and(is_space) {
            i += 1;
        }
        if i >= chars.len() {
            break; // only whitespace left: the regex cannot match
        }
        // First alternative: opening punctuation, one CJK character, closing punctuation.
        let mut j = i;
        while at(j).is_some_and(|ch| OPEN.contains(ch)) {
            j += 1;
        }
        if at(j).is_some_and(is_cjk) {
            i = j + 1;
            while at(i).is_some_and(|ch| CLOSE.contains(ch)) {
                i += 1;
            }
        } else if at(i).is_some_and(|ch| OPEN.contains(ch) || CLOSE.contains(ch)) {
            // Second: a run of opening/closing punctuation with no CJK character to hold onto.
            while at(i).is_some_and(|ch| OPEN.contains(ch) || CLOSE.contains(ch)) {
                i += 1;
            }
        } else {
            // Third: a run of anything else (a Latin word, digits, ASCII punctuation), with any
            // closing punctuation kept on it.
            while at(i).is_some_and(|ch| {
                !is_space(ch) && !is_cjk(ch) && !OPEN.contains(ch) && !CLOSE.contains(ch)
            }) {
                i += 1;
            }
            while at(i).is_some_and(|ch| CLOSE.contains(ch)) {
                i += 1;
            }
        }
        while at(i).is_some_and(is_space) {
            i += 1;
        }
        words.push((byte(start), byte(i)));
    }
    words
}

/// A palette colour (`#rrggbb`) as a ratatui colour; anything malformed is the terminal default.
pub fn hex_color(hex: &str) -> Color {
    let digits = hex.strip_prefix('#').unwrap_or("");
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Color::Reset;
    }
    let channel = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
    Color::Rgb(channel(0), channel(2), channel(4))
}

fn fg(p: &Palette, role: &str) -> Style {
    Style::default().fg(hex_color(p.get(role).map_or("", String::as_str)))
}

fn bg(p: &Palette, role: &str) -> Style {
    Style::default().bg(hex_color(p.get(role).map_or("", String::as_str)))
}

fn fg_on_bg(p: &Palette, fore: &str, back: &str) -> Style {
    fg(p, fore).bg(hex_color(p.get(back).map_or("", String::as_str)))
}

/// The style for a role name: rich's theme and prompt_toolkit's style table merged (they agree
/// where they overlap), plus the palette's own colour roles — `text`, `str`, `num`, `add`, `del`
/// and the spectrum `s1`..`s8` as foregrounds, `add_bg`/`del_bg`/`band` as backgrounds. An
/// unknown role is the default style.
pub fn role_style(p: &Palette, role: &str) -> Style {
    match role {
        // rich_theme and pt_style, role by role.
        "accent" | "diff.hunk" | "key" | "suggest.mark" | "suggest.desc.selected" => {
            fg(p, "accent")
        }
        "dim" | "prompt" | "placeholder" | "suggest.desc" | "markdown.link_url" => fg(p, "dim"),
        "rule" | "markdown.hr" | "markdown.table.border" => fg(p, "rule"),
        "ok" => fg(p, "ok"),
        "err" => fg(p, "err"),
        "warn" | "flash" => fg(p, "warn"),
        "shell" | "rule.shell" => fg(p, "shell"),
        "code" | "markdown.code" => fg(p, "code"),
        "accent.bold" | "suggest.selected" => fg(p, "accent").add_modifier(Modifier::BOLD),
        "shell.bold" | "prompt.shell" => fg(p, "shell").add_modifier(Modifier::BOLD),
        "band" => bg(p, "band"),
        "title"
        | "bold"
        | "diff.file"
        | "markdown.h2"
        | "markdown.h3"
        | "markdown.h4"
        | "markdown.h5"
        | "markdown.h6"
        | "markdown.table.header" => Style::default().add_modifier(Modifier::BOLD),
        "diff.add" => bg(p, "add_bg"),
        "diff.del" => bg(p, "del_bg"),
        "diff.add.sign" => fg_on_bg(p, "add", "add_bg"),
        "diff.del.sign" => fg_on_bg(p, "del", "del_bg"),
        "markdown.h1" => {
            Style::default().add_modifier(Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED)
        }
        "markdown.link" => fg(p, "accent").add_modifier(Modifier::UNDERLINED),
        "markdown.block_quote" => fg(p, "dim").add_modifier(Modifier::ITALIC),
        // Ctrl-F's matches: every one underlined on a band, the one moved to in the accent.
        "search" => fg_on_bg(p, "warn", "band").add_modifier(Modifier::UNDERLINED),
        "search.current" => fg_on_bg(p, "band", "accent").add_modifier(Modifier::BOLD),
        // "none" / "" in the originals, and the plain attributes rich also knows.
        "markdown.code_block" | "markdown.item.bullet" | "markdown.item.number" | "suggest" => {
            Style::default()
        }
        "italic" => Style::default().add_modifier(Modifier::ITALIC),
        "underline" => Style::default().add_modifier(Modifier::UNDERLINED),
        "reverse" => Style::default().add_modifier(Modifier::REVERSED),
        // The palette's own roles by name (text, str, num, add, del, s1..s8, the *_bg grounds).
        _ if p.contains_key(role) => {
            if role.ends_with("_bg") {
                bg(p, role)
            } else {
                fg(p, role)
            }
        }
        _ => Style::default(),
    }
}

/// Code blocks in the palette's own few colours, so they read the same on a dark and on a light
/// terminal (a ready-made theme such as monokai is drawn for one background and is unreadable on
/// the other). *token* is a pygments token name ("Keyword", "Name.Function", "String",...);
/// like pygments, a token with no entry of its own takes its parent's style, and the root
/// ("Token", "Name", "Operator", anything unknown) is the default style.
pub fn syntax_style(p: &Palette, token: &str) -> Style {
    // Longest first, so Keyword.Constant wins over Keyword and Name.Builtin.Pseudo is found
    // before any shorter parent could claim it.
    let table: [(&str, Style); 20] = [
        (
            "Name.Builtin.Pseudo",
            Style::default().add_modifier(Modifier::ITALIC),
        ),
        ("Generic.Subheading", fg(p, "accent")),
        ("Generic.Inserted", fg(p, "add")),
        ("Generic.Deleted", fg(p, "del")),
        (
            "Generic.Heading",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        ("Keyword.Constant", fg(p, "num")),
        ("Name.Decorator", fg(p, "code")),
        ("Name.Attribute", fg(p, "code")),
        ("Name.Function", fg(p, "code")),
        ("Generic.Prompt", fg(p, "shell")),
        (
            "Generic.Strong",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        ("Operator.Word", fg(p, "accent")),
        (
            "Generic.Emph",
            Style::default().add_modifier(Modifier::ITALIC),
        ),
        ("Name.Class", fg(p, "code")),
        ("Name.Tag", fg(p, "accent")),
        ("Comment", fg(p, "dim").add_modifier(Modifier::ITALIC)),
        ("Keyword", fg(p, "accent")),
        ("String", fg(p, "str")),
        ("Number", fg(p, "num")),
        ("Error", fg(p, "err")),
    ];
    for (name, style) in table {
        if token == name
            || token
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('.'))
        {
            return style;
        }
    }
    Style::default()
}

/// Whether *token* names a role [`role_style`] knows, for bare role words in fragment strings.
fn is_role(p: &Palette, token: &str) -> bool {
    p.contains_key(token)
        || matches!(
            token,
            "accent.bold"
                | "shell.bold"
                | "rule.shell"
                | "prompt"
                | "prompt.shell"
                | "placeholder"
                | "suggest"
                | "suggest.selected"
                | "suggest.desc"
                | "suggest.desc.selected"
                | "suggest.mark"
                | "title"
                | "flash"
                | "key"
                | "search"
                | "search.current"
                | "diff.add"
                | "diff.del"
                | "diff.add.sign"
                | "diff.del.sign"
                | "diff.hunk"
                | "diff.file"
        )
        || token.starts_with("markdown.")
}

/// A named ANSI colour as prompt_toolkit spells it ("ansired", "red", "default"), if it is one.
fn named_color(name: &str) -> Option<Color> {
    Some(match name.strip_prefix("ansi").unwrap_or(name) {
        "default" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "gray" | "grey" | "darkgray" | "darkgrey" | "brightblack" => Color::DarkGray,
        "lightred" | "brightred" => Color::LightRed,
        "lightgreen" | "brightgreen" => Color::LightGreen,
        "lightyellow" | "brightyellow" => Color::LightYellow,
        "lightblue" | "brightblue" => Color::LightBlue,
        "lightmagenta" | "brightmagenta" => Color::LightMagenta,
        "lightcyan" | "brightcyan" => Color::LightCyan,
        "lightwhite" | "brightwhite" => Color::White,
        _ => return None,
    })
}

fn apply(base: &mut Style, patch: Style) {
    if patch.fg.is_some() {
        base.fg = patch.fg;
    }
    if patch.bg.is_some() {
        base.bg = patch.bg;
    }
    if patch.underline_color.is_some() {
        base.underline_color = patch.underline_color;
    }
    base.add_modifier |= patch.add_modifier;
    base.sub_modifier |= patch.sub_modifier;
}

/// A prompt_toolkit fragment style string: `class:dim`, `fg:#rrggbb`, `fg:#rrggbb bold`,
/// `bg:#rrggbb #rrggbb underline`, `class:search.current`, the empty string, and concatenations
/// of those (highlighting appends ` reverse` or ` class:search` to a fragment's style). Words
/// apply left to right: a later colour replaces an earlier one, attributes accumulate, and the
/// `no...` forms remove an attribute again. A bare role name (`accent`, `s3`) is that role, as
/// in rich style strings; bare `dim` is the dim attribute, as in prompt_toolkit — the dim
/// colour is `class:dim`. Unknown words are ignored.
pub fn frag_style(p: &Palette, frag: &str) -> Style {
    let mut style = Style::default();
    for word in frag.split_whitespace() {
        if let Some(role) = word.strip_prefix("class:") {
            apply(&mut style, role_style(p, role));
        } else if let Some(colour) = word.strip_prefix("fg:") {
            style.fg = Some(named_color(colour).unwrap_or_else(|| hex_color(colour)));
        } else if let Some(colour) = word.strip_prefix("bg:") {
            style.bg = Some(named_color(colour).unwrap_or_else(|| hex_color(colour)));
        } else if word.starts_with('#') {
            style.fg = Some(hex_color(word));
        } else {
            match word {
                "bold" => style.add_modifier |= Modifier::BOLD,
                "italic" => style.add_modifier |= Modifier::ITALIC,
                "underline" => style.add_modifier |= Modifier::UNDERLINED,
                "reverse" => style.add_modifier |= Modifier::REVERSED,
                "dim" => style.add_modifier |= Modifier::DIM,
                "strike" | "strikethrough" => style.add_modifier |= Modifier::CROSSED_OUT,
                "blink" => style.add_modifier |= Modifier::SLOW_BLINK,
                "hidden" => style.add_modifier |= Modifier::HIDDEN,
                "nobold" => style.add_modifier.remove(Modifier::BOLD),
                "noitalic" => style.add_modifier.remove(Modifier::ITALIC),
                "nounderline" => style.add_modifier.remove(Modifier::UNDERLINED),
                "noreverse" => style.add_modifier.remove(Modifier::REVERSED),
                "nodim" => style.add_modifier.remove(Modifier::DIM),
                "nostrike" => style.add_modifier.remove(Modifier::CROSSED_OUT),
                _ if is_role(p, word) => apply(&mut style, role_style(p, word)),
                _ => {}
            }
        }
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(hex: &str) -> Color {
        hex_color(hex)
    }

    #[test]
    fn background_replies() {
        // tests/test_terminal_theme.py::test_background_replies, plus the luminance boundary.
        for (reply, expected) in [
            ("rgb:0/0/0", Some("dark")),
            ("rgb:f/f/f", Some("light")),
            ("rgb:00/00/00", Some("dark")),
            ("rgb:ff/ff/ff", Some("light")),
            ("rgb:0000/0000/0000", Some("dark")),
            ("rgb:FFFF/FFFF/FFFF", Some("light")),
            ("\u{1b}]11;rgb:ffff/ffff/ffff\u{7}", Some("light")),
            ("\u{1b}]11;rgb:0000/0000/0000\u{1b}\u{5c}", Some("dark")),
            ("rgb:/0/0", None),
            ("rgb:gg/ff/ff", None),
            ("rgb:fffff/0/0", None),
            ("not a color", None),
            ("rgb:7/7/7", Some("dark")),
            ("rgb:8/8/8", Some("light")),
            ("rgb:0/f/0", Some("light")), // green carries the luminance
            ("rgb:f/0/0", Some("dark")),
            ("rgb:0/0/f", Some("dark")),
            ("\u{1b}]11;rgb:f/f/f", Some("light")), // prefix without terminator
            ("rgb:f/f/f\u{7}", Some("light")),      // terminator without prefix
            ("rgb:f/f", None),
            ("rgb:f/f/f/f", None),
            ("", None),
        ] {
            assert_eq!(background_theme(reply).as_deref(), expected, "{reply:?}");
        }
    }

    #[test]
    fn palettes_are_complete() {
        assert_eq!(THEMES, ["auto", "dark", "light"]);
        for name in ["dark", "light"] {
            let p = palette(name);
            assert!(is_palette(name));
            for role in [
                "accent", "text", "dim", "rule", "ok", "err", "warn", "code", "shell", "str",
                "num", "add_bg", "del_bg", "add", "del", "band", "s1", "s2", "s3", "s4", "s5",
                "s6", "s7", "s8",
            ] {
                assert!(p.contains_key(role), "{name} lacks {role}");
                assert_ne!(hex_color(&p[role]), Color::Reset, "{name} {role}");
            }
            assert_eq!(p.len(), 24);
        }
        assert_eq!(palette("dark")["accent"], "#A48BFF");
        assert_eq!(palette("dark")["s1"], "#FFC42E");
        assert_eq!(palette("dark")["s8"], "#22C3F3");
        assert_eq!(palette("light")["accent"], "#6B3FF2");
        assert_eq!(palette("light")["band"], "#E9E9E4");
        assert_eq!(palette("light")["s8"], "#0FA3D6");
        // Anything unnamed is dark, and "auto" is not a palette.
        assert_eq!(palette("auto"), palette("dark"));
        assert_eq!(palette("bogus"), palette("dark"));
        assert!(!is_palette("auto"));
        assert!(!is_palette(""));
    }

    #[test]
    fn a_named_setting_is_used_as_is() {
        assert_eq!(detect(Some("dark")), "dark");
        assert_eq!(detect(Some("light")), "light");
    }

    #[test]
    fn cjk_characters_are_words_of_their_own() {
        fn words(text: &str) -> Vec<&str> {
            cjk_words(text)
                .into_iter()
                .map(|(a, b)| &text[a..b])
                .collect()
        }
        assert_eq!(words("hello world"), ["hello ", "world"]);
        assert_eq!(words("你好世界"), ["你", "好", "世", "界"]);
        assert_eq!(words("你好，世界"), ["你", "好，", "世", "界"]);
        assert_eq!(words("（你好）"), ["（你", "好）"]);
        assert_eq!(words("「你好」！"), ["「你", "好」！"]);
        assert_eq!(words("hello世界test"), ["hello", "世", "界", "test"]);
        assert_eq!(words("日本語テスト"), ["日", "本", "語", "テ", "ス", "ト"]);
        assert_eq!(words("한국어"), ["한", "국", "어"]);
        // Whitespace rides with the word before it, and before the first word.
        assert_eq!(words(" abc def "), [" abc ", "def "]);
        assert_eq!(words("你 好"), ["你 ", "好"]);
        assert_eq!(words(" "), Vec::<&str>::new());
        assert_eq!(words(""), Vec::<&str>::new());
        // Opening punctuation with no CJK character after it stands alone; closing punctuation
        // stays on a Latin word.
        assert_eq!(words("（abc"), ["（", "abc"]);
        assert_eq!(words("a（b"), ["a", "（", "b"]);
        assert_eq!(words("abc。def"), ["abc。", "def"]);
        assert_eq!(words("你好！？好"), ["你", "好！？", "好"]);
        assert_eq!(words("（（你））"), ["（（你））"]);
        // Byte ranges, not character ranges.
        assert_eq!(cjk_words("a你b"), [(0, 1), (1, 4), (4, 5)]);
    }

    #[test]
    fn hex_colours() {
        assert_eq!(hex_color("#A48BFF"), Color::Rgb(0xA4, 0x8B, 0xFF));
        assert_eq!(hex_color("#a48bff"), Color::Rgb(0xA4, 0x8B, 0xFF));
        for bad in ["", "A48BFF", "#A48BF", "#A48BFFF", "#gggggg", "#12345g"] {
            assert_eq!(hex_color(bad), Color::Reset, "{bad}");
        }
    }

    #[test]
    fn roles_from_both_tables() {
        let p = palette("dark");
        let fg = |role: &str| role_style(&p, role).fg;
        assert_eq!(fg("accent"), Some(rgb("#A48BFF")));
        assert_eq!(fg("dim"), Some(rgb("#9C9CA1")));
        assert_eq!(fg("text"), Some(rgb("#F5F5F2")));
        assert_eq!(fg("str"), Some(rgb("#9AD9AE")));
        assert_eq!(fg("num"), Some(rgb("#EDC27A")));
        assert_eq!(fg("add"), Some(rgb("#7EE2A8")));
        assert_eq!(fg("del"), Some(rgb("#FFA8B4")));
        assert_eq!(fg("s1"), Some(rgb("#FFC42E")));
        assert_eq!(fg("s8"), Some(rgb("#22C3F3")));
        assert_eq!(fg("prompt"), fg("dim"));
        assert_eq!(fg("placeholder"), fg("dim"));
        assert_eq!(fg("flash"), fg("warn"));
        assert_eq!(fg("key"), fg("accent"));
        assert_eq!(fg("rule.shell"), fg("shell"));
        assert_eq!(fg("diff.hunk"), fg("accent"));
        assert_eq!(fg("markdown.code"), fg("code"));
        assert_eq!(fg("markdown.link_url"), fg("dim"));
        assert_eq!(fg("suggest.desc"), fg("dim"));
        assert_eq!(fg("suggest.mark"), fg("accent"));

        let bold_accent = role_style(&p, "accent.bold");
        assert_eq!(bold_accent.fg, fg("accent"));
        assert!(bold_accent.add_modifier.contains(Modifier::BOLD));
        assert_eq!(role_style(&p, "suggest.selected"), bold_accent);
        assert!(role_style(&p, "shell.bold")
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(role_style(&p, "prompt.shell"), role_style(&p, "shell.bold"));

        // Grounds: band and the diff backgrounds carry no foreground of their own.
        let band = role_style(&p, "band");
        assert_eq!(band.bg, Some(rgb("#26262B")));
        assert_eq!(band.fg, None);
        assert_eq!(role_style(&p, "add_bg").bg, Some(rgb("#14361F")));
        assert_eq!(role_style(&p, "diff.add").bg, Some(rgb("#14361F")));
        assert_eq!(role_style(&p, "diff.del").bg, Some(rgb("#451A20")));
        let sign = role_style(&p, "diff.add.sign");
        assert_eq!(sign.fg, Some(rgb("#7EE2A8")));
        assert_eq!(sign.bg, Some(rgb("#14361F")));
        let del_sign = role_style(&p, "diff.del.sign");
        assert_eq!(del_sign.fg, Some(rgb("#FFA8B4")));
        assert_eq!(del_sign.bg, Some(rgb("#451A20")));

        let title = role_style(&p, "title");
        assert_eq!(title.fg, None);
        assert!(title.add_modifier.contains(Modifier::BOLD));
        assert_eq!(role_style(&p, "diff.file"), title);
        assert_eq!(role_style(&p, "markdown.h3"), title);
        let h1 = role_style(&p, "markdown.h1");
        assert!(h1
            .add_modifier
            .contains(Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED));
        let link = role_style(&p, "markdown.link");
        assert_eq!(link.fg, fg("accent"));
        assert!(link.add_modifier.contains(Modifier::UNDERLINED));
        assert!(role_style(&p, "markdown.block_quote")
            .add_modifier
            .contains(Modifier::ITALIC));

        let search = role_style(&p, "search");
        assert_eq!(search.bg, Some(rgb("#26262B")));
        assert_eq!(search.fg, fg("warn"));
        assert!(search.add_modifier.contains(Modifier::UNDERLINED));
        let current = role_style(&p, "search.current");
        assert_eq!(current.bg, fg("accent"));
        assert_eq!(current.fg, Some(rgb("#26262B")));
        assert!(current.add_modifier.contains(Modifier::BOLD));

        for plain in [
            "suggest",
            "markdown.code_block",
            "markdown.item.bullet",
            "bogus",
            "",
        ] {
            assert_eq!(role_style(&p, plain), Style::default(), "{plain}");
        }
        // The light palette answers the same roles in its own colours.
        assert_eq!(
            role_style(&palette("light"), "dim").fg,
            Some(rgb("#66666B"))
        );
    }

    #[test]
    fn syntax_tokens_take_their_parents_style() {
        let p = palette("dark");
        let fg = |token: &str| syntax_style(&p, token).fg;
        assert_eq!(fg("Keyword"), Some(rgb("#A48BFF")));
        assert_eq!(fg("Keyword.Declaration"), fg("Keyword"));
        assert_eq!(fg("Keyword.Constant"), Some(rgb("#EDC27A")));
        assert_eq!(fg("Operator.Word"), fg("Keyword"));
        assert_eq!(syntax_style(&p, "Operator"), Style::default());
        assert_eq!(fg("Name.Function"), Some(rgb("#8FB6FF")));
        assert_eq!(fg("Name.Function.Magic"), fg("Name.Function"));
        assert_eq!(fg("Name.Class"), fg("Name.Function"));
        assert_eq!(fg("Name.Decorator"), fg("Name.Function"));
        assert_eq!(fg("Name.Attribute"), fg("Name.Function"));
        assert_eq!(fg("Name.Tag"), fg("Keyword"));
        assert_eq!(syntax_style(&p, "Name"), Style::default());
        assert_eq!(syntax_style(&p, "Name.Builtin"), Style::default());
        assert_eq!(syntax_style(&p, "Name.Functional"), Style::default());
        let pseudo = syntax_style(&p, "Name.Builtin.Pseudo");
        assert_eq!(pseudo.fg, None);
        assert!(pseudo.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(fg("String"), Some(rgb("#9AD9AE")));
        assert_eq!(fg("String.Doc"), fg("String"));
        assert_eq!(fg("Number.Integer"), Some(rgb("#EDC27A")));
        let comment = syntax_style(&p, "Comment.Preproc");
        assert_eq!(comment.fg, Some(rgb("#9C9CA1")));
        assert!(comment.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(fg("Error"), Some(rgb("#FF6B6B")));
        assert_eq!(fg("Generic.Inserted"), Some(rgb("#7EE2A8")));
        assert_eq!(fg("Generic.Deleted"), Some(rgb("#FFA8B4")));
        assert!(syntax_style(&p, "Generic.Heading")
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(fg("Generic.Subheading"), fg("Keyword"));
        assert!(syntax_style(&p, "Generic.Emph")
            .add_modifier
            .contains(Modifier::ITALIC));
        assert!(syntax_style(&p, "Generic.Strong")
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(fg("Generic.Prompt"), Some(rgb("#FF4D8D")));
        for plain in [
            "Token",
            "Token.Text",
            "Generic",
            "Generic.Error",
            "bogus",
            "",
        ] {
            assert_eq!(syntax_style(&p, plain), Style::default(), "{plain}");
        }
    }

    #[test]
    fn fragment_style_strings() {
        let p = palette("dark");
        assert_eq!(frag_style(&p, ""), Style::default());
        assert_eq!(frag_style(&p, "class:dim"), role_style(&p, "dim"));
        assert_eq!(
            frag_style(&p, "class:search.current"),
            role_style(&p, "search.current")
        );
        assert_eq!(
            frag_style(&p, "fg:#112233").fg,
            Some(Color::Rgb(0x11, 0x22, 0x33))
        );
        let bold = frag_style(&p, "fg:#112233 bold");
        assert_eq!(bold.fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
        assert!(bold.add_modifier.contains(Modifier::BOLD));
        let search = frag_style(&p, "bg:#26262B #F2B84B underline");
        assert_eq!(search.bg, Some(rgb("#26262B")));
        assert_eq!(search.fg, Some(rgb("#F2B84B")));
        assert!(search.add_modifier.contains(Modifier::UNDERLINED));
        // Highlighting appends to a fragment's style.
        let reversed = frag_style(&p, "class:dim reverse");
        assert_eq!(reversed.fg, role_style(&p, "dim").fg);
        assert!(reversed.add_modifier.contains(Modifier::REVERSED));
        let matched = frag_style(&p, "fg:#112233 class:search");
        assert_eq!(matched.bg, Some(rgb("#26262B")));
        assert_eq!(matched.fg, role_style(&p, "warn").fg); // the later class wins
        let recoloured = frag_style(&p, "class:search fg:#112233");
        assert_eq!(recoloured.fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
        assert_eq!(recoloured.bg, Some(rgb("#26262B")));
        assert!(recoloured.add_modifier.contains(Modifier::UNDERLINED));
        // Attributes, and taking them away again.
        let dim = frag_style(&p, "dim");
        assert_eq!(dim.fg, None);
        assert!(dim.add_modifier.contains(Modifier::DIM));
        assert!(frag_style(&p, "italic underline")
            .add_modifier
            .contains(Modifier::ITALIC | Modifier::UNDERLINED));
        assert!(!frag_style(&p, "bold nobold")
            .add_modifier
            .contains(Modifier::BOLD));
        // Bare role names, as rich writes them; unknown words are ignored.
        assert_eq!(frag_style(&p, "accent"), role_style(&p, "accent"));
        assert_eq!(
            frag_style(&p, "accent italic").fg,
            role_style(&p, "accent").fg
        );
        assert_eq!(frag_style(&p, "s3").fg, Some(rgb("#FF4A4A")));
        assert_eq!(frag_style(&p, "nonsense"), Style::default());
        assert_eq!(frag_style(&p, "fg:bad").fg, Some(Color::Reset));
        assert_eq!(frag_style(&p, "bg:default").bg, Some(Color::Reset));
    }
}
