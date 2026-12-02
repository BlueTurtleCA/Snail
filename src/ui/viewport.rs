//! The message viewport: a bounded, scrollable list of typed lines.
//!
//! Pure state + pure wrapping logic (no I/O), so the rendering and scrolling
//! behaviour is unit-testable. Wrapping is character-based.

/// A single viewport line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// An assistant message (plain text).
    Assistant { text: String },
    /// The user's own message (distinct face).
    User { text: String },
    /// An agent thought (dimmed, collapsible).
    Thought { text: String },
    /// A UI system message (red when an error).
    System { text: String, error: bool },
}

impl Line {
    pub fn text(&self) -> &str {
        match self {
            Line::Assistant { text }
            | Line::User { text }
            | Line::Thought { text }
            | Line::System { text, .. } => text,
        }
    }
}

/// The streaming kind of a plain-text line: assistant messages vs agent
/// thoughts. Streamed chunks accumulate on the line of the matching kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Assistant,
    Thought,
}

impl StreamKind {
    fn matches(self, line: &Line) -> bool {
        matches!(
            (self, line),
            (StreamKind::Assistant, Line::Assistant { .. })
                | (StreamKind::Thought, Line::Thought { .. })
        )
    }
}

/// The scrollable, bounded message viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewport {
    lines: Vec<Line>,
    /// Display-line offset from the bottom (0 = pinned to the newest content).
    scroll: usize,
    /// Maximum number of logical lines kept (oldest are dropped).
    limit: usize,
}

impl Default for Viewport {
    fn default() -> Self {
        Self::new(500)
    }
}

impl Viewport {
    pub fn new(limit: usize) -> Self {
        Self {
            lines: Vec::new(),
            scroll: 0,
            limit: limit.max(1),
        }
    }

    /// Append a line. The viewport stays pinned (scroll = 0) when already
    /// pinned; otherwise the scroll offset grows with the new content so the
    /// user's reading position is preserved.
    pub fn push(&mut self, line: Line, width: usize) {
        if line.text().trim().is_empty() {
            return;
        }
        let old_total = self.display_line_count(width);
        let pinned = self.is_pinned();
        self.lines.push(line);
        while self.lines.len() > self.limit {
            self.lines.remove(0);
        }
        if pinned {
            self.scroll = 0;
        } else {
            let new_total = self.display_line_count(width);
            if new_total > old_total {
                self.scroll += new_total - old_total;
            }
        }
    }

    /// Pinned means scroll == 0.
    pub fn is_pinned(&self) -> bool {
        self.scroll == 0
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    /// Scroll up (reveal older content) by `n` display lines.
    pub fn scroll_up(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_add(n.max(1));
    }

    /// Scroll down (towards the newest content) by `n` display lines.
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Scroll to the very bottom (pinned).
    pub fn pin_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// Scroll so the oldest line is visible (bottom of the buffer).
    pub fn scroll_to_top(&mut self, width: usize) {
        let total = self.display_line_count(width);
        self.scroll = total.saturating_sub(1);
    }

    /// All logical lines, oldest first.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// Number of logical lines kept.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The wrapped display lines for `width` columns: each entry is
    /// `(logical_line_index, segment_text)`. Empty segments are skipped.
    pub fn display_lines(&self, width: usize) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let wrap_width = width.max(1);
        for (i, line) in self.lines.iter().enumerate() {
            for wrapped in wrap_text(line.text(), wrap_width) {
                if !wrapped.trim().is_empty() {
                    out.push((i, wrapped));
                }
            }
        }
        out
    }

    /// Number of wrapped display lines for `width` columns.
    pub fn display_line_count(&self, width: usize) -> usize {
        self.display_lines(width).len()
    }

    /// The last line's text, if any.
    pub fn last_text(&self) -> Option<&str> {
        self.lines.last().map(|l| l.text())
    }

    /// Appends `text` to the last line if it is of the given streaming kind
    /// (i.e. streamed chunks accumulate into one line). Reading-position
    /// preservation mirrors [`Viewport::push`]. Returns `false` when the last
    /// line is not of the matching kind (or there is none) — the caller
    /// should then push a new line instead.
    pub fn append_text_to_last(&mut self, kind: StreamKind, text: &str, width: usize) -> bool {
        if !matches!(self.lines.last(), Some(line) if kind.matches(line)) {
            return false;
        }
        let old_total = self.display_line_count(width);
        if let Some(line) = self.lines.last_mut() {
            match line {
                Line::Assistant { text: t } | Line::Thought { text: t } => t.push_str(text),
                _ => unreachable!("guarded by kind match"),
            }
        }
        if !self.is_pinned() {
            let new_total = self.display_line_count(width);
            if new_total > old_total {
                self.scroll += new_total - old_total;
            }
        }
        true
    }
}

