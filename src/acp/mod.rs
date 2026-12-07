//! ACP transport, client facade and fs/terminal agent→client handlers.
//!
//! See `Plans/02-acp-stdio-transport.md` and `Plans/03-client-tools.md` for
//! the design of the first two pieces and the tools respectively.
//!
//! - [`events`]: typed events surfaced from a `session/prompt` turn.
//! - [`transport`]: line-delimited JSON-RPC over stdio (or any byte stream).
//! - [`client`]: the `AcpClient` facade (initialize / session / prompt).
//! - [`launcher`]: spawns and shuts down the agent subprocess.
//! - [`tools`]: the fs/terminal handlers (`fs::handlers`, `terminal::handlers`).

pub mod client;
pub mod events;
pub mod launcher;
pub mod tools;
pub mod transport;

pub use client::{
    AcpClient, ConfigOption, ConfigSelectOption, InitializeResult, PromptStream, SessionInfo,
    SteeringOutcome,
};
pub use events::{PlanEntry, PromptEvent, ToolContent, UsageCost};
pub use launcher::{LaunchError, ShutdownOutcome, SpawnedServer, spawn as spawn_agent, spawn_argv};
pub use transport::{DEFAULT_TIMEOUT, Transport, TransportError};
