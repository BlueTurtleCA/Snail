//! Shared test fixtures.
//!
//! `mod fixtures;` in an integration test pulls in the fake ACP agent and
//! the client-side helper utilities.

#![allow(dead_code)]
#![allow(unused_imports)]

pub mod fake_server;

pub use fake_server::{Behavior, FakeAgent, RecordedReply, Replay, ScriptStep, spawn_fake};

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use snail::acp::{AcpClient, tools};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Creates a unique empty temp-directory workspace for a test.
pub fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("snail-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Installs the REAL fs/terminal handlers on the client's transport — the
/// same wiring `snail acp ping` uses (this is the regression test's job to
/// keep honest).
pub async fn install_handlers(client: &AcpClient) {
    for (method, handler) in tools::fs::handlers(client.workspace_table()) {
        client.transport().register_handler(method, handler).await;
    }
    for (method, handler) in
        tools::terminal::handlers(client.workspace_table(), client.terminal_registry())
    {
        client.transport().register_handler(method, handler).await;
    }
}

/// Waits until the fake records at least this many replies (or the timeout
/// elapses — the test asserts on what it can find).
pub async fn wait_for_replies(
    recorded: &Arc<Mutex<Vec<RecordedReply>>>,
    n: usize,
    timeout: Duration,
) -> Vec<RecordedReply> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let replies = recorded.lock().unwrap();
            if replies.len() >= n {
                return replies.clone();
            }
        }
        if Instant::now() >= deadline {
            return recorded.lock().unwrap().clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
