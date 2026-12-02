//! The TUI state machine.
//!
//! Pure state + pure transitions, no I/O. The `tui` module drives the event
//! loop and applies [`SlashAction`] side effects (start a prompt, new
//! session, cancel, quit); the app itself never touches the network.

use std::path::PathBuf;

use crate::acp::PromptEvent;

use super::header::HeaderInfo;
use super::input::InputArea;
use super::timeline::Timeline;
use super::viewport::{Line, StreamKind, Viewport};

/// What a slash command maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Status,
    Quit,
    New,
    Resume(Option<String>),
    /// An unknown command (kept for error reporting).
    Unknown(String),
}

/// What the TUI should do after a slash command decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAction {
    /// No side effect needed (the app already printed help/status).
    None,
    /// Quit the TUI.
    Quit,
    /// Start a fresh session.
    NewSession,
    /// Load an existing session (`None` = the caller asks for an id).
    ResumeSession(Option<String>),
}

/// Parses a slash command from raw input text. Returns `None` for ordinary
/// (non-slash) input.
pub fn parse_slash(text: &str) -> Option<SlashCommand> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let whitespace_at = trimmed
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i);
    let (command_raw, arg) = match whitespace_at {
        Some(i) => (&trimmed[..i], trimmed[i..].trim()),
        None => (trimmed, ""),
    };
    let command = command_raw.trim_start_matches('/').to_lowercase();
    let command = match command.as_str() {
        "help" | "h" => SlashCommand::Help,
        "status" => SlashCommand::Status,
        "quit" | "exit" => SlashCommand::Quit,
        "new" => SlashCommand::New,
        "resume" => SlashCommand::Resume(if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        }),
        other => SlashCommand::Unknown(other.to_string()),
    };
    Some(command)
}

/// The TUI's UI state.
#[derive(Debug, Clone)]
pub struct App {
    /// The workspace root.
    pub workspace: PathBuf,
    /// Server/agent identity.
    pub agent_name: String,
    pub agent_version: String,
    pub protocol_version: u64,
    /// The current session id (set by the caller after `session/new`).
    pub session_id: Option<String>,
    /// Token usage from the latest `usage_update`.
    pub usage: Option<(u64, u64)>,
    /// Whether to echo thought chunks.
    pub echo_thoughts: bool,
    /// Whether thought lines are currently shown (collapsible).
    pub thoughts_visible: bool,
    /// The messages shown in the viewport.
    pub viewport: Viewport,
    /// The recent tool calls.
    pub timeline: Timeline,
    /// The input buffer.
    pub input: InputArea,
    /// A transient error banner (rendered until the user does something).
    pub error: Option<String>,
    /// Whether a turn is in flight.
    pub turning: bool,
    /// Status for the status bar (e.g. "ready").
    pub status: String,
    /// The last stopReason from a turn.
    pub last_stop_reason: Option<String>,
    /// The rendered viewport width (set by the renderer each frame; used to
    /// compute display lines when pushing content).
    display_width: usize,
    /// The kind of line currently open for appending streamed chunks. Sealed
    /// at the start of every turn so chunks never merge into a stale line.
    stream_open: Option<StreamKind>,
}

impl App {
    pub fn new(workspace: PathBuf, echo_thoughts: bool, timeline_limit: usize) -> Self {
        Self {
            workspace,
            agent_name: "(unknown)".to_string(),
            agent_version: "?".to_string(),
            protocol_version: 1,
            session_id: None,
            usage: None,
            echo_thoughts,
            thoughts_visible: echo_thoughts,
            viewport: Viewport::new(500),
            timeline: Timeline::new(timeline_limit),
            input: InputArea::new(),
            error: None,
            turning: false,
            status: "ready".to_string(),
            last_stop_reason: None,
            display_width: 80,
            stream_open: None,
        }
    }

    /// Sets the rendered viewport width (called by the renderer).
    pub fn set_viewport_width(&mut self, width: usize) {
        self.display_width = width.max(1);
    }

    /// The configured viewport width.
    pub fn viewport_width(&self) -> usize {
        self.display_width
    }

    /// Set agent identity (from `initialize`).
    pub fn set_agent_info(&mut self, agent_name: &str, agent_version: &str, protocol_version: u64) {
        self.agent_name = agent_name.to_string();
        self.agent_version = agent_version.to_string();
        self.protocol_version = protocol_version;
    }

    /// Set the session id (after `session/new`).
    pub fn set_session(&mut self, session_id: &str) {
        self.session_id = Some(session_id.to_string());
    }

