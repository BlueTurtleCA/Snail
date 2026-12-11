//! The message viewport: a bounded, scrollable list of typed lines.
//!
//! Pure state + pure wrapping logic (no I/O), so the rendering and scrolling
//! behaviour is unit-testable. Wrapping is character-based. Assistant lines
//! optionally render through [`super::markdown`] (styled spans); every other
//! line kind stays verbatim.

use std::time::Duration;

use similar::{ChangeTag, TextDiff};

use crate::acp::events::ToolContent;

use super::markdown::TextSpan;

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
    /// `content` is the tool's output (diffs, text) from the ACP `content`
    /// blocks, also shown in the expanded detail.
    ToolCall {
        id: String,
        kind: String,
        name: String,
        title: String,
        status: String,
        params: Option<String>,
        content: Vec<ToolContent>,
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
    /// The half-height padding row above a user message band.
    UserBandTop,
    /// The half-height padding row below a user message band.
    UserBandBottom,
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
    /// A removed line of a tool-call diff (red).
    ToolCallDiffRemove,
    /// An added line of a tool-call diff (green).
    ToolCallDiffAdd,
    /// A system message (dimmed).
    SystemNormal,
    /// An error system message (red).
    SystemError,
}

/// A rendered row: the styled spans plus a styling hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayRow {
    /// Index of the logical line this row belongs to (`None` for separators).
    pub line_idx: Option<usize>,
    /// The row's kind.
    pub kind: RowKind,
    /// The row's styled spans (a single plain span for non-markdown rows).
    pub spans: Vec<TextSpan>,
    /// The raw tool status (only set on [`RowKind::ToolCallHeader`] rows; the
    /// renderer colors the label by it).
    pub status: Option<String>,
}

impl DisplayRow {
    /// A row made of a single plain (unstyled) span.
    pub fn plain(line_idx: Option<usize>, kind: RowKind, text: impl Into<String>) -> Self {
        Self {
            line_idx,
            kind,
            spans: vec![TextSpan::plain(text)],
            status: None,
        }
    }

    /// The concatenated row text (spans joined).
    pub fn text(&self) -> String {
        self.spans
            .iter()
            .map(|s| s.text.as_str())
            .collect::<String>()
    }
}

/// Formats a duration for the thought header: under a minute it stays
/// compact (`42s`, `<1s`); a minute or longer is spelled out (`1 minute 12
/// seconds`, `2 minutes`).
fn format_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs == 0 {
        "<1s".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        let minutes = secs / 60;
        let seconds = secs % 60;
        let mut parts = vec![format!(
            "{minutes} minute{}",
            if minutes == 1 { "" } else { "s" }
        )];
        if seconds > 0 {
            parts.push(format!(
                "{seconds} second{}",
                if seconds == 1 { "" } else { "s" }
            ));
        }
        parts.join(" ")
    }
}

/// The header text for a thought block: chevron + "Thinking" + duration.
/// `live_ms` feeds the header while the block is open — sealed blocks always
/// render their stamped `duration_ms`.
fn thought_header_text(collapsed: bool, duration_ms: Option<u64>, live_ms: Option<u64>) -> String {
    let chevron = if collapsed { "▸" } else { "▾" };
    let suffix = match duration_ms.or(live_ms) {
        Some(ms) => format!(" ({})", format_duration(ms)),
        None => String::new(),
    };
    format!("{chevron} Thinking{suffix}")
}

/// Re-stamps the header of every open (duration-less) thought block in a
/// cached layout for a new `live_ms` — the only part of a layout that
/// changes while the live thought timer ticks, so the rest of the cache
/// stays valid.
fn restamp_open_thoughts(rows: &mut [DisplayRow], lines: &[Line], live_ms: Option<u64>) {
    for (i, line) in lines.iter().enumerate() {
        let Line::Thought {
            collapsed,
            duration_ms,
            ..
        } = line
        else {
            continue;
        };
        if duration_ms.is_some() {
            continue;
        }
        for row in rows.iter_mut() {
            if row.line_idx == Some(i) && row.kind == RowKind::ThoughtHeader {
                *row = DisplayRow::plain(
                    Some(i),
                    RowKind::ThoughtHeader,
                    thought_header_text(*collapsed, None, live_ms),
                );
            }
        }
    }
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
        rows.push(DisplayRow::plain(Some(line_idx), kind, wrapped));
    }
}

