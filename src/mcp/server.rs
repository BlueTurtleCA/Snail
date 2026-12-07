//! The in-process MCP server: line-delimited JSON-RPC 2.0 over a byte stream.
//!
//! One connection serves one agent's MCP session. The first line is a snail
//! handshake (`{"token": "..."}`) checked against the endpoint's per-session
//! token; everything after it is MCP (`initialize`, `tools/list`,
//! `tools/call`, `notifications/cancelled`, ...). `tools/call` parks the
//! request in the [`PromptHub`] until the TUI resolves it; a
//! `notifications/cancelled` (or a dropped connection) cancels it.
//!
//! [`McpEndpoint::spawn`] binds a loopback TCP listener and accepts
//! connections; the `mcp-bridge` tunnel ([`crate::mcp::bridge`]) is what the
//! agent actually launches.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::Mutex;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::mcp::tools::{
    PROTOCOL_VERSION, PromptBusy, PromptHub, PromptOutcome, parse_tool_call, tool_definitions,
    tool_result,
};

/// JSON-RPC error code for a cancelled request (implementation-defined; the
/// MCP spec leaves cancelled-request responses to the implementation).
pub const ERR_REQUEST_CANCELLED: i64 = -32800;

/// The name Snail's MCP server is registered under in `session/new`'s
/// `mcpServers` list.
pub const SERVER_NAME: &str = "snail";

/// Builds the `mcpServers` entry (stdio transport) advertising `endpoint` to
/// the agent: Snail re-invoked as the `mcp-bridge` tunnel.
pub fn bridge_entry(endpoint: &McpEndpoint) -> Result<Value, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to resolve the snail executable: {err}"))?;
    let command = exe
        .to_str()
        .ok_or_else(|| "the snail executable path is not valid Unicode".to_string())?
        .to_string();
    Ok(json!({
        "name": SERVER_NAME,
        "command": command,
        "args": [
            "mcp-bridge",
            "--port", endpoint.port().to_string(),
            "--token", endpoint.token().to_string(),
        ],
    }))
}

/// The MCP server bound to one [`PromptHub`].
#[derive(Clone)]
pub struct McpServer {
    hub: PromptHub,
}

impl McpServer {
    /// Creates a server over the given hub.
    pub fn new(hub: PromptHub) -> Self {
        Self { hub }
    }

    /// The prompt hub behind the server.
    pub fn hub(&self) -> &PromptHub {
        &self.hub
    }

    /// Serves one MCP connection: checks the bridge hello token, then handles
    /// JSON-RPC requests until the peer closes. Requests are handled
    /// concurrently; on EOF every prompt registered on this connection is
    /// cancelled.
    pub async fn serve_connection<R, W>(
        &self,
        reader: R,
        writer: W,
        token: &str,
    ) -> Result<(), String>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let mut lines = BufReader::new(reader).lines();
        let hello = loop {
            match lines.next_line().await {
                Ok(Some(line)) if !line.trim().is_empty() => break line,
                Ok(Some(_)) => continue,
                Ok(None) => return Err("connection closed before hello".to_string()),
                Err(err) => return Err(format!("failed to read hello: {err}")),
            }
        };
        let hello: Value = serde_json::from_str(hello.trim())
            .map_err(|_| "hello line is not valid JSON".to_string())?;
        if hello.get("token").and_then(Value::as_str) != Some(token) {
            return Err("hello token mismatch".to_string());
        }

