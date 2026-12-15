//! The logo in a terminal: the script f drawn as one thin stroke, the name beside it and the
//! slogan under the name.
//!
//! Parity port of `src/freehand/brand.py` (microsoft/FreeHand main a5e3ebe). The mark is the
//! centre line of the logo's ribbon (logo/script-f-sunset) plotted into braille cells, so it
//! stays a light, hand-drawn line at any font size. The spectrum runs along the stroke as it
//! does in the logo: from the left tip up over the loop, down the stem, round the lower loop and
//! out to the right tip.
//!
//! There is no rich here, so its `Text`/`Style` become the small types below with the same
//! shape: a `Text` is a list of styled spans plus an optional whole-text style (rich's
//! `Text(SLOGAN, style=...)` carries the style on the text itself), a span's style overlays
//! the whole-text one, and `Text::ansi` renders the lot as ANSI escapes for a terminal that
//! wants bytes. Colours stay the palette's `#rrggbb` strings, exactly as rich holds them;
//! `Style::dim` is rich's `dim` attribute (the banner's version), not the palette's dim colour.

use crate::meter::{self, Palette};

pub const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
// how far along the stroke each cell is: 0 the left tip, z the right one
pub const ALONG: [&str; 6] = ["   eca", "   g 7", "   i55", "123wwxyzz", " tvv", " ro"];
/// `max(len(row) for row in MARK)`, in characters.
pub const WIDTH: usize = 9;
pub const NAME: &str = "Freehand";
pub const SLOGAN: &str = "Give the model a freehand!";
const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

/// rich's `Style`: a colour and background (palette `#rrggbb` strings), bold, italic, dim,
/// underline and reverse (brand.py uses the first few; ui.py's renderer the rest).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Style {
    pub color: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub fn color(color: &str) -> Self {
        Style {
            color: Some(color.to_string()),
            ..Style::default()
        }
    }

    pub fn bold() -> Self {
        Style {
            bold: true,
            ..Style::default()
        }
    }

    pub fn dim() -> Self {
        Style {
            dim: true,
            ..Style::default()
        }
    }

    /// This style laid over *base* (rich: a span's style over the whole text's).
    pub fn over(&self, base: &Style) -> Style {
        Style {
            color: self.color.clone().or_else(|| base.color.clone()),
            bg: self.bg.clone().or_else(|| base.bg.clone()),
            bold: self.bold || base.bold,
            italic: self.italic || base.italic,
            dim: self.dim || base.dim,
            underline: self.underline || base.underline,
            reverse: self.reverse || base.reverse,
        }
    }

    pub fn is_plain(&self) -> bool {
        self.color.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.italic
            && !self.dim
            && !self.underline
            && !self.reverse
    }

    /// The ANSI SGR sequence for this style, or "" when it sets nothing.
    pub fn ansi(&self) -> String {
        let mut codes: Vec<String> = Vec::new();
        if self.bold {
            codes.push("1".to_string());
        }
        if self.dim {
            codes.push("2".to_string());
        }
        if self.italic {
            codes.push("3".to_string());
        }
        if self.underline {
            codes.push("4".to_string());
        }
        if self.reverse {
            codes.push("7".to_string());
        }
        for (color, lead) in [(&self.color, 38), (&self.bg, 48)] {
            if let Some(color) = color {
                let hex = color.trim_start_matches('#');
                if hex.len() == 6 {
                    if let Ok(rgb) = u32::from_str_radix(hex, 16) {
                        codes.push(format!(
                            "{lead};2;{};{};{}",
                            (rgb >> 16) & 0xff,
                            (rgb >> 8) & 0xff,
                            rgb & 0xff
                        ));
                    }
                }
            }
        }
        if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        }
    }
}

/// One run of text under one style; `None` is rich's unstyled span (a space in the mark).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Option<Style>,
}

/// rich's `Text`: spans, plus the whole-text style a span's own style overlays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    pub spans: Vec<Span>,
    pub style: Option<Style>,
}

impl Text {
    pub fn new() -> Self {
        Text::default()
    }

    /// rich's `Text(text)`: one unstyled span (none at all when the text is empty).
    pub fn plain(text: &str) -> Self {
        let mut out = Text::new();
        out.append(text, None);
        out
    }

    /// rich's `Text(text, style=...)`: the style on the text itself, over one plain span.
    pub fn styled(text: &str, style: Style) -> Self {
        Text {
            spans: vec![Span {
                text: text.to_string(),
                style: None,
            }],
            style: Some(style),
        }
    }

    /// rich's `Text.append(text, style)`.
    pub fn append(&mut self, text: &str, style: Option<Style>) {
        if !text.is_empty() {
            self.spans.push(Span {
                text: text.to_string(),
                style,
            });
        }
    }

