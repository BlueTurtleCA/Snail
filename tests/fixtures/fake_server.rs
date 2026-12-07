//! A scriptable in-process fake ACP agent.
//!
//! Sits between the client and the transport over two `tokio::io::duplex`
//! pairs (no subprocess). Configurable behavior so tests can exercise
//! framing, id correlation, streamed chunks, cancellation and the fs/terminal
//! handler path.
//!
//! Script steps (`Behavior::script`) are executed during the first
//! `session/prompt`: the fake sends the request, waits for the client's
//! reply, and records it in [`FakeAgent::recorded_replies`]. This is how the
//! round-trip tests prove that a file read/write or a terminal command goes
//! through the client (the real handlers) rather than the agent's local
//! fallback.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

/// Pending scripted-request replies awaiting the client's response.
type Waiter = Arc<Mutex<HashMap<u64, (String, oneshot::Sender<RecordedReply>)>>>;

/// A scripted fs/terminal request the fake sends during the first
/// `session/prompt`.
#[derive(Debug, Clone)]
pub enum ScriptStep {
    /// `fs/read_text_file` for the given path (relative or absolute).
    FsReadTextFile { path: String },
    /// `fs/write_text_file` for the given path and content.
    FsWriteTextFile { path: String, content: String },
    /// `terminal/create` with the given command/args (and optional cwd).
    /// Later steps reference this step by its 0-based index via `terminal_index`.
    TerminalCreate {
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
    },
    /// `terminal/output` for the terminal created in step `terminal_index`.
    TerminalOutput { terminal_index: usize },
    /// `terminal/wait_for_exit` for the terminal in step `terminal_index`.
    TerminalWaitForExit { terminal_index: usize },
    /// `terminal/kill` for the terminal in step `terminal_index`.
    TerminalKill { terminal_index: usize },
    /// `terminal/release` for the terminal in step `terminal_index`.
    TerminalRelease { terminal_index: usize },
}

/// The client's reply to one of the fake's scripted requests.
#[derive(Debug, Clone)]
pub struct RecordedReply {
    /// The method the fake called (e.g. "fs/read_text_file").
    pub method: String,
    /// The request id the fake used.
    pub request_id: u64,
    /// The `result` value, if the client sent a success. `None` on error.
    pub response: Option<Value>,
    /// The `error` value, if the client sent a failure. `None` on success.
    pub error: Option<Value>,
}

/// The history the fake replays when `session/load` targets a known session.
#[derive(Debug, Clone, Default)]
pub struct Replay {
    /// The session id `session/load` must target to trigger the replay.
    pub session_id: String,
    /// Full `session/update` notification payloads (envelopes included),
    /// emitted in order *before* the load response — the way a real agent
    /// replays stored history for `loadSession`-capable sessions.
    pub notifications: Vec<Value>,
}

/// What the fake does for one test.
#[derive(Debug, Clone, Default)]
pub struct Behavior {
    /// The prompt handler waits for a `session/cancel` notification (bounded
    /// by `cancel_window`) instead of responding `end_turn` directly.
    pub wait_for_cancel: bool,
    /// How long the prompt handler waits for a cancel before responding.
    pub cancel_window: Option<Duration>,
    /// fs/terminal requests the fake sends during the first prompt.
    pub script: Vec<ScriptStep>,
    /// The history to replay for a matching `session/load` (see [`Replay`]).
    /// `None` = plain id-echo load with no updates.
    pub replay: Option<Replay>,
    /// Whether the `initialize` result advertises the mid-turn steering
    /// extension (top-level `_meta.steering.supported`).
    pub steering_supported: bool,
    /// The `result` to answer `_session/steering` with (the extension's
    /// `outcome` object, e.g. `{"outcome": "injected"}`). `None` answers
    /// `{"outcome": "promptRequired", "reason": "noRunningTurn"}` — the
    /// no-running-turn default.
    pub steering_result: Option<Value>,
    /// `usage_update` payloads the fake emits during the first prompt, after
    /// the message chunks. Each entry is the `update` object (e.g.
    /// `{"sessionUpdate": "usage_update", "used": 40000, "size": 280000}`);
    /// the fake wraps it in a `session/update` envelope for the session.
    pub usage_updates: Vec<Value>,
    /// `plan` payloads the fake emits during the first prompt, after the
    /// usage updates. Each entry is the `update` object (e.g.
    /// `{"sessionUpdate": "plan", "entries": [...]}`); wrapped and emitted
    /// like [`Behavior::usage_updates`].
    pub plan_updates: Vec<Value>,
    /// The `configOptions` array the fake advertises on `session/new` /
    /// `session/load` responses (the model / reasoning selectors). `None`
    /// advertises none. `session/set_config_option` updates the matching
    /// option's `currentValue` in the list it echoes back.
    pub config_options: Option<Value>,
}

