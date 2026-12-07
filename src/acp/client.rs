//! The `AcpClient` facade: a thin, typed wrapper over the [`Transport`].
//!
//! Implements the client→agent methods from the ACP protocol (protocol
//! version 1): `initialize`, `session/new`, `session/load`, `session/prompt`,
//! `session/cancel` and `session/delete`. The fs/terminal handlers (Plan 03)
//! are implemented for real (Plan 03).
//!
//! Also owns the two pieces of client-side state the fs/terminal tools need:
//! the [`SessionTable`] (session id to workspace root) and the
//! [`TerminalRegistry`] (live terminal entries). `new_session`/`load_session`
//! record the cwd; the handlers are built from the same tables.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::events::{PromptEvent, parse_update};
use super::tools::{SessionTable, terminal::TerminalRegistry};
use super::transport::{DEFAULT_TIMEOUT, Transport, TransportError};

/// The `initialize` result, parsed and verified.
#[derive(Debug, Clone, PartialEq)]
pub struct InitializeResult {
    pub protocol_version: u64,
    pub agent_capabilities: Value,
    pub agent_info: Value,
    pub auth_methods: Value,
    /// Whether the agent advertises the mid-turn steering extension (top-level
    /// `_meta.steering.supported` in the `initialize` result).
    pub steering_supported: bool,
}

/// One `select`-type session config option advertised by the agent in the
/// `configOptions` of a `session/new`, `session/load` or
/// `session/set_config_option` response (the ACP spec's "Session Config
/// Options"): the model selector, the reasoning-level selector, etc. The
/// client renders them as pickers and switches values with
/// [`AcpClient::set_config_option`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigOption {
    /// The stable option id (e.g. `"model"`, `"thought_level"`).
    pub id: String,
    /// The human-readable label.
    pub name: String,
    /// An optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// The grouping category (e.g. `"model"`, `"thought_level"`).
    #[serde(default)]
    pub category: String,
    /// The currently selected value — always one of `options` (the agent
    /// falls back to its default for stale selections).
    #[serde(rename = "currentValue", default)]
    pub current_value: String,
    /// The selectable values.
    #[serde(default)]
    pub options: Vec<ConfigSelectOption>,
}

impl ConfigOption {
    /// Finds a config option by `id` in a parsed list.
    pub fn find<'a>(options: &'a [ConfigOption], id: &str) -> Option<&'a ConfigOption> {
        options.iter().find(|option| option.id == id)
    }

    /// Whether the option offers at least one selectable value.
    pub fn is_selectable(&self) -> bool {
        !self.options.is_empty()
    }
}

/// One selectable value of a [`ConfigOption`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigSelectOption {
    /// The value to send to `session/set_config_option`.
    pub value: String,
    /// The human-readable label.
    pub name: String,
    /// An optional description.
    #[serde(default)]
    pub description: Option<String>,
}

/// The `session/new` / `session/load` result: the session id plus the config
/// options the agent advertises for the session (empty for agents that do
/// not offer any).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    /// The session id (from the response's `sessionId`).
    pub session_id: String,
    /// The advertised `configOptions` (parsed; empty when absent or
    /// malformed).
    pub config_options: Vec<ConfigOption>,
}

/// The outcome of a [`AcpClient::steer_session`] request (the mid-turn
/// steering extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteeringOutcome {
    /// The message joined the running turn.
    Injected,
    /// The turn had already settled and the agent started a new detached one
    /// (the legacy behavior; snail re-sends via `session/prompt` so it owns
    /// the turn).
    StartedNewTurn,
    /// The turn had already settled; the message was NOT consumed and the
    /// client owns delivery via an ordinary `session/prompt`. Also the
    /// reading for any unknown `outcome` value — the safe fallback.
    PromptRequired,
}

/// Stream of typed events from a `session/prompt` turn.
///
/// Event ordering is the order in which the agent emits them (the terminal
/// [`PromptEvent::StopReason`] or [`PromptEvent::Error`] arrives last, then
/// the channel closes). Dropping the stream aborts the internal pump task.
#[derive(Debug)]
pub struct PromptStream {
    receiver: mpsc::Receiver<PromptEvent>,
    pump: Option<tokio::task::JoinHandle<()>>,
}

impl PromptStream {
    /// Receives the next event. Returns `None` once the channel closes
    /// (after the terminal `StopReason` or `Error`).
    pub async fn next(&mut self) -> Option<PromptEvent> {
        self.receiver.recv().await
    }
}

impl Drop for PromptStream {
    fn drop(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }
}

/// How long the replay drain waits for the next `session/update` before
/// considering the history complete (see [`AcpClient::load_session`]).
const REPLAY_QUIET_PERIOD: Duration = Duration::from_millis(250);

