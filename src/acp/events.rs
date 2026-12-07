//! Typed events surfaced from a `session/prompt` turn.
//!
//! The `session/update` notification is the agent's only stream of
//! user-visible output, so `prompt()` parses every notification into one of
//! these variants. Anything unrecognized falls back to [`PromptEvent::Raw`]
//! so callers can never lose data.

use serde_json::Value;

/// Content produced by a tool call, from the ACP `content` blocks carried on
/// `tool_call` / `tool_call_update`. Terminal blocks surface separately (as
/// `terminal_id`); image and session blocks are ignored (the UI cannot
/// render them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolContent {
    /// A `{type: "diff", path, oldText, newText}` block.
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    /// A `{type: "content", content: {type: "text", text}}` block.
    Text { text: String },
}

/// Parses the `content` blocks of a tool-call update into [`ToolContent`]s,
/// skipping block types the UI cannot render.
fn parse_tool_content(update: &Value) -> Vec<ToolContent> {
    let Some(blocks) = update.get("content").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in blocks {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("diff") => {
                let Some(path) = block.get("path").and_then(|p| p.as_str()) else {
                    continue;
                };
                let old_text = match block.get("oldText") {
                    Some(value) if !value.is_null() => value.as_str().map(str::to_string),
                    _ => None,
                };
                let Some(new_text) = block.get("newText").and_then(|t| t.as_str()) else {
                    continue;
                };
                out.push(ToolContent::Diff {
                    path: path.to_string(),
                    old_text,
                    new_text: new_text.to_string(),
                });
            }
            Some("content") => {
                let Some(inner) = block.get("content") else {
                    continue;
                };
                if inner.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(text) = inner.get("text").and_then(|t| t.as_str()) {
                        out.push(ToolContent::Text {
                            text: text.to_string(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Cumulative session cost carried on a `usage_update` (`cost.amount` /
/// `cost.currency`).
#[derive(Debug, Clone, PartialEq)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
}

/// One entry of the agent's working plan, carried on a `plan` notification
/// (the `update_plan` tool's full-replacement list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    /// What the task is, in one line.
    pub content: String,
    /// `pending`, `in_progress` or `completed` (any other status the agent
    /// reports is kept verbatim for display).
    pub status: String,
}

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
        /// The rendered content blocks (diffs, text output) on the call.
        content: Vec<ToolContent>,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// A `tool_call_update` notification.
    ToolCallUpdate {
        tool_call_id: String,
        title: Option<String>,
        status: String,
        /// The content blocks carried by the update. `None` when the update
        /// has no `content` field at all (the previous content is kept);
        /// `Some` replaces it wholesale, per the spec.
        content: Option<Vec<ToolContent>>,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// A `plan` notification: the agent's full working-plan replacement list
    /// (entries with a content and a `pending` / `in_progress` / `completed`
    /// status). An empty list means the payload was malformed.
    Plan {
        entries: Vec<PlanEntry>,
        /// The raw update payload (unchanged) for forward-compat.
        raw: Value,
    },
    /// A `compaction_update` notification.
    CompactionUpdate { raw: Value },
    /// A `usage_update` notification (`used` / `size` in tokens, optional
    /// cumulative `cost`).
    UsageUpdate {
        used: Option<u64>,
        size: Option<u64>,
        cost: Option<UsageCost>,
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
            content: parse_tool_content(update),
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
            content: update.get("content").map(|_| parse_tool_content(update)),
            raw,
        }),
        "plan" => Some(PromptEvent::Plan {
            entries: parse_plan_entries(update),
            raw,
        }),
        "compaction_update" => Some(PromptEvent::CompactionUpdate { raw }),
        "usage_update" => Some(PromptEvent::UsageUpdate {
            used: update.get("used").and_then(|v| v.as_u64()),
            size: update.get("size").and_then(|v| v.as_u64()),
            cost: update.get("cost").and_then(|c| {
                let amount = c.get("amount")?.as_f64()?;
                let currency = c.get("currency")?.as_str()?;
                Some(UsageCost {
                    amount,
                    currency: currency.to_string(),
                })
            }),
            raw,
        }),
        _ => Some(PromptEvent::Raw {
            method: "session/update".to_string(),
            params: notif.clone(),
        }),
    }
}

/// The most plan entries a single update may carry (the agent caps plans at
/// 50; the client caps too so a rogue payload cannot bloat the UI).
const MAX_PLAN_ENTRIES: usize = 50;

/// Parses the `entries` array of a `plan` update
/// (`entries: [{content, status}, ...]`), skipping entries that do not carry
/// a non-empty `content` and a `status` string, and stopping at
/// [`MAX_PLAN_ENTRIES`].
fn parse_plan_entries(update: &Value) -> Vec<PlanEntry> {
    let Some(entries) = update.get("entries").and_then(|e| e.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.iter().take(MAX_PLAN_ENTRIES) {
        let Some(content) = entry.get("content").and_then(|c| c.as_str()) else {
            continue;
        };
        if content.trim().is_empty() {
            continue;
        }
        let Some(status) = entry.get("status").and_then(|s| s.as_str()) else {
            continue;
        };
        out.push(PlanEntry {
            content: content.to_string(),
            status: status.to_string(),
        });
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_update_parses_entries() {
        let notif = json!({
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "plan",
                    "entries": [
                        {"content": "Understand the code", "status": "completed"},
                        {"content": "Add the panel", "status": "in_progress"},
                        {"content": "Write tests", "status": "pending"}
                    ]
                }
            }
        });
        match parse_update(&notif, "s1") {
            Some(PromptEvent::Plan { entries, .. }) => {
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[0].content, "Understand the code");
                assert_eq!(entries[1].status, "in_progress");
                assert_eq!(entries[2].status, "pending");
            }
            other => panic!("expected a Plan event, got {other:?}"),
        }
    }

    #[test]
    fn plan_update_skips_malformed_entries() {
        let notif = json!({
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "plan",
                    "entries": [
                        {"content": "ok", "status": "pending"},
                        {"content": "  ", "status": "pending"},
                        {"content": "no status"},
                        {"status": "pending"},
                        "not an object"
                    ]
                }
            }
        });
        match parse_update(&notif, "s1") {
            Some(PromptEvent::Plan { entries, .. }) => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].content, "ok");
            }
            other => panic!("expected a Plan event, got {other:?}"),
        }
    }

    #[test]
    fn plan_update_without_entries_is_empty() {
        let notif = json!({
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "plan"}
            }
        });
        match parse_update(&notif, "s1") {
            Some(PromptEvent::Plan { entries, .. }) => assert!(entries.is_empty()),
            other => panic!("expected a Plan event, got {other:?}"),
        }
    }
}
