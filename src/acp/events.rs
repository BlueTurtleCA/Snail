//! Typed events surfaced from a `session/prompt` turn.
//!
//! The `session/update` notification is the agent's only stream of
//! user-visible output, so `prompt()` parses every notification into one of
//! these variants. Anything unrecognized falls back to [`PromptEvent::Raw`]
//! so callers can never lose data.

use serde_json::Value;

/// A typed event from a `session/prompt` turn.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptEvent {
    /// A `user_message_chunk` notification.
    UserMessageChunk { text: String },
    /// An `agent_message_chunk` notification (conversation text).
    MessageChunk { text: String },
    /// An `agent_thought_chunk` notification.
    ThoughtChunk { text: String },
    /// A `tool_call` notification. Carries the embedded `terminalId` when the
    /// call embeds a terminal (`content: [{type: "terminal", terminalId}]`).
    ToolCall {
        tool_call_id: String,
        name: Option<String>,
        title: Option<String>,
        kind: Option<String>,
        status: String,
        terminal_id: Option<String>,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// A `tool_call_update` notification.
    ToolCallUpdate {
        tool_call_id: String,
        title: Option<String>,
        status: String,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// A `plan` notification. Kept raw; plan rendering is a Plan 04 concern.
    Plan { raw: Value },
    /// A `compaction_update` notification.
    CompactionUpdate { raw: Value },
    /// A `usage_update` notification (`used` / `size` in tokens).
    UsageUpdate {
        used: Option<u64>,
        size: Option<u64>,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// Any notification we do not have a typed variant for (including
    /// non-`session/update` notifications). Preserves the raw payload.
    Raw { method: String, params: Value },
    /// The turn ended. Carries the agent's `stopReason` (`end_turn` / `cancelled`).
    StopReason { stop_reason: String },
    /// The turn ended with an error (timeout, transport failure, malformed response).
    Error { message: String },
}

impl PromptEvent {
    /// The `stopReason` for a terminal `StopReason` event.
    pub fn stop_reason(&self) -> Option<&str> {
        match self {
            PromptEvent::StopReason { stop_reason } => Some(stop_reason),
            _ => None,
        }
    }
}

/// Parses a `session/update` notification into a typed event.
///
/// Returns `None` when the notification targets a different session.
pub(crate) fn parse_update(notif: &Value, session_id: &str) -> Option<PromptEvent> {
    let method = notif.get("method").and_then(|m| m.as_str())?;
    if method != "session/update" {
        return Some(PromptEvent::Raw {
            method: method.to_string(),
            params: notif.clone(),
        });
    }

    let params = notif.get("params")?;
    let p_session = params.get("sessionId").and_then(|s| s.as_str())?;
    if p_session != session_id {
        return None;
    }

    let update = params.get("update")?;
    let session_update = update.get("sessionUpdate").and_then(|s| s.as_str())?;

    let raw = update.clone();
    match session_update {
        "user_message_chunk" => Some(PromptEvent::UserMessageChunk {
            text: content_text(update).unwrap_or_default(),
        }),
        "agent_message_chunk" => Some(PromptEvent::MessageChunk {
            text: content_text(update).unwrap_or_default(),
        }),
        "agent_thought_chunk" => Some(PromptEvent::ThoughtChunk {
            text: content_text(update).unwrap_or_default(),
        }),
        "tool_call" => Some(PromptEvent::ToolCall {
            tool_call_id: update
                .get("toolCallId")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            name: update
                .get("name")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            title: update
                .get("title")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            kind: update
                .get("kind")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            status: update
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("in_progress")
                .to_string(),
            terminal_id: terminal_id_from_content(update),
            raw,
        }),
        "tool_call_update" => Some(PromptEvent::ToolCallUpdate {
            tool_call_id: update
                .get("toolCallId")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            title: update
                .get("title")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            status: update
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("in_progress")
                .to_string(),
            raw,
        }),
        "plan" => Some(PromptEvent::Plan { raw }),
        "compaction_update" => Some(PromptEvent::CompactionUpdate { raw }),
        "usage_update" => Some(PromptEvent::UsageUpdate {
            used: update.get("used").and_then(|v| v.as_u64()),
            size: update.get("size").and_then(|v| v.as_u64()),
            raw,
        }),
        _ => Some(PromptEvent::Raw {
            method: "session/update".to_string(),
            params: notif.clone(),
        }),
    }
}

/// Extracts a terminal id from the tool_call content blocks
/// (`content: [{type: "terminal", terminalId: ...}]`).
fn terminal_id_from_content(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    let blocks = content.as_array()?;
    for block in blocks {
        if block.get("type").and_then(|t| t.as_str()) == Some("terminal") {
            if let Some(id) = block.get("terminalId").and_then(|s| s.as_str()) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Extracts the text from a `{type: "text", text: ...}` content block.
fn content_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if content.get("type").and_then(|t| t.as_str()) == Some("text") {
        return content
            .get("text")
            .and_then(|t| t.as_str())
            .map(|t| t.to_string());
    }
    None
}
