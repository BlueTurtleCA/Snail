//! Launching and tearing down the ACP agent subprocess.
//!
//! Spawns the configured server command (`[command, args...]`), pipes stdin/
//! stdout to the transport, appends the agent's stderr line-by-line to a
//! log file, and — on shutdown — gives the agent a short grace period before
//! force-killing it.
//!
//! The command string is parsed shell-style (quotes supported); no shell is
//! involved, so `command --args` needs no extra quoting.

use std::fmt;
use std::path::{Path, PathBuf};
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

/// An agent subprocess, with its pipes split for transport and stderr logging.
pub struct SpawnedServer {
    child: Child,
    stderr_task: Option<JoinHandle<()>>,
    log_path: Option<PathBuf>,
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

    /// The log file the agent's stderr is appended to, if one is configured.
    /// `None` when the home directory is unknown — in that case the stderr
    /// lines are drained and discarded.
    pub fn stderr_log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Gracefully shuts the agent down: the stdin pipe is already closed by
    /// the transport (the agent exits on stdin EOF); wait with a grace period
    /// and force-kill if the agent is still alive.
    pub async fn shutdown(mut self) -> ShutdownOutcome {
        // Stop the stderr logger and release the handle before waiting.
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

/// Spawns the server command and returns the child plus the stderr logger.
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

    // Append the agent's stderr line-by-line to the log file (see
    // [`forward_stderr_to_log`]). stderr is piped so this never mixes into
    // stdout or corrupts the alternate-screen TUI.
    let log_path = default_log_path();
    let stderr_task = child.stderr.take().map(|stderr| {
        let log_path = log_path.clone();
        tokio::spawn(async move {
            forward_stderr_to_log(stderr, log_path).await;
        })
    });

    Ok(SpawnedServer {
        child,
        stderr_task,
        log_path,
    })
}

/// The default stderr log file (`~/.snail/agent.log`), or `None` when the
/// home directory cannot be determined.
fn default_log_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    log_path_for_home(home.as_deref())
}

/// `~/.snail/agent.log` for the given home directory.
fn log_path_for_home(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|h| h.join(".snail").join("agent.log"))
}

/// Drains the agent's stderr line-by-line, appending each line to the log
/// file. Draining always happens: if the log file cannot be created or is
/// not writable, the lines are discarded (the child never blocks on a full
/// stderr pipe).
async fn forward_stderr_to_log<R>(stderr: R, log_path: Option<PathBuf>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut file = match &log_path {
        Some(path) => {
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            tokio::fs::File::create(path).await.ok()
        }
        None => None,
    };

    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(file) = file.as_mut() {
            let _ = file.write_all(line.as_bytes()).await;
            let _ = file.write_all(b"\n").await;
        }
    }

    if let Some(mut file) = file {
        let _ = file.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("snail-log-test-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn log_path_for_home_returns_snail_agent_log() {
        let home = PathBuf::from("/tmp/fakehome");
        let path = log_path_for_home(Some(&home)).expect("log path");
        assert!(
            path.starts_with(&home),
            "path {path:?} should start with {home:?}"
        );
        assert!(
            path.ends_with(".snail/agent.log"),
            "path {path:?} should end with .snail/agent.log"
        );
    }

    #[test]
    fn log_path_for_home_without_home_returns_none() {
        assert!(log_path_for_home(None).is_none());
    }

    #[tokio::test]
    async fn stderr_lines_are_written_to_log_file() {
        let dir = temp_dir("write");
        let log_path = dir.join("agent.log");

        let (mut child_end, reader_end) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            child_end
                .write_all(b"[DEBUG] hello\n[DEBUG] world\n")
                .await
                .unwrap();
            child_end.shutdown().await.unwrap();
        });

        forward_stderr_to_log(reader_end, Some(log_path.clone())).await;
        writer.await.unwrap();

        let contents = std::fs::read_to_string(&log_path).expect("log file should be written");
        assert_eq!(contents, "[DEBUG] hello\n[DEBUG] world\n");
    }

    #[tokio::test]
    async fn stderr_is_drained_even_without_a_log_file() {
        let (mut child_end, reader_end) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            child_end.write_all(b"line1\nline2\n").await.unwrap();
            child_end.shutdown().await.unwrap();
        });

        // No home directory: the lines are discarded but still drained so the
        // child never blocks.
        tokio::time::timeout(
            Duration::from_secs(5),
            forward_stderr_to_log(reader_end, None),
        )
        .await
        .expect("draining should complete");
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn unwritable_log_path_falls_back_to_discard() {
        // Force the log open to fail: the file's parent is an existing *file*.
        let dir = temp_dir("unwritable");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").expect("create blocker");
        let log_path = blocker.join("agent.log");

        let (mut child_end, reader_end) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            child_end.write_all(b"line1\nline2\n").await.unwrap();
            child_end.shutdown().await.unwrap();
        });

        tokio::time::timeout(
            Duration::from_secs(5),
            forward_stderr_to_log(reader_end, Some(log_path)),
        )
        .await
        .expect("draining should complete");
        writer.await.unwrap();
    }
}
