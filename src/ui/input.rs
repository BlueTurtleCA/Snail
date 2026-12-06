//! The multiline input area: cursor movement, editing and submission.
//!
//! Pure state (no I/O), so the editing logic is unit-testable.

/// The input buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputArea {
    lines: Vec<String>,
    row: usize,
    col: usize,
}

impl Default for InputArea {
    fn default() -> Self {
        Self::new()
    }
}

impl InputArea {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
        }
    }

    /// The current buffer content, with `\n` line separators.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Whether the buffer is empty (whitespace-only).
    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|l| l.trim().is_empty())
    }

    pub fn cursor_row(&self) -> usize {
        self.row
    }

    pub fn cursor_col(&self) -> usize {
        self.col
    }

    /// The visible lines (whole buffer; the caller renders/truncates).
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Inserts a single character at the cursor position.
    pub fn insert_char(&mut self, c: char) {
        let line = &mut self.lines[self.row];
        let mut chars: Vec<char> = line.chars().collect();
        chars.insert(self.col, c);
        let s: String = chars.into_iter().collect();
        self.lines[self.row] = s;
        self.col += 1;
    }

    /// Inserts a (possibly multi-line) string at the cursor position — used
    /// for clipboard pastes, which arrive as one atomic event. Embedded
    /// newlines split logical lines (never submitted); the cursor lands at
    /// the end of the inserted text.
    pub fn insert_str(&mut self, s: &str) {
        let mut parts = s.split('\n');
        let first = parts.next().unwrap_or("");
        for c in first.chars() {
            self.insert_char(c);
        }
        for part in parts {
            self.insert_newline();
            for c in part.chars() {
                self.insert_char(c);
            }
        }
    }

    /// Replaces the whole buffer, putting the cursor at the end.
    pub fn set_text(&mut self, s: &str) {
        self.lines = s.split('\n').map(|l| l.to_string()).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].chars().count();
    }

    /// Backspace: deletes the char before the cursor (or joins lines).
    pub fn backspace(&mut self) {
        if self.col > 0 {
            let line = &mut self.lines[self.row];
            let mut chars: Vec<char> = line.chars().collect();
            chars.remove(self.col - 1);
            let s: String = chars.into_iter().collect();
            self.lines[self.row] = s;
            self.col -= 1;
            return;
        }
        if self.row > 0 {
            let prev_len = self.lines[self.row - 1].chars().count();
            let current = self.lines.remove(self.row);
            self.lines[self.row - 1].push_str(&current);
            self.row -= 1;
            self.col = prev_len;
        }
    }

    /// Delete forward: deletes the char at the cursor (or merges lines).
    pub fn delete_forward(&mut self) {
        let line_len = self.lines[self.row].chars().count();
        if self.col < line_len {
            let line = &mut self.lines[self.row];
            let mut chars: Vec<char> = line.chars().collect();
            chars.remove(self.col);
            let s: String = chars.into_iter().collect();
            self.lines[self.row] = s;
            return;
        }
        if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    /// Inserts a newline at the cursor, splitting the current line.
    pub fn insert_newline(&mut self) {
        let line = self.lines[self.row].clone();
        let mut chars: Vec<char> = line.chars().collect();
        let tail: String = chars.split_off(self.col).into_iter().collect();
        self.lines[self.row] = chars.into_iter().collect();
        self.lines.insert(self.row + 1, tail);
        self.row += 1;
        self.col = 0;
    }

    /// Moves the cursor left (clamping at the line start).
    pub fn cursor_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].chars().count();
        }
    }

    /// Moves the cursor right (clamping at the end of the last line).
    pub fn cursor_right(&mut self) {
        let line_len = self.lines[self.row].chars().count();
        if self.col < line_len {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    /// Moves the cursor up (keeping the visual column, clamped).
    pub fn cursor_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            let len = self.lines[self.row].chars().count();
            self.col = self.col.min(len);
        }
    }

    /// Moves the cursor down (keeping the visual column, clamped).
    pub fn cursor_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            let len = self.lines[self.row].chars().count();
            self.col = self.col.min(len);
        }
    }

    /// Moves the cursor to the start of the current line.
    pub fn cursor_home(&mut self) {
        self.col = 0;
    }

    /// Moves the cursor to the end of the current line.
    pub fn cursor_end(&mut self) {
        self.col = self.lines[self.row].chars().count();
    }

    /// Clears the buffer.
    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.row = 0;
        self.col = 0;
    }
}

