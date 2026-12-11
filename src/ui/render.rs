//! ratatui rendering: header, viewport, timeline, terminal pane, input,
//! status bar. Rendering only — no I/O, no state.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line as TuiLine, Span},
    widgets::{Block, Borders, Clear, Paragraph},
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
/// Width of the docked plan panel (the agent's working plan), in columns.
const PLAN_PANEL_WIDTH: u16 = 34;
/// Width of the minimized plan tab (the panel's collapsed stand-in on the
/// right edge), in columns.
const PLAN_TAB_WIDTH: u16 = 1;
/// Columns of blank margin between the chat viewport and the plan panel's
/// border, so chat text never bumps up against the panel.
const PLAN_PANEL_GAP: u16 = 1;
/// Smallest framed width (terminal width minus the frame margin) that shows
/// the plan panel; narrower terminals keep the chat full-width and rely on
/// the status-bar progress chip instead.
const PLAN_PANEL_MIN_WIDTH: u16 = 98;
/// Min and max text rows inside the input box (grows with content, capped;
/// the vertical padding rows are added on top).
const INPUT_MIN_ROWS: usize = 1;
const INPUT_MAX_ROWS: usize = 5;
/// The input area's background: a shade lighter than the black viewport
/// (Copilot-style input), with the left bar marking its edge.
const INPUT_BG: Color = Color::Rgb(30, 30, 30);
/// The input band's left bar: a one-column background stripe in the bar
/// colour (no glyph), marking the band's edge.
const INPUT_BAR: u16 = 1;
/// Padding inside the input band: two columns of breathing room on each
/// side of the text, so it never hugs the band's edges.
const INPUT_PADDING: u16 = 2;
/// Vertical padding inside the input band: half-height band rows above and
/// below the text (half-block glyphs, so the padding reads as roughly 50%
/// of a row instead of a full blank line; the bar stripe tapers with the
/// same half-blocks, in the bar colour).
const INPUT_VPAD: u16 = 1;
/// The columns the input text is inset by: the bar plus the left padding.
const INPUT_LEFT_INSET: u16 = INPUT_BAR + INPUT_PADDING;
/// The chevron the *first* line of a user message carries in the viewport —
/// the same one actions use beside "Thinking" / "Editing". Continuation
/// lines align under the text with a two-space indent instead.
pub(crate) const USER_ROW_CHEVRON: char = '▸';
/// The columns the chevron-plus-space prefix takes.
pub(crate) const USER_ROW_PREFIX_COLS: usize = 2;
/// Max pending-dock rows: queued messages beyond this collapse into a
/// "+N more queued" summary line.
const PENDING_MAX_ROWS: usize = 4;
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

/// Whether the agent has published a non-empty working plan.
fn plan_present(app: &App) -> bool {
    app.plan.as_ref().is_some_and(|entries| !entries.is_empty())
}

/// Whether the docked plan panel is shown: the agent has published a plan,
/// the panel is not minimized, and the framed width leaves room for it.
pub fn plan_panel_visible(app: &App, area: Rect) -> bool {
    plan_present(app) && !app.plan_minimized && area.width >= PLAN_PANEL_MIN_WIDTH
}

/// Whether the minimized plan tab is shown: the agent has published a plan,
/// the panel is minimized, and the framed width leaves room for the panel.
pub fn plan_tab_visible(app: &App, area: Rect) -> bool {
    plan_present(app) && app.plan_minimized && area.width >= PLAN_PANEL_MIN_WIDTH
}

/// The vertical layout of the TUI (shared by the renderer and the mouse
/// hit-test so both agree on where things live). The result is ten rects:
/// header, blank, chat viewport, plan-panel gap, plan panel (or its
/// minimized tab; zero-width when hidden), terminal pane, pending dock
/// (zero-height when the queue is empty), blank, input, status bar. The
/// viewport and the panel sit side by side in the message band (with a
/// one-column gap between them), so a click inside the panel never
/// hit-tests a chat row underneath it.
pub fn screen_layout(
    app: &App,
    terminal_view: Option<&TerminalView>,
    area: Rect,
) -> std::rc::Rc<[Rect]> {
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();
    let terminal_rows = if show_terminal { TERMINAL_ROWS } else { 0 };
    let plan_width = if plan_panel_visible(app, area) {
        PLAN_PANEL_WIDTH
    } else if plan_tab_visible(app, area) {
        PLAN_TAB_WIDTH
    } else {
        0
    };
    // The same one-column gap keeps chat text clear of the minimized tab
    // too.
    let plan_gap = if plan_panel_visible(app, area) || plan_tab_visible(app, area) {
        PLAN_PANEL_GAP
    } else {
        0
    };

    let vertical = Layout::vertical([
        Constraint::Length(1),                                  // header
        Constraint::Length(1),                                  // blank space below the header
        Constraint::Min(2),                                     // message band
        Constraint::Length(terminal_rows as u16),               // terminal pane
        Constraint::Length(pending_rows(app)),                  // pending dock
        Constraint::Length(1),                                  // blank space above the input
        Constraint::Length(input_rows(app, area.width) as u16), // input
        Constraint::Length(1),                                  // status bar
    ])
    .split(area);
    let message = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(plan_gap),
        Constraint::Length(plan_width),
    ])
    .split(vertical[2]);

    std::rc::Rc::from(vec![
        vertical[0], // header
        vertical[1], // blank below the header
        message[0],  // chat viewport
        message[1],  // plan-panel gap (zero-width when the panel is hidden)
        message[2],  // plan panel or minimized tab (zero-width when hidden)
        vertical[3], // terminal pane
        vertical[4], // pending dock (zero-height when the queue is empty)
        vertical[5], // blank above the input
        vertical[6], // input
        vertical[7], // status bar
    ])
}

/// The number of pending-dock rows for the queued messages: one faded line
/// each, capped at [`PENDING_MAX_ROWS`] plus a "+N more queued" summary line
/// when the queue overflows (zero when the queue is empty).
fn pending_rows(app: &App) -> u16 {
    let queued = app.queued_len();
    if queued == 0 {
        return 0;
    }
    queued
        .min(PENDING_MAX_ROWS)
        .saturating_add(usize::from(queued > PENDING_MAX_ROWS)) as u16
}

/// Renders the whole TUI into `frame`, inside the one-cell [`FRAME_MARGIN`]
/// (the frame cells stay blank).
pub fn render(frame: &mut Frame, app: &App, terminal_view: Option<&TerminalView>) {
    let layout = screen_layout(app, terminal_view, framed_area(frame.area()));
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();

    render_header(frame, layout[0], app);
    // layout[1] is intentionally left blank: breathing room under the header.
    render_viewport(frame, layout[2], app);
    // layout[3] is the plan-panel gap: intentionally left blank so chat text
    // never bumps up against the panel border.
    if plan_tab_visible(app, framed_area(frame.area())) {
        render_plan_tab(frame, layout[4], app);
    } else {
        render_plan_panel(frame, layout[4], app);
    }
    if show_terminal {
        if let Some(view) = terminal_view {
            render_terminal_pane(frame, layout[5], view);
        }
    }
    render_pending(frame, layout[6], app);
    // layout[7] is intentionally left blank: breathing room above the input.
    render_input(frame, layout[8], app);
    render_status(frame, layout[9], app);
    render_prompt_overlay(frame, app);
    render_config_selector(frame, app);
    render_help_overlay(frame, app);
}

