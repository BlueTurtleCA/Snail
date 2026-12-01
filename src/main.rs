//! `snail` entry point.
//!
//! Plan 01: parse args, dispatch. Plan 02: `acp ping` launches a server and
//! runs `initialize` to prove the whole path against a real Terrapin.
//! Plan 03: `acp ping` installs the real fs/terminal handlers, so the client
//! mediates every file and process the agent wants to run.
//! The remaining subcommands (`ui`, `run`, `queue`) are unimplemented
//! placeholders until their plans land.

use clap::{CommandFactory, Parser};
use snail::acp::tools;
use snail::acp::{AcpClient, Transport, spawn_agent};
use snail::cli::{AcpSubcommand, Cli, Command, PingArgs};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = dispatch(cli).await;
    std::process::exit(code);
}

async fn dispatch(cli: Cli) -> i32 {
    match cli.command {
        None => {
            // No subcommand: show help (which lists the subcommands).
            if let Err(err) = Cli::command().print_help() {
                eprintln!("error: failed to print help: {err}");
                return 1;
            }
            0
        }
        Some(Command::Ui) => unimplemented!(
            "`snail ui` is not yet implemented — it arrives in Plan 04 (see Plans/04-interactive-tui.md)"
        ),
        Some(Command::Run) => unimplemented!(
            "`snail run` is not yet implemented — it arrives in Plan 05 (see Plans/05-orchestrator.md)"
        ),
        Some(Command::Queue) => unimplemented!(
            "`snail queue` is not yet implemented — it arrives in Plan 05 (see Plans/05-orchestrator.md)"
        ),
        Some(Command::Acp { command }) => match command {
            None => {
                // No acp subcommand: show acp-specific help.
                println!("Usage: snail acp <SUBCOMMAND>");
                println!();
                println!("Subcommands:");
                println!("  ping    Launch the configured server and run initialize");
                println!();
                println!("Options:");
                println!("  -h, --help    Print this message");
                0
            }
            Some(AcpSubcommand::Ping(ping)) => run_ping(&ping).await,
        },
    }
}

/// Runs `snail acp ping`: launch the configured server, run `initialize`,
/// print the negotiated capabilities and agent info, then shut down cleanly.
async fn run_ping(args: &PingArgs) -> i32 {
    let command_line = args
        .server_command
        .clone()
        .or_else(|| std::env::var("SNAIL_ACP_SERVER_COMMAND").ok());
    let Some(command_line) = command_line else {
        eprintln!("error: no ACP server command given");
        eprintln!("hint: pass --server-command \"<command>\" or set SNAIL_ACP_SERVER_COMMAND");
        return 2;
    };

    let mut server = match spawn_agent(&command_line).await {
        Ok(server) => server,
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!(
                "hint: example: snail acp ping --server-command \"terrapin --server http://localhost:8080\""
            );
            return 2;
        }
    };

    let Some(stdin) = server.take_stdin() else {
        eprintln!("error: agent was spawned without a stdin pipe");
        let _ = server.shutdown().await;
        return 2;
    };
    let Some(stdout) = server.take_stdout() else {
        eprintln!("error: agent was spawned without a stdout pipe");
        let _ = server.shutdown().await;
        return 2;
    };

    let transport = Transport::new(stdin, stdout);
    let client = AcpClient::new(transport);

    // Install the real fs/terminal handlers (Plan 03): file reads/writes and
    // process spawning are mediated by the client, confined to the session's
    // workspace root.
    for (method, handler) in tools::fs::handlers(client.workspace_table()) {
        client.transport().register_handler(method, handler).await;
    }
    for (method, handler) in
        tools::terminal::handlers(client.workspace_table(), client.terminal_registry())
    {
        client.transport().register_handler(method, handler).await;
    }

    let outcome = client.initialize().await;

    // Best-effort clean shutdown regardless of outcome.
    let _ = client.shutdown().await;
    let _ = server.shutdown().await;

    match outcome {
        Ok(info) => {
            println!("ACP server connected (protocol v{})", info.protocol_version);
            println!("  agent:       {}", info.agent_info);
            println!("  capabilities: {}", info.agent_capabilities);
            0
        }
        Err(err) => {
            eprintln!("error: initialize failed: {err}");
            2
        }
    }
}
