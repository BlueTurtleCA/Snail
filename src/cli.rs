//! CLI definition for the `snail` binary (clap, derive API).
//!
//! Plan 01 defined the four subcommands; Plan 02 wired up `acp ping`;
//! Plan 04 adds the interactive TUI entry point (bare `snail`), headless
//! `--print` / `--json` modes, and the global `--workspace` / `--server-command`
//! flags. `run` and `queue` remain unimplemented placeholders until Plan 05.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// A terminal ACP client (BYOA, like Terrapin, but for the terminal).
#[derive(Debug, Parser)]
#[command(name = "snail", version, about, long_about = None)]
pub struct Cli {
    /// Print the agent's streamed text to stdout and exit (one-shot headless mode).
    #[arg(long, value_name = "PROMPT")]
    pub print: Option<String>,

    /// Emit one typed NDJSON event per session/update notification, then a
    /// final stop line, and exit (one-shot headless mode).
    #[arg(long, value_name = "PROMPT", conflicts_with = "print")]
    pub json: Option<String>,

    /// Workspace root for the session (default: current directory).
    #[arg(long, value_name = "PATH")]
    pub workspace: Option<PathBuf>,

    /// Command line of the ACP server, e.g.
    /// `"terrapin --server http://localhost:8080"`.
    /// Falls back to $SNAIL_ACP_SERVER_COMMAND and `~/.snail/config.toml`.
    #[arg(long, value_name = "COMMAND")]
    pub server_command: Option<String>,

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
    /// Tunnel stdio MCP traffic to a running Snail MCP endpoint. Launched by
    /// the agent via the `mcpServers` entry Snail registers in `session/new`;
    /// not meant to be run by hand.
    McpBridge {
        /// Port of the Snail MCP endpoint (loopback).
        #[arg(long, value_name = "PORT")]
        port: u16,
        /// Token the endpoint expects in the bridge hello line.
        #[arg(long, value_name = "TOKEN")]
        token: String,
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
