//! Where lines start and end in a text with `\n` in it, and how the cursor moves between
//! them. Offsets are UTF-8 byte offsets into the text, always on a character boundary.

/// The start of the line `offset` is on.
pub fn line_start(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text[..offset].rfind('\n').map_or(0, |i| i + 1)
}

/// The end of the line `offset` is on (before its `\n`, or the end of the text).
pub fn line_end(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text[offset..].find('\n').map_or(text.len(), |i| offset + i)
}

/// How many characters `offset` is from the start of its line.
fn column(text: &str, offset: usize) -> usize {
    text[line_start(text, offset)..offset.min(text.len())]
        .chars()
        .count()
}

/// The offset `column` characters into the line starting at `start`, or the line's end if
/// it is shorter.
fn at_column(text: &str, start: usize, column: usize) -> usize {
    let end = line_end(text, start);
    text[start..end]
        .char_indices()
        .nth(column)
        .map_or(end, |(i, _)| start + i)
}

/// The cursor one line up, keeping its column where the line is long enough.
/// On the first line it goes to the start of the text.
pub fn up(text: &str, offset: usize) -> usize {
    let start = line_start(text, offset);
    if start == 0 {
        return 0;
    }
    let col = column(text, offset);
    let above = line_start(text, start - 1);
    at_column(text, above, col)
}

/// The cursor one line down, keeping its column where the line is long enough.
/// On the last line it goes to the end of the text.
pub fn down(text: &str, offset: usize) -> usize {
    let end = line_end(text, offset);
    if end >= text.len() {
        return text.len();
    }
    let col = column(text, offset);
    at_column(text, end + 1, col)
}

/// How many lines the text has (an empty text has one).
#[cfg(test)]
pub fn count(text: &str) -> usize {
    text.matches('\n').count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "ab\n\ncdef\n中文x";

    #[test]
    fn lines_start_and_end() {
        assert_eq!(line_start(T, 0), 0);
        assert_eq!(line_end(T, 0), 2);
        // The empty second line.
        assert_eq!(line_start(T, 3), 3);
        assert_eq!(line_end(T, 3), 3);
        assert_eq!(line_start(T, 6), 4);
        assert_eq!(line_end(T, 6), 8);
        // Past the end is clamped.
        assert_eq!(line_end(T, 999), T.len());
        assert_eq!(line_start("", 0), 0);
    }

    #[test]
    fn up_and_down_keep_the_column() {
        // "cdef" column 3 -> up to the empty line (its end), down to "中文x" column 3 = end.
        let in_cdef = 4 + 3;
        assert_eq!(up(T, in_cdef), 3);
        let on_empty = 3;
        assert_eq!(down(T, on_empty), 4);
        // Column 2 of "cdef" goes down to just after "中文" (two characters, 6 bytes).
        let col2 = 4 + 2;
        let target = down(T, col2);
        assert_eq!(&T[target..], "x");
        // A shorter line clamps: "ab" column 2 down -> the empty line.
        assert_eq!(down(T, 2), 3);
    }

    #[test]
    fn first_and_last_lines_go_to_the_ends() {
        assert_eq!(up(T, 1), 0);
        assert_eq!(down(T, T.len() - 1), T.len());
        assert_eq!(up("", 0), 0);
        assert_eq!(down("", 0), 0);
    }

    #[test]
    fn counts_lines() {
        assert_eq!(count(""), 1);
        assert_eq!(count("a"), 1);
        assert_eq!(count("a\nb\n"), 3);
    }
}