/// Pushes one body row per wrapped segment of `text`, each indented two
/// columns (the collapsible-block body indent).
fn push_wrapped_body(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    kind: RowKind,
    text: &str,
    body_width: usize,
) {
    for wrapped in wrap_text(text, body_width) {
        rows.push(DisplayRow::plain(
            Some(line_idx),
            kind,
            format!("  {wrapped}"),
        ));
    }
}

/// Prepends the two-column thought indent to a laid-out row (blank rows stay
/// blank).
fn indent_thought_spans(spans: &mut [TextSpan]) {
    if let Some(first) = spans.first_mut() {
        first.text.insert_str(0, "  ");
    }
}

/// Pushes the header row of a thought block, plus indented body rows when
/// expanded. With `markdown` on, the body renders through [`super::markdown`]
/// (styled spans); otherwise it stays verbatim text.
fn thought_rows(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    line: &Line,
    width: usize,
    live_ms: Option<u64>,
    markdown: bool,
) {
    let Line::Thought {
        text,
        collapsed,
        duration_ms,
    } = line
    else {
        unreachable!("thought_rows called with a non-thought line");
    };
    rows.push(DisplayRow::plain(
        Some(line_idx),
        RowKind::ThoughtHeader,
        thought_header_text(*collapsed, *duration_ms, live_ms),
    ));
    if !collapsed {
        let body_width = width.saturating_sub(2).max(1);
        if markdown {
            for mut spans in super::markdown::layout(text, body_width) {
                indent_thought_spans(&mut spans);
                rows.push(DisplayRow {
                    line_idx: Some(line_idx),
                    kind: RowKind::ThoughtBody,
                    spans,
                    status: None,
                });
            }
        } else {
            for wrapped in wrapped_lines_keep_paragraphs(text, body_width) {
                rows.push(DisplayRow::plain(
                    Some(line_idx),
                    RowKind::ThoughtBody,
                    format!("  {wrapped}"),
                ));
            }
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
        content,
        collapsed,
        ..
    } = line
    else {
        unreachable!("tool_call_rows called with a non-tool-call line");
    };
    let chevron = if *collapsed { "▸" } else { "▾" };
    let mut header = DisplayRow::plain(
        Some(line_idx),
        RowKind::ToolCallHeader,
        format!("{chevron} {} {}", tool_icon(kind), tool_label(name, title)),
    );
    header.status = Some(status.clone());
    rows.push(header);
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
        for text in &body {
            push_wrapped_body(rows, line_idx, RowKind::ToolCallBody, text, body_width);
        }
        push_tool_content_rows(rows, line_idx, content, body_width);
    }
}

/// Unchanged lines kept around each diff hunk when rendering a tool-call diff.
const DIFF_CONTEXT_LINES: usize = 3;
/// Cap on the number of changed (`-`/`+`) rows rendered per diff block; the
/// remainder collapses into a single truncation notice.
const MAX_DIFF_ROWS: usize = 400;
/// Diff timeout for pathological inputs (huge files): the algorithm gives up
/// and approximates instead of stalling the per-frame render loop.
const DIFF_TIMEOUT: Duration = Duration::from_millis(250);

/// Pushes the indented rows of a tool call's produced content: text output
/// (one `output:` label, then the text lines) and diffs (`path` header, then
/// a line-level diff: red `-` / green `+` changed lines with context).
fn push_tool_content_rows(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    content: &[ToolContent],
    body_width: usize,
) {
    for block in content {
        match block {
            ToolContent::Text { text } => {
                for (i, text_line) in text.lines().enumerate() {
                    let label = if i == 0 {
                        format!("output: {text_line}")
                    } else {
                        text_line.to_string()
                    };
                    push_wrapped_body(rows, line_idx, RowKind::ToolCallBody, &label, body_width);
                }
            }
            ToolContent::Diff {
                path,
                old_text,
                new_text,
            } => {
                push_wrapped_body(
                    rows,
                    line_idx,
                    RowKind::ToolCallBody,
                    &format!("diff: {path}"),
                    body_width,
                );
                push_diff_rows(
                    rows,
                    line_idx,
                    old_text.as_deref().unwrap_or(""),
                    new_text,
                    body_width,
                );
            }
        }
    }
}

