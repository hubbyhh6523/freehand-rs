//! The terminal itself: raw mode and the alternate screen (crossterm), and the byte stream
//! from the keyboard parsed into keys, pastes and mouse events.
//!
//! prompt_toolkit read stdin itself in the original, which is how terminal_theme's reports
//! (OSC 11, mode 2031) could be kept out of the key bindings. crossterm's event reader owns
//! stdin the same way and cannot be intercepted, so the input side is parsed here from the
//! raw bytes — after `terminal_theme::ColorParser` has taken the reports out — and crossterm
//! is used for raw mode and, through ratatui, for drawing. The key meanings are
//! prompt_toolkit's vt100 ones: Enter is `\r`, Ctrl-J is `\n` (and what Shift/Ctrl/Alt-Enter
//! send as CSI u or modifyOtherKeys), Backspace is DEL or Ctrl-H, Esc followed at once by a
//! key is Alt+that key and a lone Esc acts after a short wait (the original's 0.1 s), and a
//! bracketed paste arrives whole.

use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::style::Style as RStyle;
use ratatui::text::{Line, Span as RSpan};

use crate::brand;
use crate::meter::Palette;
use crate::style;
use crate::tui::Fragments;

/// One thing the terminal said.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Key(KeyEvent),
    Paste(String),
    Mouse(MouseEvent),
    /// stdin closed (the terminal went away).
    Eof,
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Input {
    Input::Key(KeyEvent::new(code, modifiers))
}

fn plain(code: KeyCode) -> Input {
    key(code, KeyModifiers::NONE)
}

/// The keyboard byte parser. Feed it what ColorParser let through; a trailing partial
/// sequence (a lone Esc, half a CSI, half a UTF-8 character, an unfinished paste) is held
/// for the next feed, and `flush_expired` releases a lone Esc once it has waited long
/// enough that no Alt key is coming.
#[derive(Default)]
pub struct KeyParser {
    pending: Vec<u8>,
    esc_since: Option<Instant>,
    paste: Option<Vec<u8>>,
}

impl KeyParser {
    pub fn new() -> Self {
        KeyParser::default()
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Input> {
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            if self.paste.is_some() {
                if !self.feed_paste(&mut out) {
                    break;
                }
                continue;
            }
            match self.step(&mut out) {
                Step::Progress => continue,
                Step::NeedMore => break,
            }
        }
        if self.pending == [0x1b] {
            if self.esc_since.is_none() {
                self.esc_since = Some(Instant::now());
            }
        } else {
            self.esc_since = None;
        }
        out
    }

    /// A lone Esc that has waited *timeout* is the Esc key (prompt_toolkit's ttimeoutlen).
    pub fn flush_expired(&mut self, timeout: Duration) -> Vec<Input> {
        if self.pending == [0x1b]
            && self
                .esc_since
                .is_some_and(|since| since.elapsed() >= timeout)
        {
            self.pending.clear();
            self.esc_since = None;
            return vec![plain(KeyCode::Esc)];
        }
        Vec::new()
    }

    /// Whether a lone Esc is being held (the event loop then ticks faster).
    pub fn esc_pending(&self) -> bool {
        self.pending == [0x1b]
    }

    fn feed_paste(&mut self, out: &mut Vec<Input>) -> bool {
        const END: &[u8] = b"\x1b[201~";
        let buf = self.paste.as_mut().expect("paste");
        buf.extend_from_slice(&self.pending);
        self.pending.clear();
        if let Some(at) = find_subslice(buf, END) {
            let text = String::from_utf8_lossy(&buf[..at]).into_owned();
            let rest = buf[at + END.len()..].to_vec();
            self.paste = None;
            self.pending = rest;
            out.push(Input::Paste(text));
            true
        } else {
            // Keep a possible split end marker for the next feed: everything before the
            // last ESC that could still grow into the marker stays in the paste.
            false
        }
    }

