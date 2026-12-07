//! The TUI state machine.
//!
//! Pure state + pure transitions, no I/O. The `tui` module drives the event
//! loop and applies [`SlashAction`] side effects (start a prompt, new
//! session, cancel, quit); the app itself never touches the network.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

use serde_json::Value;

use crate::acp::{ConfigOption, ConfigSelectOption, PlanEntry, PromptEvent, UsageCost};
use crate::mcp::tools::{PromptAnswer, PromptRequest, ToolName};

use super::header::HeaderInfo;
use super::input::InputArea;
use super::timeline::Timeline;
use super::viewport::{Line, StreamKind, Viewport};

/// The id of the agent's model selector config option (the ACP `model`
/// category).
pub const MODEL_OPTION_ID: &str = "model";
/// The id of the agent's reasoning-level selector config option (the ACP
/// `thought_level` category).
pub const REASONING_OPTION_ID: &str = "thought_level";
/// The reasoning-level value that means "no extended reasoning" (agents that
/// offer the selector advertise it; the status bar hides it).
pub const REASONING_OFF: &str = "off";

/// What a slash command maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Status,
    Quit,
    New,
    Resume(Option<String>),
    /// `/forget <id>` — drop a session from the log (and ask the agent to
    /// delete it, best-effort).
    Forget(Option<String>),
    /// `/forget all` — drop every session recorded for the current workspace.
    ForgetAll,
    /// `/model [name]` — pick the session's model (no arg: open the
    /// selector overlay).
    Model(Option<String>),
    /// `/reason [level]` — pick the reasoning level (no arg: open the
    /// selector overlay).
    Reasoning(Option<String>),
    /// An unknown command (kept for error reporting).
    Unknown(String),
}

/// What the TUI should do after a slash command decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAction {
    /// No side effect needed (the app already opened the help popup or
    /// printed status).
    None,
    /// Quit the TUI.
    Quit,
    /// Start a fresh session.
    NewSession,
    /// Load an existing session (`None` = the caller asks for an id).
    ResumeSession(Option<String>),
    /// Forget a session: remove it from the log and ask the agent to delete
    /// it (best-effort). `None` = the caller shows the usage hint.
    ForgetSession(Option<String>),
    /// Forget every session recorded for the current workspace.
    ForgetAllSessions,
    /// Set the model config option directly (the argument was validated
    /// against the advertised options). The caller applies it via
    /// `session/set_config_option` and chains into the reasoning selector.
    SelectModel(String),
    /// Set the reasoning-level config option directly (the argument was
    /// validated against the advertised options).
    SelectReasoning(String),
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
        "forget" if arg.eq_ignore_ascii_case("all") => SlashCommand::ForgetAll,
        "forget" => SlashCommand::Forget(if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        }),
        "model" => SlashCommand::Model(if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        }),
        "reason" | "reasoning" => SlashCommand::Reasoning(if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        }),
        other => SlashCommand::Unknown(other.to_string()),
    };
    Some(command)
}

/// An MCP prompt being presented to the user (`user_prompt` /
/// `multiple_choice`): a modal overlay with its own input buffer and choice
/// cursor. The TUI resolves the prompt through the [`PromptHub`] once the
/// user answers or cancels.
#[derive(Debug, Clone)]
pub struct PromptOverlay {
    /// The prompt id (the hub key used to answer / cancel).
    pub id: u64,
    /// What the agent is asking.
    pub request: PromptRequest,
    /// The freeform answer buffer.
    pub input: InputArea,
    /// The highlighted option. For [`ToolName::MultipleChoice`] with
    /// `allow_freeform`, index `options.len()` is the "✏️ Other…" entry.
    pub cursor: usize,
    /// Whether the user flipped to freeform text input.
    pub freeform_active: bool,
}

impl PromptOverlay {
    /// The number of selectable rows: the options plus the "Other…" entry
    /// when freeform is allowed.
    pub fn choice_count(&self) -> usize {
        self.request.options.len() + usize::from(self.request.allow_freeform)
    }

    /// Whether the freeform buffer accepts typing right now (always for
    /// `user_prompt`; for choices, only while freeform is active).
    pub fn accepts_text(&self) -> bool {
        matches!(self.request.tool, ToolName::UserPrompt) || self.freeform_active
    }

    /// Moves the choice cursor up (wrapping). No-op while typing text.
    pub fn move_up(&mut self) {
        if self.freeform_active || self.request.options.is_empty() {
            return;
        }
        let count = self.choice_count();
        self.cursor = (self.cursor + count - 1) % count;
    }

    /// Moves the choice cursor down (wrapping). No-op while typing text.
    pub fn move_down(&mut self) {
        if self.freeform_active || self.request.options.is_empty() {
            return;
        }
        self.cursor = (self.cursor + 1) % self.choice_count();
    }

    /// Highlights the 1-based digit's option. No-op while typing text or for
    /// digits past the option list.
    pub fn select_digit(&mut self, digit: u8) {
        if self.freeform_active {
            return;
        }
        let index = usize::from(digit) - 1;
        if index < self.request.options.len() {
            self.cursor = index;
        }
    }

    /// Enter: submits the answer, or (on the "Other…" entry) flips to
    /// freeform input and returns `None`. Empty freeform input submits
    /// nothing.
    pub fn submit(&mut self) -> Option<PromptAnswer> {
        match self.request.tool {
            ToolName::UserPrompt => {
                let owned = self.input.text();
                let text = owned.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(PromptAnswer::Text(text.to_string()))
                }
            }
            ToolName::MultipleChoice => {
                if self.freeform_active {
                    let owned = self.input.text();
                    let text = owned.trim();
                    if text.is_empty() {
                        None
                    } else {
                        Some(PromptAnswer::Text(text.to_string()))
                    }
                } else if self.request.allow_freeform && self.cursor == self.request.options.len() {
                    self.freeform_active = true;
                    self.input.clear();
                    None
                } else {
                    Some(PromptAnswer::Choice(self.cursor))
                }
            }
        }
    }
}

/// The open model / reasoning-level selector (`/model`, `/reason`): one
/// advertised `select`-type config option being chosen from its values. The
/// TUI applies the confirmed value via `session/set_config_option`.
#[derive(Debug, Clone)]
pub struct ConfigSelector {
    /// The config option being edited.
    pub option: ConfigOption,
    /// The highlighted value index (starts on the current value).
    pub cursor: usize,
}

impl ConfigSelector {
    /// Opens a selector for `option` (the cursor starts on the current
    /// value).
    pub fn open(option: ConfigOption) -> Self {
        let cursor = option
            .options
            .iter()
            .position(|o| o.value == option.current_value)
            .unwrap_or(0);
        Self { option, cursor }
    }

    /// Moves the cursor up (wrapping).
    pub fn move_up(&mut self) {
        if self.option.options.is_empty() {
            return;
        }
        let count = self.option.options.len();
        self.cursor = (self.cursor + count - 1) % count;
    }

    /// Moves the cursor down (wrapping).
    pub fn move_down(&mut self) {
        if self.option.options.is_empty() {
            return;
        }
        self.cursor = (self.cursor + 1) % self.option.options.len();
    }

    /// Highlights the 1-based digit's value. No-op for digits past the
    /// option list.
    pub fn select_digit(&mut self, digit: u8) {
        let index = usize::from(digit) - 1;
        if index < self.option.options.len() {
            self.cursor = index;
        }
    }

