//! The interactive TUI: terminal setup, event loop and side effects.
//!
//! This is the only place that talks to crossterm and the network (and it is
//! kept thin). All UI state lives in [`super::app::App`], all rendering in
//! [`super::render`].

use std::io;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::Terminal;
use ratatui::prelude::CrosstermBackend;
use tokio::task::JoinHandle;

use crate::acp::{AcpClient, PromptEvent, PromptStream, SteeringOutcome};
use crate::config::NotifyMode;
use crate::mcp::tools::{PromptAnswer, PromptHub};
use crate::sessions::{ResumeTarget, SessionEntry, SessionLog, age_label, now_ms, resolve_resume};

use super::app::{App, MODEL_OPTION_ID, REASONING_OPTION_ID, SlashAction, parse_slash};
use super::git;
use super::guard::TerminalGuard;
use super::notify::TurnNotifier;
use super::paste::{PASTE_GAP, PasteCoalescer};
use super::render::{self, TerminalView};
use super::viewport::Line;

/// Key events are polled with this timeout (frames are drawn on each poll).
const POLL_INTERVAL: Duration = Duration::from_millis(80);

/// How many lines of terminal output to show in the pinned pane.
const TERMINAL_OUTPUT_LINES: usize = 60;

/// How often the status-bar git summary refreshes while idle.
const GIT_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// Drives the status-bar git indicator: at most one refresh in flight,
/// rate-limited to [`GIT_REFRESH_INTERVAL`], plus an on-demand kick (set right
/// after a turn ends, when the agent has likely touched files). Refreshes run
/// as detached tasks so a slow `git status` never blocks the event loop.
struct GitTicker {
    /// The in-flight refresh, if any.
    pending: Option<JoinHandle<Option<git::GitSummary>>>,
    /// When the last refresh was started.
    last_refresh: Instant,
    /// Start the next refresh regardless of the interval.
    force: bool,
}

impl GitTicker {
    fn new() -> Self {
        Self {
            pending: None,
            last_refresh: Instant::now(),
            force: true, // refresh immediately on the first tick
        }
    }

    /// Collects a finished refresh (if any) and starts a new one when due.
    async fn tick(&mut self, app: &mut App) {
        if self.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            let handle = self.pending.take().expect("checked just above");
            // A finished handle resolves without waiting.
            if let Ok(Some(summary)) = handle.await {
                app.git = Some(summary);
            }
        }
        if self.pending.is_none()
            && (self.force || self.last_refresh.elapsed() >= GIT_REFRESH_INTERVAL)
        {
            self.force = false;
            self.last_refresh = Instant::now();
            let workspace = app.workspace.clone();
            self.pending = Some(tokio::spawn(async move { git::refresh(&workspace).await }));
        }
    }
}

