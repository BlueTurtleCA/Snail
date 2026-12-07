//! Fake-server round-trip tests: initialize → new_session → prompt (streamed
//! chunks) → delete, prompt cancellation, load_session, fs/terminal handler
//! round trips through the client, and the unknown-method error path.

use std::time::Duration;

use serde_json::{Value, json};
use snail::acp::{AcpClient, PromptEvent, SteeringOutcome, Transport};

mod fixtures;
use fixtures::{
    Behavior, FakeAgent, RecordedReply, Replay, ScriptStep, install_handlers, spawn_fake, temp_dir,
    wait_for_replies,
};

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
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let info = client.initialize().await.expect("initialize failed");
    assert_eq!(info.protocol_version, 1);
    assert_eq!(info.agent_info["name"], "fake-agent");

    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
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
    let logged = logged_methods.lock().unwrap().clone();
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

    join.abort();
}

#[tokio::test]
async fn usage_update_is_parsed_with_cost() {
    let fake = spawn_fake(Behavior {
        usage_updates: vec![json!({
            "sessionUpdate": "usage_update",
            "used": 40000,
            "size": 280000,
            "cost": { "amount": 0.045, "currency": "USD" },
        })],
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");
    let events = collect_events(&mut stream, Duration::from_secs(5)).await;

    let (used, size, cost) = events
        .iter()
        .find_map(|event| match event {
            PromptEvent::UsageUpdate {
                used, size, cost, ..
            } => Some((used, size, cost)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a usage_update event, got: {events:?}"));
    assert_eq!(used.as_ref(), Some(&40000));
    assert_eq!(size.as_ref(), Some(&280000));
    let cost = cost.as_ref().expect("expected the cost to be parsed");
    assert_eq!(cost.amount, 0.045);
    assert_eq!(cost.currency, "USD");

    join.abort();
}

#[tokio::test]
async fn plan_update_is_parsed_with_entries() {
    let fake = spawn_fake(Behavior {
        plan_updates: vec![json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "Understand the layout", "status": "completed" },
                { "content": "Add the plan panel", "status": "in_progress" },
                { "content": "Write the tests", "status": "pending" },
            ],
        })],
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");
    let events = collect_events(&mut stream, Duration::from_secs(5)).await;

    let entries = events
        .iter()
        .find_map(|event| match event {
            PromptEvent::Plan { entries, .. } => Some(entries),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a plan event, got: {events:?}"));
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].content, "Understand the layout");
    assert_eq!(entries[0].status, "completed");
    assert_eq!(entries[1].status, "in_progress");
    assert_eq!(entries[2].status, "pending");

    join.abort();
}

#[tokio::test]
async fn prompt_cancelled_on_cancel_notification() {
    let fake = spawn_fake(Behavior {
        wait_for_cancel: true,
        cancel_window: Some(Duration::from_secs(2)),
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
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

    let logged = logged_methods.lock().unwrap().clone();
    assert!(
        logged.contains(&"session/cancel".to_string()),
        "fake never saw the cancel: {logged:?}"
    );

    join.abort();
}

#[tokio::test]
async fn load_session_returns_the_echoed_id() {
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);

    let (info, replay) = client
        .load_session("sess-loaded", Some("."))
        .await
        .expect("session/load failed");
    assert_eq!(info.session_id, "sess-loaded");
    // The default fake does not replay anything.
    assert!(replay.is_empty());

    join.abort();
}

#[tokio::test]
async fn mcp_servers_are_advertised_on_session_new_and_load() {
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        logged_methods: _,
        last_params,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    // With nothing registered, `session/new` omits the parameter entirely.
    client.new_session(".").await.expect("session/new failed");
    let params = last_params
        .lock()
        .unwrap()
        .get("session/new")
        .cloned()
        .unwrap();
    assert!(
        params.get("mcpServers").is_none(),
        "unexpected mcpServers: {params}"
    );

    // Once registered, both `session/new` and `session/load` carry the list
    // (the agent reconnects to client-hosted servers on load/resume).
    let servers = vec![json!({
        "name": "snail",
        "command": "snail",
        "args": ["mcp-bridge", "--port", "1234", "--token", "tok"],
    })];
    client.set_mcp_servers(servers.clone());
    client.new_session(".").await.expect("session/new failed");
    let params = last_params
        .lock()
        .unwrap()
        .get("session/new")
        .cloned()
        .unwrap();
    assert_eq!(params["mcpServers"], json!(servers));

    client
        .load_session("sess-loaded", Some("."))
        .await
        .expect("session/load failed");
    let params = last_params
        .lock()
        .unwrap()
        .get("session/load")
        .cloned()
        .unwrap();
    assert_eq!(params["mcpServers"], json!(servers));

    join.abort();
}

#[tokio::test]
async fn load_session_replays_the_stored_history() {
    // A user message, an agent reply and a finished tool call — the shape a
    // real agent replays for a `loadSession`-capable session.
    let replay = Replay {
        session_id: "sess-loaded".to_string(),
        notifications: vec![
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-loaded",
                    "update": {
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": "hello" },
                    },
                },
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-loaded",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "hi there" },
                    },
                },
            }),
            // A different session's update must be filtered out.
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "other-session",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "wrong session" },
                    },
                },
            }),
        ],
    };
    let fake = spawn_fake(Behavior {
        replay: Some(replay),
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);

    let (info, events) = client
        .load_session("sess-loaded", Some("."))
        .await
        .expect("session/load failed");
    assert_eq!(info.session_id, "sess-loaded");
    assert_eq!(
        events,
        vec![
            PromptEvent::UserMessageChunk {
                text: "hello".to_string(),
            },
            PromptEvent::MessageChunk {
                text: "hi there".to_string(),
            },
        ],
        "replay must contain only this session's events, in order"
    );

    join.abort();
}