/// Writes one line to the fake's stdout (the client's stdin is separate).
async fn write_line(writer: &Arc<AsyncMutex<DuplexStream>>, value: &Value) {
    let line = serde_json::to_string(value).unwrap();
    let mut guard = writer.lock().await;
    let _ = guard.write_all(line.as_bytes()).await;
    let _ = guard.write_all(b"\n").await;
    let _ = guard.flush().await;
}

/// The client-side pipes plus handles the test drives. All state is shared
/// with the spawned fake task.
pub struct FakeAgent {
    /// Written to by the client (the transport's stdin).
    pub client_stdin: DuplexStream,
    /// Read from by the client (the transport's stdout).
    pub client_stdout: DuplexStream,
    /// Join handle for the fake task.
    pub join: JoinHandle<()>,
    /// Every reply the fake's scripted requests received, in order.
    pub recorded_replies: Arc<Mutex<Vec<RecordedReply>>>,
    /// Every method the client sent us (requests and notifications), in order.
    pub logged_methods: Arc<Mutex<Vec<String>>>,
    /// The most recent `params` value per request method (for asserting what
    /// the client sent, e.g. the `mcpServers` list on `session/new`).
    pub last_params: Arc<Mutex<HashMap<String, Value>>>,
}

/// Spawns the fake agent. The returned `FakeAgent` holds the two client-side
/// pipes (owned by the transport) plus assertion handles.
pub async fn spawn_fake(behavior: Behavior) -> FakeAgent {
    let (client_stdin, server_read) = tokio::io::duplex(8192);
    let (server_write, client_stdout) = tokio::io::duplex(8192);
    let writer = Arc::new(AsyncMutex::new(server_write));

    let logged_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let logged_in_task = logged_methods.clone();
    let last_params: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let last_params_in_task = last_params.clone();
    let recorded_replies: Arc<Mutex<Vec<RecordedReply>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_in_task = recorded_replies.clone();
    let waiters: Waiter = Arc::new(Mutex::new(HashMap::new()));
    let waiters_in_task = waiters.clone();

    let join = tokio::spawn(async move {
        run(
            server_read,
            writer,
            logged_in_task,
            last_params_in_task,
            recorded_in_task,
            waiters_in_task,
            behavior,
        )
        .await;
    });

    FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies,
        logged_methods,
        last_params,
    }
}