/// Runs the interactive TUI against an initialized client. `prompt_hub` is
/// the MCP prompt hub: pending prompts are presented as modal overlays and
/// answered through the hub.
pub async fn run_tui(
    client: &AcpClient,
    app: &mut App,
    session_log: &mut SessionLog,
    prompt_hub: &PromptHub,
    notify: NotifyMode,
) -> Result<(), TuiError> {
    let _guard = TerminalGuard::enter().map_err(|e| TuiError::Terminal(e.to_string()))?;
    let mut stdout = io::stdout();
    let mut terminal = Terminal::new(CrosstermBackend::new(&mut stdout))
        .map_err(|e| TuiError::Terminal(e.to_string()))?;

    // Ensure a session exists (the caller usually creates it beforehand).
    // The session is only added to the log once it has a prompt, so blank
    // sessions never show up in /resume.
    if app.session_id.is_none() {
        create_session(client, app).await;
    }

    // Hint at resumable sessions for this workspace (the log is snail-side;
    // the agent may know of more, but this is what snail recorded).
    let resumable = session_log.resumable(&app.workspace, app.session_id.as_deref(), 10);
    if resumable.len() > 1 {
        app.push_line(Line::System {
            text: format!(
                "{} resumable sessions in this workspace - /resume to list, /resume <n|id> to load",
                resumable.len()
            ),
            error: false,
        });
    }

    let mut stream: Option<PromptStream> = None;
    let mut quit = false;
    // Coalesces replayed clipboard pastes (Windows terminals send them as
    // individual key events; see `super::paste`).
    let mut coalescer = PasteCoalescer::new();
    // Status-bar git indicator (refreshed in the background; see GitTicker).
    let mut git_ticker = GitTicker::new();
    // Turn-end notification emitter (configured via `[ui] notify_on_turn`).
    let mut notifier = TurnNotifier::new(notify);

    while !quit {
        // Collect any finished git refresh / start one when due.
        git_ticker.tick(app).await;
        // Reap finished toast-helper subprocesses from prior notifications.
        notifier.reap();

        // Draw first so the UI is responsive.
        let width = terminal.size().map(|s| s.width as usize).unwrap_or(80);
        app.set_viewport_width(width.saturating_sub(2).max(1));
        let terminal_view = build_terminal_view(client, app);
        terminal
            .draw(|f| render::render(f, app, terminal_view.as_ref()))
            .map_err(|e| TuiError::Terminal(e.to_string()))?;

        // Remember whether a turn was in flight so the git summary can be
        // refreshed as soon as it ends.
        let was_turning = app.turning;

        // Poll for one event (bounded). Once events are pending, drain the
        // whole queue without the inter-iteration pacing (draw + sleep):
        // the paste coalescer measures gaps between *reads*, so pacing
        // reads ~20ms+ apart would space a pasted burst's reads beyond
        // PASTE_GAP and defeat burst detection entirely.
        if event::poll(POLL_INTERVAL).map_err(|e| TuiError::Terminal(e.to_string()))? {
            while !quit
                && event::poll(Duration::ZERO).map_err(|e| TuiError::Terminal(e.to_string()))?
            {
                // A read error means stdin hit EOF — the terminal is gone.
                // Polling a permanently-readable fd would spin forever, so
                // end the loop and let the caller shut down cleanly.
                match event::read() {
                    Ok(event) => match event {
                        Event::Key(key) => {
                            if should_handle_key(&key) {
                                let rapid = coalescer.tick();
                                // A plain character (typed or replayed paste).
                                let plain_char = match key.code {
                                    KeyCode::Char(c)
                                        if key.modifiers.is_empty()
                                            || key.modifiers == KeyModifiers::SHIFT =>
                                    {
                                        Some(c)
                                    }
                                    _ => None,
                                };
                                // While an MCP prompt overlay owns the
                                // keyboard, keys go straight to it: the paste
                                // coalescer buffers for the chat input only.
                                if rapid && app.prompt.is_none() {
                                    if let Some(c) = plain_char {
                                        // Buffer it; the burst flushes as one block.
                                        coalescer.push_char(c);
                                    } else {
                                        // Any event in this branch arrived
                                        // within PASTE_GAP of the previous
                                        // one, so it is part of the paste
                                        // burst regardless of whether the
                                        // buffer still holds characters:
                                        // flushing on one Enter empties the
                                        // buffer, and a second rapid Enter
                                        // (a pasted blank line) must still
                                        // be a newline. A human-typed Enter
                                        // arrives well beyond PASTE_GAP and
                                        // submits via the non-rapid branch.
                                        flush_paste(&mut coalescer, app);
                                        if key.code == KeyCode::Enter
                                            && !key.modifiers.contains(KeyModifiers::SHIFT)
                                        {
                                            // An Enter inside a paste burst is
                                            // a newline, not a submit.
                                            app.input.insert_newline();
                                        } else if key.code == KeyCode::Tab {
                                            // A tab inside a paste burst (code
                                            // indentation) is literal text,
                                            // not the toggle-thoughts key.
                                            app.input.insert_str("\t");
                                        } else if handle_key(
                                            key,
                                            client,
                                            app,
                                            &mut stream,
                                            session_log,
                                            prompt_hub,
                                        )
                                        .await?
                                        {
                                            quit = true;
                                        }
                                    }
                                } else {
                                    // First key of a new burst (or normal typing):
                                    // flush anything buffered, then handle.
                                    flush_paste(&mut coalescer, app);
                                    if handle_key(
                                        key,
                                        client,
                                        app,
                                        &mut stream,
                                        session_log,
                                        prompt_hub,
                                    )
                                    .await?
                                    {
                                        quit = true;
                                    }
                                }
                            }
                        }
                        Event::Mouse(mouse) => handle_mouse(mouse, app, client, &terminal),
                        Event::Paste(text) => {
                            // Bracketed paste (Unix): one atomic event. Normalize
                            // CRLF/CR and insert without ever triggering a submit.
                            // While an MCP prompt overlay is active it goes to the
                            // overlay's freeform buffer (choices ignore it).
                            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                            match app.prompt.as_mut() {
                                Some(overlay) if overlay.accepts_text() => {
                                    overlay.input.insert_str(&normalized)
                                }
                                Some(_) => {}
                                None => app.input.insert_str(&normalized),
                            }
                        }
                        _ => {}
                    },
                    Err(err) => return Err(TuiError::Terminal(err.to_string())),
                }
            }
            // The queue is drained: whatever is buffered is a complete
            // burst, so insert it now rather than waiting for the next
            // poll cycle.
            flush_paste(&mut coalescer, app);
        }

        // Flush a paste burst once the inter-key gap has elapsed.
        if !coalescer.is_empty()
            && coalescer
                .since_last_ms()
                .is_some_and(|ms| ms >= PASTE_GAP.as_millis())
        {
            flush_paste(&mut coalescer, app);
        }

        // Drain pending stream events (non-blocking).
        drain_stream(&mut stream, app).await;

        // Mirror the MCP prompt hub into the overlay state.
        sync_prompt_overlay(app, prompt_hub);

        // A turn just ended (stop, error or cancel): the agent likely touched
        // files, so refresh the git summary on the next frame rather than
        // waiting for the next interval tick.
        if was_turning && !app.turning {
            git_ticker.force = true;
            // Turn-end notification (`[ui] notify_on_turn`, default `osc`): only
            // on normal completion — cancels and errors are already visible in
            // the status bar / error banner.
            if app.turn_completed() {
                notifier.notify_turn_done();
            }
            // Auto-deliver the next queued message when the turn completed
            // normally. It leaves the pending dock and is echoed into the
            // conversation here, so the dock never hides what was sent. A
            // cancelled or failed turn keeps the queue (the user sends or
            // clears it manually; see `App::take_queued_after_turn`).
            if let Some(text) = app.take_queued_after_turn() {
                if dispatch_prompt(client, app, &mut stream, session_log, text, true).await? {
                    quit = true;
                }
            }
        }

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

/// Rows scrolled per mouse-wheel notch.
const WHEEL_SCROLL_LINES: usize = 3;

/// Handles a mouse event: the wheel scrolls the message viewport; the
/// scrollbar can be grabbed and dragged; a left click on a collapsible header
/// row (thought or tool call) toggles the block's collapsed state.
fn handle_mouse(
    mouse: MouseEvent,
    app: &mut App,
    client: &AcpClient,
    terminal: &Terminal<CrosstermBackend<&mut io::Stdout>>,
) {
    // The prompt overlay, the config selector and the help popup own the
    // screen while they are up.
    if app.prompt.is_some() || app.config_selector.is_some() || app.help_open {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            app.viewport.scroll_up(WHEEL_SCROLL_LINES);
            return;
        }
        MouseEventKind::ScrollDown => {
            app.viewport.scroll_down(WHEEL_SCROLL_LINES);
            return;
        }
        MouseEventKind::Down(MouseButton::Left)
        | MouseEventKind::Drag(MouseButton::Left)
        | MouseEventKind::Up(MouseButton::Left) => {}
        _ => return,
    }
    let Ok(size) = terminal.size() else {
        return;
    };
    let terminal_view = build_terminal_view(client, app);
    let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
    // Grabbing the viewport scrollbar starts a drag: the conversation follows
    // the pointer until the button is released.
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if render::scrollbar_hit(app, terminal_view.as_ref(), area, mouse.row, mouse.column) {
                app.scrollbar_drag = Some(mouse.row);
                return;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let Some(last_row) = app.scrollbar_drag else {
                return;
            };
            // Dragging down moves towards the newest content (the viewport
            // counts its scroll from the bottom).
            let delta = i64::from(mouse.row) - i64::from(last_row);
            if delta > 0 {
                app.viewport.scroll_down(delta as usize);
            } else if delta < 0 {
                app.viewport.scroll_up((-delta) as usize);
            }
            app.scrollbar_drag = Some(mouse.row);
            return;
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.scrollbar_drag = None;
            return;
        }
        _ => return,
    }
    if let Some(index) =
        render::collapsible_header_at(app, terminal_view.as_ref(), area, mouse.row, mouse.column)
    {
        app.toggle_collapsible(index);
    }
    if render::plan_toggle_at(app, terminal_view.as_ref(), area, mouse.row, mouse.column) {
        app.toggle_plan_panel();
    }
}