    /// The highlighted value (when the option has any).
    pub fn selected(&self) -> Option<&ConfigSelectOption> {
        self.option.options.get(self.cursor)
    }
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
    /// Cumulative session cost from the latest `usage_update`, if the agent
    /// reported one.
    pub cost: Option<UsageCost>,
    /// Whether to echo thought chunks.
    pub echo_thoughts: bool,
    /// Whether thinking blocks start collapsed when created (per-block toggles flip individual blocks; the global toggle flips all of them).
    pub thoughts_collapsed: bool,
    /// Whether the viewport shows the agent's raw Markdown instead of the
    /// rendered form (`Ctrl+G` toggles; the status bar shows `[raw]`).
    /// Session-only (not persisted).
    pub raw_markdown: bool,
    /// Whether the welcome screen (snail art + name, pinned to the top-left
    /// of the viewport) is showing: up for a fresh conversation, dismissed by
    /// the first prompt, and back after `/new`.
    pub welcome: bool,
    /// Whether the agent advertises the mid-turn steering extension (set from
    /// the `initialize` result's `_meta.steering`). Ctrl+Enter / Ctrl+S steer
    /// only when this is true; otherwise Ctrl+Enter falls back to the queue.
    pub steering_supported: bool,
    /// The agent's current working plan (the latest `plan` notification's
    /// full-replacement entry list), shown in the docked plan panel. `None`
    /// until the agent publishes a plan; cleared by `reset_conversation`.
    pub plan: Option<Vec<PlanEntry>>,
    /// Whether plan mode is on: set when a `/plan ...` prompt is submitted
    /// (mirroring the client-side tool sandbox), cleared by `/exit-plan`
    /// (bare or prefixed with a prompt). Unlike the input-buffer prefix, this persists after the
    /// buffer is cleared, so the `[plan]` indicator and the blue input border
    /// stay on for the whole plan-mode session.
    pub plan_mode: bool,
    /// Whether the docked plan panel is minimized: the panel collapses into
    /// a one-column tab on the right edge (restored by clicking the tab or
    /// pressing Ctrl+T). Cleared by `reset_conversation`.
    pub plan_minimized: bool,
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
    /// Messages submitted while a turn was in flight, sent automatically
    /// (FIFO) when the current turn ends. See
    /// `docs/proposals/steering-and-queue.md`.
    queue: VecDeque<String>,
    /// Whether the turn that just ended completed with a stop reason that
    /// allows auto-delivering the next queued message (anything except
    /// `cancelled`; errors and cancels clear it).
    turn_completed: bool,
    /// Status for the status bar (e.g. "ready").
    pub status: String,
    /// The latest git summary for the status bar (refreshed in the
    /// background by the TUI; `None` until the first refresh or when the
    /// workspace is not a repository).
    pub git: Option<super::git::GitSummary>,
    /// The last stopReason from a turn.
    pub last_stop_reason: Option<String>,
    /// The rendered viewport width (set by the renderer each frame; used to
    /// compute display lines when pushing content).
    display_width: usize,
    /// The kind of line currently open for appending streamed chunks. Sealed
    /// at the start of every turn so chunks never merge into a stale line.
    stream_open: Option<StreamKind>,
    /// Start time of the currently open thought block (None when no thought is open).
    thought_started_at: Option<Instant>,
    /// True while a `session/load` replay is being rendered. Replayed thought
    /// blocks carry no duration: the replay has no timing information, so the
    /// live counter and the stamped duration are both suppressed.
    replaying: bool,
    /// The MCP prompt currently being presented (the agent called
    /// `user_prompt` / `multiple_choice`). Set by the TUI from the prompt
    /// hub; the overlay owns the keyboard while it is `Some`.
    pub prompt: Option<PromptOverlay>,
    /// The session's advertised config options (the agent's `configOptions`
    /// from `session/new` / `session/load` / `session/set_config_option`):
    /// the model and reasoning-level selectors.
    pub config_options: Vec<ConfigOption>,
    /// The open model / reasoning selector (`/model`, `/reason`). The
    /// selector owns the keyboard while it is `Some`.
    pub config_selector: Option<ConfigSelector>,
    /// Whether the `/help` popup is showing. The popup owns the keyboard
    /// while it is `true`.
    pub help_open: bool,
    /// The help popup's scroll offset (clamped to the content at render
    /// time; arrow keys adjust it when the content is taller than the
    /// terminal).
    pub help_scroll: usize,
}

