//! `snail` entry point.
//!
//! Plan 01: parse args, dispatch. Plan 02: `acp ping`. Plan 03: the real
//! fs/terminal handlers behind `acp ping`. Plan 04: interactive TUI on a
//! TTY, `--print` / `--json` headless modes (auto-detected from stdout),
//! config resolution (CLI flags > env > `~/.snail/config.toml` > defaults).

use std::io::{IsTerminal, Read};

use clap::{CommandFactory, Parser};
use snail::acp::{self, AcpClient, spawn_agent, spawn_argv, tools};
use snail::cli::{AcpSubcommand, Cli, Command, PingArgs};
use snail::config::{CliFlags, Config, ServerSpec};
use snail::headless;
use snail::mcp;
use snail::ui::App;
use snail::ui::animation;
use snail::ui::tui::run_tui;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = dispatch(cli).await;
    std::process::exit(code);
}

async fn dispatch(cli: Cli) -> i32 {
    // `--print` / `--json` are mutually exclusive with a subcommand: they are
    // top-level modes, not subcommand flags.
    if cli.print.is_some() || cli.json.is_some() {
        if cli.command.is_some() {
            eprintln!("error: --print/--json cannot be combined with a subcommand");
            return 2;
        }
        return run_headless(
            &cli,
            cli.print
                .as_ref()
                .map(|_| HeadlessMode::Print)
                .unwrap_or(HeadlessMode::Json),
        )
        .await;
    }

    match cli.command {
        None => {
            // Auto-detect: TUI on a TTY, `--print` otherwise.
            if std::io::stdout().is_terminal() {
                return run_ui(&cli).await;
            }
            // Non-TTY stdout: read the prompt from stdin and print the
            // answer (auto-fallback to --print).
            match read_stdin_prompt() {
                Ok(Some(prompt)) => {
                    run_headless_with_prompt(&cli, HeadlessMode::Print, &prompt).await
                }
                Ok(None) => {
                    // No prompt piped in: show help.
                    if let Err(err) = Cli::command().print_help() {
                        eprintln!("error: failed to print help: {err}");
                        return 1;
                    }
                    0
                }
                Err(err) => {
                    eprintln!("error: failed to read prompt from stdin: {err}");
                    2
                }
            }
        }
        Some(Command::Ui) => run_ui(&cli).await,
        Some(Command::Run) => {
            eprintln!("error: `snail run` is not yet implemented (Plan 05)");
            2
        }
        Some(Command::Queue) => {
            eprintln!("error: `snail queue` is not yet implemented (Plan 05)");
            2
        }
        Some(Command::McpBridge { port, token }) => run_mcp_bridge(port, &token).await,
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

/// The two headless modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadlessMode {
    Print,
    Json,
}

/// Loads the resolved configuration (CLI flags > env > config file > defaults).
fn load_config(cli: &Cli) -> Result<Config, String> {
    let cli_flags = CliFlags {
        server_command: cli.server_command.clone(),
        workspace: cli.workspace.clone(),
    };
    let env = |key: &str| std::env::var(key).ok();
    Config::load(cli_flags, env).map_err(|err| err.to_string())
}

/// Spawns the agent from the resolved config and installs the fs/terminal
/// handlers, returning the bundled `(server, client)` pair.
async fn spawn_with_client(config: &Config) -> Result<(acp::SpawnedServer, AcpClient), String> {
    // Manage the server with a fresh spawn (the caller owns it).
    let mut server = match &config.server {
        ServerSpec::CommandLine(line) => spawn_agent(line).await.map_err(|e| e.to_string())?,
        ServerSpec::Structured { command, args } => {
            let mut argv = vec![command.clone()];
            argv.extend(args.iter().cloned());
            spawn_argv(argv).await.map_err(|e| e.to_string())?
        }
    };

    let Some(stdin) = server.take_stdin() else {
        return Err("agent was spawned without a stdin pipe".to_string());
    };
    let Some(stdout) = server.take_stdout() else {
        return Err("agent was spawned without a stdout pipe".to_string());
    };

    let transport = acp::Transport::new(stdin, stdout);
    let client = AcpClient::new(transport);

    // Install the real fs/terminal handlers (Plan 03): file reads/writes and
    // process spawning are mediated by the client, confined to the session's
    // workspace root, and subject to the shared tool policy (plan mode).
    for (method, handler) in
        tools::fs::handlers_with(client.workspace_table(), client.tool_policy())
    {
        client.transport().register_handler(method, handler).await;
    }
    for (method, handler) in tools::terminal::handlers_with_policy(
        client.workspace_table(),
        client.terminal_registry(),
        client.tool_policy(),
    ) {
        client.transport().register_handler(method, handler).await;
    }

    Ok((server, client))
}

/// Builds the initial App and (possibly) starts it against a fresh session.
async fn run_ui(cli: &Cli) -> i32 {
    let config = match load_config(cli) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    if !std::io::stdout().is_terminal() {
        eprintln!("error: snail is an interactive UI and stdout is not a TTY");
        eprintln!("hint: use --print '<prompt>' or --json '<prompt>' for headless output");
        return 2;
    }

    let (server, client, info) =
        match animation::run_animated_startup(&config, run_startup(&config)).await {
            Ok(triple) => triple,
            Err(err) => {
                eprintln!("error: {err}");
                return 2;
            }
        };

    let agent_info = info.agent_info;
    let agent_name = agent_info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let agent_version = agent_info
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("?")
        .to_string();

    let mut app = App::new(
        config.workspace.clone(),
        config.echo_thoughts,
        config.thoughts_collapsed,
        config.tool_timeline_limit,
    );
    app.set_agent_info(&agent_name, &agent_version, info.protocol_version);
    app.set_steering_supported(info.steering_supported);

    // Advertise the MCP prompt server to the agent (interactive mode only):
    // bind the endpoint and register the stdio bridge entry so `session/new`
    // (and `/resume`'s `session/load`) carry it. The hub is always created —
    // the TUI reads it for prompt overlays even when the endpoint is off.
    let prompt_hub = mcp::tools::PromptHub::new();
    let mcp_endpoint = if config.mcp_enabled {
        start_mcp_endpoint(&client, prompt_hub.clone()).await
    } else {
        None
    };

    // TUI (creates/reuses the session itself; errors are shown in the UI).
    let agent_log = server.stderr_log_path().map(|p| p.to_path_buf());

    // The snail-side session log (for /resume and /forget); falls back to an
    // in-memory log when the home directory is unknown.
    let mut session_log = match snail::sessions::SessionLog::default_path() {
        Some(path) => snail::sessions::SessionLog::load(path),
        None => snail::sessions::SessionLog::disabled(),
    };

    let ui_result = run_tui(
        &client,
        &mut app,
        &mut session_log,
        &prompt_hub,
        config.notify_on_turn,
    )
    .await;

    // Shut down cleanly regardless.
    if let Some(endpoint) = mcp_endpoint {
        endpoint.shutdown().await;
    }
    let _ = client.shutdown().await;
    let _ = server.shutdown().await;

    // Let the user know where the agent's diagnostics went.
    if let Some(path) = agent_log {
        eprintln!("agent log: {}", path.display());
    }

    match ui_result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            2
        }
    }
}