/// How long a `_session/steering` request may take before snail gives up on
/// it (see [`AcpClient::steer_session`]).
const STEERING_TIMEOUT: Duration = Duration::from_secs(10);

/// The async client facade. Cheap to clone (the inner state is shared).
#[derive(Clone)]
pub struct AcpClient {
    inner: Arc<AcpInner>,
}

struct AcpInner {
    transport: Transport,
    session_table: SessionTable,
    terminal_registry: TerminalRegistry,
    tool_policy: crate::acp::tools::ToolPolicy,
    /// The `mcpServers` advertised on `session/new` / `session/load` (the
    /// client-hosted MCP server pattern; see [`AcpClient::set_mcp_servers`]).
    mcp_servers: Mutex<Vec<Value>>,
    shut_down: AtomicBool,
}

impl AcpClient {
    /// Creates a facade over the given transport.
    pub fn new(transport: Transport) -> Self {
        Self {
            inner: Arc::new(AcpInner {
                transport,
                session_table: SessionTable::new(),
                terminal_registry: TerminalRegistry::new(),
                tool_policy: crate::acp::tools::ToolPolicy::new(),
                mcp_servers: Mutex::new(Vec::new()),
                shut_down: AtomicBool::new(false),
            }),
        }
    }

    /// The underlying transport (e.g. to register fs/terminal handlers).
    pub fn transport(&self) -> Transport {
        self.inner.transport.clone()
    }

    /// The session-id → workspace root table the fs/terminal handlers read.
    pub fn workspace_table(&self) -> SessionTable {
        self.inner.session_table.clone()
    }

    /// The live-terminal registry the terminal handlers use.
    pub fn terminal_registry(&self) -> TerminalRegistry {
        self.inner.terminal_registry.clone()
    }

    /// The shared tool sandbox policy (plan mode). The TUI flips it; the
    /// fs/terminal handlers enforce it.
    pub fn tool_policy(&self) -> crate::acp::tools::ToolPolicy {
        self.inner.tool_policy.clone()
    }

    /// Registers the MCP servers to advertise on `session/new` and
    /// `session/load` (the client-hosted MCP server pattern: the agent
    /// connects to servers the client provides). Replaces any previous list;
    /// an empty list means "advertise nothing".
    pub fn set_mcp_servers(&self, servers: Vec<Value>) {
        let mut guard = self.inner.mcp_servers.lock().expect("mcp_servers lock");
        *guard = servers;
    }