impl App {
    pub fn new(
        workspace: PathBuf,
        echo_thoughts: bool,
        thoughts_collapsed: bool,
        timeline_limit: usize,
    ) -> Self {
        Self {
            workspace,
            agent_name: "(unknown)".to_string(),
            agent_version: "?".to_string(),
            protocol_version: 1,
            session_id: None,
            usage: None,
            cost: None,
            echo_thoughts,
            thoughts_collapsed,
            raw_markdown: false,
            steering_supported: false,
            plan: None,
            plan_mode: false,
            plan_minimized: false,
            welcome: true,
            viewport: Viewport::new(500),
            timeline: Timeline::new(timeline_limit),
            input: InputArea::new(),
            error: None,
            turning: false,
            queue: VecDeque::new(),
            turn_completed: false,
            status: "ready".to_string(),
            git: None,
            last_stop_reason: None,
            display_width: 80,
            stream_open: None,
            thought_started_at: None,
            replaying: false,
            prompt: None,
            config_options: Vec::new(),
            config_selector: None,
            help_open: false,
            help_scroll: 0,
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

    /// Set the mid-turn steering capability (from `initialize`'s
    /// `_meta.steering.supported`).
    pub fn set_steering_supported(&mut self, supported: bool) {
        self.steering_supported = supported;
    }

    /// Presents an MCP prompt as a modal overlay (called by the TUI when the
    /// prompt hub gains a pending prompt).
    pub fn present_prompt(&mut self, id: u64, request: PromptRequest) {
        self.prompt = Some(PromptOverlay {
            id,
            request,
            input: InputArea::new(),
            cursor: 0,
            freeform_active: false,
        });
    }

    /// Set the session id (after `session/new`).
    pub fn set_session(&mut self, session_id: &str) {
        self.session_id = Some(session_id.to_string());
    }

    /// Replaces the advertised config options (from a session response:
    /// `session/new`, `session/load` or `session/set_config_option`).
    pub fn set_config_options(&mut self, options: Vec<ConfigOption>) {
        self.config_options = options;
    }

    /// The advertised config option with the given id, when present.
    pub fn config_option(&self, id: &str) -> Option<&ConfigOption> {
        ConfigOption::find(&self.config_options, id)
    }

    /// Opens the selector overlay for a config option (the cursor starts on
    /// the current value).
    pub fn open_config_selector(&mut self, option: ConfigOption) {
        self.config_selector = Some(ConfigSelector::open(option));
    }

    /// Closes the selector overlay (a cancel: nothing is applied).
    pub fn close_config_selector(&mut self) {
        self.config_selector = None;
    }

    /// `/help`: opens the help popup (the scroll resets to the top).
    pub fn open_help(&mut self) {
        self.help_open = true;
        self.help_scroll = 0;
    }

    /// Closes the help popup.
    pub fn close_help(&mut self) {
        self.help_open = false;
    }

    /// Clears the viewport, timeline and banners for a fresh session.
    pub fn reset_conversation(&mut self) {
        let limit = self.timeline.limit();
        self.viewport = Viewport::new(500);
        // The fresh viewport defaults to rendered Markdown; re-apply the
        // session's raw/rendered choice.
        self.viewport.set_markdown(!self.raw_markdown);
        self.timeline = Timeline::new(limit);
        self.usage = None;
        self.cost = None;
        self.plan = None;
        self.plan_minimized = false;
        self.error = None;
        self.last_stop_reason = None;
        self.turning = false;
        self.queue.clear();
        self.turn_completed = false;
        self.status = "ready".to_string();
        self.stream_open = None;
        self.thought_started_at = None;
        self.replaying = false;
        self.welcome = true;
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
            cost: self.cost.clone(),
        }
    }

    /// Records the user's message in the viewport (user face). The first
    /// user message dismisses the welcome screen.
    pub fn note_user_message(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.welcome = false;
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

    /// Whether plan mode is active: the mode flag is on (a `/plan ...`
    /// prompt has been submitted and the sandbox is engaged), or the input
    /// buffer itself starts (after any whitespace) with `/plan` (the live
    /// typing preview). Drives the `[plan]` indicator, the cyan input border
    /// and the tool sandbox for the submitted prompt.
    pub fn plan_active(&self) -> bool {
        self.plan_mode || Self::is_plan_prompt(&self.input.text())
    }

    /// The agent's working-plan progress as `(completed, total)`, when a
    /// plan is active.
    pub fn plan_progress(&self) -> Option<(usize, usize)> {
        let entries = self.plan.as_ref()?;
        let done = entries
            .iter()
            .filter(|e| e.status.eq_ignore_ascii_case("completed"))
            .count();
        Some((done, entries.len()))
    }

    /// Whether a prompt text is a plan prompt (starts with `/plan`). Shared
    /// by the buffer-driven indicator and the submit-time sandbox switch
    /// (the buffer is already cleared by then).
    pub fn is_plan_prompt(text: &str) -> bool {
        text.trim_start().starts_with("/plan")
    }

    /// Ctrl+T: minimizes the docked plan panel (collapsing it into the
    /// right-edge tab) or restores it.
    pub fn toggle_plan_panel(&mut self) {
        self.plan_minimized = !self.plan_minimized;
    }

    /// Ctrl+P: cycles the plan prefix on the input buffer —
    /// none → `/plan ` → `/exit-plan ` → none. Existing text is preserved
    /// (the `/plan` prefix is swapped for `/exit-plan`); the cursor lands at
    /// the end of the buffer either way. While plan mode is on (the mode flag
    /// set, buffer empty), the first press seeds the `/exit-plan ` prefix so
    /// one Enter leaves plan mode.
    pub fn toggle_plan_prefix(&mut self) {
        let text = self.input.text();
        let trimmed = text.trim_start();
        let replacement = if let Some(stripped) = trimmed.strip_prefix("/exit-plan") {
            // Third press: drop the prefix entirely.
            stripped.trim_start().to_string()
        } else if let Some(stripped) = trimmed.strip_prefix("/plan") {
            // In plan: swap the prefix for `/exit-plan`.
            format!("/exit-plan {}", stripped.trim_start())
        } else if trimmed.is_empty() && self.plan_mode {
            // Plan mode is on but the buffer is empty: seed the exit prefix.
            "/exit-plan ".to_string()
        } else {
            // Not in plan: add the prefix.
            format!("/plan {trimmed}")
        };
        self.input.set_text(&replacement);
    }

    /// The action for a slash command (after printing help/status into the
    /// viewport, which the caller is responsible for).
    pub fn slash_action(&mut self, command: &SlashCommand) -> SlashAction {
        match command {
            SlashCommand::Help => {
                self.open_help();
                SlashAction::None
            }
            SlashCommand::Status => {
                let mut usage = self
                    .usage
                    .map(|(u, s)| format!("{u}/{s} tokens"))
                    .unwrap_or_else(|| "n/a".to_string());
                if let Some(cost) = &self.cost {
                    usage.push_str(" | ");
                    usage.push_str(&super::header::format_cost(cost));
                }
                if let Some(model) = self
                    .config_option(MODEL_OPTION_ID)
                    .filter(|o| !o.current_value.is_empty())
                {
                    usage.push_str(&format!(" | model {}", model.current_value));
                    if let Some(level) = self
                        .config_option(REASONING_OPTION_ID)
                        .filter(|o| !o.current_value.is_empty() && o.current_value != REASONING_OFF)
                    {
                        usage.push_str(&format!(" | reasoning {}", level.current_value));
                    }
                }
                let session = self.session_id.as_deref().unwrap_or("(none)");
                self.push_line(Line::System {
                    // Full session id (not truncated) so it can be copied for
                    // `/resume`.
                    text: format!(
                        "status: session {session} | workspace {} | {usage}",
                        self.workspace.display()
                    ),
                    error: false,
                });
                SlashAction::None
            }
            SlashCommand::Quit => SlashAction::Quit,
            SlashCommand::New => SlashAction::NewSession,
            SlashCommand::Resume(id) => SlashAction::ResumeSession(id.clone()),
            SlashCommand::Forget(id) => SlashAction::ForgetSession(id.clone()),
            SlashCommand::ForgetAll => SlashAction::ForgetAllSessions,
            SlashCommand::Model(name) => self.model_action(name.as_deref()),
            SlashCommand::Reasoning(level) => self.reasoning_action(level.as_deref()),
            SlashCommand::Unknown(name) => {
                self.push_line(Line::System {
                    text: format!("unknown command /{name} - try /help"),
                    error: true,
                });
                SlashAction::None
            }
        }
    }

    /// `/model [name]`: without a name, opens the selector overlay; with
    /// one, validates it against the advertised model options and returns
    /// the direct-set action. Reports (and does nothing) when the agent
    /// advertises no model selector.
    fn model_action(&mut self, name: Option<&str>) -> SlashAction {
        let Some(option) = self.config_option(MODEL_OPTION_ID) else {
            self.push_line(Line::System {
                text: "the agent offers no model selection".to_string(),
                error: true,
            });
            return SlashAction::None;
        };
        match name {
            Some(name) if option.options.iter().any(|o| o.value == name) => {
                SlashAction::SelectModel(name.to_string())
            }
            Some(name) => {
                let valid: Vec<&str> = option.options.iter().map(|o| o.value.as_str()).collect();
                self.push_line(Line::System {
                    text: format!("unknown model '{name}' - available: {}", valid.join(", ")),
                    error: true,
                });
                SlashAction::None
            }
            None => {
                self.open_config_selector(option.clone());
                SlashAction::None
            }
        }
    }

    /// `/reason [level]`: the reasoning-level twin of [`model_action`]
    /// (the agent advertises the selector only when reasoning levels are
    /// configured).
    fn reasoning_action(&mut self, level: Option<&str>) -> SlashAction {
        let Some(option) = self.config_option(REASONING_OPTION_ID) else {
            self.push_line(Line::System {
                text: "the agent offers no reasoning-level selection".to_string(),
                error: true,
            });
            return SlashAction::None;
        };
        match level {
            Some(level) if option.options.iter().any(|o| o.value == level) => {
                SlashAction::SelectReasoning(level.to_string())
            }
            Some(level) => {
                let valid: Vec<&str> = option.options.iter().map(|o| o.value.as_str()).collect();
                self.push_line(Line::System {
                    text: format!(
                        "unknown reasoning level '{level}' - available: {}",
                        valid.join(", ")
                    ),
                    error: true,
                });
                SlashAction::None
            }
            None => {
                self.open_config_selector(option.clone());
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
                if self.echo_thoughts {
                    self.append_stream_chunk(StreamKind::Thought, text);
                }
            }
            PromptEvent::ToolCall {
                tool_call_id,
                name,
                title,
                kind,
                status,
                terminal_id,
                content,
                raw,
            } => {
                // Keep the timeline in sync (it drives the pinned terminal
                // pane), and render the call inline in the viewport.
                self.timeline.upsert_call(
                    tool_call_id,
                    name.as_deref().unwrap_or(""),
                    title.as_deref().unwrap_or(""),
                    status,
                    terminal_id.clone(),
                );
                self.push_line(Line::ToolCall {
                    id: tool_call_id.clone(),
                    kind: kind.as_deref().unwrap_or("other").to_string(),
                    name: name.as_deref().unwrap_or("").to_string(),
                    title: title.as_deref().unwrap_or("").to_string(),
                    status: status.clone(),
                    params: format_params(raw),
                    content: content.clone(),
                    collapsed: true,
                });
                // A tool call interrupts any open streamed line.
                self.stream_open = None;
            }
            PromptEvent::ToolCallUpdate {
                tool_call_id,
                title,
                status,
                content,
                ..
            } => {
                self.timeline
                    .apply_update(tool_call_id, title.as_deref(), status);
                if !self.viewport.update_tool_call(
                    tool_call_id,
                    title.as_deref(),
                    status,
                    None, // updates never carry new params
                    content.clone(),
                    self.display_width,
                ) {
                    // Unknown id: surface the update as a new inline line so
                    // it is not lost.
                    self.push_line(Line::ToolCall {
                        id: tool_call_id.clone(),
                        kind: "other".to_string(),
                        name: String::new(),
                        title: title.as_deref().unwrap_or("").to_string(),
                        status: status.clone(),
                        params: None,
                        content: content.clone().unwrap_or_default(),
                        collapsed: true,
                    });
                    self.stream_open = None;
                }
            }
            PromptEvent::UsageUpdate {
                used, size, cost, ..
            } => {
                if let (Some(u), Some(s)) = (used.as_ref(), size.as_ref()) {
                    self.usage = Some((*u, *s));
                } else if let Some(u) = used.as_ref() {
                    self.usage = Some((*u, self.usage.map(|(_, s)| s).unwrap_or(0)));
                }
                if let Some(c) = cost {
                    self.cost = Some(c.clone());
                }
            }
            PromptEvent::StopReason { stop_reason } => {
                self.seal_open_thought();
                self.turning = false;
                self.turn_completed = stop_reason != "cancelled";
                self.last_stop_reason = Some(stop_reason.clone());
                self.status = if stop_reason == "end_turn" {
                    "ready".to_string()
                } else {
                    format!("turn {stop_reason}")
                };
            }
            PromptEvent::Error { message } => {
                self.seal_open_thought();
                self.turning = false;
                self.turn_completed = false;
                self.status = "error".to_string();
                self.error = Some(message.clone());
            }
            PromptEvent::Plan { entries, .. } => {
                // The plan notification is a full replacement list: the newest
                // one wins. An empty (malformed) payload is ignored so a bad
                // update cannot blank a good plan.
                if !entries.is_empty() {
                    self.plan = Some(entries.clone());
                }
            }
            PromptEvent::Raw { .. } | PromptEvent::CompactionUpdate { .. } => {}
        }
    }

    /// Applies a replayed history event (`session/load`) to the app state.
    /// Identical to [`handle_event`] except user-message chunks are shown:
    /// the replay is the only source of past user messages (a live turn's
    /// mirror is suppressed there because the submit already echoed it).
    pub fn handle_replay_event(&mut self, event: &PromptEvent) {
        match event {
            PromptEvent::UserMessageChunk { text } => self.note_user_message(text),
            other => self.handle_event(other),
        }
    }

    /// Marks the start of a `session/load` replay. Thought blocks rendered
    /// while replaying get no duration (live counter or stamped) — the replay
    /// carries no timing information. Wrap the replay loop with this and
    /// [`end_replay`](Self::end_replay).
    pub fn begin_replay(&mut self) {
        self.replaying = true;
    }

    /// Marks the end of a replay; live thought timing resumes with the next
    /// turn's first thought chunk.
    pub fn end_replay(&mut self) {
        self.replaying = false;
    }

    /// Toggles every thought block between collapsed and expanded (the `Tab` key).
    pub fn toggle_thoughts(&mut self) {
        self.thoughts_collapsed = !self.thoughts_collapsed;
        self.viewport
            .set_all_thoughts_collapsed(self.thoughts_collapsed, self.display_width);
    }

    /// Toggles one collapsible block (thought or tool call) — clicking its
    /// chevron.
    pub fn toggle_collapsible(&mut self, index: usize) {
        self.viewport.toggle_collapsed_at(index, self.display_width);
    }

    /// The live elapsed milliseconds of the currently open thought block.
    pub fn current_thought_elapsed_ms(&self) -> Option<u64> {
        self.thought_started_at
            .map(|t| t.elapsed().as_millis() as u64)
    }

    /// Ctrl+G: toggles between rendered Markdown and the raw agent text for
    /// the whole viewport (session-only; the status bar shows `[raw]` while
    /// raw mode is on). Row counts change with the toggle, so the reading
    /// position is clamped to the new row count.
    pub fn toggle_raw_markdown(&mut self) {
        self.raw_markdown = !self.raw_markdown;
        self.viewport.set_markdown(!self.raw_markdown);
        self.viewport.clamp_scroll(self.display_width);
    }

    /// Toggles thought echoing at the config level.
    pub fn set_echo_thoughts(&mut self, echo: bool) {
        self.echo_thoughts = echo;
        if !echo {
            self.seal_open_thought();
        }
    }

    /// Clears the turn state (used when a new turn starts or is cancelled).
    pub fn begin_turn(&mut self) {
        self.seal_open_thought();
        self.turning = true;
        self.turn_completed = false;
        self.stream_open = None;
        self.status = "working...".to_string();
        self.error = None;
    }

    /// Queues a message submitted while a turn was in flight. Returns the
    /// new queue length (1 for the first queued message, so the caller can
    /// explain the behavior once).
    pub fn queue_message(&mut self, text: String) -> usize {
        self.queue.push_back(text);
        self.queue.len()
    }

    /// The number of queued messages (rendered as `[queued N]` in the status
    /// bar).
    pub fn queued_len(&self) -> usize {
        self.queue.len()
    }

    /// The queued messages in delivery order (the pending dock renders them
    /// faded above the input until the turn ends and they are delivered).
    pub fn queued_messages(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        self.queue.iter().map(String::as_str)
    }

    /// Clears the queue, returning how many messages were dropped.
    pub fn clear_queue(&mut self) -> usize {
        let cleared = self.queue.len();
        self.queue.clear();
        cleared
    }

    /// Pops the next queued message for automatic delivery — but only when
    /// the turn that just ended completed with a stop reason that allows it
    /// (not `cancelled`, not an error). Returns `None` otherwise (the queue
    /// is kept; the user can send manually or clear it with Ctrl+Q).
    pub fn take_queued_after_turn(&mut self) -> Option<String> {
        if self.turn_completed {
            self.queue.pop_front()
        } else {
            None
        }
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
        // The line of the previous kind (if any) is finished: stamp the
        // duration onto any open thought block.
        self.seal_open_thought();
        if text.trim().is_empty() {
            return;
        }
        let line = match kind {
            StreamKind::Assistant => Line::Assistant {
                text: text.to_string(),
            },
            StreamKind::Thought => Line::Thought {
                text: text.to_string(),
                collapsed: self.thoughts_collapsed,
                duration_ms: None,
            },
        };
        self.viewport.push(line, self.display_width);
        if kind == StreamKind::Thought && !self.replaying {
            self.thought_started_at = Some(Instant::now());
        }
        self.stream_open = Some(kind);
    }

    /// Stamps the duration of the currently open thought block (if any).
    fn seal_open_thought(&mut self) {
        let Some(start) = self.thought_started_at.take() else {
            return;
        };
        let ms = start.elapsed().as_millis() as u64;
        self.viewport.seal_last_thought(ms);
    }

    /// Records a cancelled turn.
    pub fn note_cancelled(&mut self) {
        self.turning = false;
        self.turn_completed = false;
        self.status = "cancelled".to_string();
        self.push_line(Line::System {
            text: "turn cancelled".to_string(),
            error: false,
        });
    }

    /// Records a turn that failed (e.g. transport/prompt error).
    pub fn note_turn_error(&mut self, message: &str) {
        self.seal_open_thought();
        self.turning = false;
        self.turn_completed = false;
        self.status = "error".to_string();
        self.error = Some(message.to_string());
    }

    /// Push a viewport line (keeping reading position). Any open thought
    /// block is sealed before the new line is pushed.
    pub fn push_line(&mut self, line: Line) {
        self.seal_open_thought();
        self.viewport.push(line, self.display_width);
    }
}

/// Formats a tool call's `rawInput` (the parameters sent to the tool) as
/// `key: value` lines, one per top-level parameter. Returns `None` when there
/// is no usable input, so the expanded detail just omits the section.
fn format_params(raw: &Value) -> Option<String> {
    let params = raw.get("rawInput")?.as_object()?;
    if params.is_empty() {
        return None;
    }
    let lines = params
        .iter()
        .map(|(key, value)| format!("{key}: {}", format_param_value(value)));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// One parameter value as display text: strings are shown bare, anything
/// else (numbers, bools, nested objects/arrays) as JSON.
fn format_param_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::ToolContent;

    fn app() -> App {
        App::new(PathBuf::from("/ws"), true, true, 20)
    }

    fn choice_prompt() -> PromptRequest {
        PromptRequest {
            tool: ToolName::MultipleChoice,
            prompt: "Pick one".to_string(),
            options: vec!["red".to_string(), "green".to_string(), "blue".to_string()],
            allow_freeform: true,
        }
    }

    fn user_prompt() -> PromptRequest {
        PromptRequest {
            tool: ToolName::UserPrompt,
            prompt: "Continue?".to_string(),
            options: Vec::new(),
            allow_freeform: false,
        }
    }

    #[test]
    fn present_prompt_installs_the_overlay() {
        let mut app = app();
        app.present_prompt(7, choice_prompt());
        let overlay = app.prompt.as_ref().unwrap();
        assert_eq!(overlay.id, 7);
        assert_eq!(overlay.cursor, 0);
        assert!(!overlay.freeform_active);
        assert!(overlay.input.is_empty());
    }

    #[test]
    fn choice_cursor_wraps_over_options_and_other() {
        let mut app = app();
        app.present_prompt(1, choice_prompt());
        // 3 options + "Other…" = 4 rows; up from 0 wraps to the last.
        let overlay = app.prompt.as_mut().unwrap();
        assert_eq!(overlay.choice_count(), 4);
        overlay.move_up();
        assert_eq!(overlay.cursor, 3);
        overlay.move_down();
        assert_eq!(overlay.cursor, 0);
        overlay.move_down();
        assert_eq!(overlay.cursor, 1);
    }

    #[test]
    fn choice_cursor_without_freeform_stops_at_the_options() {
        let mut request = choice_prompt();
        request.allow_freeform = false;
        let mut app = app();
        app.present_prompt(1, request);
        app.prompt.as_mut().unwrap().move_up();
        assert_eq!(app.prompt.as_ref().unwrap().cursor, 2);
    }

    #[test]
    fn select_digit_highlights_the_option() {
        let mut app = app();
        app.present_prompt(1, choice_prompt());
        app.prompt.as_mut().unwrap().select_digit(2);
        assert_eq!(app.prompt.as_ref().unwrap().cursor, 1);
        // Digits past the option list are ignored.
        app.prompt.as_mut().unwrap().select_digit(9);
        assert_eq!(app.prompt.as_ref().unwrap().cursor, 1);
    }

    #[test]
    fn choice_submit_selects_or_flips_to_freeform() {
        let mut first = app();
        first.present_prompt(1, choice_prompt());
        // Enter on an option submits it.
        first.prompt.as_mut().unwrap().select_digit(2);
        assert_eq!(
            first.prompt.as_mut().unwrap().submit(),
            Some(PromptAnswer::Choice(1))
        );

        // Enter on "Other…" flips to freeform input without submitting.
        let mut app = app();
        app.present_prompt(1, choice_prompt());
        app.prompt.as_mut().unwrap().move_up(); // wrap to the "Other…" row
        assert_eq!(app.prompt.as_mut().unwrap().submit(), None);
        assert!(app.prompt.as_ref().unwrap().freeform_active);
        assert!(app.prompt.as_ref().unwrap().accepts_text());

        // Empty freeform input submits nothing; text submits as freeform.
        assert_eq!(app.prompt.as_mut().unwrap().submit(), None);
        app.prompt.as_mut().unwrap().input.insert_str("purple");
        assert_eq!(
            app.prompt.as_mut().unwrap().submit(),
            Some(PromptAnswer::Text("purple".to_string()))
        );
    }

    #[test]
    fn freeform_mode_disables_choice_navigation() {
        let mut app = app();
        app.present_prompt(1, choice_prompt());
        app.prompt.as_mut().unwrap().move_up();
        app.prompt.as_mut().unwrap().freeform_active = true;
        app.prompt.as_mut().unwrap().move_down();
        assert_eq!(app.prompt.as_ref().unwrap().cursor, 3);
        assert!(app.prompt.as_ref().unwrap().accepts_text());
    }

    #[test]
    fn user_prompt_accepts_text_and_submits_it() {
        let mut app = app();
        app.present_prompt(2, user_prompt());
        assert!(app.prompt.as_ref().unwrap().accepts_text());
        assert_eq!(app.prompt.as_mut().unwrap().submit(), None);
        app.prompt.as_mut().unwrap().input.insert_str("  yes  ");
        assert_eq!(
            app.prompt.as_mut().unwrap().submit(),
            Some(PromptAnswer::Text("yes".to_string()))
        );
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
        assert_eq!(parse_slash("/forget"), Some(SlashCommand::Forget(None)));
        assert_eq!(
            parse_slash("/forget abc-123"),
            Some(SlashCommand::Forget(Some("abc-123".to_string())))
        );
        assert_eq!(parse_slash("/forget all"), Some(SlashCommand::ForgetAll));
        assert_eq!(parse_slash("/forget ALL"), Some(SlashCommand::ForgetAll));
        // `all` is a keyword, not a prefix: an id starting with "all" still
        // resolves as an ordinary id.
        assert_eq!(
            parse_slash("/forget allison"),
            Some(SlashCommand::Forget(Some("allison".to_string())))
        );
        assert_eq!(
            parse_slash("/bogus"),
            Some(SlashCommand::Unknown("bogus".to_string()))
        );
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash(" /help "), Some(SlashCommand::Help));
    }

    #[test]
    fn queued_messages_send_in_order_after_a_completed_turn() {
        let mut app = app();
        app.begin_turn();
        assert_eq!(app.queue_message("first".into()), 1);
        assert_eq!(app.queue_message("second".into()), 2);
        assert_eq!(app.queued_len(), 2);
        // A normally completed turn delivers the queue FIFO.
        app.handle_event(&PromptEvent::StopReason {
            stop_reason: "end_turn".into(),
        });
        assert_eq!(app.take_queued_after_turn(), Some("first".into()));
        assert_eq!(app.take_queued_after_turn(), Some("second".into()));
        assert_eq!(app.take_queued_after_turn(), None);
    }

    #[test]
    fn queued_messages_iterate_in_delivery_order() {
        let mut app = app();
        app.begin_turn();
        app.queue_message("first".into());
        app.queue_message("second".into());
        // The pending dock renders them in delivery order.
        let queued: Vec<&str> = app.queued_messages().collect();
        assert_eq!(queued, vec!["first", "second"]);
        app.clear_queue();
        assert_eq!(app.queued_messages().count(), 0);
    }

    #[test]
    fn cancelled_turn_keeps_the_queue_without_auto_sending() {
        let mut app = app();
        app.begin_turn();
        app.queue_message("later".into());
        // A `cancelled` stop reason (or a user cancel) does not auto-deliver.
        app.handle_event(&PromptEvent::StopReason {
            stop_reason: "cancelled".into(),
        });
        assert_eq!(app.take_queued_after_turn(), None);
        app.begin_turn();
        app.note_cancelled();
        assert_eq!(app.take_queued_after_turn(), None);
        assert_eq!(app.queued_len(), 1);
        // Ctrl+Q clears it and reports how many were dropped.
        assert_eq!(app.clear_queue(), 1);
        assert_eq!(app.clear_queue(), 0);
    }

    #[test]
    fn errored_turn_keeps_the_queue_and_reset_clears_it() {
        let mut app = app();
        app.begin_turn();
        app.queue_message("kept".into());
        app.handle_event(&PromptEvent::Error {
            message: "boom".into(),
        });
        assert_eq!(app.take_queued_after_turn(), None);
        assert_eq!(app.queued_len(), 1);
        // /new, /resume and friends drop the queue (it belonged to the old
        // session).
        app.reset_conversation();
        assert_eq!(app.queued_len(), 0);
    }

    #[test]
    fn plan_buffer_is_not_a_slash_command() {
        // `/plan ...` must reach the agent as an ordinary prompt: parse_slash
        // has no Plan command, and handle_submit bypasses the parser for
        // anything `is_plan_prompt` accepts (plus `/exit-plan ...`).
        assert!(App::is_plan_prompt("/plan design a thing"));
        assert!(!App::is_plan_prompt("/exit-plan fix the bug"));
        assert!(matches!(
            parse_slash("/plan design a thing"),
            Some(SlashCommand::Unknown(_))
        ));
    }

    #[test]
    fn plan_active_follows_the_input_buffer() {
        let mut app = app();
        assert!(!app.plan_active());
        app.input.insert_str("/plan design a thing");
        assert!(app.plan_active());
        // Leading whitespace still counts.
        let mut padded = App::new(PathBuf::from("/ws"), true, true, 20);
        padded.input.insert_str("   /plan");
        assert!(padded.plan_active());
        // A mid-buffer mention does not.
        let mut mid = App::new(PathBuf::from("/ws"), true, true, 20);
        mid.input.insert_str("ask /plan about it");
        assert!(!mid.plan_active());
    }

    #[test]
    fn plan_mode_flag_persists_after_the_buffer_clears() {
        let mut app = app();
        // A submitted `/plan ...` prompt sets the mode flag (the TUI mirrors
        // the sandbox switch); the indicator stays on once the buffer clears.
        app.plan_mode = true;
        app.input.insert_str("/plan design a thing");
        app.input.clear();
        assert!(app.plan_active());
        // The bare `/exit-plan` clears it.
        app.plan_mode = false;
        assert!(!app.plan_active());
    }

    #[test]
    fn toggle_plan_prefix_seeds_exit_when_mode_is_on() {
        let mut app = app();
        app.plan_mode = true;
        // Buffer empty, mode on: the first press seeds the exit prefix.
        app.toggle_plan_prefix();
        assert_eq!(app.input.text(), "/exit-plan ");
        // One more press drops it again.
        app.toggle_plan_prefix();
        assert_eq!(app.input.text(), "");
    }

    #[test]
    fn plan_events_replace_the_whole_plan() {
        let mut app = app();
        assert_eq!(app.plan_progress(), None);
        app.handle_event(&PromptEvent::Plan {
            entries: vec![
                PlanEntry {
                    content: "a".into(),
                    status: "completed".into(),
                },
                PlanEntry {
                    content: "b".into(),
                    status: "in_progress".into(),
                },
                PlanEntry {
                    content: "c".into(),
                    status: "pending".into(),
                },
            ],
            raw: serde_json::Value::Null,
        });
        assert_eq!(app.plan_progress(), Some((1, 3)));
        // A later update replaces the list wholesale.
        app.handle_event(&PromptEvent::Plan {
            entries: vec![PlanEntry {
                content: "z".into(),
                status: "pending".into(),
            }],
            raw: serde_json::Value::Null,
        });
        assert_eq!(app.plan_progress(), Some((0, 1)));
        // A malformed (empty) update is ignored.
        app.handle_event(&PromptEvent::Plan {
            entries: vec![],
            raw: serde_json::Value::Null,
        });
        assert_eq!(app.plan_progress(), Some((0, 1)));
        // /new clears the plan but keeps the plan-mode flag (the sandbox
        // survives session switches, so the indicator must too).
        app.plan_mode = true;
        app.reset_conversation();
        assert_eq!(app.plan_progress(), None);
        assert!(app.plan_mode);
    }

    #[test]
    fn toggle_plan_prefix_adds_and_removes() {
        let mut app = app();
        app.input.insert_str("fix the bug");
        // Not in plan: adds the prefix, preserving the text.
        app.toggle_plan_prefix();
        assert_eq!(app.input.text(), "/plan fix the bug");
        assert!(app.plan_active());
        // In plan: swaps the prefix for /exit-plan.
        app.toggle_plan_prefix();
        assert_eq!(app.input.text(), "/exit-plan fix the bug");
        assert!(!app.plan_active());
        // Third press: drops the prefix entirely.
        app.toggle_plan_prefix();
        assert_eq!(app.input.text(), "fix the bug");
        assert!(!app.plan_active());
        // On an empty buffer the first press just adds the prefix.
        let mut fresh = App::new(PathBuf::from("/ws"), true, true, 20);
        fresh.toggle_plan_prefix();
        assert_eq!(fresh.input.text(), "/plan ");
        assert!(fresh.plan_active());
    }

    #[test]
    fn exit_plan_prefix_is_not_a_plan_prompt() {
        let mut app = app();
        app.input.insert_str("/exit-plan fix the bug");
        assert!(!app.plan_active());
        // The bare command is handled at submit time (tui), not as a slash
        // command — parse_slash must not swallow the variant with text.
        assert!(matches!(
            parse_slash("/exit-plan fix the bug"),
            Some(SlashCommand::Unknown(_))
        ));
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
            cost: Some(UsageCost {
                amount: 0.04,
                currency: "USD".to_string(),
            }),
            raw: serde_json::json!({}),
        });
        assert_eq!(app.usage, Some((1200, 16000)));
        assert_eq!(
            app.cost,
            Some(UsageCost {
                amount: 0.04,
                currency: "USD".to_string(),
            })
        );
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
    fn help_slash_opens_the_help_popup() {
        let mut app = app();
        assert_eq!(app.slash_action(&SlashCommand::Help), SlashAction::None);
        assert!(app.help_open, "help popup should be open");
        assert_eq!(app.help_scroll, 0, "scroll resets on open");
        assert!(
            app.viewport.lines().is_empty(),
            "help must not print into the viewport"
        );
        app.close_help();
        assert!(!app.help_open);
    }