#[tokio::test]
async fn unknown_method_error_response_is_propagated() {
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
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

    join.abort();
}

#[tokio::test]
async fn steering_capability_is_parsed_from_initialize() {
    // The default fake does not advertise steering.
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let client = AcpClient::new(Transport::new(client_stdin, client_stdout));
    let info = client.initialize().await.expect("initialize failed");
    assert!(
        !info.steering_supported,
        "default fake must not advertise steering"
    );
    join.abort();

    // The steering-enabled fake advertises it at the top-level `_meta`.
    let fake = spawn_fake(Behavior {
        steering_supported: true,
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let client = AcpClient::new(Transport::new(client_stdin, client_stdout));
    let info = client.initialize().await.expect("initialize failed");
    assert!(
        info.steering_supported,
        "_meta.steering.supported must be parsed"
    );
    join.abort();
}

#[tokio::test]
async fn steer_session_injected_round_trip() {
    let fake = spawn_fake(Behavior {
        steering_result: Some(json!({ "outcome": "injected" })),
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods,
    } = fake;
    let client = AcpClient::new(Transport::new(client_stdin, client_stdout));

    let outcome = client
        .steer_session("sess-1", "change course")
        .await
        .expect("steer failed");
    assert_eq!(outcome, SteeringOutcome::Injected);

    let logged = logged_methods.lock().unwrap().clone();
    assert!(
        logged.contains(&"_session/steering".to_string()),
        "fake never saw the steering request: {logged:?}"
    );
    join.abort();
}

#[tokio::test]
async fn steer_session_idle_answers_prompt_required() {
    // The default fake has no running turn: promptRequired (the message was
    // not consumed).
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let client = AcpClient::new(Transport::new(client_stdin, client_stdout));

    let outcome = client
        .steer_session("sess-1", "later")
        .await
        .expect("steer failed");
    assert_eq!(outcome, SteeringOutcome::PromptRequired);
    join.abort();
}

#[tokio::test]
async fn steer_session_maps_outcomes() {
    // startedNewTurn maps to its own variant; any unknown outcome is read as
    // PromptRequired (the safe fallback: the client owns delivery).
    for (outcome_json, expected) in [
        (
            json!({ "outcome": "startedNewTurn" }),
            SteeringOutcome::StartedNewTurn,
        ),
        (
            json!({ "outcome": "something-new" }),
            SteeringOutcome::PromptRequired,
        ),
        (json!({}), SteeringOutcome::PromptRequired),
    ] {
        let fake = spawn_fake(Behavior {
            steering_result: Some(outcome_json.clone()),
            ..Default::default()
        })
        .await;
        let FakeAgent {
            client_stdin,
            client_stdout,
            join,
            recorded_replies: _,
            last_params: _,
            logged_methods: _,
        } = fake;
        let client = AcpClient::new(Transport::new(client_stdin, client_stdout));

        let outcome = client
            .steer_session("sess-1", "steer")
            .await
            .expect("steer failed");
        assert_eq!(outcome, expected, "unexpected mapping for {outcome_json}");
        join.abort();
    }
}

#[tokio::test]
async fn fs_read_text_file_round_trip_through_handlers() {
    let workspace = temp_dir("fs-read-rt");
    std::fs::write(workspace.join("probe.txt"), "hello world").expect("write probe");

    let fake = spawn_fake(Behavior {
        script: vec![ScriptStep::FsReadTextFile {
            path: "probe.txt".to_string(),
        }],
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies,
        logged_methods: _,
        last_params: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(workspace.to_string_lossy().as_ref())
        .await
        .expect("session/new failed")
        .session_id;
    let mut stream = client
        .prompt(&session, "hello")
        .await
        .expect("session/prompt failed");

    let replies = wait_for_replies(&recorded_replies, 1, Duration::from_secs(5)).await;
    let reply = find_reply(&replies, "fs/read_text_file");
    assert_eq!(
        reply.response.as_ref().unwrap()["content"],
        "hello world",
        "unexpected read result: {reply:?}"
    );

    // Drain the stream so the pump task doesn't leak.
    let _ = collect_events(&mut stream, Duration::from_secs(2)).await;
    join.abort();
}

#[tokio::test]
async fn fs_write_text_file_round_trip_through_handlers() {
    let workspace = temp_dir("fs-write-rt");

    let fake = spawn_fake(Behavior {
        script: vec![ScriptStep::FsWriteTextFile {
            path: "written.txt".to_string(),
            content: "hello from the client".to_string(),
        }],
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies,
        logged_methods: _,
        last_params: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(workspace.to_string_lossy().as_ref())
        .await
        .expect("session/new failed")
        .session_id;
    let mut stream = client
        .prompt(&session, "write a file")
        .await
        .expect("session/prompt failed");

    let replies = wait_for_replies(&recorded_replies, 1, Duration::from_secs(5)).await;
    let reply = find_reply(&replies, "fs/write_text_file");
    assert!(
        reply.error.is_none(),
        "expected success, got error: {reply:?}"
    );

    let content = std::fs::read_to_string(workspace.join("written.txt")).expect("written file");
    assert_eq!(content, "hello from the client");

    let _ = collect_events(&mut stream, Duration::from_secs(2)).await;
    join.abort();
}

/// Finds the first recorded reply for a method, panicking if absent.
fn find_reply<'a>(replies: &'a [RecordedReply], method: &str) -> &'a RecordedReply {
    replies
        .iter()
        .find(|r| r.method == method)
        .unwrap_or_else(|| panic!("no {method} reply, got: {replies:?}"))
}

#[tokio::test]
async fn terminal_create_wait_release_round_trip_through_client() {
    let workspace = temp_dir("term-rt");

    let (command, args): (&str, Vec<&str>) = if cfg!(windows) {
        ("cmd", vec!["/c", "echo hello-terminal"])
    } else {
        ("sh", vec!["-c", "echo hello-terminal"])
    };

    let fake = spawn_fake(Behavior {
        script: vec![
            ScriptStep::TerminalCreate {
                command: command.to_string(),
                args: args.into_iter().map(String::from).collect(),
                cwd: None,
            },
            ScriptStep::TerminalWaitForExit { terminal_index: 0 },
            ScriptStep::TerminalRelease { terminal_index: 0 },
        ],
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies,
        logged_methods: _,
        last_params: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(workspace.to_string_lossy().as_ref())
        .await
        .expect("session/new failed")
        .session_id;
    let mut stream = client
        .prompt(&session, "run a command")
        .await
        .expect("session/prompt failed");

    let replies = wait_for_replies(&recorded_replies, 3, Duration::from_secs(10)).await;
    assert!(
        replies.len() >= 3,
        "expected at least 3 terminal replies, got: {replies:?}"
    );

    let create = find_reply(&replies, "terminal/create");
    assert!(create.error.is_none(), "create failed: {create:?}");
    let terminal_id = create.response.as_ref().unwrap()["terminalId"]
        .as_str()
        .expect("terminalId")
        .to_string();
    assert!(
        terminal_id.starts_with("term-"),
        "unexpected id: {terminal_id}"
    );

    let wait = find_reply(&replies, "terminal/wait_for_exit");
    assert!(wait.error.is_none(), "wait failed: {wait:?}");
    assert_eq!(
        wait.response.as_ref().unwrap()["exitCode"],
        0,
        "unexpected wait result: {wait:?}"
    );

    let release = find_reply(&replies, "terminal/release");
    assert!(release.error.is_none(), "release failed: {release:?}");

    let _ = collect_events(&mut stream, Duration::from_secs(2)).await;
    join.abort();
}

/// A Terrapin-shaped `configOptions` array: the model selector and the
/// reasoning-level selector.
fn config_options_json() -> Value {
    json!([
        {
            "id": "model",
            "name": "Model",
            "description": "The model that answers this session",
            "category": "model",
            "type": "select",
            "currentValue": "default-model",
            "options": [
                { "value": "default-model", "name": "default-model" },
                { "value": "gpt-5", "name": "gpt-5" },
            ],
        },
        {
            "id": "thought_level",
            "name": "Reasoning Level",
            "category": "thought_level",
            "type": "select",
            "currentValue": "off",
            "options": [
                { "value": "off", "name": "Off" },
                { "value": "high", "name": "High" },
            ],
        },
    ])
}

#[tokio::test]
async fn session_new_and_load_parse_the_advertised_config_options() {
    let fake = spawn_fake(Behavior {
        config_options: Some(config_options_json()),
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);

    let info = client.new_session(".").await.expect("session/new failed");
    assert_eq!(info.config_options.len(), 2);
    let model = info
        .config_options
        .iter()
        .find(|o| o.id == "model")
        .expect("model option");
    assert_eq!(model.current_value, "default-model");
    assert_eq!(
        model.description.as_deref(),
        Some("The model that answers this session")
    );
    assert!(
        model.options.iter().any(|o| o.value == "gpt-5"),
        "missing gpt-5: {model:?}"
    );
    let reasoning = info
        .config_options
        .iter()
        .find(|o| o.id == "thought_level")
        .expect("reasoning option");
    assert_eq!(reasoning.current_value, "off");

    let loaded = client
        .load_session("sess-loaded", Some("."))
        .await
        .expect("session/load failed");
    assert_eq!(loaded.0.config_options.len(), 2);

    join.abort();
}

#[tokio::test]
async fn agents_without_config_options_yield_an_empty_list() {
    let fake = spawn_fake(Behavior::default()).await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params: _,
        logged_methods: _,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);

    let info = client.new_session(".").await.expect("session/new failed");
    assert!(info.config_options.is_empty());

    join.abort();
}

#[tokio::test]
async fn set_config_option_sends_params_and_returns_the_full_list() {
    let fake = spawn_fake(Behavior {
        config_options: Some(config_options_json()),
        ..Default::default()
    })
    .await;
    let FakeAgent {
        client_stdin,
        client_stdout,
        join,
        recorded_replies: _,
        last_params,
        logged_methods,
    } = fake;
    let transport = Transport::new(client_stdin, client_stdout);
    let client = AcpClient::new(transport);
    install_handlers(&client).await;

    let session = client
        .new_session(".")
        .await
        .expect("session/new failed")
        .session_id;
    let options = client
        .set_config_option(&session, "model", "gpt-5")
        .await
        .expect("set_config_option failed");

    // The full list comes back with the switched `currentValue`.
    let model = options
        .iter()
        .find(|o| o.id == "model")
        .expect("model option");
    assert_eq!(model.current_value, "gpt-5");
    let reasoning = options
        .iter()
        .find(|o| o.id == "thought_level")
        .expect("reasoning option");
    assert_eq!(reasoning.current_value, "off");

    // The request carried the session, option id and value.
    let params = last_params
        .lock()
        .unwrap()
        .get("session/set_config_option")
        .cloned()
        .expect("missing session/set_config_option params");
    assert_eq!(params["sessionId"], json!(session));
    assert_eq!(params["configId"], json!("model"));
    assert_eq!(params["value"], json!("gpt-5"));
    assert!(
        logged_methods
            .lock()
            .unwrap()
            .contains(&"session/set_config_option".to_string()),
        "method not logged"
    );

    join.abort();
}