/// Wraps `text` to `width` columns (character-based, splitting at the
/// last whitespace before the limit when possible).
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    for logical in text.split('\n') {
        if logical.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut remaining = logical.to_string();
        while remaining.chars().count() > width {
            let cut = match remaining
                .char_indices()
                .filter(|(i, _)| *i <= width)
                .map(|(i, c)| i + c.len_utf8())
                .collect::<Vec<_>>()
                .last()
            {
                Some(b) => *b,
                None => remaining.len(),
            };
            // Prefer the last whitespace in the first `width` chars.
            let head = &remaining[..cut];
            let whitespace_break = head
                .rfind(char::is_whitespace)
                .map(|i| i + 1)
                .filter(|&i| i < cut);
            let break_at = whitespace_break.unwrap_or(cut);
            lines.push(remaining[..break_at].trim_end().to_string());
            remaining = remaining[break_at..].trim_start().to_string();
        }
        lines.push(remaining);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_text_breaks_long_lines() {
        let wrapped = wrap_text("aaaa bbbb cccc", 7);
        assert!(wrapped.len() >= 2);
        for line in &wrapped {
            assert!(line.chars().count() <= 7, "line too long: {line:?}");
        }
        assert!(wrapped.join(" ").replace(' ', "").contains("aaa"));
    }

    #[test]
    fn wrap_text_handles_empty_and_short_lines() {
        assert_eq!(wrap_text("", 10), vec![""]);
        assert_eq!(wrap_text("hi", 10), vec!["hi"]);
    }

    #[test]
    fn push_respects_limit() {
        let mut vp = Viewport::new(3);
        for i in 0..6 {
            vp.push(
                Line::Assistant {
                    text: format!("msg {i}"),
                },
                80,
            );
        }
        assert_eq!(vp.lines().len(), 3);
        assert_eq!(vp.lines()[0].text(), "msg 3");
    }

    #[test]
    fn scroll_up_then_down_returns_to_pinned() {
        let mut vp = Viewport::new(50);
        for i in 0..10 {
            vp.push(
                Line::Assistant {
                    text: format!("msg {i}"),
                },
                80,
            );
        }
        vp.scroll_up(2);
        assert_eq!(vp.scroll_offset(), 2);
        assert!(!vp.is_pinned());
        vp.scroll_down(2);
        assert!(vp.is_pinned());
    }

    #[test]
    fn push_keeps_reading_position_when_unpinned() {
        let mut vp = Viewport::new(50);
        for i in 0..10 {
            vp.push(
                Line::Assistant {
                    text: format!("msg {i}"),
                },
                80,
            );
        }
        vp.scroll_up(3);
        let before = vp.scroll_offset();
        vp.push(
            Line::Assistant {
                text: "new line".to_string(),
            },
            80,
        );
        assert_eq!(vp.scroll_offset(), before + 1);
    }

    #[test]
    fn empty_line_is_dropped() {
        let mut vp = Viewport::new(10);
        vp.push(
            Line::Assistant {
                text: "   ".to_string(),
            },
            80,
        );
        assert!(vp.lines().is_empty());
    }

    #[test]
    fn append_to_last_appends_onto_matching_kind_line() {
        let mut vp = Viewport::new(10);
        vp.push(
            Line::Assistant {
                text: "hello".to_string(),
            },
            80,
        );
        assert!(vp.append_text_to_last(StreamKind::Assistant, " world", 80));
        assert_eq!(vp.lines().len(), 1);
        assert_eq!(vp.lines()[0].text(), "hello world");
    }

    #[test]
    fn append_to_last_refuses_mismatched_kind() {
        let mut vp = Viewport::new(10);
        vp.push(
            Line::Thought {
                text: "hmm".to_string(),
            },
            80,
        );
        // Assistant chunk must not be appended to a Thought line.
        assert!(!vp.append_text_to_last(StreamKind::Assistant, " text", 80));
        // Thought chunk is fine.
        assert!(vp.append_text_to_last(StreamKind::Thought, " hmm", 80));
        assert_eq!(vp.lines()[0].text(), "hmm hmm");
    }

    #[test]
    fn append_to_last_refuses_empty_viewport() {
        let mut vp = Viewport::new(10);
        assert!(!vp.append_text_to_last(StreamKind::Assistant, "text", 80));
    }

    #[test]
    fn display_line_count_accounts_for_wrap() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Assistant {
                text: "aaaa bbbb cccc dddd".to_string(),
            },
            10,
        );
        assert_eq!(vp.display_line_count(10), 2);
        assert_eq!(vp.display_line_count(80), 1);
    }
}
