//! Headless `--print` / `--json` tests against the plan-02 fake agent.
//! These drive the same functions the `snail` binary calls, so CI exercises
//! the print/json path end to end without real subprocesses.

mod fixtures;

use std::time::Duration;

use serde_json::{Value, json};
use snail::acp::{AcpClient, Transport};

use fixtures::{Behavior, FakeAgent, install_handlers, spawn_fake};

fn make_client(fake: FakeAgent) -> AcpClient {
    let FakeAgent {
        client_stdin,
        client_stdout,
        join: _,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    AcpClient::new(transport)
}

async fn setup() -> (AcpClient, String) {
    let fake = spawn_fake(Behavior::default()).await;
    let client = make_client(fake);
    install_handlers(&client).await;
    let _ = client.initialize().await.expect("initialize failed");
    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
    (client, session)
}

#[tokio::test]
async fn print_streams_assistant_text_and_exits_zero() {
    let (client, session) = setup().await;
    let mut out = Vec::new();
    let outcome = snail::headless::run_print(&client, &session, "hello", &mut out)
        .await
        .expect("run_print failed");

    let text = String::from_utf8(out).expect("stdout should be UTF-8");
    assert!(
        text.contains("Hello"),
        "expected the streamed text, got: {text:?}"
    );
    assert!(
        text.contains(" world"),
        "expected the second chunk, got: {text:?}"
    );
    assert_eq!(outcome.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(outcome.exit_code(), 0);
}

#[tokio::test]
async fn json_emits_ndjson_and_final_stop_line() {
    let (client, session) = setup().await;
    let mut out = Vec::new();
    let outcome = snail::headless::run_json(&client, &session, "hello", &mut out)
        .await
        .expect("run_json failed");

    let text = String::from_utf8(out).expect("stdout should be UTF-8");
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines.len() >= 3,
        "expected 2 chunk lines + stop line, got: {text:?}"
    );

    let parsed: Vec<Value> = lines
        .iter()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid NDJSON line: {line:?} ({e})"))
        })
        .collect();

    let chunks = parsed
        .iter()
        .filter(|v| v["type"] == "agent_message_chunk")
        .count();
    assert_eq!(chunks, 2, "expected two chunk events, got: {parsed:?}");

    let last = &parsed[parsed.len() - 1];
    assert_eq!(last["type"], "stop");
    assert_eq!(last["stopReason"], "end_turn");
    assert_eq!(outcome.exit_code(), 0);
}

#[tokio::test]
async fn json_emits_usage_update_lines() {
    let fake = spawn_fake(Behavior {
        usage_updates: vec![json!({
            "sessionUpdate": "usage_update",
            "used": 1200,
            "size": 16000,
        })],
        ..Default::default()
    })
    .await;
    let client = make_client(fake);
    install_handlers(&client).await;
    let _ = client.initialize().await.expect("initialize failed");
    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;

    let mut out = Vec::new();
    let outcome = snail::headless::run_json(&client, &session, "hello", &mut out)
        .await
        .expect("run_json failed");

    let text = String::from_utf8(out).expect("stdout should be UTF-8");
    let usage = text
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|e| panic!("invalid NDJSON line: {line:?} ({e})"))
        })
        .find(|v| v["type"] == "usage_update")
        .unwrap_or_else(|| panic!("expected a usage_update line, got: {text:?}"));
    assert_eq!(usage["used"], 1200);
    assert_eq!(usage["size"], 16000);
    // The scripted update carries no cost, so the line must omit it.
    assert!(usage.get("cost").is_none(), "unexpected cost: {usage:?}");
    assert_eq!(outcome.exit_code(), 0);
}

#[tokio::test]
async fn print_exits_one_on_cancel() {
    let fake = spawn_fake(Behavior {
        wait_for_cancel: true,
        cancel_window: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .await;
    let client = make_client(fake);
    install_handlers(&client).await;
    let _ = client.initialize().await.expect("initialize failed");
    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;

    // Drive the print run in a background task; cancel once the chunks
    // have had time to stream.
    let client2 = client.clone();
    let session2 = session.clone();
    let task = tokio::spawn(async move {
        let mut out = Vec::new();
        let outcome = snail::headless::run_print(&client2, &session2, "hello", &mut out).await;
        (outcome, String::from_utf8_lossy(&out).to_string())
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .cancel_session(&session)
        .await
        .expect("cancel failed");

    let (outcome, text) = task.await.expect("task panicked");
    let outcome = outcome.expect("run_print failed");
    assert_eq!(outcome.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(outcome.exit_code(), 1);
    // The chunks streamed before the cancel still reached the caller.
    assert!(text.contains("Hello"), "expected chunks, got: {text:?}");
}

#[tokio::test]
async fn json_exits_one_on_cancel() {
    let fake = spawn_fake(Behavior {
        wait_for_cancel: true,
        cancel_window: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .await;
    let client = make_client(fake);
    install_handlers(&client).await;
    let _ = client.initialize().await.expect("initialize failed");
    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;

    let client2 = client.clone();
    let session2 = session.clone();
    let task = tokio::spawn(async move {
        let mut out = Vec::new();
        let outcome = snail::headless::run_json(&client2, &session2, "hello", &mut out).await;
        (outcome, String::from_utf8_lossy(&out).to_string())
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .cancel_session(&session)
        .await
        .expect("cancel failed");

    let (outcome, text) = task.await.expect("task panicked");
    let outcome = outcome.expect("run_json failed");
    assert_eq!(outcome.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(outcome.exit_code(), 1);

    let lines: Vec<&str> = text.lines().collect();
    let last = lines.last().expect("at least one NDJSON line");
    let last_val: Value = serde_json::from_str(last).expect("final line is valid JSON");
    assert_eq!(last_val["type"], "stop");
    assert_eq!(last_val["stopReason"], "cancelled");
}
