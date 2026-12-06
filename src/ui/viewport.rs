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
    /// An agent thought (dimmed, collapsible). `collapsed` is flipped by the
    /// user; `duration_ms` is stamped once the block is sealed (`None` while
    /// it is still open).
    Thought {
        text: String,
        collapsed: bool,
        duration_ms: Option<u64>,
    },
    /// A tool call (collapsible, rendered inline). `kind` is the ACP tool
    /// kind (`read` / `edit` / `execute` / ...); it picks the header icon.
    /// `title` is the agent's human-readable text (e.g. "Reading foo.txt").
    /// `status` is the raw agent status string, updated in place by
    /// `tool_call_update` notifications. `params` is the pre-formatted tool
    /// input (from the ACP `rawInput`), shown in the expanded detail.
    ToolCall {
        id: String,
        kind: String,
        name: String,
        title: String,
        status: String,
        params: Option<String>,
        collapsed: bool,
    },
    /// A UI system message (red when an error).
    System { text: String, error: bool },
}

impl Line {
    pub fn text(&self) -> &str {
        match self {
            Line::Assistant { text }
            | Line::User { text }
            | Line::Thought { text, .. }
            | Line::System { text, .. } => text,
            Line::ToolCall { name, title, .. } => {
                if !name.is_empty() {
                    name
                } else {
                    title
                }
            }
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

/// The kind of a rendered row (used by the renderer to pick a style).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A blank separator row between two blocks.
    Separator,
    /// A user message.
    User,
    /// An assistant response.
    Assistant,
    /// The header row of a thought block ("▾ Thinking (2s)").
    ThoughtHeader,
    /// The body of an expanded thought block (indented).
    ThoughtBody,
    /// The header row of a tool-call block ("▸ 🔍 Searching for X").
    ToolCallHeader,
    /// The body of an expanded tool-call block (indented).
    ToolCallBody,
    /// A system message (dimmed).
    SystemNormal,
    /// An error system message (red).
    SystemError,
}

/// A rendered row: the text plus a styling hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayRow {
    /// Index of the logical line this row belongs to (`None` for separators).
    pub line_idx: Option<usize>,
    /// The row's kind.
    pub kind: RowKind,
    /// The row text (wrapped to width).
    pub text: String,
    /// The raw tool status (only set on [`RowKind::ToolCallHeader`] rows; the
    /// renderer colors the label by it).
    pub status: Option<String>,
}

/// The header text for a thought block: chevron + "Thinking" + duration.
/// `live_ms` feeds the header while the block is open — sealed blocks always
/// render their stamped `duration_ms`.
fn thought_header_text(collapsed: bool, duration_ms: Option<u64>, live_ms: Option<u64>) -> String {
    let chevron = if collapsed { "▸" } else { "▾" };
    let suffix = match duration_ms.or(live_ms) {
        Some(ms) => {
            let secs = ms / 1000;
            if secs == 0 {
                " (<1s)".to_string()
            } else {
                format!(" ({secs}s)")
            }
        }
        None => String::new(),
    };
    format!("{chevron} Thinking{suffix}")
}

/// Wrapped lines with trailing blank rows dropped. Blank rows *inside* the
/// text (paragraph breaks) are preserved.
fn wrapped_lines_keep_paragraphs(text: &str, width: usize) -> Vec<String> {
    let mut lines = wrap_text(text, width);
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines
}

/// Pushes one or more body rows for a non-thought line (wrapped to width).
fn body_rows(rows: &mut Vec<DisplayRow>, line_idx: usize, kind: RowKind, text: &str, width: usize) {
    for wrapped in wrapped_lines_keep_paragraphs(text, width) {
        rows.push(DisplayRow {
            line_idx: Some(line_idx),
            kind,
            text: wrapped,
            status: None,
        });
    }
}

/// Pushes the header row of a thought block, plus indented body rows when
/// expanded.
fn thought_rows(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    line: &Line,
    width: usize,
    live_ms: Option<u64>,
) {
    let Line::Thought {
        text,
        collapsed,
        duration_ms,
    } = line
    else {
        unreachable!("thought_rows called with a non-thought line");
    };
    rows.push(DisplayRow {
        line_idx: Some(line_idx),
        kind: RowKind::ThoughtHeader,
        text: thought_header_text(*collapsed, *duration_ms, live_ms),
        status: None,
    });
    if !collapsed {
        let body_width = width.saturating_sub(2).max(1);
        for wrapped in wrapped_lines_keep_paragraphs(text, body_width) {
            rows.push(DisplayRow {
                line_idx: Some(line_idx),
                kind: RowKind::ThoughtBody,
                text: format!("  {wrapped}"),
                status: None,
            });
        }
    }
}

/// The icon for a tool kind (the ACP `kind` field). Unknown kinds get a
/// generic wrench.
fn tool_icon(kind: &str) -> &'static str {
    match kind.to_lowercase().as_str() {
        "read" => "📖",
        "edit" => "✏️",
        "delete" => "🗑️",
        "move" => "📦",
        "search" => "🔍",
        "execute" => "⚡",
        "think" => "🧠",
        "fetch" => "🌐",
        "switch_mode" => "🔄",
        _ => "🔧",
    }
}

