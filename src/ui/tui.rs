//! The interactive TUI: terminal setup, event loop and side effects.
//!
//! This is the only place that talks to crossterm and the network (and it is
//! kept thin). All UI state lives in [`super::app::App`], all rendering in
//! [`super::render`].

use std::io;
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::prelude::CrosstermBackend;

use crate::acp::{AcpClient, PromptEvent, PromptStream};
use crate::config::Config;

use super::app::{App, SlashAction, parse_slash};
use super::render::{self, TerminalView};
use super::viewport::Line;

/// Key events are polled with this timeout (frames are drawn on each poll).
const POLL_INTERVAL: Duration = Duration::from_millis(80);

/// How many lines of terminal output to show in the pinned pane.
const TERMINAL_OUTPUT_LINES: usize = 60;

/// Runs the interactive TUI against an initialized client.
pub async fn run_tui(client: &AcpClient, config: &Config, app: &mut App) -> Result<(), TuiError> {
    let _guard = TerminalGuard::enter().map_err(|e| TuiError::Terminal(e.to_string()))?;
    let mut stdout = io::stdout();
    let mut terminal = Terminal::new(CrosstermBackend::new(&mut stdout))
        .map_err(|e| TuiError::Terminal(e.to_string()))?;

    let workspace = config.workspace.to_string_lossy().to_string();

    // Ensure a session exists (the caller usually creates it beforehand).
    if app.session_id.is_none() {
        match client.new_session(&workspace).await {
            Ok(id) => {
                app.set_session(&id);
            }
            Err(err) => {
                app.push_line(Line::System {
                    text: format!("session/new failed: {err}"),
                    error: true,
                });
                app.error = Some(format!("session/new failed: {err}"));
                app.status = "error".to_string();
            }
        }
    }

    let mut stream: Option<PromptStream> = None;
    let mut quit = false;

    while !quit {
        // Draw first so the UI is responsive.
        let width = terminal.size().map(|s| s.width as usize).unwrap_or(80);
        app.set_viewport_width(width.saturating_sub(2).max(1));
        let terminal_view = build_terminal_view(client, app);
        terminal
            .draw(|f| render::render(f, app, terminal_view.as_ref()))
            .map_err(|e| TuiError::Terminal(e.to_string()))?;

        // Poll for one key event (bounded).
        if event::poll(POLL_INTERVAL).map_err(|e| TuiError::Terminal(e.to_string()))? {
            if let Ok(Event::Key(key)) = event::read() {
                if handle_key(key, client, app, &mut stream).await? {
                    quit = true;
                }
            }
        }

        // Drain pending stream events (non-blocking).
        drain_stream(&mut stream, app).await;

        // Pace frames.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Best-effort: abort the stream (drops the pump).
    drop(stream);
    Ok(())
}

/// Errors from the TUI loop.
#[derive(Debug)]
pub enum TuiError {
    /// Terminal/crossterm failure.
    Terminal(String),
    /// A transport-level error.
    Transport(String),
}

impl std::fmt::Display for TuiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TuiError::Terminal(msg) => write!(f, "terminal error: {msg}"),
            TuiError::Transport(msg) => write!(f, "transport error: {msg}"),
        }
    }
}

impl std::error::Error for TuiError {}

impl From<crate::acp::TransportError> for TuiError {
    fn from(err: crate::acp::TransportError) -> Self {
        TuiError::Transport(err.to_string())
    }
}

/// Terminal guard: enters raw mode + alternate screen on construction,
/// leaves them on drop.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        execute!(io::stdout(), EnableMouseCapture)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
}

/// Builds the pinned terminal view (last lines of output + exit status).
fn build_terminal_view(client: &AcpClient, app: &App) -> Option<TerminalView> {
    let entry = app.timeline.pinned_terminal()?;
    let terminal_id = entry.terminal_id.as_deref()?;
    let registry = client.terminal_registry();
    let entry = registry.get(terminal_id)?;
    let (output, truncated) = entry.output_snapshot();
    let exit = entry.exit_status();

    // Keep the tail (the point is to watch the end of the output).
    let tail = tail_lines(&output, TERMINAL_OUTPUT_LINES);

    Some(TerminalView {
        terminal_id: terminal_id.to_string(),
        output: tail,
        truncated,
        exit_code: exit.as_ref().and_then(|e| e.exit_code),
        exited: exit.is_some(),
    })
}

fn tail_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max);
    lines[start..].join("\n")
}

