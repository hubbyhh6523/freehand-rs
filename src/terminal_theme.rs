//! Terminal appearance reports share the keyboard's input stream, including while a picker is
//! open.
//!
//! Parity port of `src/freehand/terminal_theme.py` (microsoft/FreeHand main a5e3ebe). Where
//! Python wraps prompt_toolkit's Vt100Parser and writes to its output, this module is pure: the
//! caller feeds it the raw input text and gets back the text to pass on to the key parser plus
//! any reports that were lifted out of it ([`ColorParser`]), and the strings to write to the
//! terminal come back as values ([`TerminalTheme`]). A report therefore never becomes a key
//! binding or a message to the model, and pasted escape sequences are never taken for reports.

use crate::style;

/// One appearance report lifted out of the input stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// ESC[?997;<scheme>n — the colour scheme changed: "1" is dark, "2" is light.
    Scheme(String),
    /// ESC[?2031;<mode>$y — the answer to the mode 2031 query: how the terminal holds the mode.
    Mode(String),
    /// ESC]11;<background> BEL/ST — the background colour, as reported ("rgb:ffff/ffff/ffff").
    Background(String),
}

// The three report introductions, and the bracketed-paste start that suspends report parsing.
const STARTS: [&str; 3] = ["\u{1b}[?997;", "\u{1b}[?2031;", "\u{1b}]11;"];
const PASTE_START: &str = "\u{1b}[200~";
const PASTE_END: &str = "\u{1b}[201~";

/// Keep reports out of key bindings without treating pasted escape sequences as terminal reports.
///
/// Feed it input as it is read; it returns the text to pass on to the key parser and the reports
/// found in it. A report may be split across reads at any byte: a partial prefix or an
/// unfinished report is held back until the rest arrives. Inside bracketed paste everything is
/// literal text, the paste markers themselves included. [`ColorParser::flush`] is the
/// Escape-key timeout: a lone Esc (or any other held text that is not an unfinished report) is
/// released, an unfinished report is kept, since it may span reads longer than the timeout.
#[derive(Debug, Default)]
pub struct ColorParser {
    pending: String,
    in_paste: bool,
}

impl ColorParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget any held partial report and any bracketed paste in progress.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.in_paste = false;
    }

    /// Take the next chunk of input; returns (text for the key parser, reports lifted out).
    pub fn feed(&mut self, data: &str) -> (String, Vec<Report>) {
        self.pending.push_str(data);
        let mut out = String::new();
        let mut reports = Vec::new();
        while !self.pending.is_empty() {
            if self.in_paste {
                match self.pending.find(PASTE_END) {
                    Some(end) => {
                        let split = end + PASTE_END.len();
                        out.push_str(&self.pending[..split]);
                        self.pending.drain(..split);
                        self.in_paste = false;
                    }
                    None => {
                        // Literal text, except a trailing piece that could still grow into the
                        // paste end; that is held until the next chunk decides it.
                        let hold = paste_end_prefix(&self.pending);
                        let split = self.pending.len() - hold;
                        out.push_str(&self.pending[..split]);
                        self.pending.drain(..split);
                        break;
                    }
                }
                continue;
            }
            if let Some((report, len)) = match_report(&self.pending) {
                self.pending.drain(..len);
                reports.push(report);
            } else if self.pending.starts_with(PASTE_START) {
                out.push_str(PASTE_START);
                self.pending.drain(..PASTE_START.len());
                self.in_paste = true;
            } else if STARTS
                .iter()
                .chain([&PASTE_START])
                .any(|start| start.starts_with(self.pending.as_str()))
            {
                break; // a prefix of a report or of the paste start: wait for the rest
            } else if self.pending.chars().count() <= 256 && is_partial_report(&self.pending) {
                break; // an unfinished report: wait for the rest
            } else {
                // Ordinary input: pass it on up to the next escape, which starts a new decision.
                let first = self.pending.chars().next().map_or(0, char::len_utf8);
                let end = self.pending[first..]
                    .find('\u{1b}')
                    .map_or(self.pending.len(), |i| i + first);
                out.push_str(&self.pending[..end]);
                self.pending.drain(..end);
            }
        }
        (out, reports)
    }

    /// The Escape-key timeout fired. An incomplete report may span reads longer than the
    /// timeout, so it is kept; anything else held (a lone Esc above all) is released. Inside
    /// bracketed paste the held text is a possible paste end, so it is kept too.
    pub fn flush(&mut self) -> (String, Vec<Report>) {
        let partial_report = STARTS.iter().any(|start| self.pending.starts_with(*start))
            || (self.pending.chars().count() >= 3
                && STARTS
                    .iter()
                    .any(|start| start.starts_with(self.pending.as_str())));
        if self.pending.is_empty() || partial_report || self.in_paste {
            (String::new(), Vec::new())
        } else {
            (std::mem::take(&mut self.pending), Vec::new())
        }
    }
}

