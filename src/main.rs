//! `snail` entry point.
//!
//! Plan 01: parse args, dispatch to the placeholder subcommands. Each
//! subcommand is an `unimplemented!` placeholder with a clear error message;
//! later plans (02-05) fill in the real implementations.

use clap::{CommandFactory, Parser};
use snail::cli::{Cli, Command};

fn main() {
    let cli = Cli::parse();
    match cli.command {
        None => {
            // No subcommand: show help (which lists the future subcommands).
            if let Err(err) = Cli::command().print_help() {
                eprintln!("error: failed to print help: {err}");
                std::process::exit(1);
            }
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
        Some(Command::Acp) => unimplemented!(
            "`snail acp` is not yet implemented — it arrives in Plan 02 (see Plans/02-acp-stdio-transport.md)"
        ),
    }
}