/// The startup work: spawn the agent and send `initialize`. On initialize
/// failure the spawned agent is shut down before returning.
async fn run_startup(
    config: &Config,
) -> Result<(acp::SpawnedServer, AcpClient, snail::acp::InitializeResult), String> {
    let (server, client) = spawn_with_client(config).await?;
    match initialize_ui(&client).await {
        Ok(info) => Ok((server, client, info)),
        Err(err) => {
            let _ = server.shutdown().await;
            Err(format!("initialize failed: {err}"))
        }
    }
}

/// Initializes the client and returns the full `InitializeResult`.
async fn initialize_ui(client: &AcpClient) -> Result<snail::acp::InitializeResult, String> {
    client.initialize().await.map_err(|e| e.to_string())
}

/// One-shot headless mode (--print / --json). Exits 0 on end_turn, 1 on
/// cancelled/error, 2 on setup errors.
async fn run_headless(cli: &Cli, mode: HeadlessMode) -> i32 {
    let prompt = match (cli.print.clone(), cli.json.clone()) {
        (Some(p), _) | (_, Some(p)) => p,
        _ => unreachable!("headless requires a prompt"),
    };
    run_headless_with_prompt(cli, mode, &prompt).await
}

/// One-shot headless mode with an explicit prompt string.
async fn run_headless_with_prompt(cli: &Cli, mode: HeadlessMode, prompt: &str) -> i32 {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        eprintln!("error: no prompt given (pass --print '<prompt>' or pipe a prompt into stdin)");
        return 2;
    }

    let config = match load_config(cli) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    let (server, client) = match spawn_with_client(&config).await {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };

    if let Err(err) = client.initialize().await {
        eprintln!("error: initialize failed: {err}");
        let _ = server.shutdown().await;
        return 2;
    }

    let workspace = config.workspace.to_string_lossy().to_string();
    let session_id = match client.new_session(&workspace).await {
        Ok(info) => info.session_id,
        Err(err) => {
            eprintln!("error: session/new failed: {err}");
            let _ = server.shutdown().await;
            return 2;
        }
    };

    // Write to stdout, flushed per event (see headless module).
    // BufWriter<Stdout> is an owned, Send-able handle (a StdoutLock is not).
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout);

    let agent_log = server.stderr_log_path().map(|p| p.to_path_buf());

    let outcome = match mode {
        HeadlessMode::Print => headless::run_print(&client, &session_id, prompt, &mut out).await,
        HeadlessMode::Json => headless::run_json(&client, &session_id, prompt, &mut out).await,
    };

    let _ = client.shutdown().await;
    let _ = server.shutdown().await;

    // Let the user know where the agent's diagnostics went.
    if let Some(path) = agent_log {
        eprintln!("agent log: {}", path.display());
    }

    match outcome {
        Ok(outcome) => outcome.exit_code(),
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

/// Reads a prompt from stdin (non-TTY fallback). Returns `Ok(None)` if
/// stdin is empty (EOF immediately).
fn read_stdin_prompt() -> std::io::Result<Option<String>> {
    // Read stdin to EOF; empty/whitespace = no prompt.
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

/// `snail mcp-bridge`: tunnel stdio MCP traffic to a running Snail MCP
/// endpoint. The agent launches this via the `mcpServers` entry Snail
/// registers in `session/new`; stdout carries only tunneled MCP traffic.
async fn run_mcp_bridge(port: u16, token: &str) -> i32 {
    match mcp::bridge::run_bridge(port, token, tokio::io::stdin(), tokio::io::stdout()).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: mcp-bridge: {err}");
            1
        }
    }
}