/// Runs the scripted fs/terminal requests inside the first `session/prompt`.
async fn run_script(
    writer: Arc<AsyncMutex<DuplexStream>>,
    replies: Arc<Mutex<Vec<RecordedReply>>>,
    waiters: Waiter,
    session_id: String,
    script: Vec<ScriptStep>,
) {
    let mut terminal_ids: Vec<String> = Vec::new();
    for (i, step) in script.iter().enumerate() {
        let (method, params) = match step {
            ScriptStep::FsReadTextFile { path } => (
                "fs/read_text_file",
                json!({ "sessionId": session_id, "path": path }),
            ),
            ScriptStep::FsWriteTextFile { path, content } => (
                "fs/write_text_file",
                json!({ "sessionId": session_id, "path": path, "content": content }),
            ),
            ScriptStep::TerminalCreate { command, args, cwd } => {
                let mut p = json!({
                    "sessionId": session_id,
                    "command": command,
                    "args": args,
                });
                if let Some(cwd) = cwd {
                    p["cwd"] = json!(cwd);
                }
                ("terminal/create", p)
            }
            ScriptStep::TerminalOutput { terminal_index }
            | ScriptStep::TerminalWaitForExit { terminal_index }
            | ScriptStep::TerminalKill { terminal_index }
            | ScriptStep::TerminalRelease { terminal_index } => {
                let tid = terminal_ids
                    .get(*terminal_index)
                    .cloned()
                    .unwrap_or_else(|| "MISSING-TERMINAL-ID".to_string());
                let method = match step {
                    ScriptStep::TerminalOutput { .. } => "terminal/output",
                    ScriptStep::TerminalWaitForExit { .. } => "terminal/wait_for_exit",
                    ScriptStep::TerminalKill { .. } => "terminal/kill",
                    ScriptStep::TerminalRelease { .. } => "terminal/release",
                    _ => unreachable!(),
                };
                (
                    method,
                    json!({ "sessionId": session_id, "terminalId": tid }),
                )
            }
        };

        let request_id = 9000 + i as u64;
        let (tx, rx) = oneshot::channel::<RecordedReply>();
        waiters
            .lock()
            .unwrap()
            .insert(request_id, (method.to_string(), tx));

        write_line(
            &writer,
            &json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "method": method,
                "params": params,
            }),
        )
        .await;

        let reply = match rx.await {
            Ok(reply) => reply,
            Err(_) => RecordedReply {
                method: method.to_string(),
                request_id,
                response: None,
                error: Some(json!({"code": -32000, "message": "response channel closed"})),
            },
        };

        if method == "terminal/create" {
            if let Some(tid) = reply
                .response
                .as_ref()
                .and_then(|r| r.get("terminalId"))
                .and_then(|t| t.as_str())
            {
                terminal_ids.push(tid.to_string());
            }
        }

        replies.lock().unwrap().push(reply);
    }
}