        let writer = Arc::new(AsyncMutex::new(BufWriter::new(writer)));
        // MCP request id (stringified) -> prompt id, for `notifications/cancelled`.
        let requests: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));

        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(_) => {
                    let response = error_response(Value::Null, -32700, "parse error");
                    if write_json(&writer, &response).await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            let method = message
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_string);
            let id = message.get("id").cloned();
            let has_id = id.as_ref().is_some_and(|id| !id.is_null());

            match (method, has_id) {
                (Some(method), true) => {
                    let id = id.unwrap_or(Value::Null);
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    let server = self.clone();
                    let writer = Arc::clone(&writer);
                    let requests = Arc::clone(&requests);
                    tokio::spawn(async move {
                        let response = server.handle_request(&method, params, id, &requests).await;
                        let _ = write_json(&writer, &response).await;
                    });
                }
                (Some(method), false) if method == "notifications/cancelled" => {
                    if let Some(request_id) = message
                        .get("params")
                        .and_then(|params| params.get("requestId"))
                    {
                        let key = request_id.to_string();
                        let prompt_id = requests.lock().expect("requests lock").get(&key).copied();
                        if let Some(prompt_id) = prompt_id {
                            self.hub.cancel(prompt_id);
                        }
                    }
                }
                // Other notifications (`notifications/initialized`, ...): nothing to do.
                (Some(_), false) => {}
                // Responses are not expected from the client; ignore them.
                (None, _) => {}
            }
        }

        let remaining = std::mem::take(&mut *requests.lock().expect("requests lock"));
        for prompt_id in remaining.into_values() {
            self.hub.cancel(prompt_id);
        }
        Ok(())
    }

    async fn handle_request(
        &self,
        method: &str,
        params: Value,
        id: Value,
        requests: &Arc<Mutex<HashMap<String, u64>>>,
    ) -> Value {
        match method {
            "initialize" => result_response(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "snail", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "ping" => result_response(id, json!({})),
            "tools/list" => result_response(id, json!({"tools": tool_definitions()})),
            "tools/call" => self.handle_tool_call(params, id, requests).await,
            _ => error_response(id, -32601, format!("method not found: {method}")),
        }
    }

    async fn handle_tool_call(
        &self,
        params: Value,
        id: Value,
        requests: &Arc<Mutex<HashMap<String, u64>>>,
    ) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return error_response(id, -32602, "missing `name`");
        };
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        let request = match parse_tool_call(name, &arguments) {
            Ok(request) => request,
            Err(message) => return error_response(id, -32602, message),
        };
        let handle = match self.hub.begin(request.clone()) {
            Ok(handle) => handle,
            Err(PromptBusy) => {
                return error_response(id, -32603, PromptBusy.to_string());
            }
        };
        requests
            .lock()
            .expect("requests lock")
            .insert(id.to_string(), handle.id);

        let outcome = handle.wait().await;
        requests
            .lock()
            .expect("requests lock")
            .remove(&id.to_string());

        match outcome {
            PromptOutcome::Cancelled => {
                error_response(id, ERR_REQUEST_CANCELLED, "request cancelled")
            }
            PromptOutcome::Answered(answer) => match tool_result(&request, &answer) {
                Ok(result) => result_response(id, result),
                Err(message) => error_response(id, -32602, message),
            },
        }
    }
}

/// A bound loopback MCP endpoint: the address + token the `mcp-bridge`
/// tunnel connects to, plus the accept loop task.
pub struct McpEndpoint {
    port: u16,
    token: String,
    task: JoinHandle<()>,
}

impl McpEndpoint {
    /// The loopback port the MCP server listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The per-endpoint token bridges must present.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Stops accepting connections. Already-accepted connections end when
    /// their peer closes (or their prompts are cancelled via the hub).
    pub async fn shutdown(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Binds `127.0.0.1:<ephemeral>` and spawns the accept loop.
pub async fn spawn(server: McpServer) -> std::io::Result<McpEndpoint> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = generate_token();
    let task_token = token.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let server = server.clone();
            let token = task_token.clone();
            tokio::spawn(async move {
                let (reader, writer) = stream.into_split();
                let _ = server.serve_connection(reader, writer, &token).await;
            });
        }
    });
    Ok(McpEndpoint { port, token, task })
}

fn result_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message.into()}
    })
}