/// Starts the MCP endpoint and registers its bridge entry with the client so
/// `session/new` advertises it. Returns `None` (with a stderr warning) when
/// the endpoint cannot start or the bridge command cannot be resolved.
async fn start_mcp_endpoint(
    client: &AcpClient,
    hub: mcp::tools::PromptHub,
) -> Option<mcp::server::McpEndpoint> {
    let endpoint = match mcp::server::spawn(mcp::server::McpServer::new(hub)).await {
        Ok(endpoint) => endpoint,
        Err(err) => {
            eprintln!("warning: failed to start the MCP server: {err}");
            return None;
        }
    };
    match mcp::server::bridge_entry(&endpoint) {
        Ok(entry) => {
            client.set_mcp_servers(vec![entry]);
            Some(endpoint)
        }
        Err(err) => {
            eprintln!("warning: failed to register the MCP server: {err}");
            endpoint.shutdown().await;
            None
        }
    }
}

/// `acp ping` (unchanged behavior: Launch the configured server and run initialize).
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

    let transport = acp::Transport::new(stdin, stdout);
    let client = AcpClient::new(transport);

    // Install real fs/terminal handlers (Plan 03).
    for (method, handler) in tools::fs::handlers(client.workspace_table()) {
        client.transport().register_handler(method, handler).await;
    }
    for (method, handler) in
        tools::terminal::handlers(client.workspace_table(), client.terminal_registry())
    {
        client.transport().register_handler(method, handler).await;
    }

    let outcome = client.initialize().await;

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
