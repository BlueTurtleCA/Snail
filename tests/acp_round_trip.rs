//! Fake-server round-trip tests: initialize → new_session → prompt (streamed
//! chunks) → delete, prompt cancellation, load_session, the fs/terminal stub,
//! and the unknown-method error path.

use std::time::Duration;

use serde_json::json;
use snail::acp::{AcpClient, PromptEvent, Transport};

mod fixtures;
use fixtures::{Behavior, spawn_fake};

/// Registers the fs/terminal stub handlers on the transport.
async fn install_stubs(client: &AcpClient) {
    for (method, handler) in snail::acp::tools::table() {
        client.transport().register_handler(method, handler).await;
    }
}

/// Collects events from a stream until it closes, with a per-event timeout.
async fn collect_events(
    stream: &mut snail::acp::PromptStream,
    per_event: Duration,
) -> Vec<PromptEvent> {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(per_event, stream.next()).await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => break,
            Err(_) => break, // timeout — fail the test below via the assertion
        }
    }
    events
}

#[tokio::test]
async fn round_trip_initialize_new_prompt_delete() {
    let fake = spawn_fake(Behavior::default()).await;
    let transport = Transport::new(fake.client_stdin, fake.client_stdout);
    let client = AcpClient::new(transport);
    install_stubs(&client).await;

    let info = client.initialize().await.expect("initialize failed");
    assert_eq!(info.protocol_version, 1);
    assert_eq!(info.agent_info["name"], "fake-agent");

    let session = client.new_session(".").await.expect("session/new failed");
    assert_eq!(session, "sess-1");

    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");
    let events = collect_events(&mut stream, Duration::from_secs(5)).await;

    let chunks = events
        .iter()
        .filter(|e| matches!(e, PromptEvent::MessageChunk { .. }))
        .count();
    assert_eq!(chunks, 2, "expected two chunks, got events: {events:?}");
    let last = events.last().expect("expected at least a stop event");
    assert!(
        matches!(last, PromptEvent::StopReason { stop_reason } if stop_reason == "end_turn"),
        "expected end_turn, got: {last:?}"
    );

    client
        .delete_session(&session)
        .await
        .expect("delete failed");

    // Every client-sent method should be logged by the fake.
    let logged = fake.logged_methods.lock().unwrap().clone();
    assert!(
        logged.contains(&"initialize".to_string()),
        "missing initialize: {logged:?}"
    );
    assert!(
        logged.contains(&"session/new".to_string()),
        "missing session/new: {logged:?}"
    );
    assert!(
        logged.contains(&"session/prompt".to_string()),
        "missing session/prompt: {logged:?}"
    );
    assert!(
        logged.contains(&"session/delete".to_string()),
        "missing session/delete: {logged:?}"
    );

    fake.join.abort();
}

#[tokio::test]
async fn prompt_cancelled_on_cancel_notification() {
    let fake = spawn_fake(Behavior {
        wait_for_cancel: true,
        ..Default::default()
    })
    .await;
    let transport = Transport::new(fake.client_stdin, fake.client_stdout);
    let client = AcpClient::new(transport);
    install_stubs(&client).await;

    let session = client.new_session(".").await.expect("session/new failed");
    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");

    // Wait for the two chunks, then cancel.
    let mut saw_chunks = 0;
    while saw_chunks < 2 {
        let event = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for chunks")
            .expect("stream closed before chunks");
        if matches!(event, PromptEvent::MessageChunk { .. }) {
            saw_chunks += 1;
        }
    }

    client
        .cancel_session(&session)
        .await
        .expect("cancel failed");

    // The terminal event must be stopReason cancelled.
    let mut saw_cancelled = false;
    while let Some(event) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("timed out waiting for the terminal event")
    {
        if matches!(&event, PromptEvent::StopReason { stop_reason } if stop_reason == "cancelled") {
            saw_cancelled = true;
            break;
        }
    }
    assert!(saw_cancelled, "expected stop_reason cancelled");

    let logged = fake.logged_methods.lock().unwrap().clone();
    assert!(
        logged.contains(&"session/cancel".to_string()),
        "fake never saw the cancel: {logged:?}"
    );

    fake.join.abort();
}

#[tokio::test]
async fn fs_read_text_file_stub_returns_not_implemented() {
    let mut fake = spawn_fake(Behavior {
        send_fs_request: true,
        ..Default::default()
    })
    .await;
    let transport = Transport::new(fake.client_stdin, fake.client_stdout);
    let client = AcpClient::new(transport);
    install_stubs(&client).await;

    let session = client.new_session(".").await.expect("session/new failed");
    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");
    let _ = collect_events(&mut stream, Duration::from_secs(5)).await;

    let record = tokio::time::timeout(Duration::from_secs(5), fake.fs_response.take().unwrap())
        .await
        .expect("timed out waiting for the fs response")
        .expect("fs response channel closed");

    assert!(
        record.response.is_none(),
        "expected no success payload, got: {record:?}"
    );
    let error = record
        .error
        .as_ref()
        .expect("expected an error response")
        .clone();
    assert_eq!(error["code"], -32603, "expected -32603, got: {error}");
    let message = error["message"].as_str().unwrap_or("");
    assert!(
        message.contains("not implemented"),
        "expected not-implemented message, got: {message}"
    );

    fake.join.abort();
}

#[tokio::test]
async fn load_session_returns_the_echoed_id() {
    let fake = spawn_fake(Behavior::default()).await;
    let transport = Transport::new(fake.client_stdin, fake.client_stdout);
    let client = AcpClient::new(transport);

    let sid = client
        .load_session("sess-loaded", Some("."))
        .await
        .expect("session/load failed");
    assert_eq!(sid, "sess-loaded");

    fake.join.abort();
}

#[tokio::test]
async fn unknown_method_error_response_is_propagated() {
    let fake = spawn_fake(Behavior::default()).await;
    let transport = Transport::new(fake.client_stdin, fake.client_stdout);
    let client = AcpClient::new(transport);

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.transport().send_request_and_wait(
            "session/bogus",
            &json!({}),
            Duration::from_secs(4),
        ),
    )
    .await
    .expect("session/bogus timed out");

    let err = result.expect_err("expected an error").to_string();
    assert!(
        err.contains("method not found"),
        "expected method-not-found, got: {err}"
    );

    fake.join.abort();
}