/// Inserts the paste coalescer's buffered characters into the input (a no-op
/// when the buffer is empty).
fn flush_paste(coalescer: &mut PasteCoalescer, app: &mut App) {
    if !coalescer.is_empty() {
        let text = coalescer.take();
        app.input.insert_str(&text);
    }
}

/// Returns true if the event should be acted on.
///
/// On Windows crossterm reports a `Press` and a `Release` event for every
/// physical key press (Unix terminals only report `Press`, unless the kitty
/// keyboard protocol is active and `Repeat` events are enabled). Acting on
/// `Release` events applies every keystroke twice, so only presses and
/// auto-repeats are acted on.
fn should_handle_key(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Mirrors the prompt hub into the overlay state: a newly pending prompt is
/// presented, and the overlay is cleared once the hub holds no prompt (the
/// TUI resolved it, or it was cancelled agent-side / by a dropped bridge).
fn sync_prompt_overlay(app: &mut App, hub: &PromptHub) {
    match hub.pending() {
        Some(pending) => {
            if app
                .prompt
                .as_ref()
                .is_none_or(|overlay| overlay.id != pending.id)
            {
                app.present_prompt(pending.id, pending.request);
            }
        }
        None => {
            app.prompt = None;
        }
    }
}

/// Handles one key while an MCP prompt overlay is active: navigation,
/// freeform text and submit/cancel. Resolving or cancelling updates the hub;
/// the overlay itself is cleared by the next [`sync_prompt_overlay`].
fn cancel_prompt(app: &mut App, hub: &PromptHub) {
    let id = app.prompt.as_ref().expect("overlay checked by caller").id;
    app.prompt = None;
    hub.cancel(id);
    app.push_line(Line::System {
        text: "prompt cancelled".to_string(),
        error: false,
    });
}

/// The navigation keys shared by the list-style overlays (the MCP prompt
/// and the model/reasoning selector): cancel, cursor movement and digit
/// jumps. Enter is left to each overlay — its confirm semantics differ.
enum ListNav {
    Cancel,
    Up,
    Down,
    Digit(u8),
}

/// Maps a key to its [`ListNav`] action, when it carries one.
fn list_nav_key(key: &KeyEvent) -> Option<ListNav> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
    match key.code {
        KeyCode::Esc => Some(ListNav::Cancel),
        KeyCode::Char('c') if ctrl => Some(ListNav::Cancel),
        KeyCode::Up => Some(ListNav::Up),
        KeyCode::Down => Some(ListNav::Down),
        KeyCode::Char(digit @ '1'..='9') if plain => Some(ListNav::Digit(digit as u8)),
        _ => None,
    }
}

