//! fs/terminal agent→client handlers.
//!
//! Plan 02 stubs every handler to return a JSON-RPC error; Plan 03 wires
//! these to real implementations. The stubs exist so an agent that probes the
//! capabilities advertised in `initialize` gets a clean error instead of a
//! hang.

use std::sync::Arc;

use super::transport::{BoxFuture, MethodHandler};

/// The agent→client methods this crate stubs.
pub const STUBBED_METHODS: [&str; 7] = [
    "fs/read_text_file",
    "fs/write_text_file",
    "terminal/create",
    "terminal/output",
    "terminal/wait_for_exit",
    "terminal/kill",
    "terminal/release",
];

/// A stub handler that fails with a clear "not implemented" message.
pub fn not_implemented(method: &'static str) -> MethodHandler {
    let message = format!("{method}: not implemented (see Plan 03)");
    Arc::new(
        move |_params| -> BoxFuture<'static, Result<serde_json::Value, String>> {
            let message = message.clone();
            Box::pin(async move { Err(message) })
        },
    )
}

/// Builds the [`STUBBED_METHODS`] table of stub handlers.
pub fn table() -> Vec<(&'static str, MethodHandler)> {
    STUBBED_METHODS
        .iter()
        .map(|&method| (method, not_implemented(method)))
        .collect()
}
