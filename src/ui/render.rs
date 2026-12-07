//! ratatui rendering: header, viewport, timeline, terminal pane, input,
//! status bar. Rendering only — no I/O, no state.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line as TuiLine, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};

use super::animation;
use super::app::App;
use super::input::{wrap_input_line, wrapped_cursor_position};
use super::markdown::InlineStyle;
use super::timeline::ToolStatus;
use super::viewport::{DisplayRow, RowKind};

/// The pre-fetched terminal view (tail of output + exit status).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TerminalView {
    /// The pinned terminal id (e.g. `term-1`).
    pub terminal_id: String,
    /// Tail of the terminal's combined output.
    pub output: String,
    /// Whether the output buffer was truncated.
    pub truncated: bool,
    /// The child's exit code (if known).
    pub exit_code: Option<i32>,
    /// Whether the child exited (regardless of code).
    pub exited: bool,
}

/// Number of terminal-pane rows shown.
const TERMINAL_ROWS: usize = 6;
/// Min and max input rows (grows with content, capped).
const INPUT_MIN_ROWS: usize = 2;
const INPUT_MAX_ROWS: usize = 5;
/// The frame margin: one blank row/column on each side, so the UI never
/// touches the terminal edges.
const FRAME_MARGIN: u16 = 1;

/// The background of fenced code-block rows (a subtle band, distinct from the
/// default black viewport background).
const CODE_BLOCK_BG: Color = Color::Rgb(38, 38, 38);

/// The inner area the UI renders into: `area` shrunk by [`FRAME_MARGIN`] on
/// every side. Shared by the renderer and the mouse hit-test so both agree
/// on where things live (mouse coordinates are screen coordinates, and the
/// shrunk rects are screen coordinates too).
fn framed_area(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(FRAME_MARGIN),
        y: area.y.saturating_add(FRAME_MARGIN),
        width: area.width.saturating_sub(FRAME_MARGIN * 2),
        height: area.height.saturating_sub(FRAME_MARGIN * 2),
    }
}

/// The vertical layout of the TUI (shared by the renderer and the mouse
/// hit-test so both agree on where things live).
pub fn screen_layout(
    app: &App,
    terminal_view: Option<&TerminalView>,
    area: Rect,
) -> std::rc::Rc<[Rect]> {
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();
    let terminal_rows = if show_terminal { TERMINAL_ROWS } else { 0 };

    Layout::vertical([
        Constraint::Length(1),                                  // header
        Constraint::Length(1),                                  // blank space below the header
        Constraint::Min(2),                                     // viewport
        Constraint::Length(terminal_rows as u16),               // terminal pane
        Constraint::Length(1),                                  // blank space above the input
        Constraint::Length(input_rows(app, area.width) as u16), // input
        Constraint::Length(1),                                  // status bar
    ])
    .split(area)
}

/// Renders the whole TUI into `frame`, inside the one-cell [`FRAME_MARGIN`]
/// (the frame cells stay blank).
pub fn render(frame: &mut Frame, app: &App, terminal_view: Option<&TerminalView>) {
    let layout = screen_layout(app, terminal_view, framed_area(frame.area()));
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();

    render_header(frame, layout[0], app);
    // layout[1] is intentionally left blank: breathing room under the header.
    render_viewport(frame, layout[2], app);
    if show_terminal {
        if let Some(view) = terminal_view {
            render_terminal_pane(frame, layout[3], view);
        }
    }
    // layout[4] is intentionally left blank: breathing room above the input.
    render_input(frame, layout[5], app);
    render_status(frame, layout[6], app);
}

fn input_rows(app: &App, terminal_width: u16) -> usize {
    let inner_width = terminal_width.saturating_sub(2).max(1) as usize;
    let wrapped_rows: usize = app
        .input
        .lines()
        .iter()
        .map(|l| wrap_input_line(l, inner_width).len())
        .sum();
    wrapped_rows.clamp(INPUT_MIN_ROWS, INPUT_MAX_ROWS) + 2
}

/// Renders the header bar.
fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let line = super::header::header_line(&app.header_info(), area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black).fg(Color::White)),
        area,
    );
}