fn handle_prompt_key(key: KeyEvent, app: &mut App, hub: &PromptHub) {
    if app.prompt.is_none() {
        return;
    }
    if let Some(nav) = list_nav_key(&key) {
        match nav {
            ListNav::Cancel => cancel_prompt(app, hub),
            ListNav::Up => {
                if let Some(overlay) = app.prompt.as_mut() {
                    overlay.move_up();
                }
            }
            ListNav::Down => {
                if let Some(overlay) = app.prompt.as_mut() {
                    overlay.move_down();
                }
            }
            ListNav::Digit(digit) => {
                if let Some(overlay) = app.prompt.as_mut() {
                    overlay.select_digit(digit);
                }
            }
        }
        return;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
    match key.code {
        KeyCode::Enter if !ctrl && !key.modifiers.contains(KeyModifiers::SHIFT) => {
            let Some(answer) = app.prompt.as_mut().and_then(|o| o.submit()) else {
                return;
            };
            let id = app.prompt.as_ref().expect("just submitted").id;
            let echo = match &answer {
                PromptAnswer::Text(text) => text.clone(),
                PromptAnswer::Choice(index) => app
                    .prompt
                    .as_ref()
                    .and_then(|o| o.request.options.get(*index))
                    .cloned()
                    .unwrap_or_default(),
            };
            hub.answer(id, answer);
            app.note_user_message(&echo);
        }
        KeyCode::Backspace => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.delete_forward();
            }
        }
        KeyCode::Left => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.cursor_left();
            }
        }
        KeyCode::Right => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.cursor_right();
            }
        }
        KeyCode::Home => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.cursor_home();
            }
        }
        KeyCode::End => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.cursor_end();
            }
        }
        KeyCode::Char(c) if plain => {
            if let Some(overlay) = app.prompt.as_mut().filter(|o| o.accepts_text()) {
                overlay.input.insert_char(c);
            }
        }
        _ => {}
    }
}

/// Handles one key event. Returns `true` if the app should quit.
async fn handle_key(
    key: KeyEvent,
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
    session_log: &mut SessionLog,
    prompt_hub: &PromptHub,
) -> Result<bool, TuiError> {
    if !should_handle_key(&key) {
        return Ok(false);
    }

    if key.modifiers.contains(KeyModifiers::ALT) {
        return Ok(false);
    }

    // While an MCP prompt is up, the overlay owns the keyboard.
    if app.prompt.is_some() {
        handle_prompt_key(key, app, prompt_hub);
        return Ok(false);
    }

    // While the model/reasoning selector is up, it owns the keyboard.
    if app.config_selector.is_some() {
        return handle_config_selector_key(key, client, app).await;
    }

    // While the help popup is up, it owns the keyboard.
    if app.help_open {
        return handle_help_key(key, app);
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
        // Steering (Ctrl+Enter or Ctrl+S): while a turn is in flight and the
        // agent advertises the steering extension, deliver the buffer to the
        // running turn. Otherwise Ctrl+Enter falls back to the Enter behavior
        // (queue while working, submit when idle). Ctrl+S is the alias for
        // terminals (macOS Terminal) that intercept Ctrl+Enter; when it can't
        // steer it no-ops rather than submitting.
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.turning && app.steering_supported {
                return steer_buffer(client, app, stream, session_log).await;
            }
            return handle_submit(client, app, stream, session_log).await;
        }
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.turning && app.steering_supported {
                return steer_buffer(client, app, stream, session_log).await;
            }
        }
        // Submit (single Enter).
        KeyCode::Enter => {
            return handle_submit(client, app, stream, session_log).await;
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
        // Plan-mode prefix toggle (buffer-driven: the [plan] indicator, the
        // blue input border and the tool sandbox all follow the buffer).
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_plan_prefix();
        }
        // Raw/rendered Markdown toggle (viewport-wide; [raw] in the status bar).
        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_raw_markdown();
        }
        // Plan panel minimize/restore toggle (the tab on the right edge and
        // the panel's title row also toggle it by click).
        KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_plan_panel();
        }
        // Clear the queued messages (Ctrl+Q).
        KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let cleared = app.clear_queue();
            if cleared > 0 {
                let plural = if cleared == 1 { "" } else { "s" };
                app.push_line(Line::System {
                    text: format!("cleared {cleared} queued message{plural}"),
                    error: false,
                });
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
        KeyCode::Char(c) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            // Shift is allowed so capital letters type; Ctrl/Super/Alt combos no-op.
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
    session_log: &mut SessionLog,
) -> Result<bool, TuiError> {
    let Some(text) = app.submit_input() else {
        return Ok(false);
    };

    // A turn is in flight: queue the message instead of starting a second
    // turn (ACP allows one prompt per session at a time). It is echoed now
    // and sent automatically when the turn ends (see the auto-send hook in
    // `run_tui`). Local, prompt-free commands (/help, /status, /quit) are
    // the exception: they are handled directly so help stays reachable
    // mid-turn instead of being queued as an ordinary prompt.
    if app.turning {
        if let Some(slash) = parse_slash(&text) {
            if matches!(
                slash,
                crate::ui::app::SlashCommand::Help
                    | crate::ui::app::SlashCommand::Status
                    | crate::ui::app::SlashCommand::Quit
                    | crate::ui::app::SlashCommand::Model(_)
                    | crate::ui::app::SlashCommand::Reasoning(_)
            ) {
                return handle_slash(client, stream, app, slash, session_log).await;
            }
        }
        // The message waits in the pending dock (faded above the input)
        // instead of breaking up the chat log; it is echoed into the
        // conversation when the turn ends and it is delivered.
        if app.queue_message(text) == 1 {
            queue_hint(app);
        }
        return Ok(false);
    }

    dispatch_prompt(client, app, stream, session_log, text, true).await
}

