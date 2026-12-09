//! Configuration for the `snail` binary.
//!
//! Resolves the workspace root, the server command and UI preferences from
//! the standard layering: **CLI flags > environment > `~/.snail/config.toml` > defaults**.
//! The CLI is the flag layer (`--server-command`, `--workspace`), the
//! environment is `SNAIL_ACP_SERVER_COMMAND` / `SNAIL_WORKSPACE`, and
//! everything else comes from the config file with sane defaults.
//!
//! [`Config::resolve`] is a pure function so tests can drive every layer
//! without touching the real environment or the user's config file.
//!
//! Example `~/.snail/config.toml`:
//!
//! ```toml
//! [server]
//! command = "terrapin"
//! args = ["--server", "http://localhost:8080"]
//!
//! [session]
//! workspace = "/path/to/project"
//!
//! [ui]
//! echo_thoughts = true
//! thoughts_collapsed = true
//! tool_timeline_limit = 20
//! startup_animation = true
//! startup_animation_ms = 2000
//! notify_on_turn = "osc"
//!
//! [jobs]
//! concurrency = 1
//!
//! [mcp]
//! enabled = true
//! ```

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::acp::tools::normalize_absolute;

/// Environment variable for the server command line (mirrors
/// `snail acp ping --server-command`).
pub const SERVER_COMMAND_ENV: &str = "SNAIL_ACP_SERVER_COMMAND";
/// Environment variable for the workspace root.
pub const WORKSPACE_ENV: &str = "SNAIL_WORKSPACE";
/// Environment variable that overrides the config file path
/// (default: `~/.snail/config.toml`). Primarily for tests.
pub const CONFIG_PATH_ENV: &str = "SNAIL_CONFIG";

/// Default tool-timeline length in the TUI.
pub const DEFAULT_TIMELINE_LIMIT: usize = 20;
/// Default collapsed state for thinking blocks in the TUI.
pub const DEFAULT_THOUGHTS_COLLAPSED: bool = true;
/// Default startup-animation length in milliseconds. The animation starts at
/// launch and ends as soon as the agent has booted (or this window elapses,
/// whichever comes first).
pub const DEFAULT_STARTUP_ANIMATION_MS: u64 = 2000;
/// Default job concurrency (placeholder; Plan 05 owns the queue).
pub const DEFAULT_JOBS_CONCURRENCY: usize = 1;
/// Default for `[mcp] enabled`: Snail offers its MCP prompt server to the
/// agent unless turned off.
pub const DEFAULT_MCP_ENABLED: bool = true;
/// Default for `[ui] notify_on_turn`: terminal escape sequences (OSC 777 +
/// OSC 9), which show a native notification on terminals that support them and
/// are silently ignored elsewhere.
pub const DEFAULT_NOTIFY_ON_TURN: NotifyMode = NotifyMode::Osc;

/// Errors from config loading/resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// No server command was given (no CLI flag, env var or config section).
    NoServerCommand,
    /// The config file could not be read or parsed.
    Invalid(String),
    /// The file could not be parsed as TOML.
    Parse(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::NoServerCommand => write!(
                f,
                "no ACP server command given (pass --server-command, set SNAIL_ACP_SERVER_COMMAND, or add [server] to ~/.snail/config.toml)"
            ),
            ConfigError::Invalid(message) => write!(f, "invalid config: {message}"),
            ConfigError::Parse(message) => write!(f, "config parse error: {message}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// How Snail alerts the user when a turn ends (config: `[ui] notify_on_turn`).
///
/// - [`Off`]: never notify.
/// - [`Bell`]: emit a terminal bell (`BEL`, `\x07`); the terminal's own
///   bell/flash/sound setting decides what the user sees.
/// - [`Osc`]: emit `OSC 777` + `OSC 9` escape sequences. Terminals that
///   support them (Ghostty, kitty, iTerm2, WezTerm, Warp, VS Code, recent
///   Windows Terminal) show a native notification; others ignore the bytes.
/// - [`Toast`]: spawn the platform notification helper (`osascript` on macOS,
///   `notify-send` on Linux, a PowerShell WinRT toast on Windows) for delivery
///   that doesn't depend on terminal support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyMode {
    /// No notification.
    Off,
    /// Terminal bell.
    Bell,
    /// Terminal escape sequences (the default).
    Osc,
    /// Platform notification helper subprocess.
    Toast,
}

/// The resolved server spec (see [`ServerSpec`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerSpec {
    /// Shell-style command line (CLI `--server-command`, `SNAIL_ACP_SERVER_COMMAND`).
    CommandLine(String),
    /// Structured command + args (config file `[server]`).
    Structured { command: String, args: Vec<String> },
}

/// The CLI flag layer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliFlags {
    /// Shell-style command line (`--server-command`).
    pub server_command: Option<String>,
    /// Workspace root (`--workspace`).
    pub workspace: Option<PathBuf>,
}

/// The merged, resolved configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// How to launch the ACP agent.
    pub server: ServerSpec,
    /// Workspace root (absolute, lexically normalized).
    pub workspace: PathBuf,
    /// Whether the TUI echoes thought chunks.
    pub echo_thoughts: bool,
    /// Whether thinking blocks start collapsed when created (a per-block toggle can still flip them).
    pub thoughts_collapsed: bool,
    /// Maximum number of tool-timeline entries kept in the TUI.
    pub tool_timeline_limit: usize,
    /// Whether the startup animation (snail slinking across the screen) plays
    /// on launch.
    pub startup_animation: bool,
    /// Total startup-animation length in milliseconds. The animation cuts off
    /// early once startup work completes.
    pub startup_animation_ms: u64,
    /// (Plan 05 placeholder) intended job concurrency.
    pub jobs_concurrency: usize,
    /// Whether Snail advertises its MCP prompt server to the agent via
    /// `session/new`'s `mcpServers` (interactive mode only).
    pub mcp_enabled: bool,
    /// How the interactive TUI alerts the user when a turn ends.
    pub notify_on_turn: NotifyMode,
}

