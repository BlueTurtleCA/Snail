//! Line-delimited JSON-RPC transport over stdio-style byte streams.
//!
//! The transport owns:
//! - the request/response plumbing for an agent subprocess (framing,
//!   id correlation via `oneshot` channels, per-request timeouts),
//! - a dispatcher task that reads the agent's stdout one JSON object per line,
//! - a broadcast channel for notifications (`session/update` and anything else),
//! - a handler registry for agent→client requests (`fs/*`, `terminal/*`).
//!
//! The byte streams are boxed trait objects so the same code runs in production
//! (`tokio::process::ChildStdin`/`ChildStdout`) and in tests (in-process
//! `tokio::io::duplex` pairs, no subprocess).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio::task::AbortHandle;

/// A boxed future used for agent→client request handlers.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Handler for an agent→client request (`fs/read_text_file`, `terminal/create`, ...).
/// Receives the raw `params` value; returns the response `result` value.
pub type MethodHandler =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync + 'static>;

/// The default per-request timeout (matches Terrapin's own 120 s client-channel timeout).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Errors surfaced by the transport.
#[derive(Debug)]
pub enum TransportError {
    /// An underlying I/O failure on the pipes (child closed its end).
    Io(String),
    /// A request timed out before the agent answered.
    Timeout { method: String, timeout: Duration },
    /// The agent closed its stdout (the process exited).
    AgentExited,
    /// The transport was shut down.
    Closed,
    /// The agent replied with an error, or a line was not parseable JSON.
    Protocol(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Io(message) => write!(f, "I/O error: {message}"),
            TransportError::Timeout { method, timeout } => {
                write!(f, "timed out after {timeout:?} waiting for `{method}`")
            }
            TransportError::AgentExited => write!(f, "agent exited (stdout closed)"),
            TransportError::Closed => write!(f, "transport is closed"),
            TransportError::Protocol(message) => write!(f, "protocol error: {message}"),
        }
    }
}

impl std::error::Error for TransportError {}

type PendingResult = Result<Value, TransportError>;

struct TransportInner {
    /// `None` after `shutdown()`; further writes fail with `Closed`.
    stdin: Mutex<Option<BufWriter<Box<dyn AsyncWrite + Send + Unpin>>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<PendingResult>>>,
    handlers: Mutex<HashMap<String, MethodHandler>>,
    updates_tx: broadcast::Sender<Value>,
    abort: std::sync::Mutex<Option<AbortHandle>>,
    next_id: AtomicU64,
    dropped_lines: AtomicUsize,
    requests_sent: AtomicU64,
}

/// The transport handle. Cheap to clone; all state is shared.
///
/// The dispatcher task is spawned lazily on construction; drop the handle and
/// the stream to stop it, or call `shutdown()` explicitly.
#[derive(Clone)]
pub struct Transport {
    inner: Arc<TransportInner>,
}

impl Transport {
    /// Creates a transport over the given byte streams and starts the dispatcher.
    ///
    /// Panics if called outside a tokio runtime.
    pub fn new(
        stdin: impl AsyncWrite + Send + Unpin + 'static,
        stdout: impl AsyncRead + Send + Unpin + 'static,
    ) -> Self {
        let (updates_tx, _) = broadcast::channel(256);
        let inner = Arc::new(TransportInner {
            stdin: Mutex::new(Some(BufWriter::new(
                Box::new(stdin) as Box<dyn AsyncWrite + Send + Unpin>
            ))),
            pending: Mutex::new(HashMap::new()),
            handlers: Mutex::new(HashMap::new()),
            updates_tx,
            abort: std::sync::Mutex::new(None),
            next_id: AtomicU64::new(1),
            dropped_lines: AtomicUsize::new(0),
            requests_sent: AtomicU64::new(0),
        });
        let abort = spawn_dispatcher(
            Box::new(stdout) as Box<dyn AsyncRead + Send + Unpin>,
            inner.clone(),
        );
        *inner.abort.lock().expect("abort lock") = Some(abort);
        Self { inner }
    }

    /// Sends a notification (no response expected).
    pub async fn send_notification(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<(), TransportError> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        write_line(&self.inner, &message).await
    }

    /// Sends a request and returns the receiver for its response.
    ///
    /// The caller is responsible for awaiting the receiver (with a timeout).
    /// Cheaper than `send_request_and_wait` for callers that also want to
    /// listen for notifications concurrently.
    pub async fn prepare_request(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<oneshot::Receiver<PendingResult>, TransportError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner.requests_sent.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(err) = write_line(&self.inner, &message).await {
            self.inner.pending.lock().await.remove(&id);
            return Err(err);
        }
        Ok(rx)
    }