    fn step(&mut self, out: &mut Vec<Input>) -> Step {
        let Some(&first) = self.pending.first() else {
            return Step::NeedMore;
        };
        match first {
            0x1b => self.step_escape(out),
            b'\r' => {
                self.pending.drain(..1);
                // A terminal that sends CRLF for Enter: the LF is not Ctrl-J.
                if self.pending.first() == Some(&b'\n') {
                    self.pending.drain(..1);
                }
                out.push(plain(KeyCode::Enter));
                Step::Progress
            }
            b'\n' => {
                self.pending.drain(..1);
                out.push(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
                Step::Progress
            }
            b'\t' => {
                self.pending.drain(..1);
                out.push(plain(KeyCode::Tab));
                Step::Progress
            }
            0x7f | 0x08 => {
                self.pending.drain(..1);
                out.push(plain(KeyCode::Backspace));
                Step::Progress
            }
            0x00 => {
                self.pending.drain(..1);
                out.push(key(KeyCode::Char(' '), KeyModifiers::CONTROL));
                Step::Progress
            }
            0x01..=0x1a => {
                self.pending.drain(..1);
                out.push(key(
                    KeyCode::Char((b'a' + first - 1) as char),
                    KeyModifiers::CONTROL,
                ));
                Step::Progress
            }
            0x1c..=0x1f => {
                self.pending.drain(..1);
                out.push(key(
                    KeyCode::Char((b'4' + first - 0x1c) as char),
                    KeyModifiers::CONTROL,
                ));
                Step::Progress
            }
            _ => match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    let ch = text.chars().next().expect("nonempty");
                    self.pending.drain(..ch.len_utf8());
                    out.push(plain(KeyCode::Char(ch)));
                    Step::Progress
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let text = std::str::from_utf8(&self.pending[..e.valid_up_to()])
                        .expect("valid prefix")
                        .to_string();
                    let ch = text.chars().next().expect("nonempty");
                    self.pending.drain(..ch.len_utf8());
                    out.push(plain(KeyCode::Char(ch)));
                    Step::Progress
                }
                Err(e) if e.error_len().is_none() => Step::NeedMore, // half a character
                Err(_) => {
                    self.pending.drain(..1); // not UTF-8: drop the byte, as a terminal would
                    Step::Progress
                }
            },
        }
    }

    fn step_escape(&mut self, out: &mut Vec<Input>) -> Step {
        if self.pending.len() < 2 {
            return Step::NeedMore; // lone Esc so far: Alt may follow
        }
        match self.pending[1] {
            b'[' => self.step_csi(out),
            b'O' => {
                if self.pending.len() < 3 {
                    return Step::NeedMore;
                }
                let code = match self.pending[2] {
                    b'A' => Some(KeyCode::Up),
                    b'B' => Some(KeyCode::Down),
                    b'C' => Some(KeyCode::Right),
                    b'D' => Some(KeyCode::Left),
                    b'H' => Some(KeyCode::Home),
                    b'F' => Some(KeyCode::End),
                    b'P' => Some(KeyCode::F(1)),
                    b'Q' => Some(KeyCode::F(2)),
                    b'R' => Some(KeyCode::F(3)),
                    b'S' => Some(KeyCode::F(4)),
                    _ => None,
                };
                self.pending.drain(..3);
                if let Some(code) = code {
                    out.push(plain(code));
                }
                Step::Progress
            }
            0x1b => {
                // Esc Esc: the first is the Esc key; the second may still start Alt.
                self.pending.drain(..1);
                out.push(plain(KeyCode::Esc));
                Step::Progress
            }
            b'\r' => {
                self.pending.drain(..2);
                out.push(key(KeyCode::Enter, KeyModifiers::ALT));
                Step::Progress
            }
            0x7f | 0x08 => {
                self.pending.drain(..2);
                out.push(key(KeyCode::Backspace, KeyModifiers::ALT));
                Step::Progress
            }
            b'\t' => {
                self.pending.drain(..2);
                out.push(key(KeyCode::Tab, KeyModifiers::ALT));
                Step::Progress
            }
            0x01..=0x1a => {
                let ch = (b'a' + self.pending[1] - 1) as char;
                self.pending.drain(..2);
                out.push(key(
                    KeyCode::Char(ch),
                    KeyModifiers::CONTROL | KeyModifiers::ALT,
                ));
                Step::Progress
            }
            _ => {
                // Alt+character (possibly multi-byte).
                let rest = &self.pending[1..];
                match std::str::from_utf8(rest) {
                    Ok(text) => {
                        let ch = text.chars().next().expect("nonempty");
                        self.pending.drain(..1 + ch.len_utf8());
                        out.push(key(KeyCode::Char(ch), KeyModifiers::ALT));
                        Step::Progress
                    }
                    Err(e) if e.valid_up_to() > 0 => {
                        let text = std::str::from_utf8(&rest[..e.valid_up_to()])
                            .expect("valid prefix")
                            .to_string();
                        let ch = text.chars().next().expect("nonempty");
                        self.pending.drain(..1 + ch.len_utf8());
                        out.push(key(KeyCode::Char(ch), KeyModifiers::ALT));
                        Step::Progress
                    }
                    Err(e) if e.error_len().is_none() => Step::NeedMore,
                    Err(_) => {
                        self.pending.drain(..2);
                        Step::Progress
                    }
                }
            }
        }
    }

    fn step_csi(&mut self, out: &mut Vec<Input>) -> Step {
        // ESC [ params intermediates final (0x40..=0x7e). X10 mouse is ESC [ M + 3 bytes.
        if self.pending.len() >= 3 && self.pending[2] == b'M' {
            if self.pending.len() < 6 {
                return Step::NeedMore;
            }
            let (b, x, y) = (
                self.pending[3].saturating_sub(32),
                self.pending[4].saturating_sub(33),
                self.pending[5].saturating_sub(33),
            );
            self.pending.drain(..6);
            out.push(Input::Mouse(mouse_event(b, x as u16, y as u16, false)));
            return Step::Progress;
        }
        let mut i = 2;
        while i < self.pending.len() && (0x30..=0x3f).contains(&self.pending[i]) {
            i += 1;
        }
        while i < self.pending.len() && (0x20..=0x2f).contains(&self.pending[i]) {
            i += 1;
        }
        if i >= self.pending.len() {
            return Step::NeedMore;
        }
        let final_byte = self.pending[i];
        if !(0x40..=0x7e).contains(&final_byte) {
            // Not a CSI after all: drop the ESC and reparse the rest.
            self.pending.drain(..1);
            return Step::Progress;
        }
        let params = String::from_utf8_lossy(&self.pending[2..i]).into_owned();
        self.pending.drain(..=i);
        self.csi(&params, final_byte, out);
        Step::Progress
    }

    fn csi(&mut self, params: &str, final_byte: u8, out: &mut Vec<Input>) {
        let private = params.starts_with(['<', '?', '>', '=']);
        let nums: Vec<i64> = params
            .trim_start_matches(['<', '?', '>', '='])
            .split(';')
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        let at = |n: usize| nums.get(n).copied().unwrap_or(0);
        let mods = modifiers(at(1));
        match final_byte {
            b'A' => out.push(key(KeyCode::Up, mods)),
            b'B' => out.push(key(KeyCode::Down, mods)),
            b'C' => out.push(key(KeyCode::Right, mods)),
            b'D' => out.push(key(KeyCode::Left, mods)),
            b'E' => out.push(key(KeyCode::Char('5'), mods)), // keypad centre
            b'F' => out.push(key(KeyCode::End, mods)),
            b'H' => out.push(key(KeyCode::Home, mods)),
            b'Z' => out.push(key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            b'P'..=b'S' if !private => {
                out.push(key(KeyCode::F(final_byte - b'P' + 1), mods));
            }
            b'R' if !private && at(0) <= 1 => {
                out.push(key(KeyCode::F(3), mods));
            }
            b'M' | b'm' if params.starts_with('<') => {
                // SGR mouse: button;x;y, 1-based cells.
                let x = (at(1) - 1).max(0) as u16;
                let y = (at(2) - 1).max(0) as u16;
                out.push(Input::Mouse(mouse_event(
                    at(0) as u8,
                    x,
                    y,
                    final_byte == b'm',
                )));
            }
            b'~' => match at(0) {
                1 | 7 => out.push(key(KeyCode::Home, mods)),
                2 => out.push(key(KeyCode::Insert, mods)),
                3 => out.push(key(KeyCode::Delete, mods)),
                4 | 8 => out.push(key(KeyCode::End, mods)),
                5 => out.push(key(KeyCode::PageUp, mods)),
                6 => out.push(key(KeyCode::PageDown, mods)),
                11..=26 => {
                    let n = match at(0) {
                        11..=15 => at(0) - 10,
                        17..=21 => at(0) - 11,
                        23..=26 => at(0) - 12,
                        _ => 0,
                    };
                    if n > 0 {
                        out.push(key(KeyCode::F(n as u8), mods));
                    }
                }
                27 => {
                    // modifyOtherKeys: 27;mod;codepoint~ — Shift/Ctrl/Alt-Enter is a new line.
                    let code = at(2);
                    if code == 13 {
                        out.push(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
                    } else if let Some(ch) = char::from_u32(code as u32) {
                        out.push(key(KeyCode::Char(ch), modifiers(at(1))));
                    }
                }
                200 => {
                    self.paste = Some(Vec::new());
                }
                _ => {}
            },
            b'u' => {
                // CSI u (kitty): codepoint;modifiers. Enter with a modifier is a new line,
                // as tui.py maps it; Esc (27) and Backspace (127) keep their meanings.
                let code = at(0);
                let m = modifiers(at(1));
                match code {
                    13 if m != KeyModifiers::NONE => {
                        out.push(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
                    }
                    13 => out.push(plain(KeyCode::Enter)),
                    27 => out.push(key(KeyCode::Esc, m)),
                    9 => out.push(key(
                        if m.contains(KeyModifiers::SHIFT) {
                            KeyCode::BackTab
                        } else {
                            KeyCode::Tab
                        },
                        m,
                    )),
                    127 => out.push(key(KeyCode::Backspace, m)),
                    _ => {
                        if let Some(ch) = char::from_u32(code as u32) {
                            let ch = if m.contains(KeyModifiers::CONTROL) {
                                ch.to_ascii_lowercase()
                            } else {
                                ch
                            };
                            out.push(key(KeyCode::Char(ch), m));
                        }
                    }
                }
            }
            _ => {} // focus in/out, cursor position, device attributes: not keys
        }
    }
}

enum Step {
    Progress,
    NeedMore,
}

fn modifiers(param: i64) -> KeyModifiers {
    // xterm: 1 + shift(1) + alt(2) + ctrl(4) + meta(8); 0 or 1 is none.
    let bits = (param - 1).max(0);
    let mut mods = KeyModifiers::NONE;
    if bits & 1 != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        mods |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        mods |= KeyModifiers::SUPER;
    }
    mods
}

fn mouse_event(button: u8, column: u16, row: u16, release: bool) -> MouseEvent {
    let mut mods = KeyModifiers::NONE;
    if button & 4 != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if button & 8 != 0 {
        mods |= KeyModifiers::ALT;
    }
    if button & 16 != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    let kind = if button & 64 != 0 {
        if button & 1 != 0 {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        }
    } else {
        let which = match button & 3 {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            _ => MouseButton::Right,
        };
        if release || button & 3 == 3 {
            MouseEventKind::Up(which)
        } else if button & 32 != 0 {
            MouseEventKind::Drag(which)
        } else {
            MouseEventKind::Down(which)
        }
    };
    MouseEvent {
        kind,
        column,
        row,
        modifiers: mods,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The terminal modes the full screen wants, restored on drop (also on a panic unwind):
/// raw mode, the alternate screen, bracketed paste, and mouse capture when asked. The
/// conversation is written back to the scrollback by the caller after leaving, as the
/// original does; this guard only puts the terminal back.
pub struct TermGuard {
    mouse: bool,
    active: bool,
}

impl TermGuard {
    pub fn enter(mouse: bool) -> std::io::Result<TermGuard> {
        crossterm::terminal::enable_raw_mode()?;
        let mut out = std::io::stdout().lock();
        // Alternate screen, bracketed paste, cursor shown (ratatui positions it).
        out.write_all(b"\x1b[?1049h\x1b[?2004h\x1b[?25h")?;
        if mouse {
            out.write_all(MOUSE_ON)?;
        }
        out.flush()?;
        Ok(TermGuard {
            mouse,
            active: true,
        })
    }

    pub fn set_mouse(&mut self, on: bool) {
        if on == self.mouse || !self.active {
            return;
        }
        self.mouse = on;
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(if on { MOUSE_ON } else { MOUSE_OFF });
        let _ = out.flush();
    }

    pub fn mouse(&self) -> bool {
        self.mouse
    }

    /// Leave the alternate screen and raw mode now (the editor, /context): the caller
    /// re-enters with `resume` after. Idempotent.
    pub fn suspend(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(MOUSE_OFF);
        let _ = out.write_all(b"\x1b[?2004l\x1b[?1049l\x1b[?7h\x1b[?25h");
        let _ = out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }

    pub fn resume(&mut self) {
        if self.active {
            return;
        }
        let _ = crossterm::terminal::enable_raw_mode();
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[?25h");
        if self.mouse {
            let _ = out.write_all(MOUSE_ON);
        }
        let _ = out.flush();
        self.active = true;
    }
}

const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l";

impl Drop for TermGuard {
    fn drop(&mut self) {
        self.suspend();
    }
}

/// Write raw bytes to the terminal (OSC 52 copies, theme queries, the bell).
pub fn write_raw(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// prompt_toolkit fragments as a ratatui line, in the palette's colours.
pub fn frags_line(frags: &Fragments, palette: &Palette) -> Line<'static> {
    let spans: Vec<RSpan<'static>> = frags
        .iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(frag, text)| RSpan::styled(text.clone(), style::frag_style(palette, frag)))
        .collect();
    Line::from(spans)
}

/// A rich Text (brand's) as a ratatui line.
pub fn text_line(text: &brand::Text) -> Line<'static> {
    let spans: Vec<RSpan<'static>> = text
        .resolved_spans()
        .into_iter()
        .filter(|span| !span.text.is_empty())
        .map(|span| {
            let s = span.style.unwrap_or_default();
            RSpan::styled(span.text, brand_style(&s))
        })
        .collect();
    Line::from(spans)
}

pub fn brand_style(s: &brand::Style) -> RStyle {
    let mut out = RStyle::default();
    if let Some(color) = &s.color {
        out = out.fg(style::hex_color(color));
    }
    if let Some(bg) = &s.bg {
        out = out.bg(style::hex_color(bg));
    }
    use ratatui::style::Modifier;
    if s.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if s.dim {
        out = out.add_modifier(Modifier::DIM);
    }
    if s.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if s.underline {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if s.reverse {
        out = out.add_modifier(Modifier::REVERSED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(parser: &mut KeyParser, data: &[u8]) -> Vec<Input> {
        parser.feed(data)
    }

    #[test]
    fn plain_and_control_keys() {
        let mut p = KeyParser::new();
        assert_eq!(
            keys(&mut p, b"a\r\x03\x04\x7f\t\n"),
            vec![
                plain(KeyCode::Char('a')),
                plain(KeyCode::Enter),
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                key(KeyCode::Char('d'), KeyModifiers::CONTROL),
                plain(KeyCode::Backspace),
                plain(KeyCode::Tab),
                key(KeyCode::Char('j'), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn arrows_and_modifiers() {
        let mut p = KeyParser::new();
        assert_eq!(
            keys(
                &mut p,
                b"\x1b[A\x1b[1;3B\x1b[1;5A\x1b[5~\x1b[3~\x1b[H\x1b[F\x1b[Z"
            ),
            vec![
                plain(KeyCode::Up),
                key(KeyCode::Down, KeyModifiers::ALT),
                key(KeyCode::Up, KeyModifiers::CONTROL),
                plain(KeyCode::PageUp),
                plain(KeyCode::Delete),
                plain(KeyCode::Home),
                plain(KeyCode::End),
                key(KeyCode::BackTab, KeyModifiers::SHIFT),
            ]
        );
    }

    #[test]
    fn alt_keys_and_lone_escape() {
        let mut p = KeyParser::new();
        assert_eq!(
            keys(&mut p, b"\x1bp\x1bP\x1b\r"),
            vec![
                key(KeyCode::Char('p'), KeyModifiers::ALT),
                key(KeyCode::Char('P'), KeyModifiers::ALT),
                key(KeyCode::Enter, KeyModifiers::ALT),
            ]
        );
        assert!(keys(&mut p, b"\x1b").is_empty());
        assert!(p.esc_pending());
        assert_eq!(p.flush_expired(Duration::ZERO), vec![plain(KeyCode::Esc)]);
        // Esc Esc in one chunk: first at once, second held for Alt, then flushed.
        assert_eq!(keys(&mut p, b"\x1b\x1b"), vec![plain(KeyCode::Esc)]);
        assert_eq!(p.flush_expired(Duration::ZERO), vec![plain(KeyCode::Esc)]);
    }

    #[test]
    fn modified_enter_is_a_new_line() {
        let mut p = KeyParser::new();
        for seq in [&b"\x1b[13;2u"[..], b"\x1b[27;5;13~", b"\x1b[13;3u"] {
            assert_eq!(
                keys(&mut p, seq),
                vec![key(KeyCode::Char('j'), KeyModifiers::CONTROL)],
                "{seq:?}"
            );
        }
    }

    #[test]
    fn bracketed_paste_is_whole_and_literal() {
        let mut p = KeyParser::new();
        assert!(keys(&mut p, b"\x1b[200~hello \x1b[31mred").is_empty());
        assert_eq!(
            keys(&mut p, b"\r\nworld\x1b[201~x"),
            vec![
                Input::Paste("hello \x1b[31mred\r\nworld".to_string()),
                plain(KeyCode::Char('x')),
            ]
        );
    }

    #[test]
    fn sgr_mouse() {
        let mut p = KeyParser::new();
        let got = keys(
            &mut p,
            b"\x1b[<0;11;6M\x1b[<32;12;6M\x1b[<0;12;6m\x1b[<65;1;1M",
        );
        assert_eq!(got.len(), 4);
        match &got[0] {
            Input::Mouse(m) => {
                assert_eq!(m.kind, MouseEventKind::Down(MouseButton::Left));
                assert_eq!((m.column, m.row), (10, 5));
            }
            other => panic!("{other:?}"),
        }
        match &got[3] {
            Input::Mouse(m) => assert_eq!(m.kind, MouseEventKind::ScrollDown),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn split_sequences_wait() {
        let mut p = KeyParser::new();
        assert!(keys(&mut p, b"\x1b[").is_empty());
        assert_eq!(keys(&mut p, b"A"), vec![plain(KeyCode::Up)]);
        let mut p = KeyParser::new();
        assert!(keys(&mut p, "中".as_bytes()[..2].as_ref()).is_empty());
        assert_eq!(
            keys(&mut p, "中".as_bytes()[2..].as_ref()),
            vec![plain(KeyCode::Char('中'))]
        );
    }
}
