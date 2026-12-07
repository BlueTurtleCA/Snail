//! ratatui rendering: header, viewport, timeline, terminal pane, input,
//! status bar. Rendering only — no I/O, no state.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line as TuiLine, Span},
    widgets::{Block, Borders, Padding, Paragraph},
};

use crate::mcp::tools::ToolName;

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
    render_prompt_overlay(frame, app);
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
/// blank rows above the content), the visible (row, logical display row)
/// pairs, and the index of the first visible row in the full row list.
fn viewport_geometry(app: &App, area: Rect) -> (usize, Vec<(u16, DisplayRow)>, usize) {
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
    (pad, out, start)
}

/// The collapsible header to pin at the top of the viewport (a "sticky"
/// header), if any: when the topmost visible row is the body of an expanded
/// thought or tool-call block whose header has scrolled above the window,
/// that block's header row is returned so the user can always click it to
/// collapse the block.
fn sticky_header(app: &App, area: Rect) -> Option<DisplayRow> {
    let (pad, geometry, start) = viewport_geometry(app, area);
    if app.welcome || pad > 0 {
        return None;
    }
    let first = &geometry.first()?.1;
    let is_body = matches!(
        first.kind,
        RowKind::ThoughtBody
            | RowKind::ToolCallBody
            | RowKind::ToolCallDiffRemove
            | RowKind::ToolCallDiffAdd
    );
    if !is_body {
        return None;
    }
    let width = area.width as usize;
    let rows = app.viewport.display_rows(
        width.saturating_sub(2).max(1),
        app.current_thought_elapsed_ms(),
    );
    let header = rows[..start].iter().rev().find(|row| {
        row.line_idx == first.line_idx
            && matches!(row.kind, RowKind::ThoughtHeader | RowKind::ToolCallHeader)
    })?;
    Some(header.clone())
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
    let (mut pad, geometry, _start) = viewport_geometry(app, area);
    // The sticky header replaces the topmost visible row when a block's
    // header has scrolled off the top of the viewport.
    let sticky = sticky_header(app, area);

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
    let mut rows = geometry.iter();
    if let Some(header) = &sticky {
        lines.push(render_row_sticky_header(header, area.width as usize));
        rows.next();
    }
    for (_y, row) in rows {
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
    let (pad, geometry, _start) = viewport_geometry(app, viewport_area);
    // A click on the sticky header row collapses the block it belongs to.
    if let Some(sticky) = sticky_header(app, viewport_area)
        && row == viewport_area.y.saturating_add(pad as u16)
    {
        return sticky.line_idx;
    }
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

/// Renders a collapsible header row pinned to the top of the viewport
/// (the sticky header). Same content as the normal header row, but with a
/// background band so it reads as an overlay the user can click to collapse
/// the block.
fn render_row_sticky_header(row: &DisplayRow, width: usize) -> TuiLine<'_> {
    let mut style = Style::default()
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD)
        .bg(Color::DarkGray);
    if row.kind == RowKind::ThoughtHeader {
        style = style.add_modifier(Modifier::ITALIC);
    }
    let text = row.text();
    let mut line = TuiLine::from(Span::styled(text.clone(), style));
    // Extend the band to the full row so it reads as one overlay strip.
    let used: usize = text.chars().count();
    if used < width {
        line.spans
            .push(Span::styled(" ".repeat(width - used), style));
    }
    line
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

/// Renders the MCP prompt modal (when one is active) centered over the rest
/// of the UI: the question, the choices (or the freeform line), and a hint.
fn render_prompt_overlay(frame: &mut Frame, app: &App) {
    let Some(overlay) = app.prompt.as_ref() else {
        return;
    };
    let area = framed_area(frame.area());
    let width = area.width.saturating_sub(6).clamp(12, 72);
    // Content width inside the border and one column of padding per side.
    let content_width = width.saturating_sub(4).max(4) as usize;

    let selected_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let answer_style = Style::default().fg(Color::Green);

    let mut lines: Vec<TuiLine> = Vec::new();
    for segment in wrap_input_line(&overlay.request.prompt, content_width) {
        lines.push(TuiLine::from(Span::styled(
            segment.text,
            Style::default().add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(TuiLine::from(""));

    match overlay.request.tool {
        ToolName::UserPrompt => {
            let answer_text = overlay.input.text();
            lines.push(answer_line(
                &answer_text,
                overlay.input_cursor_col(),
                answer_style,
            ));
        }
        ToolName::MultipleChoice => {
            for (index, option) in overlay.request.options.iter().enumerate() {
                let selected = index == overlay.cursor && !overlay.freeform_active;
                let marker = if selected { "❯ " } else { "  " };
                let style = if selected {
                    selected_style
                } else {
                    Style::default()
                };
                lines.push(TuiLine::from(Span::styled(
                    format!("{marker}{}. {option}", index + 1),
                    style,
                )));
            }
            if overlay.request.allow_freeform {
                let on_other =
                    overlay.cursor == overlay.request.options.len() && !overlay.freeform_active;
                let marker = if on_other { "❯ " } else { "  " };
                let style = if overlay.freeform_active || on_other {
                    selected_style
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                lines.push(TuiLine::from(Span::styled(
                    format!("{marker}✏️ Other…"),
                    style,
                )));
            }
            if overlay.freeform_active {
                let answer_text = overlay.input.text();
                lines.push(TuiLine::from(""));
                lines.push(answer_line(
                    &answer_text,
                    overlay.input_cursor_col(),
                    answer_style,
                ));
            }
        }
    }

    lines.push(TuiLine::from(""));
    let hint = if overlay.request.tool == ToolName::UserPrompt || overlay.freeform_active {
        "Enter submit · Esc cancel"
    } else {
        "↑/↓ or 1-9 select · Enter confirm · Esc cancel"
    };
    lines.push(TuiLine::from(Span::styled(
        hint,
        Style::default().fg(Color::DarkGray),
    )));

    let height = (lines.len() as u16).saturating_add(2).min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let modal = Rect {
        x,
        y,
        width,
        height,
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(format!(" {} ", overlay.request.tool.as_str()))
        .style(Style::default().bg(Color::Rgb(24, 24, 24)));
    let paragraph = Paragraph::new(lines).block(block);
    frame.render_widget(paragraph, modal);
}

/// One answer line: the prompt glyph, the buffer text, and (when `cursor_col`
/// is `Some`) a block cursor at that column of the first line.
fn answer_line(text: &str, cursor_col: Option<usize>, style: Style) -> TuiLine<'static> {
    let mut spans = vec![Span::styled("> ", style)];
    match cursor_col {
        Some(col) => {
            let chars: Vec<char> = text.chars().collect();
            let before: String = chars.iter().take(col).collect();
            let at = chars.get(col).copied().unwrap_or(' ');
            let after: String = chars.iter().skip(col + 1).collect();
            spans.push(Span::styled(before, style));
            spans.push(Span::styled(
                at.to_string(),
                Style::default().bg(Color::Gray).fg(Color::Black),
            ));
            spans.push(Span::styled(after, style));
        }
        None => spans.push(Span::styled(text.to_string(), style)),
    }
    TuiLine::from(spans)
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
    fn prompt_overlay_shows_question_and_choices() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.present_prompt(
            1,
            crate::mcp::tools::PromptRequest {
                tool: ToolName::MultipleChoice,
                prompt: "Deploy to?".to_string(),
                options: vec!["staging".to_string(), "prod".to_string()],
                allow_freeform: true,
            },
        );
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(joined.contains("Deploy to?"), "question missing: {rows:?}");
        assert!(joined.contains("1. staging"), "option missing: {rows:?}");
        assert!(joined.contains("2. prod"), "option missing: {rows:?}");
        assert!(joined.contains("Other"), "freeform entry missing: {rows:?}");
        assert!(
            joined.contains("multiple_choice"),
            "tool title missing: {rows:?}"
        );
    }

    #[test]
    fn prompt_overlay_shows_the_answer_line_for_user_prompt() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.present_prompt(
            2,
            crate::mcp::tools::PromptRequest {
                tool: ToolName::UserPrompt,
                prompt: "Continue?".to_string(),
                options: Vec::new(),
                allow_freeform: false,
            },
        );
        app.prompt.as_mut().unwrap().input.insert_str("yes");
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(joined.contains("Continue?"), "question missing: {rows:?}");
        assert!(joined.contains("> yes"), "answer missing: {rows:?}");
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

    /// An app with one expanded tool call whose output is long enough to
    /// overflow the viewport, plus the viewport's screen rect for a
    /// 60x20 terminal.
    fn sticky_test_app(area: Rect) -> (App, Rect) {
        use crate::acp::events::ToolContent;
        use crate::ui::viewport::Line;

        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.welcome = false;
        let long_output = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.viewport.push(
            Line::ToolCall {
                id: "c1".to_string(),
                kind: "execute".to_string(),
                name: "run_command".to_string(),
                title: "ls -la".to_string(),
                status: "completed".to_string(),
                params: None,
                content: vec![ToolContent::Text { text: long_output }],
                collapsed: false,
            },
            60,
        );
        let layout = screen_layout(&app, None, framed_area(area));
        (app, layout[2])
    }

    #[test]
    fn sticky_header_appears_when_the_block_header_scrolls_off_top() {
        let area = Rect::new(0, 0, 60, 20);
        let (app, viewport_area) = sticky_test_app(area);
        // The output is taller than the viewport, so even pinned to the
        // bottom the header sits above the visible window: the sticky header
        // shows right away.
        let sticky = sticky_header(&app, viewport_area).expect("sticky header");
        assert_eq!(sticky.line_idx, Some(0));
        assert!(sticky.text().contains("ls -la"));

        // The sticky row renders at the top of the viewport ...
        let rows = render_rows(&app, 60, 20);
        let top = &rows[viewport_area.y as usize];
        assert!(
            top.contains('▾') && top.contains("ls -la"),
            "sticky header missing from the viewport top: {rows:?}"
        );
        // ... and the header is not duplicated further down the viewport:
        // exactly one sticky strip is visible.
        let count = rows
            .iter()
            .filter(|r| r.contains('▾') && r.contains("ls -la"))
            .count();
        assert_eq!(count, 1, "sticky header rendered more than once");

        // The sticky band is styled distinctly (DarkGray background).
        let buffer = render_buffer(&app, 60, 20);
        let cell = buffer
            .cell((viewport_area.x + 1, viewport_area.y))
            .expect("cell");
        assert_eq!(cell.style().bg, Some(Color::DarkGray));
    }

    #[test]
    fn sticky_header_click_collapses_the_block() {
        let area = Rect::new(0, 0, 60, 20);
        let (mut app, viewport_area) = sticky_test_app(area);
        app.viewport.scroll_up(50);

        let index = collapsible_header_at(&app, None, area, viewport_area.y, viewport_area.x + 2);
        assert_eq!(index, Some(0));
        app.toggle_collapsible(0);
        assert!(matches!(
            &app.viewport.lines()[0],
            crate::ui::viewport::Line::ToolCall {
                collapsed: true,
                ..
            }
        ));
        // Collapsing removes the body, so the sticky header goes away.
        assert!(sticky_header(&app, viewport_area).is_none());
    }

    #[test]
    fn sticky_header_disappears_when_scrolled_back_to_the_header() {
        let area = Rect::new(0, 0, 60, 20);
        let (mut app, viewport_area) = sticky_test_app(area);
        assert!(sticky_header(&app, viewport_area).is_some());
        // Scrolling all the way up brings the header itself into view, so
        // the sticky strip is no longer needed.
        app.viewport.scroll_up(500);
        assert!(sticky_header(&app, viewport_area).is_none());
    }
}
