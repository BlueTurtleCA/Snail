//! Transport-level tests: framing (split/partial lines), id correlation,
//! and the unknown-method error path. Uses raw duplex pairs so the agent
//! side is fully controlled by the test.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};
use tokio::task::JoinHandle;

use snail::acp::AcpClient;
use snail::acp::Transport;

/// Spawns a minimal agent that answers `session/new` with `sess-split`-style
/// results. `respond` controls how each response is written.
async fn spawn_raw_agent<F, Fut>(
    server_read: DuplexStream,
    server_write: DuplexStream,
    respond: F,
) -> JoinHandle<()>
where
    F: Fn(Value, DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_read).lines();
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            _ => return,
        };
        let msg: Value = serde_json::from_str(&line).unwrap();
        respond(msg, server_write).await;
    })
}

#[tokio::test]
async fn transport_handles_split_lines() {
    let (client_stdin, server_read) = duplex(4096);
    let (server_write, client_stdout) = duplex(4096);

    let agent = spawn_raw_agent(server_read, server_write, |msg, mut w| async move {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": { "sessionId": "sess-split" },
        });
        // Split the response across two writes (server-side partial line).
        let s = serde_json::to_string(&resp).unwrap();
        let mid = s.len() / 2;
        w.write_all(&s.as_bytes()[..mid]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        w.write_all(&s.as_bytes()[mid..]).await.unwrap();
        w.write_all(b"\n").await.unwrap();
        w.flush().await.unwrap();
    })
    .await;

    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    let sid = tokio::time::timeout(Duration::from_secs(5), client.new_session("."))
        .await
        .expect("new_session timed out")
        .expect("new_session failed");

    assert_eq!(sid.session_id, "sess-split");
    agent.abort();
}

#[tokio::test]
async fn transport_correlates_concurrent_requests_out_of_order() {
    let (client_stdin, server_read) = duplex(4096);
    let (server_write, client_stdout) = duplex(4096);

    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(server_read).lines();
        let mut collected = Vec::new();
        while collected.len() < 2 {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                _ => return,
            };
            collected.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        let mut w = server_write;
        // Respond to the second request first.
        for (i, _) in collected.iter().enumerate() {
            let id = collected[1 - i]["id"].clone();
            let session = if i == 0 { "sess-2" } else { "sess-1" };
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "sessionId": session },
            });
            w.write_all(serde_json::to_string(&resp).unwrap().as_bytes())
                .await
                .unwrap();
            w.write_all(b"\n").await.unwrap();
        }
    });

    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);

    let (s1, s2) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(client.new_session("."), client.new_session("."))
    })
    .await
    .expect("concurrent new_session timed out");

    assert_eq!(s1.unwrap().session_id, "sess-1");
    assert_eq!(s2.unwrap().session_id, "sess-2");
    agent.abort();
}

#[tokio::test]
async fn transport_propagates_agent_error_response() {
    let (client_stdin, server_read) = duplex(4096);
    let (server_write, client_stdout) = duplex(4096);

    let agent = spawn_raw_agent(server_read, server_write, |msg, mut w| async move {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "error": { "code": -32601, "message": "method not found" },
        });
        w.write_all(serde_json::to_string(&resp).unwrap().as_bytes())
            .await
            .unwrap();
        w.write_all(b"\n").await.unwrap();
    })
    .await;

    let transport = Transport::new(client_stdin, client_stdout);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        transport.send_request_and_wait("session/bogus", &json!({}), Duration::from_secs(4)),
    )
    .await
    .expect("send_request_and_wait timed out");

    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("method not found"),
        "expected agent error message, got: {err}"
    );
    agent.abort();
}

#[tokio::test]
async fn initialize_requires_protocol_version() {
    let (client_stdin, server_read) = duplex(4096);
    let (server_write, client_stdout) = duplex(4096);

    let agent = spawn_raw_agent(server_read, server_write, |msg, mut w| async move {
        // Respond with a result that has no protocolVersion.
        let resp = json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": { "agentInfo": { "name": "broken-agent" } },
        });
        w.write_all(serde_json::to_string(&resp).unwrap().as_bytes())
            .await
            .unwrap();
        w.write_all(b"\n").await.unwrap();
    })
    .await;

    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    let result = tokio::time::timeout(Duration::from_secs(5), client.initialize())
        .await
        .expect("initialize timed out");

    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("protocolVersion"),
        "expected protocolVersion error, got: {err}"
    );
    agent.abort();
}
