//! CLI definition for the `snail` binary (clap, derive API).
//!
//! Plan 01 defines the four top-level subcommands; Plan 02 wires up `acp ping`.
//! The remaining subcommands (`ui`, `run`, `queue`) remain unimplemented
//! placeholders until their plans land.

use clap::{Args, Parser, Subcommand};

/// A terminal ACP client (BYOA, like Terrapin, but for the terminal).
#[derive(Debug, Parser)]
#[command(name = "snail", version, about, long_about = None)]
pub struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Launch the interactive terminal UI.
    Ui,
    /// Run the orchestrator (drain the job queue headlessly).
    Run,
    /// Manage the job queue.
    Queue,
    /// ACP transport dev tooling.
    Acp {
        /// ACP dev tooling subcommand.
        #[command(subcommand)]
        command: Option<AcpSubcommand>,
    },
}

/// Subcommands under `acp`.
#[derive(Debug, Subcommand)]
pub enum AcpSubcommand {
    /// Launch the configured server and run `initialize` (dev tool).
    Ping(PingArgs),
}

/// Arguments for `acp ping`.
#[derive(Debug, Args)]
pub struct PingArgs {
    /// Command line of the ACP server to launch, e.g.
    /// `"terrapin --server http://localhost:8080"`.
    /// Falls back to the `SNAIL_ACP_SERVER_COMMAND` environment variable.
    #[arg(long, value_name = "COMMAND")]
    pub server_command: Option<String>,
}