async fn run(
    server_read: DuplexStream,
    writer: Arc<AsyncMutex<DuplexStream>>,
    logged_methods: Arc<Mutex<Vec<String>>>,
    last_params: Arc<Mutex<HashMap<String, Value>>>,
    recorded_replies: Arc<Mutex<Vec<RecordedReply>>>,
    waiters: Waiter,
    behavior: Behavior,
) {
    let mut lines = BufReader::new(server_read).lines();
    let mut pending_prompt: Option<(u64, String)> = None;
    let mut deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    _ => break, // EOF or error — the server exits.
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let method = msg.get("method").and_then(|m| m.as_str()).map(|s| s.to_string());
                let id = msg.get("id").cloned();

                match (method, id) {
                    (Some(method), Some(id)) => {
                        logged_methods.lock().unwrap().push(method.clone());
                        if let Some(params) = msg.get("params") {
                            last_params
                                .lock()
                                .unwrap()
                                .insert(method.clone(), params.clone());
                        }
                        match method.as_str() {
                            "initialize" => {
                                let mut result = json!({
                                    "protocolVersion": 1,
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "sessionCapabilities": { "delete": {} },
                                    },
                                    "agentInfo": { "name": "fake-agent", "version": "1.0.0" },
                                    "authMethods": [],
                                });
                                // The steering extension advertises support
                                // at the top-level `_meta` of the result.
                                if behavior.steering_supported {
                                    result["_meta"] = json!({
                                        "steering": { "supported": true }
                                    });
                                }
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": result,
                                    }),
                                )
                                .await;
                            }
                            "session/new" => {
                                let mut result = json!({ "sessionId": "sess-1" });
                                if let Some(options) = &behavior.config_options {
                                    result["configOptions"] = options.clone();
                                }
                                write_line(
                                    &writer,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .await;
                            }
                            "session/set_config_option" => {
                                let config_id = msg
                                    .get("params")
                                    .and_then(|p| p.get("configId"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let value = msg
                                    .get("params")
                                    .and_then(|p| p.get("value"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                // Echo the full list back with the matching
                                // option's `currentValue` switched (the ACP
                                // spec requires the complete list).
                                let mut options = behavior.config_options.clone().unwrap_or_else(|| json!([]));
                                if let Some(options_arr) = options.as_array_mut() {
                                    for option in options_arr.iter_mut() {
                                        if option.get("id").and_then(|i| i.as_str()) == Some(config_id.as_str()) {
                                            option["currentValue"] = json!(value);
                                        }
                                    }
                                }
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "configOptions": options },
                                    }),
                                )
                                .await;
                            }
                            "session/load" => {
                                let sid = msg
                                    .get("params")
                                    .and_then(|p| p.get("sessionId"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                // Replay the stored history first (updates
                                // before the response), the way a real agent
                                // does for a loaded session.
                                if let Some(replay) =
                                    behavior.replay.as_ref().filter(|r| r.session_id == sid)
                                {
                                    for notification in &replay.notifications {
                                        write_line(&writer, notification).await;
                                    }
                                }
                                let mut result = json!({ "sessionId": sid });
                                if let Some(options) = &behavior.config_options {
                                    result["configOptions"] = options.clone();
                                }
                                write_line(
                                    &writer,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .await;
                            }
                            "session/prompt" => {
                                let session_id = msg
                                    .get("params")
                                    .and_then(|p| p.get("sessionId"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                // Send two chunks, with a small gap between
                                // them to model a real streamed turn.
                                for chunk in ["Hello", " world"] {
                                    write_line(
                                        &writer,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": {
                                                    "sessionUpdate": "agent_message_chunk",
                                                    "content": { "type": "text", "text": chunk },
                                                },
                                            },
                                        }),
                                    )
                                    .await;
                                    sleep(Duration::from_millis(20)).await;
                                }
                                // Any scripted usage_update payloads, wrapped
                                // for this session (each entry is the update
                                // object; see Behavior::usage_updates).
                                for update in &behavior.usage_updates {
                                    write_line(
                                        &writer,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": update,
                                            },
                                        }),
                                    )
                                    .await;
                                }
                                // Any scripted plan payloads, wrapped the same
                                // way (see Behavior::plan_updates).
                                for update in &behavior.plan_updates {
                                    write_line(
                                        &writer,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": update,
                                            },
                                        }),
                                    )
                                    .await;
                                }
                                if !behavior.script.is_empty() {
                                    let writer2 = writer.clone();
                                    let replies2 = recorded_replies.clone();
                                    let waiters2 = waiters.clone();
                                    let session_id2 = session_id.clone();
                                    let script = behavior.script.clone();
                                    tokio::spawn(async move {
                                        run_script(
                                            writer2,
                                            replies2,
                                            waiters2,
                                            session_id2,
                                            script,
                                        )
                                        .await;
                                    });
                                }
                                if behavior.wait_for_cancel {
                                    pending_prompt = Some((id.as_u64().unwrap(), session_id));
                                    deadline = Some(
                                        Instant::now() + behavior.cancel_window.unwrap_or(Duration::from_secs(2)),
                                    );
                                } else {
                                    write_line(
                                        &writer,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "stopReason": "end_turn" },
                                        }),
                                    )
                                    .await;
                                }
                            }
                            "session/delete" => {
                                write_line(
                                    &writer,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                                )
                                .await;
                            }
                            "_session/steering" => {
                                let result = behavior.steering_result.clone().unwrap_or_else(|| {
                                    json!({ "outcome": "promptRequired", "reason": "noRunningTurn" })
                                });
                                write_line(
                                    &writer,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .await;
                            }
                            _ => {
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": -32601, "message": "method not found" },
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    (Some(method), None) => {
                        logged_methods.lock().unwrap().push(method.clone());
                        if method == "session/cancel" {
                            if let Some((prompt_id, _session_id)) = pending_prompt.take() {
                                deadline = None;
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": prompt_id,
                                        "result": { "stopReason": "cancelled" },
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    (None, Some(id)) => {
                        // Response to one of the fake's own scripted requests
                        // (fs/*, terminal/*). Route it to the waiting script task.
                        if let Some(id_u64) = id.as_u64() {
                            let tx = waiters.lock().unwrap().remove(&id_u64);
                            if let Some((method, tx)) = tx {
                                let reply = RecordedReply {
                                    method,
                                    request_id: id_u64,
                                    response: msg.get("result").cloned(),
                                    error: msg.get("error").cloned(),
                                };
                                let _ = tx.send(reply);
                            }
                        }
                    }
                    (None, None) => {}
                }
            }
            _ = async {
                if let Some(d) = deadline {
                    sleep_until(d).await;
                }
            }, if deadline.is_some() => {
                if let Some((prompt_id, _session_id)) = pending_prompt.take() {
                    deadline = None;
                    write_line(
                        &writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": prompt_id,
                            "result": { "stopReason": "end_turn" },
                        }),
                    )
                    .await;
                }
            }
        }
    }
}

/// Sleeps until the deadline.
async fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        sleep(deadline - now).await;
    }
}