/// The header label for a tool call: the agent's title (e.g. "Reading
/// foo.txt"), falling back to the tool name, then a generic label.
fn tool_label<'a>(name: &'a str, title: &'a str) -> &'a str {
    if !title.is_empty() {
        title
    } else if !name.is_empty() {
        name
    } else {
        "tool call"
    }
}

/// Pushes the header row of a tool-call block, plus indented body rows when
/// expanded (the status, and the tool name when the header shows the title).
fn tool_call_rows(rows: &mut Vec<DisplayRow>, line_idx: usize, line: &Line, width: usize) {
    let Line::ToolCall {
        kind,
        name,
        title,
        status,
        params,
        collapsed,
        ..
    } = line
    else {
        unreachable!("tool_call_rows called with a non-tool-call line");
    };
    let chevron = if *collapsed { "▸" } else { "▾" };
    rows.push(DisplayRow {
        line_idx: Some(line_idx),
        kind: RowKind::ToolCallHeader,
        text: format!("{chevron} {} {}", tool_icon(kind), tool_label(name, title)),
        status: Some(status.clone()),
    });
    if !collapsed {
        let body_width = width.saturating_sub(2).max(1);
        // Status, then the tool name when the header already shows the title
        // (so detail is never repeated), then the tool's input parameters.
        let mut body = vec![format!("status: {status}")];
        if !name.is_empty() && title != name {
            body.push(format!("tool: {name}"));
        }
        if let Some(params) = params {
            for (i, param_line) in params.lines().enumerate() {
                // Label the first parameter line; continuation lines stay
                // indented under it.
                let text = if i == 0 {
                    format!("params: {param_line}")
                } else {
                    param_line.to_string()
                };
                body.push(text);
            }
        }
        for text in body {
            for wrapped in wrap_text(&text, body_width) {
                rows.push(DisplayRow {
                    line_idx: Some(line_idx),
                    kind: RowKind::ToolCallBody,
                    text: format!("  {wrapped}"),
                    status: None,
                });
            }
        }
    }
}