    /// Clears the viewport, timeline and banners for a fresh session.
    pub fn reset_conversation(&mut self) {
        let limit = self.timeline.limit();
        self.viewport = Viewport::new(500);
        self.timeline = Timeline::new(limit);
        self.usage = None;
        self.error = None;
        self.last_stop_reason = None;
        self.turning = false;
        self.status = "ready".to_string();
        self.stream_open = None;
    }

    /// The header info for rendering.
    pub fn header_info(&self) -> HeaderInfo {
        HeaderInfo {
            agent_name: self.agent_name.clone(),
            agent_version: self.agent_version.clone(),
            protocol_version: self.protocol_version as u32,
            session_id: self.session_id.clone().unwrap_or_default(),
            workspace: self.workspace.clone(),
            usage: self.usage,
        }
    }

    /// Records the user's message in the viewport (user face).
    pub fn note_user_message(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.push_line(Line::User {
                text: text.to_string(),
            });
        }
    }

    /// Clears a stale error banner.
    pub fn clear_banner(&mut self) {
        self.error = None;
    }

    /// Submits the current buffer. Returns the trimmed text when it is
    /// non-empty; otherwise `None`.
    pub fn submit_input(&mut self) -> Option<String> {
        let text = self.input.text().trim().to_string();
        if text.is_empty() {
            return None;
        }
        self.input.clear();
        self.error = None;
        Some(text)
    }

    /// The action for a slash command (after printing help/status into the
    /// viewport, which the caller is responsible for).
    pub fn slash_action(&mut self, command: &SlashCommand) -> SlashAction {
        match command {
            SlashCommand::Help => {
                self.push_line(Line::System {
                    text: "help: /new  /resume <id>  /status  /help  /quit\nkeys: Enter submit - Shift+Enter newline - Esc/Ctrl+C cancel - Up/Down scroll - t toggle thoughts".to_string(),
                    error: false,
                });
                SlashAction::None
            }
            SlashCommand::Status => {
                let usage = self
                    .usage
                    .map(|(u, s)| format!("{u}/{s} tokens"))
                    .unwrap_or_else(|| "n/a".to_string());
                let session = self.session_id.as_deref().unwrap_or("(none)");
                self.push_line(Line::System {
                    text: format!(
                        "status: session {} | workspace {} | {}",
                        &session[..session.len().min(8)],
                        self.workspace.display(),
                        usage
                    ),
                    error: false,
                });
                SlashAction::None
            }
            SlashCommand::Quit => SlashAction::Quit,
            SlashCommand::New => SlashAction::NewSession,
            SlashCommand::Resume(id) => SlashAction::ResumeSession(id.clone()),
            SlashCommand::Unknown(name) => {
                self.push_line(Line::System {
                    text: format!("unknown command /{name} - try /help"),
                    error: true,
                });
                SlashAction::None
            }
        }
    }

    /// Applies a prompt event to the app state.
    pub fn handle_event(&mut self, event: &PromptEvent) {
        match event {
            // User messages are echoed by the caller at submit time (an
            // immediate user line); agent-side user-message chunks are the
            // same message mirrored, so they are consumed, not displayed.
            PromptEvent::UserMessageChunk { .. } => {}
            PromptEvent::MessageChunk { text } => {
                self.append_stream_chunk(StreamKind::Assistant, text);
            }
            PromptEvent::ThoughtChunk { text } => {
                if self.thoughts_visible {
                    self.append_stream_chunk(StreamKind::Thought, text);
                }
            }
            PromptEvent::ToolCall {
                tool_call_id,
                name,
                title,
                status,
                terminal_id,
                ..
            } => {
                self.timeline.upsert_call(
                    tool_call_id,
                    name.as_deref().unwrap_or(""),
                    title.as_deref().unwrap_or(""),
                    status,
                    terminal_id.clone(),
                );
            }
            PromptEvent::ToolCallUpdate {
                tool_call_id,
                title,
                status,
                ..
            } => {
                self.timeline
                    .apply_update(tool_call_id, title.as_deref(), status);
            }
            PromptEvent::UsageUpdate { used, size, .. } => {
                if let (Some(u), Some(s)) = (used.as_ref(), size.as_ref()) {
                    self.usage = Some((*u, *s));
                } else if let Some(u) = used.as_ref() {
                    self.usage = Some((*u, self.usage.map(|(_, s)| s).unwrap_or(0)));
                }
            }
            PromptEvent::StopReason { stop_reason } => {
                self.turning = false;
                self.last_stop_reason = Some(stop_reason.clone());
                self.status = if stop_reason == "end_turn" {
                    "ready".to_string()
                } else {
                    format!("turn {stop_reason}")
                };
            }
            PromptEvent::Error { message } => {
                self.turning = false;
                self.status = "error".to_string();
                self.error = Some(message.clone());
            }
            PromptEvent::Raw { .. }
            | PromptEvent::Plan { .. }
            | PromptEvent::CompactionUpdate { .. } => {}
        }
    }

    /// Toggles thought visibility (the `t` key).
    pub fn toggle_thoughts(&mut self) {
        self.thoughts_visible = !self.thoughts_visible;
    }

    /// Toggles thought echoing at the config level.
    pub fn set_echo_thoughts(&mut self, echo: bool) {
        self.echo_thoughts = echo;
        if !echo {
            self.thoughts_visible = false;
        }
    }

    /// Whether thought lines are rendered.
    pub fn thoughts_are_visible(&self) -> bool {
        self.thoughts_visible && self.echo_thoughts
    }

    /// Clears the turn state (used when a new turn starts or is cancelled).
    pub fn begin_turn(&mut self) {
        self.turning = true;
        self.stream_open = None;
        self.status = "working...".to_string();
        self.error = None;
    }

    /// Appends a streamed chunk to the current line of the matching kind,
    /// starting a new line when no such line is open (turn start, or the
    /// previous line is a different kind). Whitespace-only chunks append to
    /// the open line as-is (they carry meaningful spacing); a whitespace-only
    /// chunk with no line open adds nothing.
    fn append_stream_chunk(&mut self, kind: StreamKind, text: &str) {
        if self.stream_open == Some(kind)
            && self
                .viewport
                .append_text_to_last(kind, text, self.display_width)
        {
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        let line = match kind {
            StreamKind::Assistant => Line::Assistant {
                text: text.to_string(),
            },
            StreamKind::Thought => Line::Thought {
                text: text.to_string(),
            },
        };
        self.viewport.push(line, self.display_width);
        self.stream_open = Some(kind);
    }

    /// Records a cancelled turn.
    pub fn note_cancelled(&mut self) {
        self.turning = false;
        self.status = "cancelled".to_string();
        self.push_line(Line::System {
            text: "turn cancelled".to_string(),
            error: false,
        });
    }

    /// Records a turn that failed (e.g. transport/prompt error).
    pub fn note_turn_error(&mut self, message: &str) {
        self.turning = false;
        self.status = "error".to_string();
        self.error = Some(message.to_string());
    }

    /// Push a viewport line (keeping reading position).
    pub fn push_line(&mut self, line: Line) {
        self.viewport.push(line, self.display_width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(PathBuf::from("/ws"), true, 20)
    }

    #[test]
    fn parse_slash_commands() {
        assert_eq!(parse_slash("/help"), Some(SlashCommand::Help));
        assert_eq!(parse_slash("/status"), Some(SlashCommand::Status));
        assert_eq!(parse_slash("/quit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash("/exit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash("/new"), Some(SlashCommand::New));
        assert_eq!(parse_slash("/resume"), Some(SlashCommand::Resume(None)));
        assert_eq!(
            parse_slash("/resume abc-123"),
            Some(SlashCommand::Resume(Some("abc-123".to_string())))
        );
        assert_eq!(
            parse_slash("/bogus"),
            Some(SlashCommand::Unknown("bogus".to_string()))
        );
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash(" /help "), Some(SlashCommand::Help));
    }

    #[test]
    fn submit_input_clears_and_trims() {
        let mut app = app();
        app.input.insert_char('h');
        app.input.insert_char('i');
        let text = app.submit_input();
        assert_eq!(text.as_deref(), Some("hi"));
        assert!(app.input.is_empty());
    }

    #[test]
    fn submit_input_empty_returns_none() {
        let mut app = app();
        assert_eq!(app.submit_input(), None);
    }

    #[test]
    fn handle_event_updates_viewport_and_status() {
        let mut app = app();
        app.handle_event(&PromptEvent::MessageChunk {
            text: "hello".into(),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        app.handle_event(&PromptEvent::StopReason {
            stop_reason: "end_turn".into(),
        });
        assert_eq!(app.status, "ready");
        assert!(!app.turning);
    }

    #[test]
    fn handle_error_sets_banner() {
        let mut app = app();
        app.handle_event(&PromptEvent::Error {
            message: "boom".into(),
        });
        assert_eq!(app.error.as_deref(), Some("boom"));
        assert_eq!(app.status, "error");
    }

    #[test]
    fn thoughts_hidden_when_disabled() {
        let mut app = app();
        app.set_echo_thoughts(false);
        app.handle_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        assert!(app.viewport.lines().is_empty());
    }

    #[test]
    fn usage_update_stored() {
        let mut app = app();
        app.handle_event(&PromptEvent::UsageUpdate {
            used: Some(1200),
            size: Some(16000),
            raw: serde_json::json!({}),
        });
        assert_eq!(app.usage, Some((1200, 16000)));
    }

    #[test]
    fn slash_action_quit_and_new() {
        let mut app = app();
        assert_eq!(app.slash_action(&SlashCommand::Quit), SlashAction::Quit);
        assert_eq!(
            app.slash_action(&SlashCommand::New),
            SlashAction::NewSession
        );
    }

    #[test]
    fn status_slash_prints_system_line() {
        let mut app = app();
        app.set_session("abcdef-123456");
        assert_eq!(app.slash_action(&SlashCommand::Status), SlashAction::None);
        assert!(!app.viewport.lines().is_empty());
    }

    #[test]
    fn help_slash_prints_help_line() {
        let mut app = app();
        assert_eq!(app.slash_action(&SlashCommand::Help), SlashAction::None);
        let text = app.viewport.lines()[0].text().to_string();
        assert!(text.contains("/help"), "missing help text: {text}");
    }

    #[test]
    fn unknown_slash_reports_error_system_line() {
        let mut app = app();
        assert_eq!(
            app.slash_action(&SlashCommand::Unknown("bogus".into())),
            SlashAction::None
        );
        assert!(
            app.viewport
                .lines()
                .last()
                .unwrap()
                .text()
                .contains("unknown command")
        );
    }

    #[test]
    fn reset_conversation_clears_state() {
        let mut app = app();
        app.set_session("abc");
        app.push_line(Line::Assistant {
            text: "hello".into(),
        });
        app.handle_event(&PromptEvent::UsageUpdate {
            used: Some(1),
            size: Some(2),
            raw: serde_json::json!({}),
        });
        app.reset_conversation();
        assert!(app.viewport.is_empty());
        assert!(app.timeline.is_empty());
        assert_eq!(app.usage, None);
        assert!(!app.turning);
    }

    #[test]
    fn note_user_message_appends_user_line() {
        let mut app = app();
        app.note_user_message("hello world");
        assert_eq!(app.viewport.lines().len(), 1);
        assert_eq!(app.viewport.lines()[0].text(), "hello world");
    }

    #[test]
    fn assistant_chunks_accumulate_on_one_line() {
        let mut app = app();
        app.handle_event(&PromptEvent::MessageChunk {
            text: "hello".into(),
        });
        app.handle_event(&PromptEvent::MessageChunk { text: " ".into() });
        app.handle_event(&PromptEvent::MessageChunk {
            text: "world".into(),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        assert_eq!(app.viewport.lines()[0].text(), "hello world");
    }

    #[test]
    fn chunks_start_a_new_line_when_a_turn_begins() {
        let mut app = app();
        app.begin_turn();
        app.handle_event(&PromptEvent::MessageChunk {
            text: "first".into(),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        app.begin_turn();
        app.handle_event(&PromptEvent::MessageChunk {
            text: "second".into(),
        });
        assert_eq!(app.viewport.lines().len(), 2);
        assert_eq!(app.viewport.lines()[0].text(), "first");
        assert_eq!(app.viewport.lines()[1].text(), "second");
    }

    #[test]
    fn thought_and_assistant_chunks_stay_separate() {
        let mut app = app();
        app.begin_turn();
        app.handle_event(&PromptEvent::ThoughtChunk {
            text: "thinking ".into(),
        });
        app.handle_event(&PromptEvent::MessageChunk {
            text: "reply".into(),
        });
        let texts: Vec<&str> = app.viewport.lines().iter().map(|l| l.text()).collect();
        assert_eq!(texts, vec!["thinking ", "reply"]);
    }

    #[test]
    fn leading_whitespace_chunk_adds_no_line() {
        let mut app = app();
        app.handle_event(&PromptEvent::MessageChunk { text: "  ".into() });
        assert!(app.viewport.is_empty());
    }

    #[test]
    fn agent_echo_of_user_message_is_not_displayed_twice() {
        let mut app = app();
        app.note_user_message("hello");
        app.handle_event(&PromptEvent::UserMessageChunk {
            text: "hello".into(),
        });
        assert_eq!(app.viewport.lines().len(), 1);
    }
}