    /// rich's `Text.plain`: the words with no styling.
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// rich's `Text.append_text`: the other's spans, each keeping its whole-text style as
    /// the base under them.
    pub fn append_text(&mut self, other: Text) {
        *self = std::mem::take(self).concat(other);
    }

    /// The spans with the whole-text style laid under each (what a renderer draws).
    pub fn resolved_spans(&self) -> Vec<Span> {
        let base = self.style.clone().unwrap_or_default();
        self.spans
            .iter()
            .map(|span| Span {
                text: span.text.clone(),
                style: Some(match &span.style {
                    Some(style) => style.over(&base),
                    None => base.clone(),
                }),
            })
            .collect()
    }

    /// rich's `Text.cell_len`: the width in terminal cells.
    pub fn cell_len(&self) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.text.as_str()))
            .sum()
    }

    /// The text as ANSI escapes: each styled span wrapped in its SGR sequence and a reset.
    pub fn ansi(&self) -> String {
        let base = self.style.clone().unwrap_or_default();
        let mut out = String::new();
        for span in &self.spans {
            let style = match &span.style {
                Some(style) => style.over(&base),
                None => base.clone(),
            };
            if style.is_plain() {
                out.push_str(&span.text);
            } else {
                out.push_str(&style.ansi());
                out.push_str(&span.text);
                out.push_str("\x1b[0m");
            }
        }
        out
    }

    /// rich's `Text + Text`: the spans of both, each keeping its own whole-text style as the
    /// base under its spans.
    fn concat(mut self, other: Text) -> Text {
        let base = self.style.take().unwrap_or_default();
        if !base.is_plain() {
            for span in &mut self.spans {
                span.style = Some(match &span.style {
                    Some(style) => style.over(&base),
                    None => base.clone(),
                });
            }
        }
        let other_base = other.style.clone().unwrap_or_default();
        for span in other.spans {
            self.spans.push(Span {
                text: span.text,
                style: if other_base.is_plain() {
                    span.style
                } else {
                    Some(match &span.style {
                        Some(style) => style.over(&other_base),
                        None => other_base.clone(),
                    })
                },
            });
        }
        self
    }
}

impl std::ops::Add for Text {
    type Output = Text;

    fn add(self, other: Text) -> Text {
        self.concat(other)
    }
}

pub fn mark(p: &Palette) -> Vec<Text> {
    // The f, a row of the terminal per entry, each padded to WIDTH.
    let stops = meter::spectrum(p);
    let mut rows = Vec::new();
    for (cells, along) in MARK.iter().zip(ALONG.iter()) {
        let mut row = Text::new();
        for (ch, at) in cells.chars().zip(along.chars()) {
            let style = if ch != ' ' {
                let index = SCALE.find(at).unwrap_or(0);
                Some(Style::color(&meter::ramp(
                    &stops,
                    index as f64 / (SCALE.len() - 1) as f64,
                )))
            } else {
                None
            };
            row.append(&ch.to_string(), style);
        }
        row.append(&" ".repeat(WIDTH - cells.chars().count()), None);
        rows.push(row);
    }
    rows
}

pub fn slogan(p: &Palette) -> Text {
    // The slogan, slanted as the logo sets it and in grey: the mark beside it is the one place
    // the spectrum is.
    Text::styled(
        SLOGAN,
        Style {
            color: Some(p["dim"].clone()),
            italic: true,
            ..Style::default()
        },
    )
}

