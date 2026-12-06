//! ratatui rendering: header, viewport, timeline, terminal pane, input,
//! status bar. Rendering only — no I/O, no state.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line as TuiLine, Span},
    widgets::{Block, Borders, Paragraph},
};

use super::animation;
use super::app::App;
use super::input::{wrap_input_line, wrapped_cursor_position};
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
        Constraint::Min(2),                                     // viewport
        Constraint::Length(terminal_rows as u16),               // terminal pane
        Constraint::Length(1),                                  // blank space above the input
        Constraint::Length(input_rows(app, area.width) as u16), // input
        Constraint::Length(1),                                  // status bar
    ])
    .split(area)
}

/// Renders the whole TUI into `frame`.
pub fn render(frame: &mut Frame, app: &App, terminal_view: Option<&TerminalView>) {
    let layout = screen_layout(app, terminal_view, frame.area());
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();

    render_header(frame, layout[0], app);
    render_viewport(frame, layout[1], app);
    if show_terminal {
        if let Some(view) = terminal_view {
            render_terminal_pane(frame, layout[2], view);
        }
    }
    // layout[3] is intentionally left blank: breathing room above the input.
    render_input(frame, layout[4], app);
    render_status(frame, layout[5], app);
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
/// app name, pinned near the top-left of the viewport — two lines down and
/// indented four columns from the edge.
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
        lines.push(render_row(row));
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
    let layout = screen_layout(app, terminal_view, area);
    let viewport_area = layout[1];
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

/// Renders one display row.
fn render_row(row: &DisplayRow) -> TuiLine<'_> {
    match row.kind {
        RowKind::Separator => TuiLine::from(""),
        RowKind::User => TuiLine::from(Span::styled(
            row.text.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        RowKind::Assistant => TuiLine::from(Span::styled(
            row.text.clone(),
            Style::default().fg(Color::White),
        )),
        RowKind::ThoughtHeader => {
            let mut parts = row.text.splitn(2, ' ');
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
        RowKind::ThoughtBody => TuiLine::from(Span::styled(
            row.text.clone(),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )),
        RowKind::ToolCallHeader => {
            // "▸ <icon> <label>": chevron, kind icon, then the status-colored
            // label.
            let mut parts = row.text.splitn(3, ' ');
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
            row.text.clone(),
            Style::default().fg(Color::DarkGray),
        )),
        RowKind::SystemNormal => TuiLine::from(Span::styled(
            row.text.clone(),
            Style::default().fg(Color::DarkGray),
        )),
        RowKind::SystemError => TuiLine::from(Span::styled(
            row.text.clone(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
    }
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
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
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
        .title(" input ")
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
        .saturating_add(1)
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
    let mode = if app.plan_active() { "[plan] " } else { "" };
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
        // The viewport starts on the row below the header (row index 1); the
        // hero is offset two lines down from there.
        assert_eq!(rows[1].trim(), "", "hero offset rows should be blank");
        assert_eq!(rows[2].trim(), "", "hero offset rows should be blank");
        // The art is indented four columns from the viewport's left edge.
        assert!(
            rows[3].starts_with("    .----."),
            "snail art missing from the expected spot: {rows:?}"
        );
        // The name sits underneath the art, indented to match.
        let joined = rows.join("\n");
        assert!(joined.contains("    Snail"), "name missing: {rows:?}");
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
}
