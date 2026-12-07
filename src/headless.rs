//! Headless one-shot modes: `--print` (stream assistant text) and `--json`
//! (typed NDJSON events + a final stop line).
//!
//! Both modes share the same underlying loop over `client.prompt`: the
//! difference is how events become bytes. Exit semantics (see
//! [`Outcome::exit_code`]) are identical: 0 on `end_turn`, 1 on
//! cancelled / error / timeout.

use std::io::Write;

use serde_json::{Value, json};

use crate::acp::{AcpClient, PromptEvent, TransportError};

/// The outcome of a headless run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The turn's stopReason (`end_turn` / `cancelled`) when the stream
    /// reached a terminal `StopReason`. `None` when the turn errored or the
    /// stream ended without one.
    pub stop_reason: Option<String>,
    /// The error message when the turn errored.
    pub error: Option<String>,
}

impl Outcome {
    /// 0 on `end_turn`, 1 on cancelled / error / timeout (the scripting
    /// contract the README and CI rely on).
    pub fn exit_code(&self) -> i32 {
        match self.stop_reason.as_deref() {
            Some("end_turn") => 0,
            _ => 1,
        }
    }
}

/// `--print`: streams assistant text to `out` (flushed per chunk).
pub async fn run_print<W: Write + Send + ?Sized>(
    client: &AcpClient,
    session: &str,
    prompt: &str,
    out: &mut W,
) -> Result<Outcome, TransportError> {
    let mut stream = client.prompt(session, prompt).await?;
    let mut outcome = Outcome {
        stop_reason: None,
        error: None,
    };
    loop {
        match stream.next().await {
            Some(PromptEvent::MessageChunk { text }) => {
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }
            Some(PromptEvent::StopReason { stop_reason }) => {
                outcome.stop_reason = Some(stop_reason);
                break;
            }
            Some(PromptEvent::Error { message }) => {
                outcome.error = Some(message);
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    let _ = out.flush();
    Ok(outcome)
}

/// `--json`: one NDJSON object per session/update event, then a final
/// `{"type":"stop",...}` line. Stdout is flushed after every line so
/// long-running turns stream.
pub async fn run_json<W: Write + Send + ?Sized>(
    client: &AcpClient,
    session: &str,
    prompt: &str,
    out: &mut W,
) -> Result<Outcome, TransportError> {
    let mut stream = client.prompt(session, prompt).await?;
    let mut outcome = Outcome {
        stop_reason: None,
        error: None,
    };
    loop {
        match stream.next().await {
            Some(event) => {
                if let Some(line) = json_event(&event) {
                    writeln_json(out, &line)?;
                }
                match &event {
                    PromptEvent::StopReason { stop_reason } => {
                        outcome.stop_reason = Some(stop_reason.clone());
                        let line = json!({ "type": "stop", "stopReason": stop_reason });
                        writeln_json(out, &line)?;
                        break;
                    }
                    PromptEvent::Error { message } => {
                        outcome.error = Some(message.clone());
                        let line = json!({
                            "type": "stop",
                            "stopReason": "error",
                            "message": message,
                        });
                        writeln_json(out, &line)?;
                        break;
                    }
                    _ => {}
                }
            }
            None => {
                // Stream closed without a terminal event (shouldn't happen;
                // still emit a stop line so consumers can rely on it).
                let line = json!({ "type": "stop", "stopReason": "unknown" });
                let _ = writeln_json(out, &line);
                break;
            }
        }
    }
    Ok(outcome)
}

/// The NDJSON value for a typed event (or `None` for events with no
/// meaningful headless representation).
fn json_event(event: &PromptEvent) -> Option<Value> {
    match event {
        PromptEvent::MessageChunk { text } => Some(json!({
            "type": "agent_message_chunk",
            "text": text,
        })),
        PromptEvent::ThoughtChunk { text } => Some(json!({
            "type": "agent_thought_chunk",
            "text": text,
        })),
        PromptEvent::UserMessageChunk { text } => Some(json!({
            "type": "user_message_chunk",
            "text": text,
        })),
        PromptEvent::ToolCall {
            tool_call_id,
            name,
            title,
            status,
            terminal_id,
            ..
        } => {
            let mut line = json!({
                "type": "tool_call",
                "toolCallId": tool_call_id,
                "status": status,
            });
            if let Some(name) = name {
                line["name"] = json!(name);
            }
            if let Some(title) = title {
                line["title"] = json!(title);
            }
            if let Some(terminal_id) = terminal_id {
                line["terminalId"] = json!(terminal_id);
            }
            Some(line)
        }
        PromptEvent::ToolCallUpdate {
            tool_call_id,
            title,
            status,
            ..
        } => {
            let mut line = json!({
                "type": "tool_call_update",
                "toolCallId": tool_call_id,
                "status": status,
            });
            if let Some(title) = title {
                line["title"] = json!(title);
            }
            Some(line)
        }
        PromptEvent::UsageUpdate {
            used, size, cost, ..
        } => {
            let mut line = json!({ "type": "usage_update" });
            if let Some(used) = used {
                line["used"] = json!(used);
            }
            if let Some(size) = size {
                line["size"] = json!(size);
            }
            if let Some(cost) = cost {
                line["cost"] = json!({
                    "amount": cost.amount,
                    "currency": cost.currency,
                });
            }
            Some(line)
        }
        PromptEvent::Raw { method, params } => Some(json!({
            "type": "raw",
            "method": method,
            "params": params,
        })),
        _ => None,
    }
}

fn writeln_json<W: Write + ?Sized>(out: &mut W, line: &Value) -> Result<(), TransportError> {
    let mut s = serde_json::to_string(line)
        .map_err(|e| TransportError::Protocol(format!("failed to serialize event: {e}")))?;
    s.push('\n');
    out.write_all(s.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| TransportError::Io(e.to_string()))
}