/// One visually wrapped segment of a logical input line: the display text and
/// the char-index span it covers within the logical line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSegment {
    pub text: String,
    /// Char index (in the logical line) where the segment starts.
    pub start: usize,
    /// Char index (in the logical line) where the segment ends.
    pub end: usize,
}

/// Word-wraps one logical line into display segments, using the same rules
/// as the message viewport: break after the last whitespace within the width
/// limit, and hard-break a word longer than the width. Whitespace at break
/// points is consumed (not displayed) so continuation lines start flush.
pub fn wrap_input_line(line: &str, width: usize) -> Vec<InputSegment> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() || chars.len() <= width || width == 0 {
        return vec![InputSegment {
            text: line.to_string(),
            start: 0,
            end: chars.len(),
        }];
    }
    let mut segments = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        let end = (i + width).min(chars.len());
        if end == chars.len() {
            segments.push(InputSegment {
                text: chars[i..end].iter().collect(),
                start,
                end,
            });
            break;
        }
        // Prefer breaking after the last whitespace inside the limit.
        let mut break_at = end;
        for j in (i..end).rev() {
            if chars[j].is_whitespace() {
                break_at = j + 1;
                break;
            }
        }
        segments.push(InputSegment {
            text: chars[i..break_at]
                .iter()
                .collect::<String>()
                .trim_end()
                .to_string(),
            start,
            end: break_at,
        });
        // Skip the whitespace run so the next segment starts flush.
        while break_at < chars.len() && chars[break_at].is_whitespace() {
            break_at += 1;
        }
        i = break_at;
        start = i;
    }
    segments
}