/// The one-time hint shown when the first message is queued.
fn queue_hint(app: &mut App) {
    app.push_line(Line::System {
        text: "queued above the input - sent automatically when the turn ends (Ctrl+Q to clear)"
            .to_string(),
        error: false,
    });
}

/// Ctrl+Enter / Ctrl+S while a turn is in flight (agent advertised steering): deliver
/// the buffer to the running turn via the `_session/steering` extension. The
/// outcome decides where the message lands:
/// - [`SteeringOutcome::Injected`]: the agent folds it into the running turn;
///   the message is echoed into the conversation right away.
/// - [`SteeringOutcome::PromptRequired`] / [`SteeringOutcome::StartedNewTurn`]:
///   the turn had already settled — [`deliver_settled`] owns it from here
///   (queued into the pending dock, or sent as an ordinary prompt).
/// - transport error: same fallback, so a steering failure never loses the
///   message.
async fn steer_buffer(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
    session_log: &mut SessionLog,
) -> Result<bool, TuiError> {
    let Some(text) = app.submit_input() else {
        return Ok(false);
    };
    let session_id = app.session_id.clone().unwrap_or_default();
    match client.steer_session(&session_id, &text).await {
        Ok(SteeringOutcome::Injected) => {
            // It joined the running turn: show it in the conversation now.
            app.note_user_message(&text);
            app.push_line(Line::System {
                text: "steered - joins the running turn".to_string(),
                error: false,
            });
        }
        Ok(SteeringOutcome::StartedNewTurn) => {
            app.push_line(Line::System {
                text: "the turn had already settled - re-sending it as a prompt".to_string(),
                error: false,
            });
            deliver_settled(client, app, stream, session_log, text).await?;
        }
        Ok(SteeringOutcome::PromptRequired) => {
            deliver_settled(client, app, stream, session_log, text).await?;
        }
        Err(err) => {
            app.push_line(Line::System {
                text: format!("steering failed ({err}) - delivering the message as a prompt"),
                error: false,
            });
            deliver_settled(client, app, stream, session_log, text).await?;
        }
    }
    Ok(false)
}

/// Delivers a message whose steering was declined (the agent's turn had
/// already settled): queue it into the pending dock when snail still thinks
/// a turn is in flight (the StopReason is on its way and the auto-send hook
/// picks it up), otherwise send it as an ordinary prompt now. Never send a
/// prompt while snail believes a turn is in flight — the agent would cancel
/// it.
async fn deliver_settled(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
    session_log: &mut SessionLog,
    text: String,
) -> Result<bool, TuiError> {
    if app.turning {
        app.queue_message(text);
        return Ok(false);
    }
    dispatch_prompt(client, app, stream, session_log, text, true).await
}

