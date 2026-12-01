//! CLI definition for the `snail` binary (clap, derive API).
//!
//! Plan 01 defines the *shape* of the CLI only: the four subcommands below
//! exist so that help output lists them, and each is an `unimplemented!`
//! placeholder until its plan lands. Plans 02–05 wire up each subcommand.

use clap::{Parser, Subcommand};

/// A terminal ACP client (BYOA, like Terrapin, but for the terminal).
#[derive(Debug, Parser)]
#[command(name = "snail", version, about, long_about = None)]
pub struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Future subcommands. Each is a placeholder until its plan lands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Launch the interactive terminal UI.
    Ui,
    /// Run the orchestrator (drain the job queue headlessly).
    Run,
    /// Manage the job queue.
    Queue,
    /// ACP transport dev tooling (e.g. `acp ping`).
    Acp,
}