/// The visible viewport rows with their screen coordinates (shared by the
/// renderer and the mouse hit-test). Returns the top padding (the number of
/// blank rows above the content) and the visible (row, logical display row)
/// pairs.
fn viewport_geometry(app: &App, area: Rect) -> (usize, Vec<(u16, DisplayRow)>) {
    let width = area.width as usize;
    let height = area.height as usize;
    let rows = app.viewport.display_rows(
        width.saturating_sub(2).max(1),
        app.current_thought_elapsed_ms(),
    );
    let total = rows.len();
    let scroll = app.viewport.scroll_offset().min(total.saturating_sub(1));
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(height);

    let pad = height.saturating_sub(end - start);
    let mut out = Vec::new();
    for (k, row) in rows[start..end].iter().enumerate() {
        out.push((area.y + pad as u16 + k as u16, row.clone()));
    }
    (pad, out)
}

/// The welcome screen (shown until the first prompt): the snail art plus the
/// app name and tagline, pinned near the top-left of the viewport — two
/// lines down and indented four columns from the edge.
fn welcome_lines() -> Vec<TuiLine<'static>> {
    const INDENT: &str = "    ";
    let mut lines: Vec<TuiLine> = vec![TuiLine::from(""), TuiLine::from("")];
    lines.extend(animation::art_lines().into_iter().map(|line| {
        TuiLine::from(Span::styled(
            format!("{INDENT}{line}"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ))
    }));
    lines.push(TuiLine::from(""));
    lines.push(TuiLine::from(Span::styled(
        format!("{INDENT}Snail ACP Client"),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(TuiLine::from(Span::styled(
        format!("{INDENT}If you can dream it, you can build it!"),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines
}

/// Renders the message viewport (bottom-anchored, scrolled). While the
/// welcome screen is up, the snail + name are pinned near the top-left of the
/// viewport (two lines down, indented four columns) and the content keeps its
/// bottom-anchored place below.
fn render_viewport(frame: &mut Frame, area: Rect, app: &App) {
    let (mut pad, geometry) = viewport_geometry(app, area);

    let mut lines: Vec<TuiLine> = Vec::new();
    if app.welcome {
        let hero = welcome_lines();
        // Shrink the top padding by the hero's height so the bottom-anchored
        // content is not pushed out of the area.
        pad = pad.saturating_sub(hero.len());
        lines.extend(hero);
    }
    // Pad at the top so short conversations pin to the bottom (chat style).
    for _ in 0..pad {
        lines.push(TuiLine::from(""));
    }
    for (_y, row) in &geometry {
        lines.push(render_row(row, area.width as usize));
    }

    let paragraph = Paragraph::new(lines).style(Style::default().fg(Color::White));
    frame.render_widget(paragraph, area);
}

/// The logical index of the collapsible header row (thought or tool call)
/// under `(row, col)`, if any.
pub fn collapsible_header_at(
    app: &App,
    terminal_view: Option<&TerminalView>,
    area: Rect,
    row: u16,
    col: u16,
) -> Option<usize> {
    let layout = screen_layout(app, terminal_view, framed_area(area));
    let viewport_area = layout[2];
    if col < viewport_area.x || col >= viewport_area.x + viewport_area.width {
        return None;
    }
    let (_pad, geometry) = viewport_geometry(app, viewport_area);
    for (y, row_) in &geometry {
        if *y == row
            && (row_.kind == RowKind::ThoughtHeader || row_.kind == RowKind::ToolCallHeader)
        {
            return row_.line_idx;
        }
    }
    None
}

/// Renders one display row. `width` is the viewport width used to pad
/// code-block background bands to the full row.
fn render_row(row: &DisplayRow, width: usize) -> TuiLine<'_> {
    match row.kind {
        RowKind::Separator => TuiLine::from(""),
        RowKind::User => TuiLine::from(Span::styled(
            row.text(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        RowKind::Assistant => {
            let mut line = TuiLine::from(
                row.spans
                    .iter()
                    .map(|s| Span::styled(s.text.clone(), inline_style(&s.style)))
                    .collect::<Vec<_>>(),
            );
            pad_code_band(&mut line, row, width);
            line
        }
        RowKind::ThoughtHeader => {
            let text = row.text();
            let mut parts = text.splitn(2, ' ');
            let chevron = parts.next().unwrap_or("");
            let rest = parts.next().unwrap_or("");
            TuiLine::from(vec![
                Span::styled(
                    format!("{chevron} "),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    rest.to_string(),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            ])
        }
        RowKind::ThoughtBody => {
            let mut line = TuiLine::from(
                row.spans
                    .iter()
                    .map(|s| Span::styled(s.text.clone(), thought_inline_style(&s.style)))
                    .collect::<Vec<_>>(),
            );
            pad_code_band(&mut line, row, width);
            line
        }
        RowKind::ToolCallHeader => {
            // "▸ <icon> <label>": chevron, kind icon, then the status-colored
            // label.
            let text = row.text();
            let mut parts = text.splitn(3, ' ');
            let chevron = parts.next().unwrap_or("");
            let icon = parts.next().unwrap_or("");
            let label = parts.next().unwrap_or("");
            let color = row
                .status
                .as_deref()
                .map(tool_status_color)
                .unwrap_or(Color::White);
            TuiLine::from(vec![
                Span::styled(
                    format!("{chevron} "),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{icon} "), Style::default().fg(Color::DarkGray)),
                Span::styled(
                    label.to_string(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
            ])
        }
        RowKind::ToolCallBody => TuiLine::from(Span::styled(
            row.text(),
            Style::default().fg(Color::DarkGray),
        )),
        RowKind::ToolCallDiffRemove => {
            TuiLine::from(Span::styled(row.text(), Style::default().fg(Color::Red)))
        }
        RowKind::ToolCallDiffAdd => {
            TuiLine::from(Span::styled(row.text(), Style::default().fg(Color::Green)))
        }
        RowKind::SystemNormal => TuiLine::from(Span::styled(
            row.text(),
            Style::default().fg(Color::DarkGray),
        )),
        RowKind::SystemError => TuiLine::from(Span::styled(
            row.text(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
    }
}

/// Maps a Markdown [`InlineStyle`] onto a ratatui [`Style`]. Flags are
/// additive; `code_block` is applied last so it wins over other faces inside
/// code blocks.
fn inline_style(style: &InlineStyle) -> Style {
    let mut st = Style::default();
    if style.bold {
        st = st.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        st = st.add_modifier(Modifier::ITALIC);
    }
    if style.strikethrough {
        st = st.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.quote {
        st = st.fg(Color::DarkGray).add_modifier(Modifier::ITALIC);
    }
    if style.quote_gutter {
        st = st.fg(Color::DarkGray);
    }
    if style.heading_level > 0 {
        st = st.fg(Color::Cyan).add_modifier(Modifier::BOLD);
        if style.heading_level <= 2 {
            st = st.add_modifier(Modifier::UNDERLINED);
        }
    }
    if style.code {
        st = st.fg(Color::Yellow);
    }
    if style.link {
        st = st.add_modifier(Modifier::UNDERLINED);
    }
    if style.url {
        st = st.fg(Color::DarkGray);
    }
    if style.marker {
        st = st.fg(Color::Cyan);
    }
    if style.border {
        st = st.fg(Color::DarkGray);
    }
    if style.code_block {
        st = st.fg(Color::White).bg(CODE_BLOCK_BG);
    }
    st
}

/// Pads a row with background-coloured spaces so a code-block band reaches
/// the right edge of the viewport (no-op when the row has no code block).
fn pad_code_band(line: &mut TuiLine<'_>, row: &DisplayRow, width: usize) {
    if row.spans.iter().any(|s| s.style.code_block) {
        let used: usize = row.spans.iter().map(|s| s.text.chars().count()).sum();
        if used < width {
            line.spans.push(Span::styled(
                " ".repeat(width - used),
                Style::default().bg(CODE_BLOCK_BG),
            ));
        }
    }
}

/// Maps a Markdown [`InlineStyle`] onto a thought-body face: the grayish base
/// stays, with a few accents (bold, code, headings, links) so the structure
/// is visible without breaking the dimmed look.
fn thought_inline_style(style: &InlineStyle) -> Style {
    let mut st = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::ITALIC);
    if style.bold || style.heading_level > 0 {
        st = st.add_modifier(Modifier::BOLD);
    }
    if style.heading_level > 0 && style.heading_level <= 2 {
        st = st.add_modifier(Modifier::UNDERLINED);
    }
    if style.strikethrough {
        st = st.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.link {
        st = st.add_modifier(Modifier::UNDERLINED);
    }
    if style.code {
        st = st.fg(Color::Yellow);
    }
    if style.code_block {
        st = st.fg(Color::White).bg(CODE_BLOCK_BG);
    }
    st
}

/// The status-bar color for a raw tool status string.
fn tool_status_color(status: &str) -> Color {
    match ToolStatus::from_raw(status) {
        ToolStatus::InProgress => Color::Yellow,
        ToolStatus::Completed => Color::Green,
        ToolStatus::Failed => Color::Red,
        ToolStatus::Cancelled => Color::DarkGray,
        ToolStatus::Other(_) => Color::DarkGray,
    }
}

/// Renders the pinned terminal output pane.
fn render_terminal_pane(frame: &mut Frame, area: Rect, view: &TerminalView) {
    let status = if view.exited {
        format!("exited ({})", view.exit_code.unwrap_or(0))
    } else {
        "running".to_string()
    };
    let truncated = if view.truncated { " [truncated]" } else { "" };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" terminal {}{} ", view.terminal_id, truncated))
        .title_bottom(format!(" {} ", status));
    let paragraph = Paragraph::new(view.output.as_str())
        .block(block)
        .style(Style::default().fg(Color::Yellow));
    frame.render_widget(paragraph, area);
}

/// Renders the input area. Long logical lines are word-wrapped into display
/// segments and the box scrolls so the cursor stays visible.
fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    // 2 for the border, 2 more for the horizontal padding.
    let inner_width = area.width.saturating_sub(4).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let lines = app.input.lines();

    let segments: Vec<_> = lines
        .iter()
        .flat_map(|l| wrap_input_line(l, inner_width))
        .collect();
    let (cursor_row, cursor_col) = wrapped_cursor_position(
        lines,
        app.input.cursor_row(),
        app.input.cursor_col(),
        inner_width,
    );
    // Scroll just enough that the cursor's row is visible.
    let scroll = cursor_row.saturating_sub(inner_height.saturating_sub(1));

    let visible: Vec<TuiLine> = segments
        .iter()
        .skip(scroll)
        .take(inner_height)
        .map(|seg| {
            TuiLine::from(Span::styled(
                seg.text.clone(),
                Style::default().fg(Color::White),
            ))
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::horizontal(1))
        .title(" Prompt ")
        // Blue border while the buffer is in plan mode (starts with /plan).
        .border_style(if app.plan_active() {
            Style::default().fg(Color::Blue)
        } else {
            Style::default()
        });
    let paragraph = Paragraph::new(visible).block(block);
    frame.render_widget(paragraph, area);

    // Position the cursor inside the input box (account for the border, the
    // wrap scroll, and keep it off the right border).
    let cursor_x = area
        .x
        .saturating_add(2)
        .saturating_add(cursor_col.min(inner_width.saturating_sub(1)) as u16);
    let cursor_y = area
        .y
        .saturating_add(1)
        .saturating_add(cursor_row.saturating_sub(scroll) as u16);
    frame.set_cursor_position((cursor_x, cursor_y));
}

/// Renders the status bar (1 row): the status text on the left and the git
/// summary (when the workspace is a repository) on the right.
fn render_status(frame: &mut Frame, area: Rect, app: &App) {
    let mut mode = String::new();
    if app.plan_active() {
        mode.push_str("[plan] ");
    }
    if app.raw_markdown {
        mode.push_str("[raw] ");
    }
    let queued = app.queued_len();
    if queued > 0 {
        mode.push_str(&format!("[queued {queued}] "));
    }
    let (text, fg) = if let Some(error) = &app.error {
        (format!(" error: {error} "), Color::Red)
    } else if app.turning {
        (format!("{mode}working..."), Color::Yellow)
    } else {
        (
            format!(" {mode}{}  (Esc: cancel | /help) ", app.status),
            Color::DarkGray,
        )
    };

    // The git summary occupies the right edge; the status text gets the rest.
    let git_spans: Vec<Span<'static>> = app
        .git
        .as_ref()
        .map(super::git::status_spans)
        .unwrap_or_default();
    let git_width: u16 = git_spans
        .iter()
        .map(|s| s.content.chars().count() as u16)
        .sum();
    let git_width = git_width.min(area.width);

    let left_width = area.width.saturating_sub(git_width);
    let left_area = Rect::new(area.x, area.y, left_width, area.height);
    let git_area = Rect::new(area.x + left_width, area.y, git_width, area.height);

    let paragraph = Paragraph::new(TuiLine::from(Span::styled(
        text,
        Style::default().fg(fg).add_modifier(Modifier::BOLD),
    )))
    .style(Style::default().bg(Color::Black));
    frame.render_widget(paragraph, left_area);

    if git_width > 0 {
        frame.render_widget(
            Paragraph::new(TuiLine::from(git_spans)).style(Style::default().bg(Color::Black)),
            git_area,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// Renders `app` into a fixed-size buffer and returns it as text rows.
    fn render_rows(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, app, None)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "))
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn welcome_screen_shows_snail_and_name_upper_left() {
        let app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        let rows = render_rows(&app, 60, 20);
        // Row 0 is the frame, the header sits on row 1, row 2 is the
        // breathing room, and the viewport starts on row 3; the hero is
        // offset two lines down from there.
        assert_eq!(rows[3].trim(), "", "hero offset rows should be blank");
        assert_eq!(rows[4].trim(), "", "hero offset rows should be blank");
        // The art is indented four columns inside the viewport, plus the
        // frame margin.
        let prefix = " ".repeat(FRAME_MARGIN as usize + 4);
        assert!(
            rows[5].starts_with(&format!("{prefix}.----.")),
            "snail art missing from the expected spot: {rows:?}"
        );
        // The name and tagline sit underneath the art, indented to match.
        let joined = rows.join("\n");
        assert!(
            joined.contains("Snail ACP Client"),
            "name missing: {rows:?}"
        );
        assert!(
            joined.contains("If you can dream it"),
            "tagline missing: {rows:?}"
        );
    }

    #[test]
    fn ui_keeps_a_one_cell_frame() {
        let app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal.draw(|f| render(f, &app, None)).unwrap();
        let buffer = terminal.backend().buffer();
        let blank = |x: u16, y: u16| {
            buffer
                .cell((x, y))
                .map(|c| c.symbol() == " ")
                .unwrap_or(true)
        };
        // The outer ring is entirely blank ...
        for x in 0..60 {
            assert!(blank(x, 0), "top frame row has content at ({x}, 0)");
            assert!(blank(x, 19), "bottom frame row has content at ({x}, 19)");
        }
        for y in 0..20 {
            assert!(blank(0, y), "left frame column has content at (0, {y})");
            assert!(blank(59, y), "right frame column has content at (59, {y})");
        }
        // ... and the header sits just inside the top frame row.
        assert!(
            (1..59).any(|x| !blank(x, 1)),
            "header missing just inside the frame"
        );
    }

    #[test]
    fn welcome_screen_disappears_after_first_prompt() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("hello");
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(
            !joined.contains(".----."),
            "snail art still visible after the first prompt: {rows:?}"
        );
        assert!(!joined.contains("Snail"), "name still visible: {rows:?}");
    }

    /// Renders `app` and returns the backend buffer for style assertions.
    fn render_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, app, None)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn rendered_mode_strips_markdown_markers() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("hi");
        app.handle_event(&crate::acp::PromptEvent::MessageChunk {
            text: "**bold** text".into(),
        });
        let rows = render_rows(&app, 60, 20);
        assert!(
            rows.iter().any(|r| r.contains("bold text")),
            "rendered text missing: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("**bold**")),
            "markers still visible: {rows:?}"
        );
    }

    #[test]
    fn raw_mode_shows_markdown_verbatim_and_flags_the_status_bar() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("hi");
        app.handle_event(&crate::acp::PromptEvent::MessageChunk {
            text: "**bold** text".into(),
        });
        app.toggle_raw_markdown();
        let rows = render_rows(&app, 60, 20);
        assert!(
            rows.iter().any(|r| r.contains("**bold** text")),
            "raw text missing: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("[raw]")),
            "status bar missing [raw]: {rows:?}"
        );
    }

    #[test]
    fn queued_messages_flag_the_status_bar() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        assert!(
            !render_rows(&app, 60, 20)
                .iter()
                .any(|r| r.contains("[queued"))
        );
        app.begin_turn();
        app.queue_message("next".into());
        app.queue_message("later".into());
        let rows = render_rows(&app, 60, 20);
        assert!(
            rows.iter().any(|r| r.contains("[queued 2]")),
            "status bar missing [queued 2]: {rows:?}"
        );
        // The indicator is there while working and gone once cleared.
        app.clear_queue();
        assert!(
            !render_rows(&app, 60, 20)
                .iter()
                .any(|r| r.contains("[queued"))
        );
    }

    #[test]
    fn headings_render_cyan_underlined_and_code_blocks_get_a_band() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("hi");
        app.handle_event(&crate::acp::PromptEvent::MessageChunk {
            text: "# Title\n\n```rust\nfn x() {}\n```\n".into(),
        });
        let buffer = render_buffer(&app, 60, 20);
        let mut heading = false;
        let mut band = false;
        for y in 0..20 {
            for x in 0..60 {
                let Some(cell) = buffer.cell((x, y)) else {
                    continue;
                };
                let st = cell.style();
                // h1 headings: cyan + bold + underlined (user lines are cyan +
                // bold *without* underline, so this is unambiguous).
                if st.fg == Some(Color::Cyan)
                    && st
                        .add_modifier
                        .contains(Modifier::BOLD | Modifier::UNDERLINED)
                {
                    heading = true;
                }
                if st.bg == Some(CODE_BLOCK_BG) {
                    band = true;
                }
            }
        }
        assert!(heading, "no cyan underlined heading cell found");
        assert!(band, "no code-block background cell found");
    }
}