/// Runs a submitted prompt: the bare `/exit-plan` toggle and slash commands
/// are handled locally; everything else starts a turn via [`start_prompt`].
/// `echo` controls whether the user message is echoed into the conversation
/// first (queued messages waited faded in the pending dock; they are echoed
/// here, when they are actually delivered). Returns `true` if the app should
/// quit.
async fn dispatch_prompt(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
    session_log: &mut SessionLog,
    text: String,
    echo: bool,
) -> Result<bool, TuiError> {
    // Bare `/exit-plan` exits plan mode locally (no agent round-trip).
    if text == "/exit-plan" {
        client.tool_policy().set_plan_mode(false);
        app.plan_mode = false;
        app.push_line(Line::System {
            text: "plan mode: off - the next prompt runs without the plan sandbox".to_string(),
            error: false,
        });
        return Ok(false);
    }
    // `/exit-plan <prompt>` also exits plan mode locally, then sends the
    // prompt (the Ctrl+P exit prefix promises one Enter leaves plan mode).
    if text.starts_with("/exit-plan") && app.plan_mode {
        client.tool_policy().set_plan_mode(false);
        app.plan_mode = false;
        app.push_line(Line::System {
            text: "plan mode: off - the next prompt runs without the plan sandbox".to_string(),
            error: false,
        });
    }
    // `/plan ...` and `/exit-plan ...` are ordinary prompts for the agent
    // (the plan-prefix convention) — they must not be mistaken for slash
    // commands.
    if !App::is_plan_prompt(&text) && !text.starts_with("/exit-plan") {
        if let Some(slash) = parse_slash(&text) {
            return handle_slash(client, stream, app, slash, session_log).await;
        }
    }

    start_prompt(client, app, stream, session_log, text, echo).await
}