/// Maps a logical cursor position (line, column) to wrapped display
/// coordinates: `(display_row, display_col)` within the word-wrapped text.
pub fn wrapped_cursor_position(
    lines: &[String],
    row: usize,
    col: usize,
    width: usize,
) -> (usize, usize) {
    let mut display_row = 0;
    for (i, line) in lines.iter().enumerate() {
        let segments = wrap_input_line(line, width);
        if i < row {
            display_row += segments.len();
            continue;
        }
        let last = segments.len() - 1;
        for (k, seg) in segments.iter().enumerate() {
            if col < seg.end || k == last {
                // Clamp into the (trimmed) display text.
                let display_col = (col - seg.start.min(col)).min(seg.text.chars().count());
                return (display_row + k, display_col);
            }
        }
        return (display_row, 0);
    }
    (display_row, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_read_back() {
        let mut input = InputArea::new();
        input.insert_char('h');
        input.insert_char('i');
        assert_eq!(input.text(), "hi");
        assert_eq!(input.cursor_col(), 2);
    }

    #[test]
    fn backspace_at_col_zero_merges_lines() {
        let mut input = InputArea::new();
        input.insert_char('a');
        input.insert_newline();
        input.insert_char('b');
        assert_eq!(input.lines().len(), 2);
        // cursor is on the second line at col 1; move to its start
        input.cursor_left();
        assert_eq!(input.cursor_col(), 0);
        input.backspace(); // merges line 1 with line 0
        assert_eq!(input.lines(), &["ab"]);
        assert_eq!(input.cursor_row(), 0);
        assert_eq!(input.cursor_col(), 1);
    }

    #[test]
    fn backspace_removes_char_before_cursor() {
        let mut input = InputArea::new();
        input.insert_char('a');
        input.insert_char('b');
        input.backspace();
        assert_eq!(input.text(), "a");
        assert_eq!(input.cursor_col(), 1);
    }

    #[test]
    fn insert_newline_splits_and_cursor_moves() {
        let mut input = InputArea::new();
        input.insert_char('a');
        input.insert_char('b');
        input.cursor_left(); // cursor col 1
        input.insert_newline();
        assert_eq!(input.lines(), &["a", "b"]);
        assert_eq!(input.cursor_row(), 1);
        assert_eq!(input.cursor_col(), 0);
    }

    #[test]
    fn cursor_navigation_wraps_across_lines() {
        let mut input = InputArea::new();
        input.insert_char('a');
        input.insert_newline();
        input.insert_char('b');
        assert_eq!(input.cursor_row(), 1);
        // move to the start of line 1
        input.cursor_left();
        input.cursor_left();
        assert_eq!(input.cursor_row(), 0);
        assert_eq!(input.cursor_col(), 1);
        input.cursor_right();
        assert_eq!(input.cursor_row(), 1);
        assert_eq!(input.cursor_col(), 0);
    }

    #[test]
    fn empty_buffer_is_empty() {
        let input = InputArea::new();
        assert!(input.is_empty());
    }

    #[test]
    fn insert_str_pastes_multiline_text_atomically() {
        let mut input = InputArea::new();
        input.insert_str("FOO\n\nBAR");
        assert_eq!(input.lines(), &["FOO", "", "BAR"]);
        // The cursor lands at the end of the pasted text.
        assert_eq!((input.cursor_row(), input.cursor_col()), (2, 3));
    }

    #[test]
    fn insert_str_splits_at_the_cursor() {
        let mut input = InputArea::new();
        input.insert_char('a');
        input.insert_char('b');
        input.cursor_left(); // between a and b
        input.insert_str("X\nY");
        assert_eq!(input.lines(), &["aX", "Yb"]);
        assert_eq!((input.cursor_row(), input.cursor_col()), (1, 1));
    }

    #[test]
    fn insert_str_single_line_is_just_typing() {
        let mut input = InputArea::new();
        input.insert_str("hello");
        assert_eq!(input.text(), "hello");
        assert_eq!(input.cursor_col(), 5);
    }

    #[test]
    fn set_text_replaces_the_buffer_and_parks_at_the_end() {
        let mut input = InputArea::new();
        input.insert_str("old");
        input.set_text("a\nbc");
        assert_eq!(input.lines(), &["a", "bc"]);
        assert_eq!((input.cursor_row(), input.cursor_col()), (1, 2));
        // Empty string keeps one (empty) line.
        input.set_text("");
        assert_eq!(input.lines(), &[""]);
        assert_eq!((input.cursor_row(), input.cursor_col()), (0, 0));
    }

    #[test]
    fn wrap_keeps_short_lines_on_one_segment() {
        let segments = wrap_input_line("hello world", 80);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "hello world");
        assert_eq!((segments[0].start, segments[0].end), (0, 11));
    }

    #[test]
    fn wrap_breaks_at_the_last_whitespace() {
        // "alpha beta gamma" (16 chars) at width 11: "alpha beta" then
        // "gamma" (the break prefers the last whitespace in the limit).
        let segments = wrap_input_line("alpha beta gamma", 11);
        let texts: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["alpha beta", "gamma"]);
        // The second segment starts after the whitespace that was skipped.
        assert_eq!(segments[1].start, 11);
    }

    #[test]
    fn wrap_hard_breaks_a_word_longer_than_the_width() {
        let segments = wrap_input_line("abcdefghij", 4);
        let texts: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["abcd", "efgh", "ij"]);
        assert_eq!((segments[1].start, segments[1].end), (4, 8));
    }

    #[test]
    fn wrapped_cursor_maps_across_segments() {
        let lines = ["alpha beta gamma".to_string()];
        // Columns 12.. land on the second display row (past "alpha beta ").
        assert_eq!(wrapped_cursor_position(&lines, 0, 0, 11), (0, 0));
        assert_eq!(wrapped_cursor_position(&lines, 0, 11, 11), (1, 0));
        assert_eq!(wrapped_cursor_position(&lines, 0, 15, 11), (1, 4));
    }

    #[test]
    fn wrapped_cursor_maps_across_logical_lines() {
        let lines = ["one two three".to_string(), "short".to_string()];
        // "one two three" wraps to two rows at width 8, so the second
        // logical line starts at display row 2.
        assert_eq!(wrapped_cursor_position(&lines, 1, 2, 8), (2, 2));
    }

    #[test]
    fn wrapped_cursor_at_end_of_a_wrapped_line() {
        let lines = ["alpha beta".to_string()];
        // The cursor past the end of the last segment clamps to its text.
        assert_eq!(wrapped_cursor_position(&lines, 0, 10, 20), (0, 10));
    }
}