    #[test]
    fn forget_slash_maps_to_forget_action() {
        let mut app = app();
        assert_eq!(
            app.slash_action(&SlashCommand::Forget(Some("abc".into()))),
            SlashAction::ForgetSession(Some("abc".into()))
        );
        assert_eq!(
            app.slash_action(&SlashCommand::Forget(None)),
            SlashAction::ForgetSession(None)
        );
    }

    #[test]
    fn forget_all_slash_maps_to_forget_all_action() {
        let mut app = app();
        assert_eq!(
            app.slash_action(&SlashCommand::ForgetAll),
            SlashAction::ForgetAllSessions
        );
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
            cost: None,
            raw: serde_json::json!({}),
        });
        app.reset_conversation();
        assert!(app.viewport.is_empty());
        assert!(app.timeline.is_empty());
        assert_eq!(app.usage, None);
        assert_eq!(app.cost, None);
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
    fn welcome_dismisses_on_first_prompt_and_returns_on_new_session() {
        let mut app = app();
        assert!(app.welcome);
        // A blank message does not count as starting the conversation.
        app.note_user_message("   ");
        assert!(app.welcome);
        // The first real prompt dismisses it.
        app.note_user_message("hello");
        assert!(!app.welcome);
        // Later messages do not revive it.
        app.note_user_message("again");
        assert!(!app.welcome);
        // A fresh session brings it back.
        app.reset_conversation();
        assert!(app.welcome);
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

    #[test]
    fn thoughts_start_collapsed_and_sealed_on_turn_end() {
        let mut app = app();
        app.handle_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                collapsed: true,
                ..
            }
        ));
        app.handle_event(&PromptEvent::StopReason {
            stop_reason: "end_turn".into(),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought { duration_ms: Some(ms), .. } if *ms <= 1000
        ));
        assert!(app.current_thought_elapsed_ms().is_none());
    }

    #[test]
    fn replayed_thoughts_carry_no_duration() {
        let mut app = app();
        app.begin_replay();
        app.handle_replay_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        // A following assistant chunk would seal (stamp) the thought live;
        // during a replay it must not.
        app.handle_replay_event(&PromptEvent::MessageChunk { text: "hi".into() });
        app.end_replay();
        // No live counter and no stamped duration: the header renders bare.
        assert!(app.current_thought_elapsed_ms().is_none());
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                duration_ms: None,
                ..
            }
        ));
        // Live turns after the replay still time their thoughts.
        app.begin_turn();
        app.handle_event(&PromptEvent::ThoughtChunk {
            text: "live".into(),
        });
        assert!(app.current_thought_elapsed_ms().is_some());
    }

    #[test]
    fn toggle_thoughts_flips_every_block() {
        let mut app = app();
        app.handle_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        app.handle_event(&PromptEvent::MessageChunk {
            text: "reply".into(),
        });
        // The assistant chunk seals the thought (stamps its duration).
        app.toggle_thoughts();
        assert!(!app.thoughts_collapsed);
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                collapsed: false,
                ..
            }
        ));
        app.toggle_thoughts();
        assert!(app.thoughts_collapsed);
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                collapsed: true,
                ..
            }
        ));
    }

    #[test]
    fn toggle_collapsible_flips_one_block_only() {
        let mut app = app();
        app.handle_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        app.toggle_collapsible(0);
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                collapsed: false,
                ..
            }
        ));
        // The global default stays untouched.
        assert!(app.thoughts_collapsed);
    }

    #[test]
    fn sealed_thought_keeps_stamped_duration_after_assistant_chunk() {
        let mut app = app();
        app.handle_event(&PromptEvent::ThoughtChunk {
            text: "thinking ".into(),
        });
        app.handle_event(&PromptEvent::MessageChunk {
            text: "reply".into(),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                duration_ms: Some(_),
                ..
            }
        ));
        assert!(app.current_thought_elapsed_ms().is_none());
    }

    #[test]
    fn tool_call_renders_inline_and_starts_collapsed() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("read_file".into()),
            title: Some("Reading foo.txt".into()),
            kind: Some("read".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({}),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall {
                collapsed: true,
                kind,
                title,
                ..
            } if kind == "read" && title == "Reading foo.txt"
        ));
        // The timeline still tracks the call (for the pinned terminal pane).
        assert_eq!(app.timeline.len(), 1);
    }

    #[test]
    fn tool_call_params_come_from_raw_input() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("read_file".into()),
            title: Some("Reading foo.txt".into()),
            kind: Some("read".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({
                "toolCallId": "c1",
                "rawInput": { "path": "foo.txt", "limit": 100 },
            }),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall { params: Some(p), .. }
                // serde_json maps sort keys alphabetically.
                if p == "limit: 100\npath: foo.txt"
        ));
    }

    #[test]
    fn tool_call_content_is_stored_on_the_inline_line() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("grep_file".into()),
            title: Some("grep -E -e foo".into()),
            kind: Some("search".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: vec![ToolContent::Text {
                text: "src/main.rs:1:use foo;".into(),
            }],
            raw: serde_json::json!({}),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall { content, .. }
                if matches!(content.as_slice(), [ToolContent::Text { text }] if text == "src/main.rs:1:use foo;")
        ));
    }

    #[test]
    fn tool_call_update_content_replaces_the_line_content() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("write_file".into()),
            title: Some("Writing f.txt".into()),
            kind: Some("edit".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({}),
        });
        app.handle_event(&PromptEvent::ToolCallUpdate {
            tool_call_id: "c1".into(),
            title: None,
            status: "completed".into(),
            content: Some(vec![ToolContent::Diff {
                path: "f.txt".into(),
                old_text: None,
                new_text: "hello".into(),
            }]),
            raw: serde_json::json!({}),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall {
                status,
                content,
                ..
            } if status == "completed" && matches!(content.as_slice(), [ToolContent::Diff { new_text, .. }] if new_text == "hello")
        ));
    }

    #[test]
    fn tool_call_without_raw_input_has_no_params() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("read_file".into()),
            title: Some("Reading foo.txt".into()),
            kind: Some("read".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({ "toolCallId": "c1" }),
        });
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall { params: None, .. }
        ));
    }

    #[test]
    fn tool_call_update_updates_the_inline_line() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("run_command".into()),
            title: Some("ls".into()),
            kind: Some("execute".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({}),
        });
        app.handle_event(&PromptEvent::ToolCallUpdate {
            tool_call_id: "c1".into(),
            title: Some("ls -la".into()),
            status: "completed".into(),
            content: None,
            raw: serde_json::json!({}),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::ToolCall { title, status, .. } if title == "ls -la" && status == "completed"
        ));
    }

    #[test]
    fn tool_call_update_for_unknown_id_pushes_a_new_line() {
        let mut app = app();
        app.handle_event(&PromptEvent::ToolCallUpdate {
            tool_call_id: "ghost".into(),
            title: Some("late update".into()),
            status: "completed".into(),
            content: None,
            raw: serde_json::json!({}),
        });
        assert_eq!(app.viewport.lines().len(), 1);
        assert!(
            matches!(&app.viewport.lines()[0], Line::ToolCall { title, .. } if title == "late update")
        );
    }

    #[test]
    fn tool_call_seals_open_thought_and_breaks_the_stream() {
        let mut app = app();
        app.handle_event(&PromptEvent::ThoughtChunk { text: "hm".into() });
        app.handle_event(&PromptEvent::ToolCall {
            tool_call_id: "c1".into(),
            name: Some("read_file".into()),
            title: Some("Reading".into()),
            kind: Some("read".into()),
            status: "in_progress".into(),
            terminal_id: None,
            content: Vec::new(),
            raw: serde_json::json!({}),
        });
        // The thought is sealed (duration stamped) by the tool-call push.
        assert!(matches!(
            &app.viewport.lines()[0],
            Line::Thought {
                duration_ms: Some(_),
                ..
            }
        ));
        // A following assistant chunk starts a fresh line (not appended to the
        // pre-tool-call stream).
        app.handle_event(&PromptEvent::MessageChunk {
            text: "after".into(),
        });
        assert_eq!(app.viewport.lines().len(), 3);
        assert_eq!(app.viewport.lines()[2].text(), "after");
    }

    #[test]
    fn toggle_raw_markdown_flips_the_viewport_and_round_trips() {
        let mut app = app();
        assert!(!app.raw_markdown);
        assert!(app.viewport.markdown_enabled());
        app.toggle_raw_markdown();
        assert!(app.raw_markdown);
        assert!(!app.viewport.markdown_enabled());
        app.toggle_raw_markdown();
        assert!(!app.raw_markdown);
        assert!(app.viewport.markdown_enabled());
    }

    #[test]
    fn toggle_raw_markdown_clamps_the_scroll_offset() {
        let mut app = app();
        app.handle_event(&PromptEvent::MessageChunk { text: "x".into() });
        app.viewport.scroll_up(100);
        app.toggle_raw_markdown();
        assert!(app.viewport.scroll_offset() < app.viewport.row_count(app.viewport_width()));
    }

    #[test]
    fn reset_conversation_keeps_the_raw_markdown_choice() {
        let mut app = app();
        app.toggle_raw_markdown();
        app.reset_conversation();
        assert!(app.raw_markdown);
        assert!(!app.viewport.markdown_enabled());
    }

    /// A Terrapin-shaped config-option list (model + reasoning selectors).
    fn config_options() -> Vec<ConfigOption> {
        serde_json::from_value(serde_json::json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "default-model",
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
                "currentValue": "off",
                "options": [
                    { "value": "off", "name": "Off" },
                    { "value": "high", "name": "High" },
                ],
            },
        ]))
        .expect("fixture parses")
    }

    #[test]
    fn parse_slash_model_and_reasoning() {
        assert_eq!(parse_slash("/model"), Some(SlashCommand::Model(None)));
        assert_eq!(
            parse_slash("/model gpt-5"),
            Some(SlashCommand::Model(Some("gpt-5".to_string())))
        );
        assert_eq!(parse_slash("/reason"), Some(SlashCommand::Reasoning(None)));
        assert_eq!(
            parse_slash("/reason off"),
            Some(SlashCommand::Reasoning(Some("off".to_string())))
        );
        assert_eq!(
            parse_slash("/reasoning high"),
            Some(SlashCommand::Reasoning(Some("high".to_string())))
        );
    }

    #[test]
    fn model_command_opens_the_selector_without_an_argument() {
        let mut app = app();
        app.set_config_options(config_options());
        assert_eq!(
            app.slash_action(&SlashCommand::Model(None)),
            SlashAction::None
        );
        let selector = app.config_selector.as_ref().expect("selector open");
        assert_eq!(selector.option.id, MODEL_OPTION_ID);
        // The cursor starts on the current value.
        assert_eq!(selector.selected().unwrap().value, "default-model");
    }

    #[test]
    fn model_command_with_a_valid_argument_sets_it_directly() {
        let mut app = app();
        app.set_config_options(config_options());
        assert_eq!(
            app.slash_action(&SlashCommand::Model(Some("gpt-5".into()))),
            SlashAction::SelectModel("gpt-5".to_string())
        );
        assert!(app.config_selector.is_none());
    }

    #[test]
    fn model_command_with_an_unknown_argument_reports_the_options() {
        let mut app = app();
        app.set_config_options(config_options());
        assert_eq!(
            app.slash_action(&SlashCommand::Model(Some("gpt-4".into()))),
            SlashAction::None
        );
        let last = app.viewport.lines().last().expect("a line was pushed");
        let text = last.text();
        assert!(text.contains("unknown model 'gpt-4'"), "got: {text}");
        assert!(text.contains("default-model, gpt-5"), "got: {text}");
    }

    #[test]
    fn model_and_reasoning_commands_report_when_not_advertised() {
        let mut app = app();
        assert_eq!(
            app.slash_action(&SlashCommand::Model(None)),
            SlashAction::None
        );
        assert_eq!(
            app.slash_action(&SlashCommand::Reasoning(None)),
            SlashAction::None
        );
        let texts: Vec<String> = app
            .viewport
            .lines()
            .iter()
            .map(|line| line.text().to_string())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("no model selection")),
            "got: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("no reasoning-level selection")),
            "got: {texts:?}"
        );
    }

    #[test]
    fn reasoning_command_validates_and_sets() {
        let mut app = app();
        app.set_config_options(config_options());
        assert_eq!(
            app.slash_action(&SlashCommand::Reasoning(Some("high".into()))),
            SlashAction::SelectReasoning("high".to_string())
        );
        assert_eq!(
            app.slash_action(&SlashCommand::Reasoning(Some("ultra".into()))),
            SlashAction::None
        );
        let last = app.viewport.lines().last().expect("a line was pushed");
        assert!(
            last.text().contains("unknown reasoning level 'ultra'"),
            "got: {}",
            last.text()
        );
    }

    #[test]
    fn config_selector_navigates_with_wrap_and_digits() {
        let mut app = app();
        app.set_config_options(config_options());
        app.open_config_selector(app.config_option(MODEL_OPTION_ID).unwrap().clone());
        let selector = app.config_selector.as_mut().unwrap();
        assert_eq!(selector.cursor, 0);
        selector.move_up();
        assert_eq!(selector.cursor, 1); // wraps up to the last option
        selector.move_down();
        assert_eq!(selector.cursor, 0);
        selector.select_digit(2);
        assert_eq!(selector.cursor, 1);
        selector.select_digit(9); // past the list: no-op
        assert_eq!(selector.cursor, 1);
        app.close_config_selector();
        assert!(app.config_selector.is_none());
    }

    #[test]
    fn status_lists_the_model_and_reasoning() {
        let mut app = app();
        app.set_config_options(config_options());
        app.slash_action(&SlashCommand::Status);
        let last = app.viewport.lines().last().expect("a line was pushed");
        let text = last.text();
        assert!(text.contains("model default-model"), "got: {text}");
        // `off` is not shown (it means "no extended reasoning").
        assert!(!text.contains("reasoning"), "got: {text}");
    }
}
