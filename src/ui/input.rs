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
}
