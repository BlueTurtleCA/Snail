//! MCP tool definitions, argument validation, and the prompt hub.
//!
//! Snail exposes two human-in-the-loop tools to the agent (see
//! `Plans/mcp-prompt-server.md`):
//!
//! - [`USER_PROMPT`]: freeform text question.
//! - [`MULTIPLE_CHOICE`]: pick one of several options, with an optional
//!   freeform escape hatch (`allow_freeform`, default `true`).
//!
//! [`PromptHub`] holds the single in-flight prompt: a `tools/call` parks on
//! its receiver while the TUI shows the matching overlay and resolves it with
//! the user's answer (or a cancellation).

use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::sync::oneshot;

/// The MCP protocol version Snail speaks.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The freeform prompt tool name.
pub const USER_PROMPT: &str = "user_prompt";

/// The multiple-choice prompt tool name.
pub const MULTIPLE_CHOICE: &str = "multiple_choice";

/// The two tools Snail exposes over MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolName {
    /// Freeform text question.
    UserPrompt,
    /// Pick one of several options.
    MultipleChoice,
}

impl ToolName {
    /// Maps a tool name to its variant.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            USER_PROMPT => Some(Self::UserPrompt),
            MULTIPLE_CHOICE => Some(Self::MultipleChoice),
            _ => None,
        }
    }

    /// The wire name of the tool.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserPrompt => USER_PROMPT,
            Self::MultipleChoice => MULTIPLE_CHOICE,
        }
    }
}

/// A validated prompt request built from a `tools/call` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRequest {
    /// Which tool was called.
    pub tool: ToolName,
    /// The question shown to the user (the `prompt` / `question` argument).
    pub prompt: String,
    /// The options for [`MULTIPLE_CHOICE`]; empty for [`USER_PROMPT`].
    pub options: Vec<String>,
    /// Whether a [`MULTIPLE_CHOICE`] answer may be freeform text.
    pub allow_freeform: bool,
}

/// The user's answer to a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptAnswer {
    /// Freeform text (a `user_prompt` answer, or `multiple_choice` freeform).
    Text(String),
    /// Index into [`PromptRequest::options`].
    Choice(usize),
}

/// Parses and validates `tools/call` arguments into a [`PromptRequest`].
pub fn parse_tool_call(name: &str, arguments: &Value) -> Result<PromptRequest, String> {
    match ToolName::parse(name) {
        None => Err(format!("unknown tool `{name}`")),
        Some(ToolName::UserPrompt) => {
            let prompt = non_empty_str(arguments, "prompt")?;
            Ok(PromptRequest {
                tool: ToolName::UserPrompt,
                prompt,
                options: Vec::new(),
                allow_freeform: false,
            })
        }
        Some(ToolName::MultipleChoice) => {
            let prompt = non_empty_str(arguments, "question")?;
            let options_value = arguments
                .get("options")
                .and_then(Value::as_array)
                .ok_or("`options` must be an array of strings")?;
            if options_value.len() < 2 {
                return Err("`options` must contain at least two entries".to_string());
            }
            let mut options = Vec::with_capacity(options_value.len());
            for (index, item) in options_value.iter().enumerate() {
                let option = item
                    .as_str()
                    .ok_or_else(|| format!("options[{index}] must be a string"))?;
                if option.trim().is_empty() {
                    return Err(format!("options[{index}] must be non-empty"));
                }
                options.push(option.to_string());
            }
            let allow_freeform = match arguments.get("allow_freeform") {
                None => true,
                Some(value) => value
                    .as_bool()
                    .ok_or("`allow_freeform` must be a boolean")?,
            };
            Ok(PromptRequest {
                tool: ToolName::MultipleChoice,
                prompt,
                options,
                allow_freeform,
            })
        }
    }
}

/// The `tools/list` payload: the two prompt tools with their input schemas.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": USER_PROMPT,
            "title": "Ask the user a question",
            "description": "Ask the user a freeform question and return their answer as text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "The question to show the user."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": MULTIPLE_CHOICE,
            "title": "Ask the user to pick an option",
            "description": "Ask the user to pick one of several options. The answer may be freeform text when `allow_freeform` is true (the default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "The question to show the user."
                    },
                    "options": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 2,
                        "description": "The options to choose from (at least two)."
                    },
                    "allow_freeform": {
                        "type": "boolean",
                        "default": true,
                        "description": "Whether the user may answer with freeform text instead of an option (default: true)."
                    }
                },
                "required": ["question", "options"],
                "additionalProperties": false
            }
        }
    ])
}

