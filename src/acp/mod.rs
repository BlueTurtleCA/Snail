//! ACP transport, client facade and fs/terminal handler stubs.
//!
//! See `Plans/02-acp-stdio-transport.md` for the design.
//!
//! - [`events`]: typed events surfaced from a `session/prompt` turn.
//! - [`transport`]: line-delimited JSON-RPC over stdio (or any byte stream).
//! - [`client`]: the `AcpClient` facade (initialize / session / prompt).
//! - [`launcher`]: spawns and shuts down the agent subprocess.
//! - [`tools`]: fs/terminal handler stubs (Plan 03 wires these for real).

pub mod client;
pub mod events;
pub mod launcher;
pub mod tools;
pub mod transport;

pub use client::{AcpClient, InitializeResult, PromptStream};
pub use events::PromptEvent;
pub use launcher::{LaunchError, ShutdownOutcome, spawn as spawn_agent};
pub use transport::{DEFAULT_TIMEOUT, Transport, TransportError};