/// Renders the pending dock: the messages queued while a turn is in flight,
/// faded above the input until the turn ends and they are delivered (the
/// auto-send hook echoes them into the conversation at that point). Each
/// queued message is one faded line (newlines flattened, ellipsized to the
/// width); beyond [`PENDING_MAX_ROWS`] the overflow collapses into a
/// "+N more queued" summary line.
fn render_pending(frame: &mut Frame, area: Rect, app: &App) {
    let queued: Vec<&str> = app.queued_messages().collect();
    if queued.is_empty() || area.is_empty() {
        return;
    }
    let faded = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<TuiLine> = Vec::new();
    for text in queued.iter().take(PENDING_MAX_ROWS) {
        let flat = text.replace('\n', " ").trim().to_string();
        lines.push(TuiLine::from(vec![
            Span::styled("» ", faded),
            Span::styled(
                ellipsize(&flat, area.width.saturating_sub(2) as usize),
                faded,
            ),
        ]));
    }
    let extra = queued.len().saturating_sub(PENDING_MAX_ROWS);
    if extra > 0 {
        lines.push(TuiLine::from(Span::styled(
            format!("+{extra} more queued"),
            faded,
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// Truncates `text` to `width` characters, appending an ellipsis when cut.
fn ellipsize(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The input area's height: the wrapped row count clamped to
/// [`INPUT_MIN_ROWS`]..[`INPUT_MAX_ROWS`], plus the vertical padding rows
/// above and below the text (the box has no border, so every row is band).
fn input_rows(app: &App, terminal_width: u16) -> usize {
    let inner_width = terminal_width
        .saturating_sub(INPUT_LEFT_INSET + INPUT_PADDING)
        .max(1) as usize;
    let wrapped_rows: usize = app
        .input
        .lines()
        .iter()
        .map(|l| wrap_input_line(l, inner_width).len())
        .sum();
    wrapped_rows.clamp(INPUT_MIN_ROWS, INPUT_MAX_ROWS) + 2 * INPUT_VPAD as usize
}

/// Renders the header bar.
fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let line = super::header::header_line(&app.header_info(), area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black).fg(Color::White)),
        area,
    );
}

/// Everything the renderer and the mouse hit-test need from the viewport,
/// computed in a single `display_rows` pass (shared by [`render_viewport`]
/// and [`collapsible_header_at`], so neither lays the viewport out twice).
struct ViewportFrame {
    /// The total number of rendered rows (the scrollbar needs it).
    total: usize,
    /// The number of blank rows above the content (bottom anchoring).
    pad: usize,
    /// The visible (screen row, logical display row) pairs.
    visible: Vec<(u16, DisplayRow)>,
    /// The sticky header to pin at the top of the viewport (if any): when
    /// the topmost visible row is the body of an expanded thought or
    /// tool-call block whose header has scrolled above the window, that
    /// block's header row, so the user can always click it to collapse the
    /// block.
    sticky: Option<DisplayRow>,
}

fn viewport_frame(app: &App, area: Rect) -> ViewportFrame {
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
    let mut visible = Vec::new();
    for (k, row) in rows[start..end].iter().enumerate() {
        visible.push((area.y + pad as u16 + k as u16, row.clone()));
    }
    let sticky = if app.welcome || pad > 0 {
        None
    } else {
        sticky_header(visible.first().map(|(_, row)| row), &rows[..start])
    };
    ViewportFrame {
        total,
        pad,
        visible,
        sticky,
    }
}

/// The sticky header for the topmost visible row (see [`ViewportFrame::sticky`]),
/// searched in the rows that scrolled above the window.
fn sticky_header(first: Option<&DisplayRow>, rows_above: &[DisplayRow]) -> Option<DisplayRow> {
    let first = first?;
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
    let header = rows_above.iter().rev().find(|row| {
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
/// bottom-anchored place below. When the conversation overflows the viewport,
/// the rightmost column is reserved for the scrollbar, with one column of
/// padding between the content and the track (see [`scrollbar_hit`] for its
/// mouse handling).
fn render_viewport(frame: &mut Frame, area: Rect, app: &App) {
    let view = viewport_frame(app, area);
    let overflow = view.total > area.height as usize && area.width > 2;
    // With the scrollbar up, the content renders two columns narrower: the
    // scrollbar's own column, plus one column of padding so no text or
    // code-block band touches the track.
    let content = if overflow {
        Rect {
            width: area.width - 2,
            ..area
        }
    } else {
        area
    };
    let mut pad = view.pad;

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
    let mut rows = view.visible.iter();
    // The sticky header replaces the topmost visible row when a block's
    // header has scrolled off the top of the viewport.
    if let Some(header) = &view.sticky {
        lines.push(render_row_sticky_header(header, content.width as usize));
        rows.next();
    }
    for (_y, row) in rows {
        lines.push(render_row(row, content.width as usize));
    }

    let paragraph = Paragraph::new(lines).style(Style::default().fg(Color::White));
    frame.render_widget(paragraph, content);
    if overflow {
        // The scrollbar is a background-coloured thumb with no glyphs: the
        // terminal paints background cells as full-cell rectangles, so the
        // thumb tiles seamlessly, unlike glyph-drawn tracks/thumbs whose
        // cells can show hairline gaps between them.
        let height = area.height as usize;
        let total = view.total;
        // The viewport counts its scroll from the bottom; the thumb counts
        // from the top (overflow guarantees max_top >= 1).
        let top = total.saturating_sub(height + app.viewport.scroll_offset());
        let max_top = total.saturating_sub(height);
        // Thumb height: the visible fraction of the content, at least one
        // cell; thumb top: proportional across the remaining track.
        let thumb_h = ((height * height) / total).clamp(1, height);
        let thumb_top = (top * (height - thumb_h)) / max_top;
        let track = Rect {
            x: area.x + area.width - 1,
            width: 1,
            ..area
        };
        let thumb_style = Style::default().bg(Color::DarkGray);
        let lines: Vec<TuiLine> = (0..height)
            .map(|y| {
                if (thumb_top..thumb_top + thumb_h).contains(&y) {
                    TuiLine::from(Span::styled(" ", thumb_style))
                } else {
                    TuiLine::from("")
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), track);
    }
}

/// Whether `(row, col)` is a hit on the chat viewport's scrollbar (the
/// rightmost viewport column, shown only while the conversation overflows
/// the viewport). The TUI uses this to grab-and-drag the scrollbar.
pub fn scrollbar_hit(
    app: &App,
    terminal_view: Option<&TerminalView>,
    area: Rect,
    row: u16,
    col: u16,
) -> bool {
    let viewport_area = screen_layout(app, terminal_view, framed_area(area))[2];
    if col != viewport_area.x + viewport_area.width - 1 {
        return false;
    }
    if row < viewport_area.y || row >= viewport_area.y + viewport_area.height {
        return false;
    }
    let width = viewport_area.width as usize;
    let total = app.viewport.row_count(width.saturating_sub(2).max(1));
    total > viewport_area.height as usize && viewport_area.width > 2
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
    let view = viewport_frame(app, viewport_area);
    // A click on the sticky header row collapses the block it belongs to.
    if let Some(sticky) = &view.sticky {
        if row == viewport_area.y.saturating_add(view.pad as u16) {
            return sticky.line_idx;
        }
    }
    for (y, row_) in &view.visible {
        if *y == row
            && (row_.kind == RowKind::ThoughtHeader || row_.kind == RowKind::ToolCallHeader)
        {
            return row_.line_idx;
        }
    }
    None
}

/// Whether `(row, col)` is a hit on the plan panel's minimize/restore
/// affordance: anywhere on the minimized tab (restores the panel), or the
/// panel's title row — its top border (minimizes it). Returns `false` when
/// no plan panel or tab is on screen.
pub fn plan_toggle_at(
    app: &App,
    terminal_view: Option<&TerminalView>,
    area: Rect,
    row: u16,
    col: u16,
) -> bool {
    let framed = framed_area(area);
    if !plan_tab_visible(app, framed) && !plan_panel_visible(app, framed) {
        return false;
    }
    let layout = screen_layout(app, terminal_view, framed);
    let panel = layout[4];
    if plan_tab_visible(app, framed) {
        return row >= panel.y
            && row < panel.y + panel.height
            && col >= panel.x
            && col < panel.x + panel.width;
    }
    // Only the title row (the top border) collapses the panel, so clicks on
    // the entries themselves stay inert.
    row == panel.y && col >= panel.x && col < panel.x + panel.width
}

/// A half-height padding row at a user message band's edge: the band colour
/// as half-block glyphs, so the edge reads as roughly 50% of a row (the
/// same treatment as the input box's edges).
fn band_edge_row(glyph: char, width: usize) -> TuiLine<'static> {
    TuiLine::from(Span::styled(
        glyph.to_string().repeat(width),
        Style::default().fg(INPUT_BG),
    ))
}

/// Renders one display row. `width` is the viewport width used to pad
/// code-block background bands to the full row.
fn render_row(row: &DisplayRow, width: usize) -> TuiLine<'_> {
    match row.kind {
        RowKind::Separator => TuiLine::from(""),
        RowKind::User => {
            // The input box's background colour as a full-width band (the
            // "> " prefix of the first line is part of the row's text).
            let text = row.text();
            let used = text.chars().count();
            let mut spans = vec![Span::styled(
                text.to_string(),
                Style::default().fg(Color::White).bg(INPUT_BG),
            )];
            if used < width {
                spans.push(Span::styled(
                    " ".repeat(width - used),
                    Style::default().bg(INPUT_BG),
                ));
            }
            TuiLine::from(spans)
        }
        RowKind::UserBandTop => band_edge_row('▄', width),
        RowKind::UserBandBottom => band_edge_row('▀', width),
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

/// Renders the docked plan panel: the agent's working plan as a status-marked
/// list (`✓` completed, `◐` in progress, `○` pending), with long entries
/// word-wrapped under a hanging indent. The panel scrolls so the first
/// in-progress entry stays visible (the bottom of the list when nothing is
/// in progress).
fn render_plan_panel(frame: &mut Frame, area: Rect, app: &App) {
    let Some(entries) = app.plan.as_ref().filter(|entries| !entries.is_empty()) else {
        return;
    };
    let (done, total) = app.plan_progress().unwrap_or((0, entries.len()));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(format!(" Plan ({done}/{total}) "));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // One blank row above and below and one blank column left and right
    // inside the border, so the bullets never touch it.
    let inner = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(inner)[1];
    let inner = Layout::horizontal([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(inner)[1];

    // The marker takes two columns ("✓ "), so wrapped continuation lines
    // indent to match.
    let marker_width = 2usize;
    let text_width = inner.width.saturating_sub(marker_width as u16).max(1) as usize;
    let indent = " ".repeat(marker_width);

    let mut lines: Vec<TuiLine> = Vec::new();
    let mut in_progress_line: Option<usize> = None;
    for entry in entries {
        let (marker, style) = match entry.status.as_str() {
            "completed" => ("✓ ", Style::default().fg(Color::Green)),
            "in_progress" => (
                "◐ ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            _ => ("○ ", Style::default().fg(Color::DarkGray)),
        };
        if entry.status == "in_progress" && in_progress_line.is_none() {
            in_progress_line = Some(lines.len());
        }
        for (k, segment) in wrap_input_line(&entry.content, text_width)
            .iter()
            .enumerate()
        {
            let prefix = if k == 0 {
                Span::styled(marker.to_string(), style)
            } else {
                Span::raw(indent.clone())
            };
            let mut spans = vec![prefix];
            spans.push(Span::styled(segment.text.clone(), style));
            lines.push(TuiLine::from(spans));
        }
    }

    // Scroll so the focus row (the first in-progress entry, else the last)
    // stays visible.
    let max_rows = inner.height as usize;
    let focus = in_progress_line.unwrap_or(lines.len().saturating_sub(1));
    let scroll = focus
        .saturating_sub(max_rows.saturating_sub(1))
        .min(lines.len().saturating_sub(max_rows));
    let visible: Vec<TuiLine> = lines.iter().skip(scroll).take(max_rows).cloned().collect();
    let paragraph = Paragraph::new(visible);
    frame.render_widget(paragraph, inner);
}

/// Renders the minimized plan tab: a one-column strip on the right edge (the
/// panel's collapsed stand-in) with a `▸` handle at the vertical middle.
/// Clicking the handle — or pressing Ctrl+T — restores the panel.
fn render_plan_tab(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(Color::DarkGray));
    frame.render_widget(block, area);
    // The handle glows green once every entry is done, cyan while work
    // remains.
    let all_done = app
        .plan_progress()
        .is_some_and(|(done, total)| done == total && total > 0);
    let handle = Span::styled(
        "▸",
        Style::default()
            .fg(if all_done { Color::Green } else { Color::Cyan })
            .add_modifier(Modifier::BOLD),
    );
    let y = area.y.saturating_add(area.height / 2);
    frame.render_widget(
        Paragraph::new(handle),
        Rect {
            x: area.x,
            y,
            width: 1,
            height: 1,
        },
    );
}

/// The modal geometry shared by all overlays: the box width (clamped to the
/// framed area) and the content width inside the border and one column of
/// padding per side.
fn modal_geometry(framed: Rect) -> (u16, usize) {
    let width = framed.width.saturating_sub(6).clamp(12, 72);
    let content_width = width.saturating_sub(4).max(4) as usize;
    (width, content_width)
}

/// Renders a centered modal over the rest of the UI: clears the box area
/// (a `Block` only paints its border and style, so the chat glyphs
/// underneath would otherwise show through the modal's empty cells), draws
/// the bordered box every overlay shares, and renders the scrolled window
/// of `lines` (clipped to the box height).
fn render_modal(
    frame: &mut Frame,
    framed: Rect,
    title: &str,
    lines: Vec<TuiLine<'static>>,
    scroll: usize,
) {
    let (width, _content_width) = modal_geometry(framed);
    let max_content = framed.height.saturating_sub(2).max(1) as usize;
    let visible: Vec<TuiLine> = lines.into_iter().skip(scroll).take(max_content).collect();
    let height = (visible.len() as u16).saturating_add(2);
    let modal = Rect {
        x: framed.x + framed.width.saturating_sub(width) / 2,
        y: framed.y + framed.height.saturating_sub(height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, modal);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(format!(" {title} "))
        .style(Style::default().bg(Color::Rgb(24, 24, 24)));
    frame.render_widget(Paragraph::new(visible).block(block), modal);
}

/// Renders the MCP prompt modal (when one is active) centered over the rest
/// of the UI: the question, the choices (or the freeform line), and a hint.
fn render_prompt_overlay(frame: &mut Frame, app: &App) {
    let Some(overlay) = app.prompt.as_ref() else {
        return;
    };
    let area = framed_area(frame.area());
    let (_width, content_width) = modal_geometry(area);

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

    // The answer buffer's cursor line within `lines` (for scrolling once the
    // wrapped content no longer fits).
    let mut cursor_line: Option<usize> = None;

    match overlay.request.tool {
        ToolName::UserPrompt => {
            let (answer, answer_cursor) = answer_lines(&overlay.input, content_width, answer_style);
            cursor_line = Some(lines.len() + answer_cursor);
            lines.extend(answer);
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
                lines.push(TuiLine::from(""));
                let (answer, answer_cursor) =
                    answer_lines(&overlay.input, content_width, answer_style);
                cursor_line = Some(lines.len() + answer_cursor);
                lines.extend(answer);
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

    // The box grows downward with the wrapped content; once the content no
    // longer fits between the borders it scrolls to keep the cursor's line
    // visible.
    let max_content = area.height.saturating_sub(2).max(1) as usize;
    let scroll = match cursor_line {
        Some(cl) if lines.len() > max_content => cl
            .saturating_sub(max_content - 1)
            .min(lines.len() - max_content),
        _ => 0,
    };
    render_modal(frame, area, overlay.request.tool.as_str(), lines, scroll);
}

/// Renders the model / reasoning-level selector modal (when one is open):
/// the option's label and description, its values with the cursor (the
/// current value marked), and a hint.
fn render_config_selector(frame: &mut Frame, app: &App) {
    let Some(selector) = app.config_selector.as_ref() else {
        return;
    };
    let area = framed_area(frame.area());
    let (_width, content_width) = modal_geometry(area);

    let selected_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let mut lines: Vec<TuiLine> = Vec::new();
    for segment in wrap_input_line(&selector.option.name, content_width) {
        lines.push(TuiLine::from(Span::styled(
            segment.text,
            Style::default().add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(description) = &selector.option.description {
        for segment in wrap_input_line(description, content_width) {
            lines.push(TuiLine::from(Span::styled(
                segment.text,
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    lines.push(TuiLine::from(""));

    for (index, option) in selector.option.options.iter().enumerate() {
        let selected = index == selector.cursor;
        let marker = if selected { "❯ " } else { "  " };
        let style = if selected {
            selected_style
        } else {
            Style::default()
        };
        let mut line = vec![Span::styled(
            format!("{marker}{}. {}", index + 1, option.name),
            style,
        )];
        if option.value == selector.option.current_value {
            line.push(Span::styled(
                "  (current)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(TuiLine::from(line));
    }

    lines.push(TuiLine::from(""));
    lines.push(TuiLine::from(Span::styled(
        "↑/↓ or 1-9 select · Enter confirm · Esc cancel",
        Style::default().fg(Color::DarkGray),
    )));

    // The list is short; clip rather than scroll (a value list taller than
    // the terminal is out of scope).
    render_modal(frame, area, &selector.option.name, lines, 0);
}

/// The `/help` popup's command section (`(command, description)` pairs).
const HELP_COMMANDS: &[(&str, &str)] = &[
    ("/new", "start a fresh session"),
    ("/resume [id]", "resume a session (no argument lists them)"),
    ("/forget <id|all>", "forget a session from the log"),
    (
        "/model [name]",
        "pick the model (no argument opens the picker)",
    ),
    ("/reason [level]", "pick the reasoning level"),
    ("/status", "session, model and usage info"),
    ("/help", "this popup"),
    ("/quit", "quit (/exit works too)"),
];

/// The `/help` popup's key section (`(keys, description)` pairs).
const HELP_KEYS: &[(&str, &str)] = &[
    ("Enter", "submit (queues while working)"),
    ("Ctrl+Enter / Ctrl+S", "steer while working"),
    ("Shift+Enter", "newline"),
    ("Esc / Ctrl+C", "cancel"),
    ("Ctrl+Q", "clear queued messages"),
    ("Ctrl+P", "cycle the /plan prefix"),
    ("Ctrl+G", "raw/rendered markdown"),
    ("Ctrl+T", "plan panel minimize/restore"),
    ("PageUp / PageDown / wheel", "scroll"),
    ("Ctrl+Home / Ctrl+End", "jump to top / bottom"),
    ("Tab", "toggle thinking"),
];

/// Renders the `/help` popup (when open) centered over the rest of the UI:
/// the commands and keys in two sections, scrollable with the arrow keys
/// when the content is taller than the terminal.
fn render_help_overlay(frame: &mut Frame, app: &App) {
    if !app.help_open {
        return;
    }
    let area = framed_area(frame.area());
    let (_width, content_width) = modal_geometry(area);

    let heading_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let cmd_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(Color::DarkGray);

    let mut lines: Vec<TuiLine> = Vec::new();
    push_help_section(
        &mut lines,
        "commands",
        HELP_COMMANDS,
        content_width,
        heading_style,
        cmd_style,
        desc_style,
    );
    lines.push(TuiLine::from(""));
    push_help_section(
        &mut lines,
        "keys",
        HELP_KEYS,
        content_width,
        heading_style,
        cmd_style,
        desc_style,
    );
    lines.push(TuiLine::from(""));
    lines.push(TuiLine::from(Span::styled(
        "↑/↓ scroll · Esc close",
        desc_style,
    )));

    // The popup scrolls when the content is taller than the terminal (the
    // offset is clamped here so the stored value can never over-scroll).
    let max_content = area.height.saturating_sub(2).max(1) as usize;
    let scroll = app.help_scroll.min(lines.len().saturating_sub(max_content));
    render_modal(frame, area, "help", lines, scroll);
}

/// Pushes one `/help` section: an uppercase heading, then one line per entry
/// (`command` column padded and highlighted, `description` in the faded
/// style). Descriptions too long for one line wrap onto indented continuation
/// lines.
fn push_help_section(
    lines: &mut Vec<TuiLine<'static>>,
    title: &str,
    entries: &[(&str, &str)],
    content_width: usize,
    heading_style: Style,
    cmd_style: Style,
    desc_style: Style,
) {
    lines.push(TuiLine::from(Span::styled(
        title.to_uppercase(),
        heading_style,
    )));
    let pad = entries
        .iter()
        .map(|(cmd, _)| cmd.chars().count())
        .max()
        .unwrap_or(0);
    let desc_width = content_width.saturating_sub(pad + 2).max(4);
    for (cmd, desc) in entries {
        if desc.chars().count() <= desc_width {
            lines.push(TuiLine::from(vec![
                Span::styled(format!("{cmd:<pad$}  "), cmd_style),
                Span::styled((*desc).to_string(), desc_style),
            ]));
        } else {
            lines.push(TuiLine::from(Span::styled(
                format!("{cmd:<pad$}  "),
                cmd_style,
            )));
            for segment in wrap_input_line(desc, desc_width) {
                lines.push(TuiLine::from(Span::styled(
                    format!("{}{}", " ".repeat(pad + 2), segment.text),
                    desc_style,
                )));
            }
        }
    }
}

/// The answer buffer rendered as wrapped display lines: every logical line is
/// word-wrapped to `width` (the box grows downward instead of running past
/// the border), the first line carries the `"> "` prompt prefix, and a block
/// cursor marks the wrapped cursor position. Returns the lines and the index
/// of the cursor's line within them.
fn answer_lines(
    input: &super::input::InputArea,
    width: usize,
    style: Style,
) -> (Vec<TuiLine<'static>>, usize) {
    let mut out: Vec<TuiLine<'static>> = Vec::new();
    let mut cursor_row = 0;
    for (i, line) in input.lines().iter().enumerate() {
        // The first line carries the "> " prefix: it wraps two columns
        // narrower, and the prefix shifts its char indices by two.
        let (text, shift) = if i == 0 {
            (format!("> {line}"), 2)
        } else {
            (line.clone(), 0)
        };
        let segments = wrap_input_line(&text, width);
        let target = if i == input.cursor_row() {
            Some(input.cursor_col() + shift)
        } else {
            None
        };
        let last = segments.len() - 1;
        for (k, seg) in segments.iter().enumerate() {
            let cursor_col = target.and_then(|t| {
                if t < seg.end || k == last {
                    Some((t - seg.start.min(t)).min(seg.text.chars().count()))
                } else {
                    None
                }
            });
            let mut spans = Vec::new();
            match cursor_col {
                None => spans.push(Span::styled(seg.text.clone(), style)),
                Some(col) => {
                    let chars: Vec<char> = seg.text.chars().collect();
                    let before: String = chars.iter().take(col).collect();
                    let at = chars.get(col).copied().unwrap_or(' ');
                    let after: String = chars.iter().skip(col + 1).collect();
                    spans.push(Span::styled(before, style));
                    spans.push(Span::styled(
                        at.to_string(),
                        Style::default().bg(Color::Gray).fg(Color::Black),
                    ));
                    spans.push(Span::styled(after, style));
                    cursor_row = out.len();
                }
            }
            out.push(TuiLine::from(spans));
        }
    }
    (out, cursor_row)
}

/// Renders the input area: a Copilot-style box — no border, a lighter
/// background, a bar-coloured stripe on the left (cyan while plan mode is
/// on), and half-height padding rows above and below the text. Long logical
/// lines are word-wrapped into display segments and the box scrolls so the
/// cursor stays visible.
fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    // The bar plus the left padding; the right padding keeps wrapped text
    // clear of the band's edge.
    let inner_width = area
        .width
        .saturating_sub(INPUT_LEFT_INSET + INPUT_PADDING)
        .max(1) as usize;
    // The text rows between the vertical padding rows.
    let inner_height = area.height.saturating_sub(2 * INPUT_VPAD).max(1) as usize;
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

    // The bar stays engaged after the buffer clears (like the old border):
    // the mode flag outlives the text.
    let bar_color = if app.plan_active() {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let width = area.width as usize;
    // The bar is a background stripe in the bar colour (no glyph), matching
    // the band's half-height treatment: the padding rows are half-block rows
    // in the bar colour and the band colour, so the whole box reads as if the
    // text carried ~50% padding instead of a full blank row on each side.
    let edge_row = |glyph: char| {
        TuiLine::from(vec![
            Span::styled(glyph.to_string(), Style::default().fg(bar_color)),
            Span::styled(
                vec![glyph; width.saturating_sub(1)]
                    .into_iter()
                    .collect::<String>(),
                Style::default().fg(INPUT_BG),
            ),
        ])
    };
    let mut visible: Vec<TuiLine> = (0..INPUT_VPAD).map(|_| edge_row('▄')).collect();
    // Full band rows: the bar stripe, then the band-coloured padding, text
    // and fill up to the edge.
    visible.extend(segments.iter().skip(scroll).take(inner_height).map(|seg| {
        let used = 1 + INPUT_PADDING as usize + seg.text.chars().count();
        TuiLine::from(vec![
            Span::styled(" ", Style::default().bg(bar_color)),
            Span::styled(
                format!("{}{}", " ".repeat(INPUT_PADDING as usize), seg.text),
                Style::default().fg(Color::White).bg(INPUT_BG),
            ),
            Span::styled(
                " ".repeat(width.saturating_sub(used)),
                Style::default().bg(INPUT_BG),
            ),
        ])
    }));
    visible.extend((0..INPUT_VPAD).map(|_| edge_row('▀')));
    let paragraph = Paragraph::new(visible);
    frame.render_widget(paragraph, area);

    // Position the cursor inside the input area (account for the bar, the
    // vertical padding, the wrap scroll, and keep it off the right edge).
    let cursor_x = area
        .x
        .saturating_add(INPUT_LEFT_INSET)
        .saturating_add(cursor_col.min(inner_width.saturating_sub(1)) as u16);
    let cursor_y = area
        .y
        .saturating_add(INPUT_VPAD)
        .saturating_add(cursor_row.saturating_sub(scroll) as u16);
    frame.set_cursor_position((cursor_x, cursor_y));
}

/// Renders the status bar (1 row): the status text on the left; on the
/// right, the model / reasoning labels (when the agent advertises a model
/// selector) followed by the git summary (when the workspace is a
/// repository).
fn render_status(frame: &mut Frame, area: Rect, app: &App) {
    let mut mode = String::new();
    if app.plan_active() {
        mode.push_str("[plan] ");
    }
    // The plan-progress chip stands in for the panel title on terminals too
    // narrow to dock the panel.
    if !plan_panel_visible(app, area) {
        if let Some((done, total)) = app.plan_progress() {
            mode.push_str(&format!("[plan {done}/{total}] "));
        }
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

    // The model/reasoning labels and the git summary occupy the right edge
    // (model first, then git); the status text gets the rest.
    let mut right_spans = config_spans(app);
    if !right_spans.is_empty() && app.git.is_some() {
        // Extra breathing room between the model info and the git summary
        // (the git spans start with their own `Git: ` label).
        right_spans.push(Span::raw("   "));
    }
    right_spans.extend(
        app.git
            .as_ref()
            .map(super::git::status_spans)
            .unwrap_or_default(),
    );
    let right_width: u16 = right_spans
        .iter()
        .map(|s| s.content.chars().count() as u16)
        .sum();
    let right_width = right_width.min(area.width);

    let left_width = area.width.saturating_sub(right_width);
    let left_area = Rect::new(area.x, area.y, left_width, area.height);
    let right_area = Rect::new(area.x + left_width, area.y, right_width, area.height);

    let paragraph = Paragraph::new(TuiLine::from(Span::styled(
        text,
        Style::default().fg(fg).add_modifier(Modifier::BOLD),
    )))
    .style(Style::default().bg(Color::Black));
    frame.render_widget(paragraph, left_area);

    if right_width > 0 {
        frame.render_widget(
            Paragraph::new(TuiLine::from(right_spans)).style(Style::default().bg(Color::Black)),
            right_area,
        );
    }
}

/// Longest model label shown in the status bar before truncation.
const MODEL_LABEL_MAX: usize = 28;
/// Longest reasoning-level label shown in the status bar before truncation.
const REASONING_LABEL_MAX: usize = 12;

/// The status-bar model / reasoning labels (rendered left of the git
/// summary): a dimmed `Model:` label, the selected model (cyan) plus the
/// reasoning level (yellow) when one other than `off` is selected. Empty
/// when the agent advertises no model selector.
fn config_spans(app: &App) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let Some(model) = app
        .config_option(super::app::MODEL_OPTION_ID)
        .filter(|o| !o.current_value.is_empty())
    else {
        return spans;
    };
    spans.push(Span::styled("Model:", Color::DarkGray));
    spans.push(Span::styled(
        format!(" {}", ellipsize(&model.current_value, MODEL_LABEL_MAX)),
        Style::default().fg(Color::Cyan),
    ));
    if let Some(level) = app
        .config_option(super::app::REASONING_OPTION_ID)
        .filter(|o| !o.current_value.is_empty() && o.current_value != super::app::REASONING_OFF)
    {
        spans.push(Span::styled(
            format!(" {}", ellipsize(&level.current_value, REASONING_LABEL_MAX)),
            Style::default().fg(Color::Yellow),
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// A model + reasoning config-option pair (current: `gpt-5` / `high`).
    fn config_options() -> Vec<crate::acp::ConfigOption> {
        serde_json::from_value(serde_json::json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gpt-5",
                "options": [
                    { "value": "default-model", "name": "default-model" },
                    { "value": "gpt-5", "name": "gpt-5" },
                ],
            },
            {
                "id": "thought_level",
                "name": "Reasoning Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": "high",
                "options": [
                    { "value": "off", "name": "Off" },
                    { "value": "high", "name": "High" },
                ],
            },
        ]))
        .expect("fixture parses")
    }

    #[test]
    fn status_bar_shows_model_then_reasoning_then_git_on_the_right() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.set_config_options(config_options());
        app.git = Some(super::super::git::GitSummary {
            branch: Some("main".to_string()),
            ..Default::default()
        });
        let rows = render_rows(&app, 60, 20);
        let status = &rows[18];
        let model = status.find("gpt-5").expect("model missing");
        let reasoning = status.find("high").expect("reasoning missing");
        let git = status.find("Git:").expect("git missing");
        assert!(model < reasoning, "model must precede reasoning: {status}");
        assert!(
            reasoning < git,
            "model info must precede git info: {status}"
        );
        let gap = &status[reasoning + "high".len()..git];
        assert_eq!(
            gap, "   ",
            "model/git info must be 3 spaces apart: {status}"
        );
    }

    #[test]
    fn status_bar_hides_the_off_reasoning_level() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        let mut options = config_options();
        options[1].current_value = "off".to_string();
        app.set_config_options(options);
        let rows = render_rows(&app, 60, 20);
        let status = &rows[18];
        assert!(status.contains("gpt-5"), "model missing: {status}");
        assert!(!status.contains("off"), "off must stay hidden: {status}");
    }

    #[test]
    fn status_bar_without_config_options_is_unchanged() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.git = Some(super::super::git::GitSummary {
            branch: Some("main".to_string()),
            ..Default::default()
        });
        let rows = render_rows(&app, 60, 20);
        let status = &rows[18];
        assert!(status.contains("main"), "git missing: {status}");
    }

    #[test]
    fn config_selector_modal_lists_the_options_and_the_current_value() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.set_config_options(config_options());
        let option = app.config_option("model").unwrap().clone();
        app.open_config_selector(option);
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(joined.contains("Model"), "title missing: {rows:?}");
        assert!(
            joined.contains("default-model"),
            "options missing: {rows:?}"
        );
        assert!(joined.contains("gpt-5"), "options missing: {rows:?}");
        assert!(
            joined.contains("(current)"),
            "current marker missing: {rows:?}"
        );
        assert!(joined.contains("Enter confirm"), "hint missing: {rows:?}");
    }

    #[test]
    fn help_popup_lists_commands_and_keys() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.open_help();
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(joined.contains("COMMANDS"), "heading missing: {rows:?}");
        assert!(joined.contains("/resume"), "command missing: {rows:?}");
        assert!(joined.contains("/forget"), "command missing: {rows:?}");
        assert!(joined.contains("KEYS"), "heading missing: {rows:?}");
        assert!(joined.contains("Enter"), "key missing: {rows:?}");
    }

    #[test]
    fn help_popup_scrolls_to_reach_the_hint() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.open_help();
        // An over-large offset clamps to the bottom of the content.
        app.help_scroll = usize::MAX;
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(joined.contains("Esc close"), "hint missing: {rows:?}");
        assert!(
            !joined.contains("COMMANDS"),
            "top should scroll out of view: {rows:?}"
        );
    }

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

    /// An app with a three-entry working plan (one done, one in progress).
    fn app_with_plan() -> App {
        use crate::acp::PlanEntry;
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("do the thing");
        app.plan = Some(vec![
            PlanEntry {
                content: "Understand the layout".into(),
                status: "completed".into(),
            },
            PlanEntry {
                content: "Add the plan panel".into(),
                status: "in_progress".into(),
            },
            PlanEntry {
                content: "Write the tests".into(),
                status: "pending".into(),
            },
        ]);
        app
    }

    #[test]
    fn plan_panel_shows_entries_with_status_markers() {
        let app = app_with_plan();
        let rows = render_rows(&app, 110, 24);
        let joined = rows.join("\n");
        assert!(
            joined.contains("Plan (1/3)"),
            "panel title missing: {rows:?}"
        );
        assert!(
            joined.contains("✓ Understand the layout"),
            "completed entry missing: {rows:?}"
        );
        assert!(
            joined.contains("◐ Add the plan panel"),
            "in-progress entry missing: {rows:?}"
        );
        assert!(
            joined.contains("○ Write the tests"),
            "pending entry missing: {rows:?}"
        );
        // The chat still renders alongside the panel.
        assert!(joined.contains("do the thing"), "chat missing: {rows:?}");
        // The entries keep a one-column margin inside the border: the row
        // below the title border is blank, and the first entry sits one
        // space clear of the left border.
        let title_row = rows
            .iter()
            .position(|r| r.contains("Plan (1/3)"))
            .expect("title row");
        let below = &rows[title_row + 1];
        assert!(
            !below.contains('✓') && !below.contains('◐') && !below.contains('○'),
            "row below the title border must be blank padding: {below:?}"
        );
        assert!(
            rows[title_row + 2].contains("│ ✓"),
            "first entry must sit one column clear of the border: {rows:?}"
        );
    }

    #[test]
    fn plan_panel_hidden_on_narrow_terminals_shows_the_chip() {
        let app = app_with_plan();
        let rows = render_rows(&app, 80, 24);
        let joined = rows.join("\n");
        assert!(!joined.contains("Plan ("), "panel must be hidden: {rows:?}");
        assert!(
            joined.contains("[plan 1/3]"),
            "progress chip missing from the status bar: {rows:?}"
        );
    }

    #[test]
    fn plan_panel_sits_one_column_clear_of_the_chat() {
        let app = app_with_plan();
        let area = Rect::new(0, 0, 110, 24);
        let layout = screen_layout(&app, None, framed_area(area));
        let chat = layout[2];
        let panel = layout[4];
        assert_eq!(
            chat.x + chat.width + PLAN_PANEL_GAP,
            panel.x,
            "chat must stop one column short of the plan border"
        );
        assert_eq!(panel.width, PLAN_PANEL_WIDTH);
    }

    #[test]
    fn minimizing_the_plan_collapses_it_to_a_tab() {
        let mut app = app_with_plan();
        app.toggle_plan_panel();
        let rows = render_rows(&app, 110, 24);
        let joined = rows.join("\n");
        assert!(
            !joined.contains("Plan ("),
            "panel must stay collapsed: {rows:?}"
        );
        assert!(joined.contains('▸'), "tab handle missing: {rows:?}");
        assert!(
            joined.contains("[plan 1/3]"),
            "progress chip missing from the status bar: {rows:?}"
        );
        let area = Rect::new(0, 0, 110, 24);
        let layout = screen_layout(&app, None, framed_area(area));
        assert_eq!(layout[4].width, PLAN_TAB_WIDTH);
        // The minimized tab keeps the same one-column gap as the panel.
        let chat = layout[2];
        assert_eq!(
            chat.x + chat.width + PLAN_PANEL_GAP,
            layout[4].x,
            "chat must stop one column short of the tab"
        );
    }

    #[test]
    fn plan_toggle_clicks_hit_the_title_row_and_the_tab() {
        let mut app = app_with_plan();
        let area = Rect::new(0, 0, 110, 24);
        let framed = framed_area(area);
        let panel = screen_layout(&app, None, framed)[4];
        // The panel's title row minimizes it; the entries do not.
        assert!(plan_toggle_at(&app, None, area, panel.y, panel.x + 2));
        assert!(!plan_toggle_at(&app, None, area, panel.y + 2, panel.x + 2));
        // Once minimized, the tab is a hit anywhere.
        app.toggle_plan_panel();
        let tab = screen_layout(&app, None, framed)[4];
        assert!(plan_toggle_at(&app, None, area, tab.y, tab.x));
        assert!(plan_toggle_at(
            &app,
            None,
            area,
            tab.y + tab.height - 1,
            tab.x
        ));
        assert!(!plan_toggle_at(&app, None, area, tab.y, tab.x + tab.width));
        // No plan: no hits.
        let bare = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        assert!(!plan_toggle_at(&bare, None, area, panel.y, panel.x + 2));
    }

    #[test]
    fn no_plan_panel_and_no_chip_without_a_plan() {
        let app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        let rows = render_rows(&app, 110, 24);
        let joined = rows.join("\n");
        assert!(!joined.contains("Plan ("), "panel must be absent: {rows:?}");
        assert!(!joined.contains("[plan "), "chip must be absent: {rows:?}");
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
    fn prompt_overlay_diff_over_chat_covers_every_modal_cell() {
        // Frame 1: dense chat log only (no modal).
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX");
        for _ in 0..12 {
            app.handle_event(&crate::acp::PromptEvent::MessageChunk {
                text: "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\n".into(),
            });
        }
        let before = render_buffer(&app, 60, 20);
        // Frame 2: the modal appears over the same chat log.
        app.present_prompt(
            1,
            crate::mcp::tools::PromptRequest {
                tool: ToolName::UserPrompt,
                prompt: "Continue?".to_string(),
                options: Vec::new(),
                allow_freeform: false,
            },
        );
        let after = render_buffer(&app, 60, 20);
        // The diff the terminal receives between the two frames must rewrite
        // every modal cell: no chat glyph may survive, and every cell must
        // carry the modal background (the answer cursor excepted).
        let updates = before.diff(&after);
        let modal = user_prompt_modal_rect(60, 20);
        let bg = Color::Rgb(24, 24, 24);
        for gy in modal.top()..modal.bottom() {
            for gx in modal.left()..modal.right() {
                let cell = updates
                    .iter()
                    .find(|(ux, uy, _)| *ux == gx && *uy == gy)
                    .map(|(_, _, cell)| cell)
                    .unwrap_or_else(|| {
                        panic!("modal cell ({gx},{gy}) missing from the frame diff")
                    });
                assert_ne!(
                    cell.symbol(),
                    "X",
                    "chat glyph leaks through the modal diff at ({gx},{gy}): {cell:?}"
                );
                assert!(
                    cell.style().bg == Some(bg) || cell.style().bg == Some(Color::Gray),
                    "modal cell ({gx},{gy}) has wrong bg in diff: {cell:?}"
                );
            }
        }
    }

    /// The modal rect `render_prompt_overlay` computes for a 60x20 terminal
    /// with a five-content-line modal (prompt, blank, answer, blank, hint).
    fn user_prompt_modal_rect(width: u16, height: u16) -> Rect {
        let area = framed_area(Rect::new(0, 0, width, height));
        let w = area.width.saturating_sub(6).clamp(12, 72);
        let h: u16 = 5 + 2;
        Rect::new(
            area.x + area.width.saturating_sub(w) / 2,
            area.y + area.height.saturating_sub(h) / 2,
            w,
            h,
        )
    }

    /// An app with dense chat content filling the viewport plus a
    /// `user_prompt` modal.
    fn chat_plus_prompt_app() -> App {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX");
        for _ in 0..12 {
            app.handle_event(&crate::acp::PromptEvent::MessageChunk {
                text: "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\n".into(),
            });
        }
        app.present_prompt(
            1,
            crate::mcp::tools::PromptRequest {
                tool: ToolName::UserPrompt,
                prompt: "Continue?".to_string(),
                options: Vec::new(),
                allow_freeform: false,
            },
        );
        app
    }

    #[test]
    fn prompt_overlay_background_masks_chat_log() {
        let app = chat_plus_prompt_app();
        let buffer = render_buffer(&app, 60, 20);
        let modal = user_prompt_modal_rect(60, 20);
        let bg = Color::Rgb(24, 24, 24);
        for gy in modal.top()..modal.bottom() {
            for gx in modal.left()..modal.right() {
                let cell = buffer.cell((gx, gy)).expect("cell in buffer");
                assert_ne!(
                    cell.symbol(),
                    "X",
                    "chat glyph leaks through the modal at ({gx},{gy}): {cell:?}"
                );
                // The answer cursor cell intentionally carries a Gray bg.
                assert!(
                    cell.style().bg == Some(bg) || cell.style().bg == Some(Color::Gray),
                    "modal cell ({gx},{gy}) missing bg: {cell:?}"
                );
            }
        }
    }

    #[test]
    fn prompt_overlay_wraps_long_answers_within_the_border() {
        let mut app = chat_plus_prompt_app();
        app.prompt
            .as_mut()
            .unwrap()
            .input
            .insert_str(&"alpha beta gamma delta epsilon zeta ".repeat(5));
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        // The long answer wraps across several display lines instead of
        // running past the border (where it would be cut off).
        assert!(
            joined.matches("alpha").count() >= 2,
            "long answer did not wrap: {rows:?}"
        );
        assert!(joined.contains("zeta"), "answer text lost: {rows:?}");
    }

    #[test]
    fn prompt_overlay_scrolls_to_keep_the_cursor_visible() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.present_prompt(
            1,
            crate::mcp::tools::PromptRequest {
                tool: ToolName::UserPrompt,
                prompt: "Question?".to_string(),
                options: Vec::new(),
                allow_freeform: false,
            },
        );
        // Far more text than fits: the box fills up and scrolls, keeping the
        // cursor's line inside the modal.
        app.prompt
            .as_mut()
            .unwrap()
            .input
            .insert_str(&"fill text ".repeat(150));
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(
            !joined.contains("Enter submit"),
            "hint should have scrolled out of the full box: {rows:?}"
        );
        let buffer = render_buffer(&app, 60, 20);
        let mut cursor = None;
        for y in 0..20 {
            for x in 0..60 {
                if let Some(cell) = buffer.cell((x, y)) {
                    if cell.style().bg == Some(Color::Gray) {
                        cursor = Some((x, y));
                    }
                }
            }
        }
        let (cx, cy) = cursor.expect("answer cursor missing from the buffer");
        // The cursor sits inside the framed area, on a visible line.
        assert!(
            (1..19).contains(&cy) && (1..59).contains(&cx),
            "cursor escaped the modal at ({cx},{cy})"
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
    fn pending_dock_shows_queued_messages_faded_above_the_input() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.begin_turn();
        app.queue_message("first queued".into());
        app.queue_message("second queued".into());
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(
            joined.contains("» first queued"),
            "first queued message missing: {rows:?}"
        );
        assert!(
            joined.contains("» second queued"),
            "second queued message missing: {rows:?}"
        );
        // The dock sits directly above the blank row and the input box.
        let area = Rect::new(0, 0, 60, 20);
        let layout = screen_layout(&app, None, framed_area(area));
        let dock = layout[6];
        assert_eq!(dock.height, 2);
        // The queued rows render inside the dock rect, not the chat viewport.
        let first_dock_row = &rows[dock.y as usize];
        assert!(
            first_dock_row.contains("» first queued"),
            "dock row missing its message: {rows:?}"
        );
        // Clearing the queue removes the dock (and the status-bar chip).
        app.clear_queue();
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(
            !joined.contains("» first queued"),
            "dock must be gone: {rows:?}"
        );
        assert!(!joined.contains("[queued"), "chip must be gone: {rows:?}");
    }

    #[test]
    fn pending_dock_collapses_the_overflow_into_a_summary() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.begin_turn();
        for i in 0..6 {
            app.queue_message(format!("msg {i}"));
        }
        let rows = render_rows(&app, 60, 20);
        let joined = rows.join("\n");
        assert!(
            joined.contains("» msg 3"),
            "the last visible entry missing: {rows:?}"
        );
        assert!(
            !joined.contains("» msg 4"),
            "overflow entry must be collapsed: {rows:?}"
        );
        assert!(
            joined.contains("+2 more queued"),
            "overflow summary missing: {rows:?}"
        );
    }

    #[test]
    fn ellipsize_truncates_with_an_ellipsis() {
        assert_eq!(ellipsize("hello", 10), "hello");
        assert_eq!(ellipsize("hello", 5), "hello");
        assert_eq!(ellipsize("hello", 4), "hel…");
        assert_eq!(ellipsize("hello", 1), "…");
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
                // h1 headings: cyan + bold + underlined (user lines carry
                // the input band's background, not cyan, so this is
                // unambiguous).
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
        let sticky = viewport_frame(&app, viewport_area)
            .sticky
            .expect("sticky header");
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
        assert!(viewport_frame(&app, viewport_area).sticky.is_none());
    }

    #[test]
    fn sticky_header_disappears_when_scrolled_back_to_the_header() {
        let area = Rect::new(0, 0, 60, 20);
        let (mut app, viewport_area) = sticky_test_app(area);
        assert!(viewport_frame(&app, viewport_area).sticky.is_some());
        // Scrolling all the way up brings the header itself into view, so
        // the sticky strip is no longer needed.
        app.viewport.scroll_up(500);
        assert!(viewport_frame(&app, viewport_area).sticky.is_none());
    }

    #[test]
    fn scrollbar_thumb_is_a_background_cell_at_the_expected_end() {
        let area = Rect::new(0, 0, 60, 20);
        let (app, viewport_area) = sticky_test_app(area);
        let col = viewport_area.x + viewport_area.width - 1;
        let bottom = viewport_area.y + viewport_area.height - 1;
        let bg = |app: &App, y: u16| {
            render_buffer(app, 60, 20)
                .cell((col, y))
                .expect("cell")
                .style()
                .bg
        };
        // Pinned to the bottom: the thumb (a background-coloured cell) sits
        // at the bottom of the track, and the track above it is untouched.
        assert_eq!(bg(&app, bottom), Some(Color::DarkGray));
        assert_ne!(bg(&app, bottom - 1), Some(Color::DarkGray));
        // Scrolled all the way up, the thumb moves to the top.
        let mut scrolled = app.clone();
        scrolled.viewport.scroll_up(500);
        assert_eq!(bg(&scrolled, viewport_area.y), Some(Color::DarkGray));
        assert_ne!(bg(&scrolled, bottom), Some(Color::DarkGray));
    }

    #[test]
    fn no_scrollbar_when_the_conversation_fits() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.welcome = false;
        app.note_user_message("hi");
        let area = Rect::new(0, 0, 60, 20);
        let viewport_area = screen_layout(&app, None, framed_area(area))[2];
        let col = viewport_area.x + viewport_area.width - 1;
        let buffer = render_buffer(&app, 60, 20);
        for y in viewport_area.y..viewport_area.y + viewport_area.height {
            let c = buffer.cell((col, y)).expect("cell");
            assert_ne!(
                c.style().bg,
                Some(Color::DarkGray),
                "scrollbar thumb leaked at row {y}"
            );
        }
    }

    #[test]
    fn the_scrollbar_has_a_column_of_padding_from_the_content() {
        let area = Rect::new(0, 0, 60, 20);
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.welcome = false;
        // A user message long enough to overflow the viewport (so the
        // scrollbar is up) and paint the band.
        let long = (0..25)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.note_user_message(&long);
        let viewport_area = screen_layout(&app, None, framed_area(area))[2];
        let col = viewport_area.x + viewport_area.width - 1;
        let buffer = render_buffer(&app, 60, 20);
        // The thumb is up, on the rightmost column ...
        let thumb = buffer
            .cell((col, viewport_area.y + viewport_area.height - 1))
            .expect("cell");
        assert_eq!(thumb.style().bg, Some(Color::DarkGray));
        // ... and the band never reaches the track: the column between them
        // is untouched padding.
        let mut band_rows = 0;
        for y in viewport_area.y..viewport_area.y + viewport_area.height {
            let band = (0..viewport_area.width.saturating_sub(2)).any(|x| {
                buffer
                    .cell((viewport_area.x + x, y))
                    .map(|c| c.style().bg == Some(INPUT_BG))
                    .unwrap_or(false)
            });
            if band {
                band_rows += 1;
                let padding = buffer.cell((col - 1, y)).expect("cell");
                assert_ne!(
                    padding.style().bg,
                    Some(INPUT_BG),
                    "the band touches the scrollbar at row {y}"
                );
            }
        }
        assert!(band_rows > 0, "no band row rendered");
    }

    #[test]
    fn scrollbar_hit_covers_only_the_rightmost_viewport_column() {
        let area = Rect::new(0, 0, 60, 20);
        let (app, viewport_area) = sticky_test_app(area);
        let col = viewport_area.x + viewport_area.width - 1;
        assert!(scrollbar_hit(&app, None, area, viewport_area.y, col));
        assert!(scrollbar_hit(
            &app,
            None,
            area,
            viewport_area.y + viewport_area.height - 1,
            col
        ));
        // One column left, or a row above / below the viewport: no hit.
        assert!(!scrollbar_hit(&app, None, area, viewport_area.y, col - 1));
        assert!(!scrollbar_hit(&app, None, area, viewport_area.y - 1, col));
        assert!(!scrollbar_hit(
            &app,
            None,
            area,
            viewport_area.y + viewport_area.height,
            col
        ));
    }

    #[test]
    fn input_box_has_half_height_padding_rows_above_and_below_the_text() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.welcome = false;
        app.input.insert_str("hello");
        let area = Rect::new(0, 0, 60, 20);
        let input = screen_layout(&app, None, framed_area(area))[8];
        // One text row wrapped in half-height padding rows.
        assert_eq!(input.height, 1 + 2 * INPUT_VPAD);
        let buffer = render_buffer(&app, 60, 20);
        // The bar is a background stripe, not a glyph: on the padding rows
        // it tapers with the same half-blocks, in the bar colour ...
        let top_bar = buffer.cell((input.x, input.y)).expect("cell");
        assert_eq!(top_bar.symbol(), "▄");
        assert_eq!(top_bar.style().fg, Some(Color::DarkGray));
        let bottom_bar = buffer
            .cell((input.x, input.y + input.height - 1))
            .expect("cell");
        assert_eq!(bottom_bar.symbol(), "▀");
        assert_eq!(bottom_bar.style().fg, Some(Color::DarkGray));
        // ... and on the text rows it is a solid stripe of the bar colour.
        let stripe = buffer.cell((input.x, input.y + INPUT_VPAD)).expect("cell");
        assert_eq!(stripe.symbol(), " ");
        assert_eq!(stripe.style().bg, Some(Color::DarkGray));
        // ... and the padding rows are half-height bands: a half-block
        // glyph coloured with the band colour, filling only half of the
        // cell (no full-cell background).
        let top_edge = buffer
            .cell((input.x + INPUT_LEFT_INSET, input.y))
            .expect("cell");
        assert_eq!(top_edge.symbol(), "▄");
        assert_eq!(top_edge.style().fg, Some(INPUT_BG));
        // The cell is not fully painted: only the half-block's half carries
        // the band colour.
        assert_ne!(top_edge.style().bg, Some(INPUT_BG));
        let bottom_edge = buffer
            .cell((input.x + INPUT_LEFT_INSET, input.y + input.height - 1))
            .expect("cell");
        assert_eq!(bottom_edge.symbol(), "▀");
        assert_eq!(bottom_edge.style().fg, Some(INPUT_BG));
        assert_ne!(bottom_edge.style().bg, Some(INPUT_BG));
        // The text sits between the padding rows, past the bar and the left
        // padding, on the full band background.
        let text_cell = buffer
            .cell((input.x + INPUT_LEFT_INSET, input.y + INPUT_VPAD))
            .expect("cell");
        assert_eq!(text_cell.symbol(), "h");
        assert_eq!(text_cell.style().bg, Some(INPUT_BG));
        // The old bordered "Prompt" box is gone.
        let rows = render_rows(&app, 60, 20);
        assert!(
            !rows.iter().any(|r| r.contains("Prompt")),
            "the Prompt title should be gone: {rows:?}"
        );
    }

    #[test]
    fn input_box_grows_with_multiline_content() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.input.set_text("one\ntwo\nthree");
        let area = Rect::new(0, 0, 60, 20);
        let input = screen_layout(&app, None, framed_area(area))[8];
        assert_eq!(input.height, 3 + 2 * INPUT_VPAD);
    }

    #[test]
    fn input_bar_turns_cyan_in_plan_mode() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.plan_mode = true;
        let area = Rect::new(0, 0, 60, 20);
        let input = screen_layout(&app, None, framed_area(area))[8];
        let buffer = render_buffer(&app, 60, 20);
        let bar = buffer.cell((input.x, input.y)).expect("cell");
        assert_eq!(bar.style().fg, Some(Color::Cyan));
    }

    #[test]
    fn user_rows_carry_the_input_background_with_an_action_chevron() {
        let mut app = App::new(std::path::PathBuf::from("/ws"), false, true, 20);
        app.note_user_message("one\ntwo");
        let area = Rect::new(0, 0, 60, 20);
        let viewport = screen_layout(&app, None, framed_area(area))[2];
        let buffer = render_buffer(&app, 60, 20);
        // The band's first text row opens with the action chevron, in the
        // input's background colour.
        let mut text_y = None;
        for y in viewport.y..viewport.y + viewport.height {
            if let Some(cell) = buffer.cell((viewport.x, y)) {
                if cell.symbol() == "▸" {
                    text_y = Some(y);
                }
            }
        }
        let y = text_y.expect("no user chevron cell found");
        let prefix = buffer.cell((viewport.x, y)).expect("cell");
        assert_eq!(prefix.style().bg, Some(INPUT_BG));
        // The text follows the chevron, on the same band background in white.
        let text_cell = buffer
            .cell((viewport.x + USER_ROW_PREFIX_COLS as u16, y))
            .expect("cell");
        assert_eq!(text_cell.symbol(), "o");
        assert_eq!(text_cell.style().fg, Some(Color::White));
        assert_eq!(text_cell.style().bg, Some(INPUT_BG));
        // Continuation lines carry no chevron; they align under the text
        // with a two-space indent on the band background.
        let second_indent = buffer.cell((viewport.x, y + 1)).expect("cell");
        assert_eq!(second_indent.symbol(), " ");
        assert_eq!(second_indent.style().bg, Some(INPUT_BG));
        let second = buffer
            .cell((viewport.x + USER_ROW_PREFIX_COLS as u16, y + 1))
            .expect("cell");
        assert_eq!(second.symbol(), "t");
        assert_eq!(second.style().bg, Some(INPUT_BG));
        // The band's edges are half-height padding rows in the band colour
        // (the input box's edge treatment).
        let top = buffer.cell((viewport.x, y - 1)).expect("cell");
        assert_eq!(top.symbol(), "▄");
        assert_eq!(top.style().fg, Some(INPUT_BG));
        let bottom = buffer.cell((viewport.x, y + 2)).expect("cell");
        assert_eq!(bottom.symbol(), "▀");
        assert_eq!(bottom.style().fg, Some(INPUT_BG));
        // The band fills the rows to their right edges.
        let fill = buffer
            .cell((viewport.x + viewport.width - 1, y))
            .expect("cell");
        assert_eq!(fill.style().bg, Some(INPUT_BG));
    }
}