/// Builds the MCP `tools/call` result for an answer to a prompt.
pub fn tool_result(request: &PromptRequest, answer: &PromptAnswer) -> Result<Value, String> {
    match (&request.tool, answer) {
        (ToolName::UserPrompt, PromptAnswer::Text(text)) => Ok(json!({
            "content": [{"type": "text", "text": text}]
        })),
        (ToolName::UserPrompt, PromptAnswer::Choice(_)) => {
            Err("user_prompt expects a text answer".to_string())
        }
        (ToolName::MultipleChoice, PromptAnswer::Choice(index)) => {
            let label = request
                .options
                .get(*index)
                .ok_or("selected option index out of range")?;
            Ok(json!({
                "content": [{"type": "text", "text": label}],
                "structuredContent": {"kind": "selected", "index": index, "value": label}
            }))
        }
        (ToolName::MultipleChoice, PromptAnswer::Text(text)) => {
            if !request.allow_freeform {
                return Err("freeform answers are not allowed for this prompt".to_string());
            }
            Ok(json!({
                "content": [{"type": "text", "text": text}],
                "structuredContent": {"kind": "freeform", "text": text}
            }))
        }
    }
}

fn non_empty_str(value: &Value, key: &str) -> Result<String, String> {
    let text = value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` must be a non-empty string"))?;
    if text.trim().is_empty() {
        return Err(format!("`{key}` must be a non-empty string"));
    }
    Ok(text.trim().to_string())
}

/// A prompt the user has not answered yet.
#[derive(Debug, Clone)]
pub struct PendingPrompt {
    /// The prompt id (stable for the life of the prompt).
    pub id: u64,
    /// What the user is being asked.
    pub request: PromptRequest,
}

/// How a pending prompt was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    /// The user answered.
    Answered(PromptAnswer),
    /// The prompt was cancelled (agent-side cancel, session end, ...).
    Cancelled,
}

/// Returned by [`PromptHub::begin`] when a prompt is already in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptBusy;

impl fmt::Display for PromptBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "another prompt is already pending")
    }
}

impl std::error::Error for PromptBusy {}

/// A prompt request parked in the hub, awaiting the user's answer.
#[derive(Debug)]
pub struct PromptHandle {
    /// The prompt id (also the key for [`PromptHub::answer`] / `cancel`).
    pub id: u64,
    rx: oneshot::Receiver<PromptOutcome>,
}

impl PromptHandle {
    /// Waits for the outcome; a dropped hub resolves as [`PromptOutcome::Cancelled`].
    pub async fn wait(self) -> PromptOutcome {
        self.rx.await.unwrap_or(PromptOutcome::Cancelled)
    }
}

struct Pending {
    id: u64,
    request: PromptRequest,
    tx: oneshot::Sender<PromptOutcome>,
}

#[derive(Default)]
struct HubInner {
    pending: Option<Pending>,
}

/// The single in-flight prompt slot, shared between the MCP server (which
/// parks `tools/call`s here) and the TUI (which shows and resolves them).
#[derive(Clone)]
pub struct PromptHub {
    inner: Arc<Mutex<HubInner>>,
    next_id: Arc<AtomicU64>,
}

impl Default for PromptHub {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HubInner::default())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl PromptHub {
    /// Creates an empty hub.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parks a prompt. Fails with [`PromptBusy`] if one is already pending.
    pub fn begin(&self, request: PromptRequest) -> Result<PromptHandle, PromptBusy> {
        let mut guard = self.inner.lock().expect("hub lock");
        if guard.pending.is_some() {
            return Err(PromptBusy);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        guard.pending = Some(Pending {
            id,
            request: request.clone(),
            tx,
        });
        Ok(PromptHandle { id, rx })
    }

    /// The prompt currently in flight, if any.
    pub fn pending(&self) -> Option<PendingPrompt> {
        let guard = self.inner.lock().expect("hub lock");
        guard.pending.as_ref().map(|pending| PendingPrompt {
            id: pending.id,
            request: pending.request.clone(),
        })
    }

    /// Resolves the prompt with the user's answer. Returns `false` if no
    /// prompt with `id` is pending.
    pub fn answer(&self, id: u64, answer: PromptAnswer) -> bool {
        self.resolve(id, PromptOutcome::Answered(answer))
    }

    /// Cancels the prompt with `id`. Returns `false` if no prompt with `id`
    /// is pending.
    pub fn cancel(&self, id: u64) -> bool {
        self.resolve(id, PromptOutcome::Cancelled)
    }

    fn resolve(&self, id: u64, outcome: PromptOutcome) -> bool {
        let mut guard = self.inner.lock().expect("hub lock");
        let matches = guard
            .pending
            .as_ref()
            .is_some_and(|pending| pending.id == id);
        if !matches {
            return false;
        }
        if let Some(pending) = guard.pending.take() {
            let _ = pending.tx.send(outcome);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice_request() -> PromptRequest {
        parse_tool_call(
            MULTIPLE_CHOICE,
            &json!({"question": "Pick one", "options": ["a", "b", "c"]}),
        )
        .expect("valid choice request")
    }

    #[test]
    fn parse_user_prompt() {
        let request = parse_tool_call(USER_PROMPT, &json!({"prompt": "Continue?" })).unwrap();
        assert_eq!(request.tool, ToolName::UserPrompt);
        assert_eq!(request.prompt, "Continue?");
        assert!(request.options.is_empty());
        assert!(!request.allow_freeform);
    }

    #[test]
    fn parse_user_prompt_rejects_empty() {
        assert!(parse_tool_call(USER_PROMPT, &json!({"prompt": "  "})).is_err());
        assert!(parse_tool_call(USER_PROMPT, &json!({})).is_err());
    }

    #[test]
    fn parse_multiple_choice_defaults() {
        let request = choice_request();
        assert_eq!(request.tool, ToolName::MultipleChoice);
        assert_eq!(request.options, vec!["a", "b", "c"]);
        assert!(request.allow_freeform);
    }

    #[test]
    fn parse_multiple_choice_validation() {
        assert!(parse_tool_call(MULTIPLE_CHOICE, &json!({"question": "q"})).is_err());
        assert!(
            parse_tool_call(
                MULTIPLE_CHOICE,
                &json!({"question": "q", "options": ["only"]})
            )
            .is_err()
        );
        assert!(
            parse_tool_call(
                MULTIPLE_CHOICE,
                &json!({"question": "q", "options": ["a", "  "]})
            )
            .is_err()
        );
        assert!(
            parse_tool_call(
                MULTIPLE_CHOICE,
                &json!({"question": "q", "options": ["a", 2]})
            )
            .is_err()
        );
        assert!(
            parse_tool_call(
                MULTIPLE_CHOICE,
                &json!({"question": "q", "options": ["a", "b"], "allow_freeform": "yes"})
            )
            .is_err()
        );
        let request = parse_tool_call(
            MULTIPLE_CHOICE,
            &json!({"question": "q", "options": ["a", "b"], "allow_freeform": false}),
        )
        .unwrap();
        assert!(!request.allow_freeform);
    }

    #[test]
    fn parse_unknown_tool() {
        assert!(parse_tool_call("bogus", &json!({})).is_err());
    }

    #[test]
    fn tool_definitions_cover_both_tools() {
        let definitions = tool_definitions();
        let names: Vec<&str> = definitions
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec![USER_PROMPT, MULTIPLE_CHOICE]);
        for tool in definitions.as_array().unwrap() {
            assert!(tool["inputSchema"]["type"] == "object");
            assert!(tool["description"].as_str().is_some());
            assert!(tool["title"].as_str().is_some());
        }
    }

    #[test]
    fn tool_result_user_prompt() {
        let request = parse_tool_call(USER_PROMPT, &json!({"prompt": "q"})).unwrap();
        let result = tool_result(&request, &PromptAnswer::Text("yes".into())).unwrap();
        assert_eq!(result["content"][0]["text"], "yes");
        assert!(tool_result(&request, &PromptAnswer::Choice(0)).is_err());
    }

    #[test]
    fn tool_result_choice_and_freeform() {
        let request = choice_request();
        let result = tool_result(&request, &PromptAnswer::Choice(1)).unwrap();
        assert_eq!(result["content"][0]["text"], "b");
        assert_eq!(result["structuredContent"]["kind"], "selected");
        assert_eq!(result["structuredContent"]["index"], 1);
        assert!(tool_result(&request, &PromptAnswer::Choice(9)).is_err());

        let result = tool_result(&request, &PromptAnswer::Text("other".into())).unwrap();
        assert_eq!(result["structuredContent"]["kind"], "freeform");
        assert_eq!(result["content"][0]["text"], "other");
    }

    #[test]
    fn tool_result_freeform_denied() {
        let request = parse_tool_call(
            MULTIPLE_CHOICE,
            &json!({"question": "q", "options": ["a", "b"], "allow_freeform": false}),
        )
        .unwrap();
        assert!(tool_result(&request, &PromptAnswer::Text("no".into())).is_err());
    }

    #[tokio::test]
    async fn hub_busy_then_answer() {
        let hub = PromptHub::new();
        let handle = hub.begin(choice_request()).unwrap();
        let id = handle.id;
        assert!(matches!(hub.begin(choice_request()), Err(PromptBusy)));
        assert_eq!(hub.pending().unwrap().request, choice_request());
        assert!(hub.answer(id, PromptAnswer::Choice(2)));
        assert_eq!(
            handle.wait().await,
            PromptOutcome::Answered(PromptAnswer::Choice(2))
        );
        assert!(hub.pending().is_none());
        assert!(!hub.answer(id, PromptAnswer::Text("x".into())));
    }

    #[tokio::test]
    async fn hub_cancel_and_dropped_handle() {
        let hub = PromptHub::new();
        let handle = hub.begin(choice_request()).unwrap();
        assert!(hub.cancel(handle.id));
        assert_eq!(handle.wait().await, PromptOutcome::Cancelled);

        let handle = hub.begin(choice_request()).unwrap();
        drop(handle);
        assert!(hub.pending().is_some());
        // The next begin still fails until something resolves the stale prompt.
        assert!(matches!(hub.begin(choice_request()), Err(PromptBusy)));
        assert!(hub.cancel(hub.pending().unwrap().id));
    }
}
