//! A scriptable in-process fake ACP agent.
//!
//! Sits between the client and the transport over two `tokio::io::duplex`
//! pairs (no subprocess). Configurable behavior so tests can exercise
//! framing, id correlation, streamed chunks, cancellation and the fs/terminal
//! stub path.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

/// What the fake does for one test.
#[derive(Debug, Clone, Copy)]
pub struct Behavior {
    /// The prompt handler waits for a `session/cancel` notification (bounded by
    /// `cancel_window`) before responding. Without this, it responds `end_turn`
    /// immediately after the chunks.
    pub wait_for_cancel: bool,
    /// The fake sends `fs/read_text_file` during the first `session/prompt`.
    pub send_fs_request: bool,
    /// How long the prompt handler waits for a cancel before responding.
    pub cancel_window: Duration,
}

impl Default for Behavior {
    fn default() -> Self {
        Behavior {
            wait_for_cancel: false,
            send_fs_request: false,
            cancel_window: Duration::from_secs(2),
        }
    }
}

/// What the client sent back for the fake's `fs/read_text_file` request.
#[derive(Debug, Clone)]
pub struct FsResponseRecord {
    /// The `result` value, if the client sent a success.
    pub response: Option<Value>,
    /// The `error` value, if the client sent a failure.
    pub error: Option<Value>,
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
    /// Receives the client's response to the fake's `fs/read_text_file`
    /// request (only when `Behavior::send_fs_request` was set).
    pub fs_response: Option<oneshot::Receiver<FsResponseRecord>>,
    /// Every method the client sent us (requests and notifications), in order.
    pub logged_methods: Arc<Mutex<Vec<String>>>,
}

/// Writes one line to the fake's stdout (the client's stdin is separate).
async fn write_line(writer: &Arc<AsyncMutex<DuplexStream>>, value: &Value) {
    let line = serde_json::to_string(value).unwrap();
    let mut guard = writer.lock().await;
    let _ = guard.write_all(line.as_bytes()).await;
    let _ = guard.write_all(b"\n").await;
    let _ = guard.flush().await;
}

/// Spawns the fake agent. The returned `FakeAgent` holds the two client-side
/// pipes (owned by the transport) plus assertion handles.
pub async fn spawn_fake(behavior: Behavior) -> FakeAgent {
    let (client_stdin, server_read) = tokio::io::duplex(8192);
    let (server_write, client_stdout) = tokio::io::duplex(8192);
    let writer = Arc::new(AsyncMutex::new(server_write));

    let logged_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let logged_in_task = logged_methods.clone();

    let (fs_pending, fs_response_rx) = if behavior.send_fs_request {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let join = tokio::spawn(async move {
        run(server_read, writer, logged_in_task, fs_pending, behavior).await;
    });

    FakeAgent {
        client_stdin,
        client_stdout,
        join,
        fs_response: fs_response_rx,
        logged_methods,
    }
}

async fn run(
    server_read: DuplexStream,
    writer: Arc<AsyncMutex<DuplexStream>>,
    logged_methods: Arc<Mutex<Vec<String>>>,
    fs_pending: Option<oneshot::Sender<FsResponseRecord>>,
    behavior: Behavior,
) {
    let mut lines = BufReader::new(server_read).lines();
    let mut prompt_fs: Option<(u64, oneshot::Sender<FsResponseRecord>)> =
        fs_pending.map(|tx| (9001, tx));
    let mut fs_sent = false;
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
                        match method.as_str() {
                            "initialize" => {
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": 1,
                                            "agentCapabilities": {
                                                "loadSession": true,
                                                "sessionCapabilities": { "delete": {} },
                                            },
                                            "agentInfo": { "name": "fake-agent", "version": "1.0.0" },
                                            "authMethods": [],
                                        }
                                    }),
                                )
                                .await;
                            }
                            "session/new" => {
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "sessionId": "sess-1" },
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
                                write_line(
                                    &writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "sessionId": sid },
                                    }),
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
                                if behavior.send_fs_request && !fs_sent {
                                    fs_sent = true;
                                    if let Some((fs_id, _tx)) = &prompt_fs {
                                        let fs_id = *fs_id;
                                        write_line(
                                            &writer,
                                            &json!({
                                                "jsonrpc": "2.0",
                                                "id": fs_id,
                                                "method": "fs/read_text_file",
                                                "params": { "sessionId": session_id, "path": "/tmp/fake.txt" },
                                            }),
                                        )
                                        .await;
                                    }
                                }
                                if behavior.wait_for_cancel {
                                    pending_prompt = Some((id.as_u64().unwrap(), session_id));
                                    deadline = Some(Instant::now() + behavior.cancel_window);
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
                        // Response to one of the fake's own requests
                        // (fs/read_text_file). Route it to the test.
                        let matches = prompt_fs
                            .as_ref()
                            .is_some_and(|(fs_id, _tx)| Some(*fs_id) == id.as_u64());
                        if matches {
                            if let Some((_, tx)) = prompt_fs.take() {
                                let _ = tx.send(FsResponseRecord {
                                    response: msg.get("result").cloned(),
                                    error: msg.get("error").cloned(),
                                });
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

    // The log was accumulated in place; nothing to flush.
}

/// Sleeps until the deadline.
async fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        sleep(deadline - now).await;
    }
}