/// Renders a line-level diff of `old`/`new` as indented rows: changed lines
/// as red `-` / green `+` rows, up to [`DIFF_CONTEXT_LINES`] unchanged lines
/// around each hunk, a `...` row between distant hunks, and a truncation
/// notice once [`MAX_DIFF_ROWS`] changed rows have been emitted. `old` is the
/// empty string for new files (ACP `oldText: null`), so everything renders
/// as `+` lines.
fn push_diff_rows(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    old: &str,
    new: &str,
    body_width: usize,
) {
    let diff = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(old, new);
    let changes: Vec<(ChangeTag, &str)> = diff
        .iter_all_changes()
        .map(|c| (c.tag(), strip_line_end(c.value())))
        .collect();
    // Indices of the changed entries. A run of more than
    // 2 * DIFF_CONTEXT_LINES unchanged entries between two changes splits
    // them into separate hunks (the context windows would not overlap);
    // shorter runs fold into the surrounding hunk.
    let changed: Vec<usize> = changes
        .iter()
        .enumerate()
        .filter(|(_, (tag, _))| *tag != ChangeTag::Equal)
        .map(|(i, _)| i)
        .collect();
    if changed.is_empty() {
        return;
    }
    let mut emitted = 0usize;
    let mut start = 0;
    let mut first_hunk = true;
    while start < changed.len() {
        let mut end = start;
        while end + 1 < changed.len()
            && changed[end + 1] - changed[end] - 1 <= 2 * DIFF_CONTEXT_LINES
        {
            end += 1;
        }
        if !first_hunk {
            rows.push(DisplayRow::plain(
                Some(line_idx),
                RowKind::ToolCallBody,
                "  ...".to_string(),
            ));
        }
        first_hunk = false;
        let from = changed[start].saturating_sub(DIFF_CONTEXT_LINES);
        let to = (changed[end] + 1 + DIFF_CONTEXT_LINES).min(changes.len());
        for &(tag, text) in changes.iter().take(to).skip(from) {
            if emitted >= MAX_DIFF_ROWS {
                let remaining = changed.len() - emitted;
                rows.push(DisplayRow::plain(
                    Some(line_idx),
                    RowKind::ToolCallBody,
                    format!("  ... {remaining} more changed lines - diff truncated"),
                ));
                return;
            }
            match tag {
                ChangeTag::Equal => {
                    push_diff_line(rows, line_idx, body_width, "", text, RowKind::ToolCallBody)
                }
                ChangeTag::Delete => {
                    emitted += 1;
                    push_diff_line(
                        rows,
                        line_idx,
                        body_width,
                        "- ",
                        text,
                        RowKind::ToolCallDiffRemove,
                    );
                }
                ChangeTag::Insert => {
                    emitted += 1;
                    push_diff_line(
                        rows,
                        line_idx,
                        body_width,
                        "+ ",
                        text,
                        RowKind::ToolCallDiffAdd,
                    );
                }
            }
        }
        start = end + 1;
    }
}

/// Pushes one diff row: the `prefix` (`"- "`, `"+ "` or `""` for context)
/// and the line text, wrapped like the other body rows.
fn push_diff_line(
    rows: &mut Vec<DisplayRow>,
    line_idx: usize,
    body_width: usize,
    prefix: &str,
    text: &str,
    kind: RowKind,
) {
    push_wrapped_body(rows, line_idx, kind, &format!("{prefix}{text}"), body_width);
}

/// Strips the line terminator `similar` keeps on each change value (line
/// diffs preserve the original `\n` / `\r\n`).
fn strip_line_end(line: &str) -> &str {
    let without_lf = line.strip_suffix('\n').unwrap_or(line);
    without_lf.strip_suffix('\r').unwrap_or(without_lf)
}

/// The cached layout: the rendered rows for one width, laid out with one
/// `live_ms` value. Every mutation that changes the rows drops the cache
/// (see [`Viewport::invalidate`]), so a hit is always current.
#[derive(Debug, Clone)]
struct LayoutCache {
    width: usize,
    live_ms: Option<u64>,
    rows: Vec<DisplayRow>,
}