/// The length of the longest suffix of *text* that is a proper prefix of the paste end marker.
fn paste_end_prefix(text: &str) -> usize {
    (1..PASTE_END.len())
        .rev()
        .find(|&len| text.ends_with(&PASTE_END[..len]))
        .unwrap_or(0)
}

/// A whole report at the start of *text*, and its length, as Python's `_REPORT` regex matches:
/// the scheme and mode captures are digits and semicolons (possibly empty), the background
/// capture is anything but BEL and ESC, ended by BEL or ST.
fn match_report(text: &str) -> Option<(Report, usize)> {
    if let Some(rest) = text.strip_prefix(STARTS[0]) {
        let (capture, tail) = digits_and_semicolons(rest);
        let tail = tail.strip_prefix('n')?;
        return Some((Report::Scheme(capture.to_string()), text.len() - tail.len()));
    }
    if let Some(rest) = text.strip_prefix(STARTS[1]) {
        let (capture, tail) = digits_and_semicolons(rest);
        let tail = tail.strip_prefix("$y")?;
        return Some((Report::Mode(capture.to_string()), text.len() - tail.len()));
    }
    if let Some(rest) = text.strip_prefix(STARTS[2]) {
        let end = rest.find(['\u{7}', '\u{1b}'])?;
        let (capture, tail) = rest.split_at(end);
        let tail = tail
            .strip_prefix('\u{7}')
            .or_else(|| tail.strip_prefix("\u{1b}\u{5c}"))?;
        return Some((
            Report::Background(capture.to_string()),
            text.len() - tail.len(),
        ));
    }
    None
}

fn digits_and_semicolons(text: &str) -> (&str, &str) {
    let end = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != ';')
        .unwrap_or(text.len());
    text.split_at(end)
}

/// Whether *text* is an unfinished report, as Python's `_PARTIAL` regex full-matches: a report
/// introduction and a capture that has not reached its terminator yet. The mode report may also
/// be waiting for its final `y`, the background report for the backslash of its ST.
fn is_partial_report(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix(STARTS[0]) {
        return digits_and_semicolons(rest).1.is_empty();
    }
    if let Some(rest) = text.strip_prefix(STARTS[1]) {
        let tail = digits_and_semicolons(rest).1;
        return tail.is_empty() || tail == "$";
    }
    if let Some(rest) = text.strip_prefix(STARTS[2]) {
        let body = rest.strip_suffix('\u{1b}').unwrap_or(rest);
        return !body.contains(['\u{7}', '\u{1b}']);
    }
    false
}

/// Negotiate mode 2031; unsupported terminals still answer explicit OSC 11 refreshes if they can.
///
/// The caller writes the returned strings to the terminal (only when there is a real terminal to
/// write to — Python checks that itself and stays silent for plain-text output) and applies a
/// returned theme name as the new appearance. An explicit theme never subscribes: while `auto`
/// is off, reports change nothing, though the terminal's original mode is still remembered for
/// when auto comes back on.
#[derive(Debug, Default)]
pub struct TerminalTheme {
    pub auto: bool,
    pub mode: Option<String>,
    pub owns_mode: bool,
}

impl TerminalTheme {
    pub fn new() -> Self {
        Self::default()
    }

    /// Follow the terminal's appearance, or stop following it. Turning auto on asks the terminal
    /// how it holds mode 2031 (once; after that it subscribes directly), turning it off gives
    /// the mode back if this side switched it on. No change, no writes.
    pub fn set_auto(&mut self, on: bool) -> Vec<String> {
        if self.auto == on {
            return Vec::new();
        }
        self.auto = on;
        if on {
            if self.mode.is_none() {
                vec!["\u{1b}[?2031$p".to_string()]
            } else {
                self.subscribe()
            }
        } else if self.owns_mode {
            self.owns_mode = false;
            vec!["\u{1b}[?2031l".to_string()]
        } else {
            Vec::new()
        }
    }

