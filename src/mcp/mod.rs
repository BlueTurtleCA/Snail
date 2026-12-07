//! Snail's MCP server: human-in-the-loop prompt tools for the ACP agent.
//!
//! Snail advertises an MCP server to the agent via `session/new`'s
//! `mcpServers` list (the Android Studio / Xcode pattern — see
//! `Plans/mcp-prompt-server.md`). The agent connects through the `mcp-bridge`
//! stdio tunnel; the real server lives in-process and surfaces each prompt as
//! an overlay in the Snail TUI.
//!
//! - [`tools`]: the two prompt tools (`user_prompt`, `multiple_choice`),
//!   their schemas and validation, and [`PromptHub`] — the single in-flight
//!   prompt slot the TUI resolves.
//! - [`server`]: the line-delimited JSON-RPC MCP server over loopback TCP,
//!   plus [`McpEndpoint`] (the bound listener).
//! - [`bridge`]: the stdio↔TCP tunnel the agent launches.

pub mod bridge;
pub mod server;
pub mod tools;

pub use server::{McpEndpoint, McpServer, spawn};
pub use tools::{PromptAnswer, PromptHub, PromptOutcome, PromptRequest};