    /// Sends a request and awaits its response (with a timeout).
    pub async fn send_request_and_wait(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let rx = self.prepare_request(method, params).await?;
        let result = tokio::time::timeout(timeout, rx).await;
        match result {
            Err(_) => Err(TransportError::Timeout {
                method: method.to_string(),
                timeout,
            }),
            Ok(Err(_recv)) => Err(TransportError::Closed),
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(err))) => Err(err),
        }
    }

    /// Subscribes to raw notifications coming from the agent.
    ///
    /// Notifications are only broadcast to *current* subscribers; callers
    /// should subscribe before sending the request that triggers them.
    pub fn updates(&self) -> broadcast::Receiver<Value> {
        self.inner.updates_tx.subscribe()
    }

    /// Registers a handler for an agent→client request.
    pub async fn register_handler(&self, method: &str, handler: MethodHandler) {
        self.inner
            .handlers
            .lock()
            .await
            .insert(method.to_string(), handler);
    }

    /// Number of unparseable lines dropped by the dispatcher so far.
    pub fn dropped_lines(&self) -> usize {
        self.inner.dropped_lines.load(Ordering::SeqCst)
    }

    /// Number of client requests sent so far.
    pub fn requests_sent(&self) -> u64 {
        self.inner.requests_sent.load(Ordering::SeqCst)
    }

    /// Aborts the dispatcher, closes the stdin pipe, and resolves all pending
    /// requests as `Closed`. Safe to call more than once and from drop.
    pub async fn shutdown(&self) {
        if let Some(abort) = self.inner.abort.lock().expect("abort lock").take() {
            abort.abort();
        }
        let writer = self.inner.stdin.lock().await.take();
        drop(writer);
        let mut pending = self.inner.pending.lock().await;
        for (_id, tx) in pending.drain() {
            let _ = tx.send(Err(TransportError::Closed));
        }
    }
}

/// Spawns the background task that reads the agent's stdout.
///
/// Returns the task's abort handle (the task is `Send` and owned by the runtime).
fn spawn_dispatcher(
    stdout: Box<dyn AsyncRead + Send + Unpin>,
    inner: Arc<TransportInner>,
) -> AbortHandle {
    let task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                // Clean EOF (agent exited) or an unreadable stream — end the reader.
                Ok(None) => break,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(_) => {
                    inner.dropped_lines.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
            };
            handle_message(&inner, message).await;
        }
        // The agent exited: fail everything still in flight.
        let mut pending = inner.pending.lock().await;
        for (_id, tx) in pending.drain() {
            let _ = tx.send(Err(TransportError::AgentExited));
        }
    });
    task.abort_handle()
}

/// Routes one parsed message from the agent.
async fn handle_message(inner: &Arc<TransportInner>, message: Value) {
    let method = message
        .get("method")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());
    let has_id = message.get("id").map(|id| !id.is_null()).unwrap_or(false);

    match (method, has_id) {
        // Agent→client request (e.g. fs/*, terminal/*): respond via a handler.
        (Some(method), true) => {
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let inner2 = inner.clone();
            let handler = inner.handlers.lock().await.get(&method).cloned();
            match handler {
                Some(handler) => {
                    tokio::spawn(async move {
                        let result = handler(params).await;
                        let response = match result {
                            Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
                            Err(message) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32603, "message": message},
                            }),
                        };
                        let _ = write_line(&inner2, &response).await;
                    });
                }
                None => {
                    // No handler registered: reply -32601 (method not found).
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "method not found"},
                    });
                    let _ = write_line(inner, &response).await;
                }
            }
        }
        // Notification (no id): broadcast to subscribers.
        (Some(_), false) => {
            let _ = inner.updates_tx.send(message);
        }
        // Response (has id, no method): route to the waiting request by id.
        (None, true) => {
            if let Some(id) = message.get("id").and_then(|id| id.as_u64()) {
                let tx = inner.pending.lock().await.remove(&id);
                if let Some(tx) = tx {
                    let result = match (message.get("result"), message.get("error")) {
                        (Some(result), _) => Ok(result.clone()),
                        (None, Some(error)) => {
                            let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                            let message = error
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("unknown error");
                            let message = if code == 0 {
                                message.to_string()
                            } else {
                                format!("[{code}] {message}")
                            };
                            Err(TransportError::Protocol(message))
                        }
                        (None, None) => Err(TransportError::Protocol(
                            "response is missing both \"result\" and \"error\"".to_string(),
                        )),
                    };
                    let _ = tx.send(result);
                }
            }
        }
        // Empty or malformed message: count and drop.
        (None, false) => {
            inner.dropped_lines.fetch_add(1, Ordering::SeqCst);
        }
    }
}

async fn write_line(inner: &Arc<TransportInner>, value: &Value) -> Result<(), TransportError> {
    let line = serde_json::to_string(value)
        .map_err(|e| TransportError::Protocol(format!("failed to serialize: {e}")))?;
    let mut guard = inner.stdin.lock().await;
    let writer = guard.as_mut().ok_or(TransportError::Closed)?;
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|e| TransportError::Io(e.to_string()))?;
    writer
        .write_all(b"\n")
        .await
        .map_err(|e| TransportError::Io(e.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|e| TransportError::Io(e.to_string()))?;
    Ok(())
}