/// Echoes the user message (when asked), engages the plan-mode sandbox for a
/// `/plan ...` prompt, sends `session/prompt` and records the session in the
/// snail-side log. Once engaged, plan mode persists across follow-up prompts
/// until the user exits it (bare `/exit-plan` or the Ctrl+P seed prefix).
/// Returns `true` if the app should quit (never, currently — kept symmetric
/// with the other handlers).
async fn start_prompt(
    client: &AcpClient,
    app: &mut App,
    stream: &mut Option<PromptStream>,
    session_log: &mut SessionLog,
    text: String,
    echo: bool,
) -> Result<bool, TuiError> {
    if echo {
        app.note_user_message(&text);
    }
    app.begin_turn();
    // A `/plan ...` prompt engages the sandbox; a plain follow-up prompt
    // leaves an already-engaged plan mode untouched (only `/exit-plan`,
    // bare or with a prompt, clears it).
    if App::is_plan_prompt(&text) {
        client.tool_policy().set_plan_mode(true);
        // The UI follows the sandbox: the `[plan]` indicator and the cyan
        // input border stay on for as long as plan mode is engaged, not
        // just while the buffer still carries the prefix.
        app.plan_mode = true;
    }
    let session_id = app.session_id.clone().unwrap_or_default();
    match client.prompt(&session_id, &text).await {
        Ok(prompt_stream) => {
            *stream = Some(prompt_stream);
            // Record this session (and its first prompt) in the snail-side
            // log so `/resume` can find it later.
            session_log.touch(&session_id, &app.workspace, &text, now_ms());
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
/// Creates a fresh session and installs it in the app (id + advertised
/// config options). On failure the error is reported in the viewport and the
/// status bar. Returns the new session id when the session was created, so
/// the caller can tell success from failure (the app keeps whatever session
/// it had on failure).
async fn create_session(client: &AcpClient, app: &mut App) -> Option<String> {
    let workspace = app.workspace.to_string_lossy().to_string();
    match client.new_session(&workspace).await {
        Ok(info) => {
            app.set_session(&info.session_id);
            app.set_config_options(info.config_options);
            Some(info.session_id)
        }
        Err(err) => {
            app.push_line(Line::System {
                text: format!("session/new failed: {err}"),
                error: true,
            });
            app.error = Some(format!("session/new failed: {err}"));
            app.status = "error".to_string();
            None
        }
    }
}

/// Handles a slash command decision.
async fn handle_slash(
    client: &AcpClient,
    stream: &mut Option<PromptStream>,
    app: &mut App,
    command: crate::ui::app::SlashCommand,
    session_log: &mut SessionLog,
) -> Result<bool, TuiError> {
    match app.slash_action(&command) {
        SlashAction::Quit => Ok(true),
        SlashAction::NewSession => {
            // Cancel any in-flight turn first (drop its stream so the stale
            // pump cannot emit into the new session).
            cancel_in_flight_turn(client, app, stream).await;
            // Start a fresh session (the conversation resets with it; a
            // failed `session/new` keeps the current one untouched).
            if let Some(session_id) = create_session(client, app).await {
                app.reset_conversation();
                app.push_line(Line::System {
                    text: format!("new session {session_id}"),
                    error: false,
                });
            }
            Ok(false)
        }
        SlashAction::ResumeSession(id) => {
            // Resolve the argument against the workspace's resumable sessions
            // (prompts recorded, current session excluded): no arg lists, a
            // digit is a list index, anything else is a unique id prefix.
            let target = {
                let recent = session_log.resumable(&app.workspace, app.session_id.as_deref(), 10);
                match id.as_deref() {
                    Some(arg) => resolve_resume(Some(arg), &recent),
                    None => {
                        print_session_list(session_log, app, true);
                        ResumeTarget::List
                    }
                }
            };
            match target {
                ResumeTarget::List => Ok(false),
                ResumeTarget::Error(msg) => {
                    app.push_line(Line::System {
                        text: msg,
                        error: true,
                    });
                    Ok(false)
                }
                ResumeTarget::Id(session_id) => {
                    cancel_in_flight_turn(client, app, stream).await;
                    let workspace = app.workspace.to_string_lossy().to_string();
                    match client.load_session(&session_id, Some(&workspace)).await {
                        Ok((info, replay)) => {
                            app.reset_conversation();
                            app.set_session(&info.session_id);
                            app.set_config_options(info.config_options);
                            session_log.record(&info.session_id, &app.workspace, now_ms());
                            app.push_line(Line::System {
                                text: format!("resumed session {}", info.session_id),
                                error: false,
                            });
                            // Render the agent's replayed history (if any).
                            // User chunks dismiss the welcome screen; an
                            // empty replay leaves it up. Thoughts in the
                            // replay carry no duration (no timing info).
                            app.begin_replay();
                            for event in &replay {
                                app.handle_replay_event(event);
                            }
                            app.end_replay();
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
            }
        }
        SlashAction::ForgetSession(id) => {
            match id {
                Some(arg) => {
                    // Same list and resolution rules as /resume (digit = list
                    // index, else unique id prefix), so `/forget 2` drops the
                    // second session of the list /resume shows.
                    let recent =
                        session_log.resumable(&app.workspace, app.session_id.as_deref(), 10);
                    match resolve_resume(Some(&arg), &recent) {
                        ResumeTarget::Error(msg) => {
                            app.push_line(Line::System {
                                text: msg,
                                error: true,
                            });
                        }
                        ResumeTarget::Id(session_id) => {
                            let removed = session_log.remove(&session_id);
                            // Best-effort agent-side delete (the session
                            // store may not support it; the log removal is
                            // what matters to snail).
                            let _ = client.delete_session(&session_id).await;
                            let current = app.session_id.as_deref() == Some(session_id.as_str());
                            app.push_line(Line::System {
                                text: format!(
                                    "forgot session {session_id}{}",
                                    if removed { "" } else { " (log: already gone)" }
                                ) + if current {
                                    " - still current; /new to switch away"
                                } else {
                                    ""
                                },
                                error: false,
                            });
                        }
                        ResumeTarget::List => {}
                    }
                }
                None => {
                    app.push_line(Line::System {
                        text: "usage: /forget <session-id|index|all> - drops it from the log and asks the agent to delete it ('all' clears this workspace)".to_string(),
                        error: false,
                    });
                    // The same list /resume shows and resolves against.
                    print_session_list(session_log, app, false);
                }
            }
            Ok(false)
        }
        SlashAction::ForgetAllSessions => {
            forget_all_sessions(client, session_log, app).await;
            Ok(false)
        }
        SlashAction::SelectConfig(id, value) => {
            apply_config_option(client, app, &id, &value).await?;
            // A model pick chains into the reasoning-level selector (the
            // GitHub CLI flow), when the agent advertises one.
            if id == MODEL_OPTION_ID {
                open_reasoning_selector_if_available(app);
            }
            Ok(false)
        }
        SlashAction::None => Ok(false),
    }
}

/// Applies one config-option change (model / reasoning level) via
/// `session/set_config_option` and refreshes the advertised options from the
/// agent's full response. The session persists the selection, so `/resume`
/// restores it.
async fn apply_config_option(
    client: &AcpClient,
    app: &mut App,
    config_id: &str,
    value: &str,
) -> Result<(), TuiError> {
    let Some(session_id) = app.session_id.clone() else {
        app.push_line(Line::System {
            text: "no session yet - /new first".to_string(),
            error: true,
        });
        return Ok(());
    };
    match client
        .set_config_option(&session_id, config_id, value)
        .await
    {
        Ok(options) => {
            app.set_config_options(options);
            app.push_line(Line::System {
                text: format!("{config_id}: {value}"),
                error: false,
            });
        }
        Err(err) => {
            app.push_line(Line::System {
                text: format!("failed to set {config_id}: {err}"),
                error: true,
            });
            app.error = Some(format!("failed to set {config_id}: {err}"));
        }
    }
    Ok(())
}

/// Opens the reasoning-level selector after a model pick, when the agent
/// advertises one with selectable values (the GitHub CLI flow: pick the
/// model, then the reasoning level).
fn open_reasoning_selector_if_available(app: &mut App) {
    if let Some(reasoning) = app
        .config_option(REASONING_OPTION_ID)
        .filter(|o| o.is_selectable())
        .cloned()
    {
        app.open_config_selector(reasoning);
    }
}

/// Handles one key while the model/reasoning selector owns the keyboard:
/// navigation, confirm (apply via `session/set_config_option`; a model pick
/// chains into the reasoning selector) and cancel.
async fn handle_config_selector_key(
    key: KeyEvent,
    client: &AcpClient,
    app: &mut App,
) -> Result<bool, TuiError> {
    if let Some(nav) = list_nav_key(&key) {
        match nav {
            ListNav::Cancel => app.close_config_selector(),
            ListNav::Up => {
                if let Some(selector) = app.config_selector.as_mut() {
                    selector.move_up();
                }
            }
            ListNav::Down => {
                if let Some(selector) = app.config_selector.as_mut() {
                    selector.move_down();
                }
            }
            ListNav::Digit(digit) => {
                if let Some(selector) = app.config_selector.as_mut() {
                    selector.select_digit(digit);
                }
            }
        }
        return Ok(false);
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter if !ctrl && !key.modifiers.contains(KeyModifiers::SHIFT) => {
            let Some(value) = app
                .config_selector
                .as_ref()
                .and_then(|selector| selector.selected())
                .map(|selected| selected.value.clone())
            else {
                return Ok(false);
            };
            let Some(config_id) = app
                .config_selector
                .as_ref()
                .map(|selector| selector.option.id.clone())
            else {
                return Ok(false);
            };
            app.close_config_selector();
            apply_config_option(client, app, &config_id, &value).await?;
            if config_id == MODEL_OPTION_ID {
                open_reasoning_selector_if_available(app);
            }
        }
        _ => {}
    }
    Ok(false)
}

/// Handles one key while the `/help` popup owns the keyboard: arrow-key
/// scrolling (the render clamps the offset to the content) and close.
fn handle_help_key(key: KeyEvent, app: &mut App) -> Result<bool, TuiError> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc | KeyCode::Enter => app.close_help(),
        KeyCode::Char('c') if ctrl => app.close_help(),
        KeyCode::Up => app.help_scroll = app.help_scroll.saturating_sub(1),
        KeyCode::Down => app.help_scroll = app.help_scroll.saturating_add(1),
        KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(8),
        KeyCode::PageDown => app.help_scroll = app.help_scroll.saturating_add(8),
        KeyCode::Home => app.help_scroll = 0,
        _ => {}
    }
    Ok(false)
}

/// Forgets every session recorded for the current workspace (`/forget all`):
/// drops each from the log and asks the agent to delete it (best-effort). The
/// live session keeps working — it just stops being resumable.
async fn forget_all_sessions(client: &AcpClient, session_log: &mut SessionLog, app: &mut App) {
    let removed = session_log.remove_workspace(&app.workspace);
    if removed.is_empty() {
        app.push_line(Line::System {
            text: "no sessions recorded for this workspace yet".to_string(),
            error: false,
        });
        return;
    }
    for id in &removed {
        // Best-effort agent-side delete (same as single `/forget`).
        let _ = client.delete_session(id).await;
    }
    let current_was_included = app
        .session_id
        .as_deref()
        .is_some_and(|id| removed.iter().any(|removed_id| removed_id == id));
    let plural = if removed.len() == 1 { "" } else { "s" };
    app.push_line(Line::System {
        text: format!(
            "forgot {} session{plural} for this workspace{}",
            removed.len(),
            if current_was_included {
                " - current session still live; /new to switch away"
            } else {
                ""
            }
        ),
        error: false,
    });
}

/// Prints the session list for the current workspace — the same resumable
/// view (prompts recorded, current session excluded) that `/resume` and
/// `/forget` both list and resolve against, so their indices correspond.
/// `resume` picks the footer hint for the command being used.
fn print_session_list(session_log: &SessionLog, app: &mut App, resume: bool) {
    let recent = session_log.resumable(&app.workspace, app.session_id.as_deref(), 10);
    if recent.is_empty() {
        app.push_line(Line::System {
            text: "no resumable sessions for this workspace yet".to_string(),
            error: false,
        });
        return;
    }
    let now = now_ms();
    app.push_line(Line::System {
        text: format!("recent sessions in {}:", app.workspace.display()),
        error: false,
    });
    for (i, entry) in recent.iter().enumerate() {
        app.push_line(Line::System {
            text: format_session_row(i + 1, entry, now),
            error: false,
        });
    }
    app.push_line(Line::System {
        text: if resume {
            "/resume <n> or /resume <id-prefix> to load one".to_string()
        } else {
            "/forget <n> or /forget <id-prefix> to drop one".to_string()
        },
        error: false,
    });
}

/// One row of the session list: `  1  <id>  5m ago  first prompt…`.
fn format_session_row(index: usize, entry: &SessionEntry, now: u64) -> String {
    let age = age_label(now.saturating_sub(entry.last_used_ms));
    let prompt: String = entry.first_prompt.chars().take(60).collect();
    let prompt = if prompt.is_empty() {
        "(no prompt recorded)".to_string()
    } else if entry.first_prompt.chars().count() > 60 {
        format!("{prompt}…")
    } else {
        prompt
    };
    format!("{index:>3}. {}  {age}  {prompt}", entry.id)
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

#[cfg(test)]
mod tests {
    use super::should_handle_key;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    fn key(kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(KeyCode::Char('h'), KeyModifiers::empty(), kind)
    }

    #[test]
    fn press_and_repeat_are_handled() {
        assert!(should_handle_key(&key(KeyEventKind::Press)));
        assert!(should_handle_key(&key(KeyEventKind::Repeat)));
    }

    #[test]
    fn release_is_ignored() {
        assert!(!should_handle_key(&key(KeyEventKind::Release)));
    }
}