/// The scrollable, bounded message viewport.
#[derive(Debug, Clone)]
pub struct Viewport {
    lines: Vec<Line>,
    /// Display-row offset from the bottom (0 = pinned to the newest content).
    scroll: usize,
    /// Maximum number of logical lines kept (oldest are dropped).
    limit: usize,
    /// Whether assistant lines render through the Markdown layout (`Ctrl+G`
    /// toggles this; raw mode shows the agent's verbatim text).
    markdown: bool,
    /// The cached `display_rows` output (interior mutability so the
    /// per-frame renderer can hit the cache through `&self`).
    layout: std::cell::RefCell<Option<LayoutCache>>,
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
            markdown: true,
            layout: std::cell::RefCell::new(None),
        }
    }

    /// Sets whether assistant lines render as Markdown.
    pub fn set_markdown(&mut self, markdown: bool) {
        self.markdown = markdown;
        self.invalidate();
    }

    /// Drops the cached layout (call after any mutation that changes rows).
    fn invalidate(&mut self) {
        *self.layout.borrow_mut() = None;
    }

    /// Whether assistant lines render as Markdown.
    pub fn markdown_enabled(&self) -> bool {
        self.markdown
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
        let overflow = self.lines.len().saturating_sub(self.limit);
        if overflow > 0 {
            self.lines.drain(..overflow);
        }
        self.invalidate();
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

    /// Clamps the scroll offset to the current row count (after content
    /// changes that shift row counts, e.g. toggling Markdown rendering).
    pub fn clamp_scroll(&mut self, width: usize) {
        let total = self.row_count(width);
        self.scroll = self.scroll.min(total.saturating_sub(1));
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
        if let Some(cached) = self.layout.borrow().as_ref() {
            if cached.width == wrap_width {
                if cached.live_ms == live_ms {
                    return cached.rows.clone();
                }
                // Only the live thought timer differs from the cached
                // layout: re-stamp the open thought's header instead of a
                // full re-layout.
                let mut rows = cached.rows.clone();
                restamp_open_thoughts(&mut rows, &self.lines, live_ms);
                return rows;
            }
        }
        let rows = self.layout_rows(wrap_width, live_ms);
        *self.layout.borrow_mut() = Some(LayoutCache {
            width: wrap_width,
            live_ms,
            rows: rows.clone(),
        });
        rows
    }

    /// The full layout for `wrap_width` columns (no cache involved).
    fn layout_rows(&self, wrap_width: usize, live_ms: Option<u64>) -> Vec<DisplayRow> {
        let mut rows = Vec::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                rows.push(DisplayRow::plain(None, RowKind::Separator, String::new()));
            }
            match line {
                Line::Assistant { text } => {
                    if self.markdown {
                        for spans in super::markdown::layout(text, wrap_width) {
                            rows.push(DisplayRow {
                                line_idx: Some(i),
                                kind: RowKind::Assistant,
                                spans,
                                status: None,
                            });
                        }
                    } else {
                        body_rows(&mut rows, i, RowKind::Assistant, text, wrap_width);
                    }
                }
                Line::User { text } => {
                    // A band with half-height padding rows above and below
                    // the text (the input box's edge treatment). The first
                    // text line carries the action chevron ("▾ "), the rest
                    // align under it with a two-space indent; every line
                    // wraps two columns narrower to make room for its prefix.
                    let mut wrapped = Vec::new();
                    for logical in text.split('\n') {
                        let width = wrap_width
                            .saturating_sub(super::render::USER_ROW_PREFIX_COLS)
                            .max(1);
                        wrapped.extend(wrap_text(logical, width));
                    }
                    while wrapped.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                        wrapped.pop();
                    }
                    if wrapped.is_empty() {
                        continue;
                    }
                    rows.push(DisplayRow::plain(
                        Some(i),
                        RowKind::UserBandTop,
                        String::new(),
                    ));
                    for (k, line_text) in wrapped.into_iter().enumerate() {
                        let text = if k == 0 {
                            format!("{} {line_text}", super::render::USER_ROW_CHEVRON)
                        } else if line_text.trim().is_empty() {
                            line_text
                        } else {
                            format!("  {line_text}")
                        };
                        rows.push(DisplayRow::plain(Some(i), RowKind::User, text));
                    }
                    rows.push(DisplayRow::plain(
                        Some(i),
                        RowKind::UserBandBottom,
                        String::new(),
                    ));
                }
                Line::System { text, error } => {
                    let kind = if *error {
                        RowKind::SystemError
                    } else {
                        RowKind::SystemNormal
                    };
                    body_rows(&mut rows, i, kind, text, wrap_width);
                }
                Line::Thought { .. } => {
                    thought_rows(&mut rows, i, line, wrap_width, live_ms, self.markdown)
                }
                Line::ToolCall { .. } => tool_call_rows(&mut rows, i, line, wrap_width),
            }
        }
        rows
    }

    /// Number of rendered rows for `width` columns (served from the layout
    /// cache when it matches).
    pub fn row_count(&self, width: usize) -> usize {
        if let Some(cached) = self.layout.borrow().as_ref() {
            if cached.width == width.max(1) {
                return cached.rows.len();
            }
        }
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
                self.invalidate();
            }
        }
    }

    /// Adjusts the scroll offset by the row-count change so the reading
    /// position is preserved (only called while unpinned; clamped at the
    /// bottom).
    fn preserve_scroll(&mut self, old_total: usize, width: usize) {
        let delta = self.row_count(width) as isize - old_total as isize;
        let next = self.scroll as isize + delta;
        self.scroll = if next <= 0 { 0 } else { next as usize };
    }

    /// Flips the collapsed state of the collapsible block (thought or
    /// tool call) at `index`, if it is one. The reading position is
    /// preserved while unpinned.
    pub fn toggle_collapsed_at(&mut self, index: usize, width: usize) {
        let old_total = self.row_count(width);
        let pinned = self.is_pinned();
        match self.lines.get_mut(index) {
            Some(Line::Thought { collapsed, .. }) | Some(Line::ToolCall { collapsed, .. }) => {
                *collapsed = !*collapsed;
            }
            _ => return,
        }
        self.invalidate();
        if !pinned {
            self.preserve_scroll(old_total, width);
        }
    }

    /// Updates the tool-call line with `tool_call_id` in place (title, status,
    /// optionally params and content), preserving the reading position.
    /// `params: Some(..)` replaces the stored parameters; `None` leaves them
    /// unchanged. `content: Some(..)` replaces the stored content (an update's
    /// content blocks replace the whole array); `None` leaves it unchanged.
    /// Returns `false` when no such line exists (the caller should push a new
    /// one).
    pub fn update_tool_call(
        &mut self,
        tool_call_id: &str,
        title: Option<&str>,
        status: &str,
        params: Option<String>,
        content: Option<Vec<ToolContent>>,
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
            content: content_slot,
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
            if let Some(content) = content {
                *content_slot = content;
            }
        }
        self.invalidate();
        if !pinned {
            let new_total = self.row_count(width);
            if new_total > old_total {
                self.scroll += new_total - old_total;
            }
        }
        true
    }

    /// Sets every thought block to the given collapsed state. The reading
    /// position is preserved while unpinned.
    pub fn set_all_thoughts_collapsed(&mut self, collapsed: bool, width: usize) {
        let old_total = self.row_count(width);
        let pinned = self.is_pinned();
        for line in self.lines.iter_mut() {
            if let Line::Thought {
                collapsed: slot, ..
            } = line
            {
                *slot = collapsed;
            }
        }
        self.invalidate();
        if !pinned {
            self.preserve_scroll(old_total, width);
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
        self.invalidate();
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
        // Slice walk (no clones per segment): `remaining` borrows from
        // `logical` for the whole loop.
        let mut remaining = logical;
        while remaining.chars().count() > width {
            // The byte offset just past the first `width` chars (the start
            // of the next one, or the end of the string).
            let cut = remaining
                .char_indices()
                .nth(width)
                .map(|(i, _)| i)
                .unwrap_or(remaining.len());
            // Prefer the last whitespace in the first `width` chars.
            let head = &remaining[..cut];
            let whitespace_break = head
                .rfind(char::is_whitespace)
                .map(|i| i + 1)
                .filter(|&i| i < cut);
            let break_at = whitespace_break.unwrap_or(cut);
            lines.push(remaining[..break_at].trim_end().to_string());
            remaining = remaining[break_at..].trim_start();
        }
        lines.push(remaining.to_string());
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
        // The user line is a band: a half-height padding row, the text, and
        // another padding row.
        assert_eq!(vp.display_rows(80, None).len(), 3);
        vp.push(
            Line::Assistant {
                text: "hi".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].kind, RowKind::UserBandTop);
        assert_eq!(rows[1].kind, RowKind::User);
        assert_eq!(rows[2].kind, RowKind::UserBandBottom);
        assert_eq!(rows[3].kind, RowKind::Separator);
        assert_eq!(rows[4].kind, RowKind::Assistant);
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
        assert!(rows[0].text().contains("▸"));
        assert!(rows[0].text().contains("Thinking"));
        assert!(rows[0].text().contains("(1s)"));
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
        assert_eq!(rows[0].text(), "▾ Thinking");
        assert_eq!(rows[1].kind, RowKind::ThoughtBody);
        assert_eq!(rows[1].text(), "  deep thoughts");
    }

    #[test]
    fn thought_markdown_renders_styled_spans() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "**bold** thought".to_string(),
                collapsed: false,
                duration_ms: None,
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].kind, RowKind::ThoughtBody);
        assert_eq!(rows[1].text(), "  bold thought");
        assert!(rows[1].spans.iter().any(|s| s.style.bold));
    }

    #[test]
    fn raw_mode_thought_body_stays_verbatim() {
        let mut vp = Viewport::new(50);
        vp.set_markdown(false);
        vp.push(
            Line::Thought {
                text: "**bold** thought".to_string(),
                collapsed: false,
                duration_ms: None,
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows[1].text(), "  **bold** thought");
        assert!(rows[1].spans.iter().all(|s| !s.style.bold));
    }

    #[test]
    fn collapsing_a_thought_preserves_the_reading_position() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::User {
                text: "hello".to_string(),
            },
            80,
        );
        vp.push(
            Line::Thought {
                text: "deep ".repeat(40),
                collapsed: false,
                duration_ms: Some(1000),
            },
            80,
        );
        vp.scroll_up(4);
        let scroll_before = vp.scroll_offset();
        let rows_before = vp.row_count(80);
        vp.toggle_collapsed_at(1, 80);
        let rows_after = vp.row_count(80);
        assert!(rows_after < rows_before);
        assert_eq!(
            vp.scroll_offset(),
            scroll_before.saturating_sub(rows_before - rows_after)
        );
    }

    #[test]
    fn expanding_a_thought_preserves_the_reading_position() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::User {
                text: "hello".to_string(),
            },
            80,
        );
        vp.push(
            Line::Thought {
                text: "deep ".repeat(40),
                collapsed: true,
                duration_ms: Some(1000),
            },
            80,
        );
        vp.scroll_up(1);
        let scroll_before = vp.scroll_offset();
        let rows_before = vp.row_count(80);
        vp.toggle_collapsed_at(1, 80);
        let rows_after = vp.row_count(80);
        assert!(rows_after > rows_before);
        assert_eq!(
            vp.scroll_offset(),
            scroll_before + (rows_after - rows_before)
        );
    }

    #[test]
    fn toggle_stays_pinned_when_pinned() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "deep ".repeat(40),
                collapsed: false,
                duration_ms: None,
            },
            80,
        );
        assert!(vp.is_pinned());
        vp.toggle_collapsed_at(0, 80);
        assert!(vp.is_pinned());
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
        assert!(rows[0].text().contains("(4s)"));
    }

    #[test]
    fn long_thought_duration_shows_minutes_and_seconds() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Thought {
                text: "hm".to_string(),
                collapsed: true,
                duration_ms: Some(72_000),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert!(rows[0].text().contains("(1 minute 12 seconds)"));

        vp.push(
            Line::Thought {
                text: "hm".to_string(),
                collapsed: true,
                duration_ms: Some(120_000),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert!(rows.last().unwrap().text().contains("(2 minutes)"));

        vp.push(
            Line::Thought {
                text: "hm".to_string(),
                collapsed: true,
                duration_ms: Some(61_000),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert!(rows.last().unwrap().text().contains("(1 minute 1 second)"));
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
        assert!(rows[0].text().contains("(<1s)"));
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
        vp.toggle_collapsed_at(0, 80);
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
        vp.set_all_thoughts_collapsed(false, 80);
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
            content: Vec::new(),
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
        // The band's two padding rows around the three text rows.
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].kind, RowKind::UserBandTop);
        assert_eq!(rows[1].text(), "▸ FOO");
        assert_eq!(rows[2].text(), "");
        assert_eq!(rows[3].text(), "  BAR");
        assert_eq!(rows[4].kind, RowKind::UserBandBottom);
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
        assert_eq!(rows[0].text(), "hello");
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
            rows[0].text().contains('🔍'),
            "missing icon: {}",
            rows[0].text()
        );
        assert!(rows[0].text().contains("Searching for X"));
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
        assert!(rows[0].text().contains("read_file"));

        vp.push(tool_call("c2", "other", "", "", "completed", true), 80);
        let rows = vp.display_rows(80, None);
        // The last row is the second tool call's header.
        assert!(rows.last().unwrap().text().contains("tool call"));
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
        assert_eq!(rows[1].text(), "  status: completed");
        assert_eq!(rows[2].kind, RowKind::ToolCallBody);
        assert_eq!(rows[2].text(), "  tool: run_command");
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
        assert_eq!(rows[1].text(), "  status: completed");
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
        let texts: Vec<String> = rows.iter().map(|r| r.text()).collect();
        assert!(texts.contains(&"  status: completed".to_string()));
        assert!(texts.contains(&"  params: path: foo.txt".to_string()));
        assert!(texts.contains(&"  limit: 100".to_string()));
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
            None,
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
        // Passing None leaves params and content unchanged.
        assert!(vp.update_tool_call("c1", None, "failed", None, None, 80));
        assert!(matches!(
            &vp.lines()[0],
            Line::ToolCall {
                params: Some(p),
                content,
                ..
            } if p == "command: ls -la" && content.is_empty()
        ));
        // Unknown id reports false.
        assert!(!vp.update_tool_call("nope", None, "completed", None, None, 80));
    }

    #[test]
    fn update_tool_call_replaces_content() {
        let mut vp = Viewport::new(50);
        let mut call = tool_call(
            "c1",
            "edit",
            "write_file",
            "Writing f.txt",
            "in_progress",
            true,
        );
        if let Line::ToolCall { content, .. } = &mut call {
            *content = vec![ToolContent::Text {
                text: "old".to_string(),
            }];
        }
        vp.push(call, 80);
        let new_content = vec![ToolContent::Diff {
            path: "f.txt".to_string(),
            old_text: None,
            new_text: "new".to_string(),
        }];
        assert!(vp.update_tool_call("c1", None, "completed", None, Some(new_content.clone()), 80));
        assert!(matches!(
            &vp.lines()[0],
            Line::ToolCall { content, .. } if *content == new_content
        ));
    }

    #[test]
    fn expanded_tool_call_renders_content_diff_and_output() {
        let mut vp = Viewport::new(50);
        let mut call = tool_call(
            "c1",
            "edit",
            "write_file",
            "Writing f.txt",
            "completed",
            false,
        );
        if let Line::ToolCall { content, .. } = &mut call {
            *content = vec![
                ToolContent::Text {
                    text: "first line\nsecond".to_string(),
                },
                ToolContent::Diff {
                    path: "f.txt".to_string(),
                    old_text: Some("before".to_string()),
                    new_text: "after".to_string(),
                },
            ];
        }
        vp.push(call, 80);
        let rows = vp.display_rows(80, None);
        let texts: Vec<String> = rows.iter().map(|r| r.text()).collect();
        assert!(texts.contains(&"  output: first line".to_string()));
        assert!(texts.contains(&"  second".to_string()));
        assert!(texts.contains(&"  diff: f.txt".to_string()));
        // The diff lines carry the remove/add row kinds.
        assert!(
            rows.iter()
                .any(|r| r.text() == "  - before" && r.kind == RowKind::ToolCallDiffRemove)
        );
        assert!(
            rows.iter()
                .any(|r| r.text() == "  + after" && r.kind == RowKind::ToolCallDiffAdd)
        );
    }

    /// Pushes a viewport with one expanded tool call whose content is a
    /// single diff block, and returns the rendered rows.
    fn diff_rows(old: Option<String>, new: String) -> Vec<DisplayRow> {
        let mut vp = Viewport::new(50);
        let mut call = tool_call(
            "c1",
            "edit",
            "write_file",
            "Writing f.txt",
            "completed",
            false,
        );
        if let Line::ToolCall { content, .. } = &mut call {
            *content = vec![ToolContent::Diff {
                path: "f.txt".to_string(),
                old_text: old,
                new_text: new,
            }];
        }
        vp.push(call, 80);
        vp.display_rows(80, None)
    }

    #[test]
    fn diff_renders_hunks_with_context_and_separators() {
        let old: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        let new = old
            .replace("line 2\n", "line TWO\n")
            .replace("line 10\n", "line TEN\n");
        let rows = diff_rows(Some(old), new);
        let texts: Vec<String> = rows.iter().map(|r| r.text()).collect();
        // Changed lines render with their prefixes.
        assert!(texts.contains(&"  - line 2".to_string()));
        assert!(texts.contains(&"  + line TWO".to_string()));
        assert!(texts.contains(&"  - line 10".to_string()));
        assert!(texts.contains(&"  + line TEN".to_string()));
        // Context lines around each hunk are present ...
        assert!(texts.contains(&"  line 1".to_string()));
        assert!(texts.contains(&"  line 5".to_string()));
        assert!(texts.contains(&"  line 12".to_string()));
        // ... but the untouched gap between the two hunks is not, and the
        // gap is marked.
        assert!(!texts.contains(&"  line 6".to_string()));
        assert!(texts.contains(&"  ...".to_string()));
    }

    #[test]
    fn diff_truncates_beyond_the_row_cap() {
        let old: String = (0..500).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..500).map(|i| format!("b{i}\n")).collect();
        let rows = diff_rows(Some(old), new);
        let changed = rows
            .iter()
            .filter(|r| r.kind == RowKind::ToolCallDiffRemove || r.kind == RowKind::ToolCallDiffAdd)
            .count();
        assert_eq!(changed, MAX_DIFF_ROWS);
        let texts: Vec<String> = rows.iter().map(|r| r.text()).collect();
        assert!(texts.iter().any(|t| t.contains("more changed lines")));
    }

    #[test]
    fn diff_of_a_new_file_is_all_additions() {
        // `oldText: null` (new file): everything renders as `+` lines.
        let rows = diff_rows(None, "x\ny\n".to_string());
        assert!(rows.iter().all(|r| r.kind != RowKind::ToolCallDiffRemove));
        assert_eq!(
            rows.iter()
                .filter(|r| r.kind == RowKind::ToolCallDiffAdd)
                .count(),
            2
        );
    }

    #[test]
    fn toggle_collapsed_at_flips_tool_calls_too() {
        let mut vp = Viewport::new(50);
        vp.push(
            tool_call("c1", "read", "read_file", "Reading", "completed", true),
            80,
        );
        vp.toggle_collapsed_at(0, 80);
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
        vp.toggle_collapsed_at(1, 80);
        assert!(matches!(&vp.lines()[1], Line::Assistant { .. }));
    }

    #[test]
    fn empty_tool_call_is_still_pushed() {
        let mut vp = Viewport::new(50);
        vp.push(tool_call("c1", "other", "", "", "in_progress", true), 80);
        assert_eq!(vp.lines().len(), 1);
    }

    #[test]
    fn markdown_mode_renders_assistant_styled_spans() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Assistant {
                text: "# Title\n\n**bold** text".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        // Heading row (markers stripped) + blank + bold paragraph row.
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].text(), "Title");
        assert!(rows[0].spans.iter().any(|s| s.style.heading_level == 1));
        assert_eq!(rows[1].text(), "");
        assert_eq!(rows[2].text(), "bold text");
        assert!(rows[2].spans.iter().any(|s| s.style.bold));
    }

    #[test]
    fn raw_mode_renders_assistant_verbatim() {
        let mut vp = Viewport::new(50);
        vp.set_markdown(false);
        vp.push(
            Line::Assistant {
                text: "# Title\n\n**bold** text".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        assert_eq!(rows[0].text(), "# Title");
        assert_eq!(rows[2].text(), "**bold** text");
        // All rows are plain single spans in raw mode.
        assert!(rows.iter().all(|r| r.spans.len() <= 1));
    }

    #[test]
    fn raw_mode_leaves_other_kinds_untouched() {
        let mut vp = Viewport::new(50);
        vp.set_markdown(false);
        vp.push(
            Line::User {
                text: "**hi**".to_string(),
            },
            80,
        );
        let rows = vp.display_rows(80, None);
        // rows[0] is the band's top padding row; the text row keeps the
        // markers verbatim (raw mode) behind the action chevron.
        assert_eq!(rows[0].kind, RowKind::UserBandTop);
        assert_eq!(rows[1].text(), "▸ **hi**");
    }

    #[test]
    fn clamp_scroll_keeps_offset_within_rows() {
        let mut vp = Viewport::new(50);
        vp.push(
            Line::Assistant {
                text: "x".to_string(),
            },
            80,
        );
        vp.scroll_up(100);
        vp.clamp_scroll(80);
        assert!(vp.scroll_offset() < vp.row_count(80));
    }
}
