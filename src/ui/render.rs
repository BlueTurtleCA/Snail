//! ratatui rendering: header, viewport, timeline, terminal pane, input,
//! status bar. Rendering only — no I/O, no state.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line as TuiLine, Span},
    widgets::{Block, Borders, Paragraph},
};

use super::app::App;
use super::timeline::ToolStatus;
use super::viewport::Line as ViewportLine;

/// The per-line style for a viewport line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStyle {
    User,
    Assistant,
    Thought,
    SystemNormal,
    SystemError,
}

impl LineStyle {
    fn style(self) -> Style {
        match self {
            LineStyle::User => Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            LineStyle::Assistant => Style::default().fg(Color::White),
            LineStyle::Thought => Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            LineStyle::SystemNormal => Style::default().fg(Color::DarkGray),
            LineStyle::SystemError => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        }
    }
}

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

/// Number of timeline rows shown (or first rows when a terminal is pinned).
const TIMELINE_ROWS: usize = 4;
/// Number of terminal-pane rows shown.
const TERMINAL_ROWS: usize = 6;
/// Min and max input rows (grows with content, capped).
const INPUT_MIN_ROWS: usize = 2;
const INPUT_MAX_ROWS: usize = 5;

/// Renders the whole TUI into `frame`.
pub fn render(frame: &mut Frame, app: &App, terminal_view: Option<&TerminalView>) {
    let show_terminal = terminal_view.is_some() && app.timeline.pinned_terminal().is_some();

    let timeline_rows = if show_terminal {
        2
    } else {
        app.timeline.entries().count().min(TIMELINE_ROWS)
    };
    let terminal_rows = if show_terminal { TERMINAL_ROWS } else { 0 };

    let layout = Layout::vertical([
        Constraint::Length(1),                      // header
        Constraint::Min(2),                         // viewport
        Constraint::Length(timeline_rows as u16),   // timeline
        Constraint::Length(terminal_rows as u16),   // terminal pane
        Constraint::Length(input_rows(app) as u16), // input
        Constraint::Length(1),                      // status bar
    ])
    .split(frame.area());

    render_header(frame, layout[0], app);
    render_viewport(frame, layout[1], app);
    render_timeline(frame, layout[2], app, show_terminal);
    if show_terminal {
        if let Some(view) = terminal_view {
            render_terminal_pane(frame, layout[3], view);
        }
    }
    render_input(frame, layout[4], app);
    render_status(frame, layout[5], app);
}

fn input_rows(app: &App) -> usize {
    app.input
        .lines()
        .len()
        .clamp(INPUT_MIN_ROWS, INPUT_MAX_ROWS)
        + 2
}

/// Renders the header bar.
fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let line = super::header::header_line(&app.header_info(), area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black).fg(Color::White)),
        area,
    );
}

/// Maps a logical viewport line to its display style.
fn style_for_logical(line: Option<&ViewportLine>) -> LineStyle {
    match line {
        Some(ViewportLine::User { .. }) => LineStyle::User,
        Some(ViewportLine::Assistant { .. }) => LineStyle::Assistant,
        Some(ViewportLine::Thought { .. }) => LineStyle::Thought,
        Some(ViewportLine::System { error: true, .. }) => LineStyle::SystemError,
        Some(ViewportLine::System { .. }) => LineStyle::SystemNormal,
        None => LineStyle::Assistant,
    }
}

/// Renders the message viewport (bottom-anchored, scrolled).
fn render_viewport(frame: &mut Frame, area: Rect, app: &App) {
    let width = area.width as usize;
    let display = app.viewport.display_lines(width.saturating_sub(2).max(1));
    let total = display.len();
    let height = area.height as usize;

    let scroll = app.viewport.scroll_offset().min(total.saturating_sub(1));
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(height);

    let mut lines: Vec<TuiLine> = Vec::new();
    // Pad at the top so short conversations pin to the bottom (chat style).
    let pad = height.saturating_sub(end - start);
    for _ in 0..pad {
        lines.push(TuiLine::from(""));
    }
    for (logical_idx, text) in &display[start..end] {
        let style = style_for_logical(app.viewport.lines().get(*logical_idx));
        lines.push(TuiLine::from(Span::styled(text.clone(), style.style())));
    }

    let paragraph = Paragraph::new(lines).style(Style::default().fg(Color::White));
    frame.render_widget(paragraph, area);
}

/// Renders the tool timeline.
fn render_timeline(frame: &mut Frame, area: Rect, app: &App, show_terminal: bool) {
    if area.height == 0 {
        return;
    }
    let limit = if show_terminal { 2 } else { TIMELINE_ROWS };
    let entries: Vec<_> = app.timeline.entries().collect();
    let start = entries.len().saturating_sub(limit);
    let mut lines = Vec::new();
    for entry in &entries[start..] {
        let style = match entry.status {
            ToolStatus::InProgress => Style::default().fg(Color::Yellow),
            ToolStatus::Completed => Style::default().fg(Color::Green),
            ToolStatus::Failed => Style::default().fg(Color::Red),
            ToolStatus::Cancelled => Style::default().fg(Color::DarkGray),
            ToolStatus::Other(_) => Style::default().fg(Color::DarkGray),
        };
        lines.push(TuiLine::from(Span::styled(entry.summary(), style)));
    }
    let paragraph = Paragraph::new(lines)
        .block(Block::default().title(" tools "))
        .style(Style::default());
    frame.render_widget(paragraph, area);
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

/// Renders the input area.
fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    let lines: Vec<TuiLine> = app
        .input
        .lines()
        .iter()
        .map(|l| TuiLine::from(Span::styled(l.as_str(), Style::default().fg(Color::White))))
        .collect();
    let block = Block::default().borders(Borders::ALL).title(" input ");
    let paragraph = Paragraph::new(lines).block(block);
    frame.render_widget(paragraph, area);

    // Position the cursor inside the input box (account for the border).
    let cursor_x = area
        .x
        .saturating_add(1)
        .saturating_add(app.input.cursor_col() as u16);
    let max_row = area.height.saturating_sub(2) as usize;
    let cursor_y = area
        .y
        .saturating_add(1)
        .saturating_add(app.input.cursor_row().min(max_row) as u16);
    frame.set_cursor_position((cursor_x, cursor_y));
}

/// Renders the status bar (1 row).
fn render_status(frame: &mut Frame, area: Rect, app: &App) {
    let (text, fg) = if let Some(error) = &app.error {
        (format!(" error: {error} "), Color::Red)
    } else if app.turning {
        (" working... ".to_string(), Color::Yellow)
    } else {
        (
            format!(" {}  (Esc: cancel | /help) ", app.status),
            Color::DarkGray,
        )
    };
    let paragraph = Paragraph::new(TuiLine::from(Span::styled(
        text,
        Style::default().fg(fg).add_modifier(Modifier::BOLD),
    )))
    .style(Style::default().bg(Color::Black));
    frame.render_widget(paragraph, area);
}