    /// Sends `initialize`, verifies the agent's response and returns the
    /// negotiated capabilities and agent info.
    pub async fn initialize(&self) -> Result<InitializeResult, TransportError> {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": true, "writeTextFile": true },
                "terminal": true,
            },
            "clientInfo": {
                "name": "snail",
                "title": "Snail",
            },
        });

        let result = self
            .inner
            .transport
            .send_request_and_wait("initialize", &params, DEFAULT_TIMEOUT)
            .await?;

        let protocol_version = result
            .get("protocolVersion")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                TransportError::Protocol("initialize response is missing protocolVersion".into())
            })?;
        if protocol_version != 1 {
            return Err(TransportError::Protocol(format!(
                "unsupported protocol version {protocol_version} (client speaks 1)"
            )));
        }
        let agent_info = result.get("agentInfo").cloned().ok_or_else(|| {
            TransportError::Protocol("initialize response is missing agentInfo".into())
        })?;
        let agent_capabilities = result
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        let auth_methods = result
            .get("authMethods")
            .cloned()
            .unwrap_or(Value::Array(vec![]));

        // The steering extension advertises support at the TOP-LEVEL `_meta`
        // of the initialize result (a sibling of `agentCapabilities`).
        let steering_supported = result
            .get("_meta")
            .and_then(|meta| meta.get("steering"))
            .and_then(|steering| steering.get("supported"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        Ok(InitializeResult {
            protocol_version,
            agent_capabilities,
            agent_info,
            auth_methods,
            steering_supported,
        })
    }

    /// Sends `session/new` for the given working directory. The cwd is
    /// recorded in the session table so the fs/terminal handlers can confine
    /// paths to it. Any servers registered via [`AcpClient::set_mcp_servers`]
    /// are advertised in the `mcpServers` parameter (omitted when empty).
    /// The result carries the session id plus the `configOptions` the agent
    /// advertises for the session (model / reasoning selectors).
    pub async fn new_session(&self, cwd: &str) -> Result<SessionInfo, TransportError> {
        let mut params = json!({"cwd": cwd});
        if let Some(servers) = mcp_servers_param(&self.inner.mcp_servers) {
            params["mcpServers"] = servers;
        }
        let result = self
            .inner
            .transport
            .send_request_and_wait("session/new", &params, DEFAULT_TIMEOUT)
            .await?;
        let session_id = result_session_id(&result)?;
        self.inner.session_table.insert(&session_id, cwd);
        Ok(SessionInfo {
            session_id,
            config_options: result_config_options(&result),
        })
    }

    /// Sends `session/load` for an existing session (optionally with a cwd)
    /// and returns the [`SessionInfo`] (id plus advertised config options)
    /// and the history the agent replayed.
    ///
    /// Per ACP, an agent that supports `loadSession` replays the stored
    /// history as ordinary `session/update` notifications around the response.
    /// This subscribes to updates *before* sending the request (so nothing is
    /// lost), awaits the response, then drains the updates until the agent goes
    /// quiet for [`REPLAY_QUIET_PERIOD`]. Events are filtered to the loaded
    /// session; agents that do not replay simply yield an empty vector.
    pub async fn load_session(
        &self,
        session_id: &str,
        cwd: Option<&str>,
    ) -> Result<(SessionInfo, Vec<PromptEvent>), TransportError> {
        let mut params = json!({"sessionId": session_id});
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        // Re-register the client-hosted MCP servers so the agent reconnects
        // to them for the loaded session (omitted when none are set).
        if let Some(servers) = mcp_servers_param(&self.inner.mcp_servers) {
            params["mcpServers"] = servers;
        }
        // Subscribe BEFORE sending so no replayed update is lost.
        let mut updates = self.inner.transport.updates();
        let result = self
            .inner
            .transport
            .send_request_and_wait("session/load", &params, DEFAULT_TIMEOUT)
            .await?;
        let loaded_id = result_session_id(&result)?;
        if let Some(cwd) = cwd {
            self.inner.session_table.insert(&loaded_id, cwd);
        }

        // Drain the replay: every update for this session until the agent goes
        // quiet (or the transport closes).
        let mut replay = Vec::new();
        loop {
            match tokio::time::timeout(REPLAY_QUIET_PERIOD, updates.recv()).await {
                Ok(Ok(notif)) => {
                    if let Some(event) = parse_update(&notif, session_id) {
                        replay.push(event);
                    }
                }
                // Lagged: some updates were skipped (slow consumer); carry on.
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                // Quiet (or transport closed): the replay is complete.
                _ => break,
            }
        }
        Ok((
            SessionInfo {
                session_id: loaded_id,
                config_options: result_config_options(&result),
            },
            replay,
        ))
    }

    /// Sends `session/set_config_option` (switching one advertised config
    /// option, e.g. `model` or `thought_level`, to `value`) and returns the
    /// agent's complete updated `configOptions` list — the ACP spec requires
    /// the full list in the response so dependent options can change.
    pub async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<ConfigOption>, TransportError> {
        let params = json!({
            "sessionId": session_id,
            "configId": config_id,
            "value": value,
        });
        let result = self
            .inner
            .transport
            .send_request_and_wait("session/set_config_option", &params, DEFAULT_TIMEOUT)
            .await?;
        Ok(result_config_options(&result))
    }

    /// Sends `session/prompt` and returns a stream of typed events.
    ///
    /// Updates are subscribed to before the request is sent, so no chunk is
    /// lost. The turn has no fixed timeout (it may run for as long as the
    /// agent needs; cancel with [`AcpClient::cancel_session`]). The terminal
    /// event is [`PromptEvent::StopReason`] or [`PromptEvent::Error`]
    /// (transport failure, malformed response); the channel then closes.
    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
    ) -> Result<PromptStream, TransportError> {
        let params = json!({"sessionId": session_id, "prompt": text});
        // Subscribe BEFORE sending so no update is lost.
        let updates = self.inner.transport.updates();
        let pending = self
            .inner
            .transport
            .prepare_request("session/prompt", &params)
            .await?;
        let (tx, rx) = mpsc::channel(256);
        let session_id = session_id.to_string();

        let pump = tokio::spawn(async move {
            // No timeout on `session/prompt`: the agent's turn may run for
            // many minutes by design. The turn ends via the response, a
            // `session/cancel`, or the transport closing (server died) — the
            // latter resolves `pending` with `Closed` and ends the stream.
            let mut pending = Box::pin(pending);
            let mut updates = updates;
            loop {
                tokio::select! {
                    notif = updates.recv() => {
                        match notif {
                            Ok(notif) => {
                                if let Some(event) = parse_update(&notif, &session_id) {
                                    if tx.send(event).await.is_err() {
                                        return; // receiver dropped (stream aborted)
                                    }
                                }
                            }
                            // Lagged: some updates were dropped because the caller is
                            // slow; carry on (they are skipped, not lost silently).
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            // Transport closed: fall through to finalize via the
                            // pending future (it will resolve with `Closed`).
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    result = &mut pending => {
                        // The response can overtake `session/update`
                        // notifications that were already broadcast: when the
                        // pump isn't polled between them, both branches are
                        // ready and `select!` may take the response first,
                        // silently dropping the buffered updates. Drain them
                        // before emitting the terminal event so every update
                        // the agent sent before its response is delivered.
                        while let Ok(notif) = updates.try_recv() {
                            if let Some(event) = parse_update(&notif, &session_id) {
                                if tx.send(event).await.is_err() {
                                    return; // receiver dropped (stream aborted)
                                }
                            }
                        }
                        let event = match result {
                            Err(_recv) => PromptEvent::Error { message: "transport closed".to_string() },
                            Ok(Ok(response)) => parse_stop_reason(&response),
                            Ok(Err(err)) => PromptEvent::Error { message: err.to_string() },
                        };
                        let _ = tx.send(event).await;
                        return;
                    }
                }
            }
        });

        Ok(PromptStream {
            receiver: rx,
            pump: Some(pump),
        })
    }

    /// Sends `session/cancel` (fire-and-forget notification — no response).
    pub async fn cancel_session(&self, session_id: &str) -> Result<(), TransportError> {
        self.inner
            .transport
            .send_notification("session/cancel", &json!({"sessionId": session_id}))
            .await
    }

    /// Sends a `_session/steering` request (the mid-turn steering extension):
    /// delivers `text` to the session's running turn. Only meaningful when
    /// the agent advertised support via `_meta.steering` in `initialize`.
    ///
    /// An unknown `outcome` value is read as [`SteeringOutcome::PromptRequired`]
    /// — the safe fallback: the message was not consumed and the client owns
    /// delivery. The timeout is deliberately far below [`DEFAULT_TIMEOUT`]:
    /// a supporting agent answers promptly, a non-supporting one may never
    /// answer, and the caller falls back to queueing on error.
    pub async fn steer_session(
        &self,
        session_id: &str,
        text: &str,
    ) -> Result<SteeringOutcome, TransportError> {
        let params = json!({"sessionId": session_id, "prompt": text});
        let result = self
            .inner
            .transport
            .send_request_and_wait("_session/steering", &params, STEERING_TIMEOUT)
            .await?;
        let outcome = result.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
        Ok(match outcome {
            "injected" => SteeringOutcome::Injected,
            "startedNewTurn" => SteeringOutcome::StartedNewTurn,
            _ => SteeringOutcome::PromptRequired,
        })
    }

    /// Sends `session/delete` and best-effort awaits the response (short
    /// timeout, errors swallowed — the session is gone server-side whether or
    /// not this call sees the result).
    pub async fn delete_session(&self, session_id: &str) -> Result<(), TransportError> {
        let result = self
            .inner
            .transport
            .send_request_and_wait(
                "session/delete",
                &json!({"sessionId": session_id}),
                Duration::from_secs(10),
            )
            .await;
        // Best-effort: swallow protocol errors and timeouts. The spec only
        // guarantees that deleting an unknown/already-deleted session succeeds.
        let _ = result;
        Ok(())
    }

    /// Aborts the dispatcher and closes the transport. Safe to call more than
    /// once. The agent subprocess is NOT killed here — use the launcher's
    /// shutdown for that.
    pub async fn shutdown(&self) {
        self.inner.shut_down.store(true, Ordering::SeqCst);
        self.inner.transport.shutdown().await;
    }

    /// Returns true after `shutdown()` has been called.
    pub fn is_shut_down(&self) -> bool {
        self.inner.shut_down.load(Ordering::SeqCst)
    }
}

/// The registered `mcpServers` as a JSON array, or `None` when empty (the
/// parameter is then omitted entirely).
fn mcp_servers_param(mcp_servers: &Mutex<Vec<Value>>) -> Option<Value> {
    let guard = mcp_servers.lock().expect("mcp_servers lock");
    if guard.is_empty() {
        None
    } else {
        Some(Value::Array(guard.clone()))
    }
}

/// Parses the `configOptions` array of a session response. A missing or
/// malformed list yields an empty vector: agents that do not advertise
/// config options remain fully functional.
fn result_config_options(result: &Value) -> Vec<ConfigOption> {
    result
        .get("configOptions")
        .and_then(|options| serde_json::from_value::<Vec<ConfigOption>>(options.clone()).ok())
        .unwrap_or_default()
}

/// Parses a `{sessionId: ...}` response, returning the id.
fn result_session_id(result: &Value) -> Result<String, TransportError> {
    result
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| TransportError::Protocol("response is missing sessionId".into()))
}

/// Maps a `session/prompt` response to a terminal event.
fn parse_stop_reason(response: &Value) -> PromptEvent {
    match response.get("stopReason").and_then(|s| s.as_str()) {
        Some(reason) => PromptEvent::StopReason {
            stop_reason: reason.to_string(),
        },
        None => PromptEvent::Error {
            message: "malformed prompt response: missing stopReason".to_string(),
        },
    }
}