/// The scrollable, bounded message viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewport {
    lines: Vec<Line>,
    /// Display-row offset from the bottom (0 = pinned to the newest content).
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
    /// user's reading position is preserved. Tool-call lines are never
    /// dropped for being empty (their header falls back to a generic label).
    pub fn push(&mut self, line: Line, width: usize) {
        if line.text().trim().is_empty() && !matches!(line, Line::ToolCall { .. }) {
            return;
        }
        let old_total = self.row_count(width);
        let pinned = self.is_pinned();
        self.lines.push(line);
        while self.lines.len() > self.limit {
            self.lines.remove(0);
        }
        if pinned {
            self.scroll = 0;
        } else {
            let new_total = self.row_count(width);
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

    /// Scroll up (reveal older content) by `n` display rows.
    pub fn scroll_up(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_add(n.max(1));
    }

    /// Scroll down (towards the newest content) by `n` display rows.
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Scroll to the very bottom (pinned).
    pub fn pin_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// Scroll so the oldest line is visible (bottom of the buffer).
    pub fn scroll_to_top(&mut self, width: usize) {
        let total = self.row_count(width);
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

    /// The rendered rows for `width` columns: a separator row between blocks,
    /// wrapped body rows for each line, and — for thought blocks — a header
    /// row plus indented body rows when expanded. Empty segments are skipped.
    /// `live_ms` is the elapsed time of the currently open thought block
    /// (its header shows it live; sealed blocks show their stamped duration).
    pub fn display_rows(&self, width: usize, live_ms: Option<u64>) -> Vec<DisplayRow> {
        let wrap_width = width.max(1);
        let mut rows = Vec::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                rows.push(DisplayRow {
                    line_idx: None,
                    kind: RowKind::Separator,
                    text: String::new(),
                    status: None,
                });
            }
            match line {
                Line::Assistant { text } => {
                    body_rows(&mut rows, i, RowKind::Assistant, text, wrap_width);
                }
                Line::User { text } => body_rows(&mut rows, i, RowKind::User, text, wrap_width),
                Line::System { text, error } => {
                    let kind = if *error {
                        RowKind::SystemError
                    } else {
                        RowKind::SystemNormal
                    };
                    body_rows(&mut rows, i, kind, text, wrap_width);
                }
                Line::Thought { .. } => thought_rows(&mut rows, i, line, wrap_width, live_ms),
                Line::ToolCall { .. } => tool_call_rows(&mut rows, i, line, wrap_width),
            }
        }
        rows
    }

    /// Number of rendered rows for `width` columns.
    pub fn row_count(&self, width: usize) -> usize {
        self.display_rows(width, None).len()
    }

    /// Stamps the elapsed duration onto the last line when it is (and is
    /// still) an open thought block. A sealed block keeps its duration.
    pub fn seal_last_thought(&mut self, duration_ms: u64) {
        if let Some(Line::Thought {
            duration_ms: slot, ..
        }) = self.lines.last_mut()
        {
            if slot.is_none() {
                *slot = Some(duration_ms);
            }
        }
    }

    /// Flips the collapsed state of the collapsible block (thought or
    /// tool call) at `index`, if it is one.
    pub fn toggle_collapsed_at(&mut self, index: usize) {
        match self.lines.get_mut(index) {
            Some(Line::Thought { collapsed, .. }) | Some(Line::ToolCall { collapsed, .. }) => {
                *collapsed = !*collapsed;
            }
            _ => {}
        }
    }

    /// Updates the tool-call line with `tool_call_id` in place (title, status
    /// and optionally params), preserving the reading position. `params:
    /// Some(..)` replaces the stored parameters; `None` leaves them unchanged.
    /// Returns `false` when no such line exists (the caller should push a new
    /// one).
    pub fn update_tool_call(
        &mut self,
        tool_call_id: &str,
        title: Option<&str>,
        status: &str,
        params: Option<String>,
        width: usize,
    ) -> bool {
        let Some(index) = self
            .lines
            .iter()
            .position(|l| matches!(l, Line::ToolCall { id, .. } if id == tool_call_id))
        else {
            return false;
        };
        let old_total = self.row_count(width);
        let pinned = self.is_pinned();
        if let Some(Line::ToolCall {
            title: title_slot,
            status: status_slot,
            params: params_slot,
            ..
        }) = self.lines.get_mut(index)
        {
            if let Some(title) = title {
                if !title.is_empty() {
                    *title_slot = title.to_string();
                }
            }
            *status_slot = status.to_string();
            if let Some(params) = params {
                *params_slot = Some(params);
            }
        }
        if !pinned {
            let new_total = self.row_count(width);
            if new_total > old_total {
                self.scroll += new_total - old_total;
            }
        }
        true
    }

    /// Sets every thought block to the given collapsed state.
    pub fn set_all_thoughts_collapsed(&mut self, collapsed: bool) {
        for line in self.lines.iter_mut() {
            if let Line::Thought {
                collapsed: slot, ..
            } = line
            {
                *slot = collapsed;
            }
        }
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
        let old_total = self.row_count(width);
        if let Some(line) = self.lines.last_mut() {
            match line {
                Line::Assistant { text: t } | Line::Thought { text: t, .. } => t.push_str(text),
                _ => unreachable!("guarded by kind match"),
            }
        }
        if !self.is_pinned() {
            let new_total = self.row_count(width);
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
        // A new block adds a separator row + one body row (2 rows).
        assert_eq!(vp.scroll_offset(), before + 2);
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
                collapsed: false,
                duration_ms: None,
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
    fn display_row_count_accounts_for_wrap() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Assistant {
                text: "aaaa bbbb cccc dddd".to_string(),
            },
            10,
        );
        assert_eq!(vp.row_count(10), 2);
        assert_eq!(vp.row_count(80), 1);
    }

    #[test]
    fn separators_appear_between_blocks_and_not_at_the_start() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::User {
                text: "hello".to_string(),
            },
            80,
        );
        assert_eq!(vp.display_rows(80, None).len(), 1);
        vp.push(
            Line::Assistant {
                text: "hi".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].kind, RowKind::User);
        assert_eq!(rows[1].kind, RowKind::Separator);
        assert_eq!(rows[2].kind, RowKind::Assistant);
    }

    #[test]
    fn collapsed_thought_shows_only_a_header() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "deep thoughts".to_string(),
                collapsed: true,
                duration_ms: Some(1500),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::ThoughtHeader);
        assert!(rows[0].text.contains("▸"));
        assert!(rows[0].text.contains("Thinking"));
        assert!(rows[0].text.contains("(1s)"));
    }

    #[test]
    fn expanded_thought_shows_header_and_indented_body() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "deep thoughts".to_string(),
                collapsed: false,
                duration_ms: None,
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, RowKind::ThoughtHeader);
        assert_eq!(rows[0].text, "▾ Thinking");
        assert_eq!(rows[1].kind, RowKind::ThoughtBody);
        assert_eq!(rows[1].text, "  deep thoughts");
    }

    #[test]
    fn open_thought_header_shows_live_duration() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "hmm".to_string(),
                collapsed: false,
                duration_ms: None,
            },
            80,
        );
        let rows = vp.display_rows(80, Some(4200));
        assert!(rows[0].text.contains("(4s)"));
    }

    #[test]
    fn sub_second_thought_shows_less_than_one_second() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "hm".to_string(),
                collapsed: true,
                duration_ms: Some(300),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert!(rows[0].text.contains("(<1s)"));
    }

    #[test]
    fn seal_last_thought_stamps_duration_once() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "hm".to_string(),
                collapsed: true,
                duration_ms: None,
            },
            80,
        );
        vp.seal_last_thought(1500);
        assert!(
            matches!(&vp.lines()[0], Line::Thought { duration_ms: Some(ms), .. } if *ms == 1500)
        );
        vp.seal_last_thought(999);
        assert!(
            matches!(&vp.lines()[0], Line::Thought { duration_ms: Some(ms), .. } if *ms == 1500)
        );
    }

    #[test]
    fn toggle_flips_one_block_and_global_toggle_sets_all() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "a".to_string(),
                collapsed: true,
                duration_ms: None,
            },
            80,
        );
        vp.push(
            Line::Thought {
                text: "b".to_string(),
                collapsed: true,
                duration_ms: None,
            },
            80,
        );
        vp.toggle_collapsed_at(0);
        assert!(matches!(
            &vp.lines()[0],
            Line::Thought {
                collapsed: false,
                ..
            }
        ));
        assert!(matches!(
            &vp.lines()[1],
            Line::Thought {
                collapsed: true,
                ..
            }
        ));
        vp.set_all_thoughts_collapsed(false);
        assert!(matches!(
            &vp.lines()[0],
            Line::Thought {
                collapsed: false,
                ..
            }
        ));
        assert!(matches!(
            &vp.lines()[1],
            Line::Thought {
                collapsed: false,
                ..
            }
        ));
    }

    fn tool_call(
        id: &str,
        kind: &str,
        name: &str,
        title: &str,
        status: &str,
        collapsed: bool,
    ) -> Line {
        Line::ToolCall {
            id: id.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            title: title.to_string(),
            status: status.to_string(),
            params: None,
            collapsed,
        }
    }

    #[test]
    fn blank_lines_between_paragraphs_are_preserved() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::User {
                text: "FOO\n\nBAR".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].text, "FOO");
        assert_eq!(rows[1].text, "");
        assert_eq!(rows[2].text, "BAR");
    }

    #[test]
    fn trailing_blank_lines_are_dropped() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Assistant {
                text: "hello\n\n".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "hello");
    }

    #[test]
    fn collapsed_tool_call_shows_only_a_header() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call(
                "c1",
                "search",
                "search",
                "Searching for X",
                "in_progress",
                true,
            ),
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::ToolCallHeader);
        // Kind icon + the agent's title text.
        assert!(
            rows[0].text.contains('🔍'),
            "missing icon: {}",
            rows[0].text
        );
        assert!(rows[0].text.contains("Searching for X"));
        assert_eq!(rows[0].status.as_deref(), Some("in_progress"));
    }

    #[test]
    fn tool_call_header_falls_back_to_name_then_generic() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "read", "read_file", "", "completed", true),
            80,
        );
        let rows = vp.display_rows(80, None);
        assert!(rows[0].text.contains("read_file"));

        vp.push(tool_call("c2", "other", "", "", "completed", true), 80);
        let rows = vp.display_rows(80, None);
        // The last row is the second tool call's header.
        assert!(rows.last().unwrap().text.contains("tool call"));
    }

    #[test]
    fn expanded_tool_call_shows_status_and_tool_name() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "execute", "run_command", "ls -la", "completed", false),
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].kind, RowKind::ToolCallHeader);
        assert_eq!(rows[1].kind, RowKind::ToolCallBody);
        assert_eq!(rows[1].text, "  status: completed");
        assert_eq!(rows[2].kind, RowKind::ToolCallBody);
        assert_eq!(rows[2].text, "  tool: run_command");
    }

    #[test]
    fn expanded_tool_call_without_name_omits_tool_row() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "read", "", "Reading foo.txt", "completed", false),
            80,
        );
        let rows = vp.display_rows(80, None);
        // Header + status only (no name to repeat).
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].text, "  status: completed");
    }

    #[test]
    fn expanded_tool_call_shows_params() {
        let mut vp = Viewport::new(50);
        let mut call = tool_call(
            "c1",
            "read",
            "read_file",
            "Reading foo.txt",
            "completed",
            false,
        );
        if let Line::ToolCall { params, .. } = &mut call {
            *params = Some("path: foo.txt\nlimit: 100".to_string());
        }
        vp.push(call, 80);
        let rows = vp.display_rows(80, None);
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert!(texts.contains(&"  status: completed"));
        assert!(texts.contains(&"  params: path: foo.txt"));
        assert!(texts.contains(&"  limit: 100"));
    }

    #[test]
    fn collapsed_tool_call_hides_params() {
        let mut vp = Viewport::new(50);
        let mut call = tool_call(
            "c1",
            "read",
            "read_file",
            "Reading foo.txt",
            "completed",
            true,
        );
        if let Line::ToolCall { params, .. } = &mut call {
            *params = Some("path: foo.txt".to_string());
        }
        vp.push(call, 80);
        let rows = vp.display_rows(80, None);
        // Collapsed: header only, no params.
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::ToolCallHeader);
    }

    #[test]
    fn update_tool_call_updates_in_place() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "execute", "run_command", "ls", "in_progress", true),
            80,
        );
        assert!(vp.update_tool_call(
            "c1",
            Some("ls -la"),
            "completed",
            Some("command: ls -la".to_string()),
            80
        ));
        assert!(matches!(
            &vp.lines()[0],
            Line::ToolCall {
                title,
                status,
                params: Some(p),
                ..
            } if title == "ls -la" && status == "completed" && p == "command: ls -la"
        ));
        // Passing None leaves params unchanged.
        assert!(vp.update_tool_call("c1", None, "failed", None, 80));
        assert!(matches!(
            &vp.lines()[0],
            Line::ToolCall { params: Some(p), .. } if p == "command: ls -la"
        ));
        // Unknown id reports false.
        assert!(!vp.update_tool_call("nope", None, "completed", None, 80));
    }

    #[test]
    fn toggle_collapsed_at_flips_tool_calls_too() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "read", "read_file", "Reading", "completed", true),
            80,
        );
        vp.toggle_collapsed_at(0);
        assert!(matches!(
            &vp.lines()[0],
            Line::ToolCall {
                collapsed: false,
                ..
            }
        ));
        // Toggling a non-collapsible line is a no-op.
        vp.push(
            Line::Assistant {
                text: "hi".to_string(),
            },
            80,
        );
        vp.toggle_collapsed_at(1);
        assert!(matches!(&vp.lines()[1], Line::Assistant { .. }));
    }

    #[test]
    fn empty_tool_call_is_still_pushed() {
        let mut vp = Viewport::new(50);
        vp.push(tool_call("c1", "other", "", "", "in_progress", true), 80);
        assert_eq!(vp.lines().len(), 1);
    }
}