async fn write_json<W: AsyncWrite + Unpin>(
    writer: &AsyncMutex<BufWriter<W>>,
    value: &Value,
) -> Result<(), String> {
    let line = serde_json::to_string(value).map_err(|err| err.to_string())?;
    let mut guard = writer.lock().await;
    guard
        .write_all(line.as_bytes())
        .await
        .map_err(|err| err.to_string())?;
    guard
        .write_all(b"\n")
        .await
        .map_err(|err| err.to_string())?;
    guard.flush().await.map_err(|err| err.to_string())
}

fn generate_token() -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    nanos.hash(&mut hasher);
    format!("{:016x}{:016x}", hasher.finish(), nanos as u64)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio::time::timeout;

    use super::*;
    use crate::mcp::tools::{MULTIPLE_CHOICE, ToolName, USER_PROMPT};

    const TOKEN: &str = "test-token";

    struct Client {
        read: tokio::io::BufReader<tokio::io::ReadHalf<DuplexStream>>,
        write: tokio::io::WriteHalf<DuplexStream>,
    }

    impl Client {
        async fn send(&mut self, value: &Value) {
            let line = serde_json::to_string(value).unwrap();
            self.write.write_all(line.as_bytes()).await.unwrap();
            self.write.write_all(b"\n").await.unwrap();
            self.write.flush().await.unwrap();
        }

        async fn recv(&mut self) -> Value {
            let mut line = String::new();
            timeout(Duration::from_secs(5), self.read.read_line(&mut line))
                .await
                .expect("timed out waiting for a response")
                .expect("read failed");
            serde_json::from_str(line.trim()).expect("response is not valid JSON")
        }
    }

    fn spawn_server(hub: PromptHub) -> (Client, PromptHub) {
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_side);
        let (client_read, client_write) = tokio::io::split(client_side);
        let server = McpServer::new(hub.clone());
        tokio::spawn(async move {
            let _ = server
                .serve_connection(server_read, server_write, TOKEN)
                .await;
        });
        (
            Client {
                read: tokio::io::BufReader::new(client_read),
                write: client_write,
            },
            hub,
        )
    }

    async fn connect() -> (Client, PromptHub) {
        let (mut client, hub) = spawn_server(PromptHub::new());
        client.send(&json!({"token": TOKEN})).await;
        (client, hub)
    }

    async fn wait_for_pending(hub: &PromptHub) -> crate::mcp::tools::PendingPrompt {
        for _ in 0..400 {
            if let Some(pending) = hub.pending() {
                return pending;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no prompt became pending");
    }

    #[tokio::test]
    async fn wrong_token_closes_connection() {
        let (client_side, server_side) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(server_side);
        let server = McpServer::new(PromptHub::new());
        tokio::spawn(async move {
            let _ = server.serve_connection(read, write, TOKEN).await;
        });
        let (read, mut write) = tokio::io::split(client_side);
        let mut reader = BufReader::new(read);
        write.write_all(b"{\"token\": \"wrong\"}\n").await.unwrap();
        write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.is_empty(), "connection should be closed, got: {line}");
    }

    #[tokio::test]
    async fn initialize_handshake() {
        let (mut client, _hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": PROTOCOL_VERSION
                }}),
            )
            .await;
        let response = client.recv().await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(response["result"]["serverInfo"]["name"], "snail");
        assert_eq!(response["result"]["capabilities"]["tools"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_advertises_both_tools() {
        let (mut client, _hub) = connect().await;
        client
            .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await;
        let response = client.recv().await;
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec![USER_PROMPT, MULTIPLE_CHOICE]);
    }

    #[tokio::test]
    async fn unknown_method_is_error() {
        let (mut client, _hub) = connect().await;
        client
            .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "bogus/method"}))
            .await;
        let response = client.recv().await;
        assert_eq!(response["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn user_prompt_round_trip() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
                    "name": USER_PROMPT,
                    "arguments": {"prompt": "Continue?"}
                }}),
            )
            .await;
        let pending = wait_for_pending(&hub).await;
        assert_eq!(pending.request.tool, ToolName::UserPrompt);
        assert_eq!(pending.request.prompt, "Continue?");
        assert!(hub.answer(
            pending.id,
            crate::mcp::tools::PromptAnswer::Text("yes".into())
        ));
        let response = client.recv().await;
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["content"][0]["text"], "yes");
        assert!(hub.pending().is_none());
    }

    #[tokio::test]
    async fn multiple_choice_round_trip() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {
                    "name": MULTIPLE_CHOICE,
                    "arguments": {"question": "Pick", "options": ["red", "green"]}
                }}),
            )
            .await;
        let pending = wait_for_pending(&hub).await;
        assert_eq!(pending.request.options, vec!["red", "green"]);
        assert!(hub.answer(pending.id, crate::mcp::tools::PromptAnswer::Choice(1)));
        let response = client.recv().await;
        assert_eq!(response["result"]["content"][0]["text"], "green");
        assert_eq!(response["result"]["structuredContent"]["kind"], "selected");
    }

    #[tokio::test]
    async fn invalid_tool_arguments_are_error() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {
                    "name": "bogus",
                    "arguments": {}
                }}),
            )
            .await;
        let response = client.recv().await;
        assert_eq!(response["error"]["code"], -32602);
        assert!(hub.pending().is_none());
    }

    #[tokio::test]
    async fn cancel_notifies_and_fails_the_call() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {
                    "name": USER_PROMPT,
                    "arguments": {"prompt": "Continue?"}
                }}),
            )
            .await;
        wait_for_pending(&hub).await;
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": 10, "reason": "user quit"}
            }))
            .await;
        let response = client.recv().await;
        assert_eq!(response["id"], 10);
        assert_eq!(response["error"]["code"], ERR_REQUEST_CANCELLED);
        assert!(hub.pending().is_none());
    }

    #[tokio::test]
    async fn second_call_is_busy() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {
                    "name": USER_PROMPT,
                    "arguments": {"prompt": "First?"}
                }}),
            )
            .await;
        let pending = wait_for_pending(&hub).await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {
                    "name": USER_PROMPT,
                    "arguments": {"prompt": "Second?"}
                }}),
            )
            .await;
        let response = client.recv().await;
        assert_eq!(response["id"], 12);
        assert_eq!(response["error"]["code"], -32603);
        hub.cancel(pending.id);
    }

    #[tokio::test]
    async fn connection_eof_cancels_pending_prompt() {
        let (mut client, hub) = connect().await;
        client
            .send(
                &json!({"jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": {
                    "name": USER_PROMPT,
                    "arguments": {"prompt": "Continue?"}
                }}),
            )
            .await;
        let _pending = wait_for_pending(&hub).await;
        drop(client);
        for _ in 0..400 {
            if hub.pending().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(hub.pending().is_none(), "EOF should cancel the prompt");
    }

    #[tokio::test]
    async fn bridge_entry_describes_the_tunnel() {
        let endpoint = spawn(McpServer::new(PromptHub::new())).await.unwrap();
        let entry = bridge_entry(&endpoint).unwrap();
        assert_eq!(entry["name"], SERVER_NAME);
        assert_eq!(
            entry["command"],
            std::env::current_exe().unwrap().to_string_lossy().as_ref()
        );
        assert_eq!(entry["args"][0], "mcp-bridge");
        assert_eq!(entry["args"][2], endpoint.port().to_string());
        assert_eq!(entry["args"][4], endpoint.token());
        endpoint.shutdown().await;
    }

    #[tokio::test]
    async fn endpoint_binds_and_accepts() {
        let endpoint = spawn(McpServer::new(PromptHub::new())).await.unwrap();
        assert!(endpoint.port() > 0);
        assert!(!endpoint.token().is_empty());
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", endpoint.port()))
            .await
            .unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let hello = json!({"token": endpoint.token()}).to_string();
        write.write_all(hello.as_bytes()).await.unwrap();
        write.write_all(b"\n").await.unwrap();
        write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut line = String::new();
        timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(response["result"], json!({}));
        endpoint.shutdown().await;
    }
}
