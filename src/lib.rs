//! Snail — a terminal ACP client.
//!
//! Snail is bring-your-own-agent (BYOA), like Terrapin, but for the terminal.
//! It speaks ACP (Agent Client Protocol) over stdio and is being built out in
//! stages — see the `Plans/` directory for the roadmap.
//!
//! Layout:
//! - [`cli`]: clap subcommand definitions.
//! - [`acp`]: transport, client facade, fs/terminal handlers, agent launcher.
//! - [`config`]: placeholder (Plan 04).

pub mod acp;
pub mod cli;
pub mod config;

pub use cli::{Cli, Command};
