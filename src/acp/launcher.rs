//! Launching and tearing down the ACP agent subprocess.
//!
//! Spawns the configured server command (`[command, args...]`), pipes stdin/
//! stdout to the transport, forwards stderr to the user's stderr, and — on
//! shutdown — gives the agent a short grace period before force-killing it.
//!
//! The command string is parsed shell-style (quotes supported); no shell is
//! involved, so `command --args` needs no extra quoting.

use std::fmt;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;

/// Grace period between stdin close and force-kill on shutdown.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Upper bound on the command string (defense against pathological input).
const MAX_COMMAND_LINE_BYTES: usize = 16 * 1024;

/// Error returned by [`spawn`].
#[derive(Debug)]
pub enum LaunchError {
    /// The command string was empty or unparseable.
    InvalidCommand(String),
    /// The child could not be spawned.
    Spawn(std::io::Error),
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchError::InvalidCommand(message) => write!(f, "invalid server command: {message}"),
            LaunchError::Spawn(err) => write!(f, "failed to launch agent: {err}"),
        }
    }
}

impl std::error::Error for LaunchError {}

/// Splits a command line into argv, honoring single/double quotes.
/// No shell expansion. Splits on ASCII whitespace outside quotes.
///
/// Quoting is for protecting paths and arguments containing whitespace;
/// e.g. `"terrapin.exe" --server "http://localhost:8080"`.
pub fn split_command(line: &str) -> Result<Vec<String>, LaunchError> {
    if line.len() > MAX_COMMAND_LINE_BYTES {
        return Err(LaunchError::InvalidCommand(format!(
            "command line exceeds {MAX_COMMAND_LINE_BYTES} bytes"
        )));
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut seen_any = false;
    for c in line.chars() {
        match c {
            '"' | '\'' if quote.is_none() => {
                quote = Some(c);
                seen_any = true;
            }
            '"' | '\'' if quote == Some(c) => {
                quote = None;
                seen_any = true;
            }
            c if (c == ' ' || c == '\t' || c == '\n' || c == '\r') && quote.is_none() => {
                if seen_any {
                    tokens.push(std::mem::take(&mut current));
                    seen_any = false;
                }
            }
            c => {
                current.push(c);
                seen_any = true;
            }
        }
    }
    if quote.is_some() {
        return Err(LaunchError::InvalidCommand("unmatched quote".into()));
    }
    if seen_any {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return Err(LaunchError::InvalidCommand("command line is empty".into()));
    }
    Ok(tokens)
}

/// An agent subprocess, with its pipes split for transport and stderr forwarding.
pub struct SpawnedServer {
    child: Child,
    stderr_task: Option<JoinHandle<()>>,
}

impl SpawnedServer {
    /// Takes the child's stdin handle (to be owned by the transport).
    /// The pipe is closed when the returned handle is dropped.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Takes the child's stdout handle (read by the dispatcher).
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Gracefully shuts the agent down: the stdin pipe is already closed by
    /// the transport (the agent exits on stdin EOF); wait with a grace period
    /// and force-kill if the agent is still alive.
    pub async fn shutdown(mut self) -> ShutdownOutcome {
        // Stop the stderr forwarder and release the handle before waiting.
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }

        // The stdin pipe was dropped by the transport; the agent should exit.
        // Give it a grace period, then force-kill.
        match tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await {
            Ok(Ok(status)) => ShutdownOutcome::Graceful(status.success()),
            Ok(Err(_)) => ShutdownOutcome::Killed,
            Err(_) => {
                let _ = self.child.start_kill();
                // Reap the child; the second wait is expected to return quickly.
                let _ = tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await;
                ShutdownOutcome::Killed
            }
        }
    }
}

/// How the agent exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// The agent exited on its own (stdin EOF), with a success or failure code.
    Graceful(bool),
    /// The agent had to be force-killed.
    Killed,
}

/// Spawns the server command and returns the child plus the stderr forwarder.
pub async fn spawn(command_line: &str) -> Result<SpawnedServer, LaunchError> {
    let tokens = split_command(command_line)?;
    spawn_argv(tokens).await
}

/// Spawns an agent from an explicit argv vector (used by the config-file
/// `[server]` path, which carries no quoting/shell semantics).
pub async fn spawn_argv(tokens: Vec<String>) -> Result<SpawnedServer, LaunchError> {
    if tokens.is_empty() {
        return Err(LaunchError::InvalidCommand("command line is empty".into()));
    }
    let mut tokens = tokens;
    let program = tokens.remove(0);
    let args: Vec<String> = tokens;

    let mut command = tokio::process::Command::new(&program);
    command.args(&args);
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());

    let mut child = command.spawn().map_err(LaunchError::Spawn)?;

    // Forward the agent's stderr line-by-line to our stderr (so Terrapin's
    // diagnostics are visible). Stdio is piped so this never mixes into stdout.
    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tokio::io::stderr()
                    .write_all(format!("[agent] {line}\n").as_bytes())
                    .await;
            }
        })
    });

    Ok(SpawnedServer { child, stderr_task })
}