/// The on-disk config file shape (all sections optional).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub server: ServerSection,
    pub session: SessionSection,
    pub ui: UiSection,
    pub jobs: JobsSection,
    pub mcp: McpSection,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ServerSection {
    pub command: Option<String>,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SessionSection {
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UiSection {
    pub echo_thoughts: Option<bool>,
    pub thoughts_collapsed: Option<bool>,
    pub tool_timeline_limit: Option<usize>,
    pub startup_animation: Option<bool>,
    pub startup_animation_ms: Option<u64>,
    pub notify_on_turn: Option<NotifyMode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct JobsSection {
    pub concurrency: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct McpSection {
    pub enabled: Option<bool>,
}

impl Config {
    /// Loads the config file (or the `SNAIL_CONFIG` override) and resolves the
    /// full configuration.
    pub fn load(
        cli: CliFlags,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Config, ConfigError> {
        let path = config_path(&env);
        let cwd = std::env::current_dir().map_err(|e| ConfigError::Invalid(e.to_string()))?;
        Self::from_file(cli, env, cwd.as_path(), &path)
    }

    /// Loads a specific config file and resolves the full configuration.
    /// `cwd` is used as the default workspace.
    pub fn from_file(
        cli: CliFlags,
        env: impl Fn(&str) -> Option<String>,
        cwd: &Path,
        config_path: &Path,
    ) -> Result<Config, ConfigError> {
        let file = read_file(config_path)?;
        Self::resolve(cli, env, file, cwd)
    }

    /// Pure resolution: merges the CLI flags, the env layer, the optional
    /// file and the defaults. `cwd` is the default workspace.
    pub fn resolve(
        cli: CliFlags,
        env: impl Fn(&str) -> Option<String>,
        file: FileConfig,
        cwd: &Path,
    ) -> Result<Config, ConfigError> {
        let server = resolve_server(&cli, &env, &file)?;
        let workspace = resolve_workspace(&cli, &env, &file, cwd);
        Ok(Config {
            server,
            workspace,
            echo_thoughts: file.ui.echo_thoughts.unwrap_or(true),
            thoughts_collapsed: file
                .ui
                .thoughts_collapsed
                .unwrap_or(DEFAULT_THOUGHTS_COLLAPSED),
            tool_timeline_limit: file
                .ui
                .tool_timeline_limit
                .unwrap_or(DEFAULT_TIMELINE_LIMIT),
            startup_animation: file.ui.startup_animation.unwrap_or(true),
            startup_animation_ms: file
                .ui
                .startup_animation_ms
                .unwrap_or(DEFAULT_STARTUP_ANIMATION_MS),
            jobs_concurrency: file.jobs.concurrency.unwrap_or(DEFAULT_JOBS_CONCURRENCY),
            mcp_enabled: file.mcp.enabled.unwrap_or(DEFAULT_MCP_ENABLED),
            notify_on_turn: file.ui.notify_on_turn.unwrap_or(DEFAULT_NOTIFY_ON_TURN),
        })
    }
}

fn read_file(path: &Path) -> Result<FileConfig, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents).map_err(|e| ConfigError::Parse(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileConfig::default()),
        Err(e) => Err(ConfigError::Invalid(format!("{}: {e}", path.display()))),
    }
}

fn resolve_server(
    cli: &CliFlags,
    env: &impl Fn(&str) -> Option<String>,
    file: &FileConfig,
) -> Result<ServerSpec, ConfigError> {
    if let Some(line) = cli.server_command.as_ref() {
        let line = line.trim();
        if !line.is_empty() {
            return Ok(ServerSpec::CommandLine(line.to_string()));
        }
    }
    if let Some(line) = env(SERVER_COMMAND_ENV) {
        let line = line.trim();
        if !line.is_empty() {
            return Ok(ServerSpec::CommandLine(line.to_string()));
        }
    }
    if let Some(command) = file.server.command.as_ref() {
        let command = command.trim();
        if !command.is_empty() {
            return Ok(ServerSpec::Structured {
                command: command.to_string(),
                args: file.server.args.clone(),
            });
        }
    }
    Err(ConfigError::NoServerCommand)
}

fn resolve_workspace(
    cli: &CliFlags,
    env: &impl Fn(&str) -> Option<String>,
    file: &FileConfig,
    cwd: &Path,
) -> PathBuf {
    let raw: Option<PathBuf> = cli
        .workspace
        .clone()
        .or_else(|| {
            env(WORKSPACE_ENV)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| file.session.workspace.clone());
    let candidate = raw.unwrap_or_else(|| cwd.to_path_buf());
    normalize_absolute(&candidate)
}

/// The config file path: `SNAIL_CONFIG` if set, else `~/.snail/config.toml`.
fn config_path(env: &impl Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(override_path) = env(CONFIG_PATH_ENV) {
        if !override_path.trim().is_empty() {
            return PathBuf::from(override_path.trim());
        }
    }
    let home = home_dir(env);
    home.map(|h| h.join(".snail").join("config.toml"))
        .unwrap_or_else(|| PathBuf::from(".snail/config.toml"))
}

fn home_dir(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = env(key) {
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    None
}