pub fn banner(p: &Palette, version: &str, lines: Vec<Text>, drawn: bool) -> Vec<Text> {
    // The welcome, a Text per row: the mark with the name, the slogan and *lines* (what this
    // session is) beside it. Without *drawn* (a terminal that cannot show braille) the same text
    // stands alone.
    let mut head = Text::new();
    head.append(NAME, Some(Style::bold()));
    head.append(&format!("  v{version}"), Some(Style::dim()));
    let mut beside: Vec<Text> = vec![Text::new(), head, slogan(p), Text::new()];
    beside.extend(lines);
    if !drawn {
        return beside
            .into_iter()
            .skip(1)
            .map(|row| Text::plain("  ") + row)
            .collect();
    }
    let mut drawing = mark(p);
    for _ in 0..beside.len().saturating_sub(MARK.len()) {
        drawing.push(Text::plain(&" ".repeat(WIDTH)));
    }
    let mut rows = Vec::new();
    for (i, row) in drawing.into_iter().enumerate() {
        let text = beside.get(i).cloned().unwrap_or_default();
        if !text.plain_text().is_empty() {
            rows.push(Text::plain("  ") + row + Text::plain("   ") + text);
        } else {
            rows.push(Text::plain("  ") + row);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette(spectrum: &str, dim: &str) -> Palette {
        let mut p = Palette::new();
        p.insert("dim".to_string(), dim.to_string());
        for (i, v) in spectrum.split(' ').enumerate() {
            p.insert(format!("s{}", i + 1), v.to_string());
        }
        p
    }

    fn dark() -> Palette {
        palette(
            "#FFC42E #FF8A2A #FF4A4A #FF4D8D #D43DD0 #7A4DFF #3A78FF #22C3F3",
            "#9C9CA1",
        )
    }

    fn light() -> Palette {
        palette(
            "#D49400 #E86A0C #EC3B3B #EC3A7C #C232BE #6B3FF2 #2F6BF0 #0FA3D6",
            "#66666B",
        )
    }

    #[test]
    fn the_welcome_is_the_logos_f_the_name_and_the_slogan() {
        let rows = banner(&dark(), "1.0", vec![Text::plain("about")], true);
        assert_eq!(rows.len(), MARK.len());
        for (row, mark_row) in rows.iter().zip(MARK.iter()) {
            assert!(
                row.plain_text().contains(mark_row.trim_end()),
                "{}",
                row.plain_text()
            );
            assert!(row.plain_text().chars().count() <= 80);
        }
        let lines: Vec<String> = rows.iter().map(|r| r.plain_text()).collect();
        assert!(lines[1].contains("Freehand  v1.0"), "{}", lines[1]);
        assert!(
            lines[2].ends_with("Give the model a freehand!"),
            "{}",
            lines[2]
        );
        assert!(lines[4].ends_with("about"), "{}", lines[4]);
        // a place on the stroke for each cell
        for (a, b) in MARK.iter().zip(ALONG.iter()) {
            assert_eq!(a.chars().count(), b.chars().count());
            assert!(a
                .chars()
                .zip(b.chars())
                .all(|(x, y)| (x == ' ') == (y == ' ')));
        }
        assert_eq!(WIDTH, MARK.iter().map(|r| r.chars().count()).max().unwrap());

        let quiet = slogan(&dark()); // grey and slanted: no rainbow text
        let style = quiet.style.clone().unwrap();
        assert!(style.italic);
        assert_eq!(
            style.color.as_deref().map(str::to_lowercase),
            Some(dark()["dim"].to_lowercase())
        );
        assert_eq!(quiet.plain_text(), SLOGAN);

        let mark = mark(&light());
        let first = mark[3].spans[0].style.clone().unwrap();
        assert_eq!(
            first.color,
            Some(meter::ramp(&meter::spectrum(&light()), 1.0 / 35.0))
        ); // the left tip
        let last = mark[3]
            .spans
            .iter()
            .rev()
            .find(|s| s.style.is_some())
            .unwrap()
            .style
            .clone()
            .unwrap();
        assert_eq!(last.color, Some(light()["s8"].to_lowercase())); // the right one
        for row in &mark {
            assert_eq!(row.plain_text().chars().count(), WIDTH); // padded to WIDTH
        }

        let words: Vec<String> = banner(&dark(), "1.0", vec![Text::plain("about")], false)
            .iter()
            .map(|t| t.plain_text())
            .collect();
        let joined = words.join("\n");
        assert!(joined.contains("Freehand") && joined.contains("Give the model a freehand!"));
        assert!(!MARK
            .iter()
            .flat_map(|row| row.chars())
            .any(|ch| ch != ' ' && joined.contains(ch))); // no room, or no braille: the words
        assert_eq!(words[0], "  Freehand  v1.0");
    }

    #[test]
    fn banner_grows_past_the_mark_for_more_lines() {
        let lines: Vec<Text> = (0..6).map(|i| Text::plain(&format!("line {i}"))).collect();
        let rows = banner(&dark(), "0.1.5", lines, true);
        // beside has 4 + 6 rows, the mark 6: drawing pads to 10
        assert_eq!(rows.len(), 10);
        assert!(rows[9].plain_text().ends_with("line 5"));
        assert!(rows[6].plain_text().starts_with("  "));
    }

    #[test]
    fn ansi_renders_colour_bold_italic_and_dim() {
        let rows = banner(&dark(), "1.0", vec![], true);
        let head = rows[1].ansi();
        assert!(head.contains("\x1b[1mFreehand\x1b[0m"), "{head:?}");
        assert!(head.contains("\x1b[2m  v1.0\x1b[0m"), "{head:?}");
        let slogan_ansi = slogan(&dark()).ansi();
        // dim #9C9CA1 = 156,156,161, italic
        assert_eq!(
            slogan_ansi,
            "\x1b[3;38;2;156;156;161mGive the model a freehand!\x1b[0m"
        );
        // the mark's left tip in truecolour, spaces unstyled
        let mark_ansi = mark(&light())[3].ansi();
        assert!(mark_ansi.starts_with("\x1b[38;2;"), "{mark_ansi:?}");
        assert_eq!(Text::plain("plain").ansi(), "plain");
        assert_eq!(Text::new().plain_text(), "");
    }
}
