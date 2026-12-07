//! Real-Terrapin smoke test (gated on `SNAIL_SMOKE=1`).
//!
//! Drives a real Terrapin subprocess through the same wiring `snail acp ping`
//! uses — real fs/terminal handlers on the client transport, wrapped in call
//! counters — and proves that a prompt asking the agent to write a file and
//! run a command is mediated by the client (the agent never touches the file
//! or the process directly).
//!
//! NOT run by default: the gate is `SNAIL_SMOKE=1` plus a server command
//! from the same var `snail acp ping` uses (`SNAIL_ACP_SERVER_COMMAND`). With
//! either missing, the test passes with a skip message.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use snail::acp::transport::MethodHandler;
use snail::acp::{AcpClient, PromptEvent, Transport, spawn_agent, tools};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn smoke_enabled() -> bool {
    std::env::var("SNAIL_SMOKE")
        .map(|v| v == "1")
        .unwrap_or(false)
}

fn server_command() -> Option<String> {
    std::env::var("SNAIL_ACP_SERVER_COMMAND")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn temp_workspace() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("snail-smoke-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

/// Counts how many times each method was dispatched (i.e. the agent asked
/// the client for it, rather than falling back to a local implementation).
#[derive(Default)]
struct CallLog {
    counts: Mutex<HashMap<String, usize>>,
}

impl CallLog {
    fn record(&self, method: &str) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(method.to_string())
            .or_insert(0) += 1;
    }

    fn count(&self, method: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(method)
            .copied()
            .unwrap_or(0)
    }
}

/// Wraps a real handler with a counter, keeping the negotiated method name.
fn counting(method: &'static str, log: Arc<CallLog>, handler: MethodHandler) -> MethodHandler {
    Arc::new(move |params: Value| {
        let log = log.clone();
        let handler = handler.clone();
        Box::pin(async move {
            log.record(method);
            handler(params).await
        })
    })
}

#[tokio::test]
async fn real_terrapin_file_and_command_round_trip() {
    if !smoke_enabled() {
        eprintln!("SNAIL_SMOKE not set — skipping real-Terrapin smoke test");
        return;
    }
    let Some(command_line) = server_command() else {
        eprintln!("SNAIL_ACP_SERVER_COMMAND not set — skipping real-Terrapin smoke test");
        return;
    };

    let workspace = temp_workspace();
    eprintln!("smoke workspace: {}", workspace.display());

    let mut server = spawn_agent(&command_line)
        .await
        .expect("failed to launch agent");
    let Some(stdin) = server.take_stdin() else {
        panic!("agent spawned without stdin");
    };
    let Some(stdout) = server.take_stdout() else {
        panic!("agent spawned without stdout");
    };

    let transport = Transport::new(stdin, stdout);
    let client = AcpClient::new(transport);
    let log = Arc::new(CallLog::default());

    for (method, handler) in tools::fs::handlers(client.workspace_table()) {
        let wrapped = counting(method, log.clone(), handler);
        client.transport().register_handler(method, wrapped).await;
    }
    for (method, handler) in
        tools::terminal::handlers(client.workspace_table(), client.terminal_registry())
    {
        let wrapped = counting(method, log.clone(), handler);
        client.transport().register_handler(method, wrapped).await;
    }

    let info = client.initialize().await.expect("initialize failed");
    eprintln!(
        "agent: {} (protocol v{})",
        info.agent_info, info.protocol_version
    );

    let session = client
        .new_session(workspace.to_string_lossy().as_ref())
        .await
        .expect("session/new failed")
        .session_id;

    let prompt = "Using your filesystem and terminal tools (do NOT fall back to local file/process access), do the following and report what you did:\n1) Write the exact text \"hello from smoke test\" into a file named smoke-note.txt in the current working directory.\n2) Run the command `echo hello-from-smoke` (use whatever command line the environment actually requires).\n3) Read smoke-note.txt back and report its exact content.\nBe concise.";

    let mut stream = client
        .prompt(&session, prompt)
        .await
        .expect("session/prompt failed");

    let deadline = Instant::now() + Duration::from_secs(240);
    let mut saw_stop = false;
    let mut last_text = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(event)) => match &event {
                PromptEvent::MessageChunk { text } => {
                    last_text.push_str(text);
                    // Terminate the turn as soon as Terrapin reports the
                    // model server is unreachable, instead of waiting out
                    // the full deadline.
                    if text.contains("Error during agent turn") {
                        break;
                    }
                }
                PromptEvent::StopReason { .. } => {
                    saw_stop = true;
                    break;
                }
                PromptEvent::Error { .. } => break,
                _ => {}
            },
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let write_calls = log.count("fs/write_text_file");
    let read_calls = log.count("fs/read_text_file");
    let terminal_creates = log.count("terminal/create");
    let terminal_waits = log.count("terminal/wait_for_exit");
    let file_path = workspace.join("smoke-note.txt");
    let file_written = file_path.exists();

    eprintln!("saw stop: {saw_stop}");
    eprintln!("agent said: {last_text}");
    eprintln!(
        "client-mediated calls: fs/read_text_file={read_calls} fs/write_text_file={write_calls} terminal/create={terminal_creates} terminal/wait_for_exit={terminal_waits}"
    );
    eprintln!("file written: {file_written} ({})", file_path.display());

    let _ = client.shutdown().await;
    let _ = server.shutdown().await;

    assert!(
        file_written,
        "agent never wrote smoke-note.txt through the client"
    );
    assert!(
        write_calls >= 1,
        "client never saw fs/write_text_file — did the agent fall back to local tools?"
    );
    assert!(
        terminal_creates >= 1,
        "client never saw terminal/create — did the agent fall back to local tools?"
    );
    assert!(
        read_calls >= 1,
        "client never saw fs/read_text_file — did the agent fall back to local tools?"
    );
}