    /// Subscribe to appearance changes, if the terminal supports them: modes 1 and 3 are already
    /// on (set by the terminal or permanently), mode 2 is off but settable, so switch it on and
    /// remember that it is ours to switch back off. Then ask for the current scheme.
    pub fn subscribe(&mut self) -> Vec<String> {
        if !self.auto || !matches!(self.mode.as_deref(), Some("1" | "2" | "3")) {
            return Vec::new();
        }
        let mut writes = Vec::new();
        if self.mode.as_deref() == Some("2") && !self.owns_mode {
            writes.push("\u{1b}[?2031h".to_string());
            self.owns_mode = true;
        }
        writes.push("\u{1b}[?996n".to_string());
        writes
    }

    /// The OSC 11 background query, for an explicit refresh (`/theme auto`): the answer comes
    /// back through the input stream as a [`Report::Background`].
    pub fn refresh(&self) -> &'static str {
        "\u{1b}]11;?\u{1b}\u{5c}"
    }

    /// Take a report. Returns the new theme name when auto is on and the report settles one
    /// ("dark" or "light"), and any strings to write: a mode report only records the terminal's
    /// original mode (the first one wins — later ones may be our own enablement answering) and
    /// subscribes if auto is on.
    pub fn report(&mut self, report: &Report) -> (Option<String>, Vec<String>) {
        let name = match report {
            Report::Mode(mode) => {
                let writes = if self.mode.is_none() {
                    self.mode = Some(mode.clone());
                    self.subscribe()
                } else {
                    Vec::new()
                };
                return (None, writes);
            }
            Report::Scheme(scheme) => match scheme.as_str() {
                "1" => Some("dark".to_string()),
                "2" => Some("light".to_string()),
                _ => None,
            },
            Report::Background(background) => style::background_theme(background),
        };
        if self.auto {
            (name, Vec::new())
        } else {
            (None, Vec::new())
        }
    }

    /// Stop following the appearance and restore the terminal's original mode. (Python also puts
    /// the original input parser back; that is the caller's side of the wiring here.)
    pub fn close(&mut self) -> Vec<String> {
        self.set_auto(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_can_split_at_every_byte_without_becoming_keys() {
        // tests/test_terminal_theme.py::test_reports_can_split_at_every_byte_without_becoming_keys
        for (report, expected) in [
            ("\u{1b}[?997;2n", Report::Scheme("2".to_string())),
            ("\u{1b}[?2031;2$y", Report::Mode("2".to_string())),
            (
                "\u{1b}]11;rgb:ffff/ffff/ffff\u{1b}\u{5c}",
                Report::Background("rgb:ffff/ffff/ffff".to_string()),
            ),
            (
                "\u{1b}]11;rgb:0/0/0\u{7}",
                Report::Background("rgb:0/0/0".to_string()),
            ),
        ] {
            for split in 0..=report.len() {
                let mut parser = ColorParser::new();
                let (mut keys, mut reports) = parser.feed(&format!("before{}", &report[..split]));
                if split >= 3 {
                    let (flushed, found) = parser.flush();
                    keys.push_str(&flushed);
                    reports.extend(found);
                }
                let (rest, found) = parser.feed(&format!("{}after\u{1b}[D", &report[split..]));
                keys.push_str(&rest);
                reports.extend(found);
                let (flushed, found) = parser.flush();
                keys.push_str(&flushed);
                reports.extend(found);
                assert_eq!(
                    reports,
                    std::slice::from_ref(&expected),
                    "{report:?} split at {split}"
                );
                assert_eq!(keys, "beforeafter\u{1b}[D", "{report:?} split at {split}");
            }
        }
    }

    #[test]
    fn slow_reports_survive_the_escape_timeout_but_escape_still_works() {
        let mut parser = ColorParser::new();
        assert_eq!(parser.feed("\u{1b}[?997;"), ("".to_string(), vec![]));
        assert_eq!(parser.flush(), ("".to_string(), vec![]));
        assert_eq!(
            parser.feed("2n"),
            ("".to_string(), vec![Report::Scheme("2".to_string())])
        );
        // A lone Esc is released by the timeout, and Alt-p passes straight through.
        assert_eq!(parser.feed("\u{1b}"), ("".to_string(), vec![]));
        assert_eq!(parser.flush(), ("\u{1b}".to_string(), vec![]));
        assert_eq!(parser.feed("\u{1b}p"), ("\u{1b}p".to_string(), vec![]));
        // A held prefix of a report introduction is kept across the timeout too.
        assert_eq!(parser.feed("\u{1b}[?"), ("".to_string(), vec![]));
        assert_eq!(parser.flush(), ("".to_string(), vec![]));
        assert_eq!(
            parser.feed("997;1n"),
            ("".to_string(), vec![Report::Scheme("1".to_string())])
        );
        // But a partial paste start is not a report, so the timeout releases it (Python's flush).
        assert_eq!(parser.feed("\u{1b}[20"), ("".to_string(), vec![]));
        assert_eq!(parser.flush(), ("\u{1b}[20".to_string(), vec![]));
    }

    #[test]
    fn pasted_reports_remain_literal_text() {
        let pasted = "hello\u{1b}[?997;2n\u{1b}]11;rgb:f/f/f\u{7}\nworld";
        let data = format!("\u{1b}[200~{pasted}\u{1b}[201~\u{1b}[?997;1n!");
        for chunk_size in [1, 3, 1000] {
            let mut parser = ColorParser::new();
            let (mut keys, mut reports) = (String::new(), Vec::new());
            let bytes: Vec<char> = data.chars().collect();
            for chunk in bytes.chunks(chunk_size) {
                let (out, found) = parser.feed(&chunk.iter().collect::<String>());
                keys.push_str(&out);
                reports.extend(found);
            }
            let (out, found) = parser.flush();
            keys.push_str(&out);
            reports.extend(found);
            assert_eq!(
                keys,
                format!("\u{1b}[200~{pasted}\u{1b}[201~!"),
                "chunk {chunk_size}"
            );
            assert_eq!(
                reports,
                [Report::Scheme("1".to_string())],
                "chunk {chunk_size}"
            );
        }
    }

    #[test]
    fn other_keyboard_mouse_and_cursor_input_is_unchanged() {
        for data in [
            "普通文字\u{1b}[A\u{1b}[Dend",
            "\u{1b}[1;1R\u{1b}[<0;2;3M",
            "\u{1b}[13;2u\u{1b}[3~",
            "\u{1b}]8;link\u{7}\u{1b}p",
            "\u{1b}[200~pasted text\u{1b}[201~",
        ] {
            for split in 0..=data.len() {
                if !data.is_char_boundary(split) {
                    continue;
                }
                let mut parser = ColorParser::new();
                let (mut keys, mut reports) = parser.feed(&data[..split]);
                let (rest, found) = parser.feed(&data[split..]);
                keys.push_str(&rest);
                reports.extend(found);
                let (flushed, found) = parser.flush();
                keys.push_str(&flushed);
                reports.extend(found);
                assert_eq!(keys, data, "{data:?} split at {split}");
                assert_eq!(reports, vec![], "{data:?} split at {split}");
            }
        }
    }

    #[test]
    fn report_captures_and_malformed_reports() {
        let mut parser = ColorParser::new();
        let (keys, reports) = parser.feed("a\u{1b}[?997;nb\u{1b}[?2031;1;2$yc\u{1b}]11;\u{7}d");
        assert_eq!(keys, "abcd");
        assert_eq!(
            reports,
            [
                Report::Scheme(String::new()),
                Report::Mode("1;2".to_string()),
                Report::Background(String::new()),
            ]
        );
        // Not reports: wrong terminators pass through as ordinary input.
        let mut parser = ColorParser::new();
        let data = "\u{1b}[?997;2x\u{1b}[?2031;2$x\u{1b}]11;rgb:f/f/f\u{1b}X";
        let (keys, reports) = parser.feed(data);
        assert_eq!(keys, data);
        assert_eq!(reports, vec![]);
        // An unfinished report longer than 256 characters is given up on, as in Python.
        let long = format!("\u{1b}]11;{}", "x".repeat(300));
        let (keys, reports) = parser.feed(&long);
        assert_eq!(keys, long);
        assert_eq!(reports, vec![]);
        // Reset drops a held partial report and a paste in progress.
        parser.feed("\u{1b}[?997;");
        parser.reset();
        assert_eq!(parser.feed("2n"), ("2n".to_string(), vec![]));
        parser.feed("\u{1b}[200~text");
        parser.reset();
        assert_eq!(
            parser.feed("\u{1b}[?997;2n"),
            ("".to_string(), vec![Report::Scheme("2".to_string())])
        );
    }

    #[test]
    fn negotiation_and_cleanup_restore_the_original_mode() {
        // tests/test_terminal_theme.py::test_negotiation_and_cleanup_restore_the_original_mode
        for (mode, subscribes, owns) in [
            ("0", false, false),
            ("1", true, false),
            ("2", true, true),
            ("3", true, false),
            ("4", false, false),
            ("9", false, false),
        ] {
            let mut theme = TerminalTheme::new();
            let mut writes = theme.set_auto(true);
            assert_eq!(writes, ["\u{1b}[?2031$p"], "mode {mode}");
            let (name, found) = theme.report(&Report::Mode(mode.to_string()));
            assert_eq!(name, None);
            writes.extend(found);
            assert_eq!(
                writes.contains(&"\u{1b}[?996n".to_string()),
                subscribes,
                "mode {mode}"
            );
            assert_eq!(
                writes.contains(&"\u{1b}[?2031h".to_string()),
                owns,
                "mode {mode}"
            );
            assert_eq!(theme.owns_mode, owns, "mode {mode}");
            assert_eq!(theme.refresh(), "\u{1b}]11;?\u{1b}\u{5c}");
            let (name, found) = theme.report(&Report::Background("rgb:f/f/f".to_string()));
            assert_eq!(name.as_deref(), Some("light"), "mode {mode}");
            assert!(found.is_empty());
            writes.extend(theme.set_auto(false));
            // An explicit theme is not moved by reports.
            assert_eq!(theme.report(&Report::Scheme("1".to_string())).0, None);
            assert_eq!(
                theme.report(&Report::Background("rgb:0/0/0".to_string())).0,
                None
            );
            assert_eq!(
                writes.contains(&"\u{1b}[?2031l".to_string()),
                owns,
                "mode {mode}"
            );
            writes.extend(theme.set_auto(true));
            let enables = writes.iter().filter(|w| *w == "\u{1b}[?2031h").count();
            assert_eq!(enables, if owns { 2 } else { 0 }, "mode {mode}");
            writes.extend(theme.close());
            assert!(!theme.auto);
            let disables = writes.iter().filter(|w| *w == "\u{1b}[?2031l").count();
            assert_eq!(disables, if owns { 2 } else { 0 }, "mode {mode}");
        }
    }

    #[test]
    fn a_late_capability_reply_does_not_override_an_explicit_theme() {
        let mut theme = TerminalTheme::new();
        let mut writes = theme.set_auto(true);
        writes.extend(theme.set_auto(false));
        assert_eq!(writes, ["\u{1b}[?2031$p"]);
        // The mode is remembered, but nothing is subscribed and no theme changes while explicit.
        let (name, found) = theme.report(&Report::Mode("2".to_string()));
        assert_eq!((name, found), (None, vec![]));
        assert_eq!(theme.mode.as_deref(), Some("2"));
        assert_eq!(theme.report(&Report::Scheme("2".to_string())).0, None);
        assert_eq!(
            theme.report(&Report::Background("rgb:f/f/f".to_string())).0,
            None
        );
        // Auto again subscribes straight away, with the remembered mode.
        assert_eq!(theme.set_auto(true), ["\u{1b}[?2031h", "\u{1b}[?996n"]);
        assert_eq!(theme.report(&Report::Scheme("8".to_string())).0, None);
        assert_eq!(theme.report(&Report::Background("bad".to_string())).0, None);
        assert_eq!(theme.close(), ["\u{1b}[?2031l"]);
    }

    #[test]
    fn an_explicit_theme_never_subscribes_and_the_first_mode_wins() {
        let mut theme = TerminalTheme::new();
        // Never turned auto on: no query, no subscription, reports change nothing.
        assert_eq!(theme.set_auto(false), Vec::<String>::new());
        let (name, writes) = theme.report(&Report::Mode("2".to_string()));
        assert_eq!((name, writes), (None, vec![]));
        assert!(!theme.owns_mode);
        assert_eq!(theme.report(&Report::Scheme("2".to_string())).0, None);
        assert_eq!(theme.close(), Vec::<String>::new());
        // Once auto, our own enablement answering back must not replace the original mode.
        assert_eq!(theme.set_auto(true), ["\u{1b}[?2031h", "\u{1b}[?996n"]);
        let (name, writes) = theme.report(&Report::Mode("1".to_string()));
        assert_eq!((name, writes), (None, vec![]));
        assert_eq!(theme.mode.as_deref(), Some("2"));
        assert!(theme.owns_mode);
        assert_eq!(
            theme.report(&Report::Scheme("1".to_string())).0.as_deref(),
            Some("dark")
        );
        assert_eq!(
            theme.report(&Report::Scheme("2".to_string())).0.as_deref(),
            Some("light")
        );
        // Subscribing again while already subscribed only re-asks the scheme.
        assert_eq!(theme.subscribe(), ["\u{1b}[?996n"]);
        assert_eq!(theme.close(), ["\u{1b}[?2031l"]);
        assert_eq!(theme.close(), Vec::<String>::new());
    }
}