/// Handles one key event. Returns `true` if the app should quit.
async fn handle_key(
    key: KeyEvent,
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
) -> Result<bool, TuiError> {
    if key.modifiers.contains(KeyModifiers::ALT) {
        return Ok(false);
    }

    match key.code {
        // Quit / cancel.
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.turning {
                cancel_turn(client, app, stream).await?;
            } else {
                return Ok(true);
            }
        }
        KeyCode::Esc => {
            if app.turning {
                cancel_turn(client, app, stream).await?;
            }
        }
        // Newline insertion (Shift+Enter).
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.input.insert_newline();
        }
        // Submit (single Enter).
        KeyCode::Enter => {
            return handle_submit(client, app, stream).await;
        }
        // Text editing.
        KeyCode::Backspace => app.input.backspace(),
        KeyCode::Delete => app.input.delete_forward(),
        KeyCode::Left => app.input.cursor_left(),
        KeyCode::Right => app.input.cursor_right(),
        KeyCode::Up => app.input.cursor_up(),
        KeyCode::Down => app.input.cursor_down(),
        KeyCode::Home => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.viewport.scroll_to_top(app.viewport_width());
            } else {
                app.input.cursor_home();
            }
        }
        KeyCode::End => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.viewport.pin_to_bottom();
            } else {
                app.input.cursor_end();
            }
        }
        KeyCode::PageUp => app.viewport.scroll_up(8),
        KeyCode::PageDown => app.viewport.scroll_down(8),
        KeyCode::Tab => app.toggle_thoughts(),
        KeyCode::Char(c) if key.modifiers.is_empty() => {
            app.input.insert_char(c);
        }
        _ => {}
    }
    Ok(false)
}

/// Submits the current input buffer (slash command or prompt).
async fn handle_submit(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
) -> Result<bool, TuiError> {
    // Don't start a new turn while one is in flight; the text stays in the
    // box for the user.
    if app.turning {
        return Ok(false);
    }

    let Some(text) = app.submit_input() else {
        return Ok(false);
    };

    if let Some(slash) = parse_slash(&text) {
        return handle_slash(client, stream, app, slash).await;
    }

    // Ordinary prompt: echo as user message, then start the turn.
    app.note_user_message(&text);
    app.begin_turn();
    let session_id = app.session_id.clone().unwrap_or_default();
    match client.prompt(&session_id, &text).await {
        Ok(prompt_stream) => {
            *stream = Some(prompt_stream);
        }
        Err(err) => {
            app.push_line(Line::System {
                text: format!("prompt failed: {err}"),
                error: true,
            });
            app.note_turn_error(&err.to_string());
        }
    }
    Ok(false)
}

/// Cancels the in-flight turn: sends session/cancel, drops the stream.
async fn cancel_turn(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
) -> Result<(), TuiError> {
    if let Some(session_id) = app.session_id.clone() {
        let _ = client.cancel_session(&session_id).await;
    }
    let _ = stream.take();
    app.note_cancelled();
    Ok(())
}

/// Cancels an in-flight turn silently (no "turn cancelled" line): used before
/// starting a fresh session. Drops the stream so the stale pump cannot
/// emit into the new session.
async fn cancel_in_flight_turn(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
) {
    if app.turning {
        if let Some(session_id) = app.session_id.clone() {
            let _ = client.cancel_session(&session_id).await;
        }
        let _ = stream.take();
        app.turning = false;
    }
}
/// Handles a slash command decision.
async fn handle_slash(
    client: &AcpClient,
    stream: &mut Option<PromptStream>,
    app: &mut App,
    command: crate::ui::app::SlashCommand,
) -> Result<bool, TuiError> {
    match app.slash_action(&command) {
        SlashAction::Quit => Ok(true),
        SlashAction::NewSession => {
            // Cancel any in-flight turn first (drop its stream so the stale
            // pump cannot emit into the new session).
            cancel_in_flight_turn(client, app, stream).await;
            // Start a fresh session.
            let workspace = app.workspace.to_string_lossy().to_string();
            match client.new_session(&workspace).await {
                Ok(id) => {
                    app.reset_conversation();
                    app.set_session(&id);
                    app.push_line(Line::System {
                        text: format!("new session {id}"),
                        error: false,
                    });
                }
                Err(err) => {
                    app.push_line(Line::System {
                        text: format!("session/new failed: {err}"),
                        error: true,
                    });
                    app.error = Some(format!("session/new failed: {err}"));
                }
            }
            Ok(false)
        }
        SlashAction::ResumeSession(id) => {
            cancel_in_flight_turn(client, app, stream).await;
            match id {
                Some(session_id) => {
                    let workspace = app.workspace.to_string_lossy().to_string();
                    match client.load_session(&session_id, Some(&workspace)).await {
                        Ok(id) => {
                            app.reset_conversation();
                            app.set_session(&id);
                            app.push_line(Line::System {
                                text: format!("resumed session {id}"),
                                error: false,
                            });
                        }
                        Err(err) => {
                            app.push_line(Line::System {
                                text: format!("session/load failed: {err}"),
                                error: true,
                            });
                            app.error = Some(format!("session/load failed: {err}"));
                        }
                    }
                    Ok(false)
                }
                None => {
                    app.push_line(Line::System {
                        text: "usage: /resume <session-id>".to_string(),
                        error: false,
                    });
                    Ok(false)
                }
            }
        }
        SlashAction::None => Ok(false),
    }
}

/// Drains the prompt stream non-blockingly.
async fn drain_stream(stream: &mut Option<PromptStream>, app: &mut App) {
    let Some(s) = stream.as_mut() else {
        return;
    };
    loop {
        match tokio::time::timeout(Duration::from_millis(0), s.next()).await {
            Ok(Some(event)) => {
                app.handle_event(&event);
                if matches!(
                    event,
                    PromptEvent::StopReason { .. } | PromptEvent::Error { .. }
                ) {
                    *stream = None;
                    return;
                }
            }
            Ok(None) => {
                *stream = None;
                return;
            }
            Err(_) => return, // empty
        }
    }
}
