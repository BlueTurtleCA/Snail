//! `terminal/create`, `terminal/output`, `terminal/wait_for_exit`,
//! `terminal/kill` and `terminal/release` agent→client handlers.
//!
//! Design notes:
//! - Commands are exec'd verbatim (`tokio::process::Command`, no shell): the
//!   agent re-expresses a shell command line as an explicit shell invocation
//!   before sending (`/bin/sh -c "<line>"` on POSIX, `powershell -Command
//!   "<line>"` on Windows) and passes the arguments through unmodified.
//! - On Windows, children are spawned with `CREATE_NO_WINDOW` so they never
//!   share Snail's console: the console host renders interactive prompts
//!   (PowerShell `Read-Host`, `-Confirm` confirmations) straight to the
//!   console device, bypassing the redirected stdio pipes — a child on the
//!   shared console paints over the TUI.
//! - `cwd` defaults to the session's workspace root and is confined to it
//!   (`"path outside workspace"`). `env` is merged over the process's
//!   environment.
//! - One entry per live terminal lives in [`TerminalRegistry`]; the capture
//!   task owns the child process and drains stdout/stderr into a rolling
//!   buffer (`outputByteLimit`, default 1 MiB). `truncated` is sticky.
//! - `wait_for_exit` blocks until the child exits, raced against a
//!   caller-side deadline (default 120 s) with a grace period (30 s) —
//!   mirroring Terrapin's own timeout + in-flight bound. On deadline the
//!   capture task kills the child (POSIX: plain `Child::kill()`, i.e.
//!   SIGKILL of the direct child; Windows: `taskkill /T /F /PID <pid>` so
//!   the whole tree dies).
//! - `terminal/release` kills the child if still running, frees the table
//!   entry, and is idempotent (unknown ids are a no-op).
//!
//! POSIX kill is the documented plain approach: `Child::kill()` SIGKILLs the
//! direct child only — grandchildren that survive are not reaped. Group kill
//! would need `setsid` + `kill(-pgid, SIGTERM)`, which is deliberately not
//! done here (no new dependencies allowed).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, BufReader};

use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use super::registry::{SessionTable, normalize_lexical};
use crate::acp::transport::{BoxFuture, MethodHandler};

/// Default rolling-buffer size (1 MiB).
const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Hard cap for `outputByteLimit` (10 MiB) — bounds memory per terminal.
const MAX_OUTPUT_LIMIT: usize = 10 * 1024 * 1024;

/// Default client-side deadline for `terminal/wait_for_exit`.
const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Grace period after firing kill on `wait_for_exit` deadline.
const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(30);

/// How long the capture task waits for the pipe readers to drain after the
/// exit was recorded (bounded, so a grandchild holding a pipe cannot wedge
/// the capture task; the readers keep draining in the background regardless).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Windows `CREATE_NO_WINDOW` process-creation flag: the child is not
/// associated with the parent's console (a hidden console is allocated for
/// console apps instead), so anything written through the console device —
/// interactive prompts, progress renderers — can never reach Snail's screen.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// The `terminal/create` result: a string id recorded in the registry.
const TERMINAL_PREFIX: &str = "term-";

/// A terminal entry shared between the registry, the capture task and the
/// handlers.
pub struct TerminalEntry {
    pub(crate) session_id: String,
    pub(crate) pid: Option<u32>,
    pub(crate) buffer: Arc<OutputBuffer>,
    pub(crate) exit: Mutex<Option<ExitInfo>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
}

/// Rolling byte buffer with a sticky `truncated` flag.
pub struct OutputBuffer {
    limit: usize,
    inner: Mutex<Vec<u8>>,
    truncated: AtomicBool,
}

/// The child's exit status, as reported to the agent.
#[derive(Debug, Clone, PartialEq)]
pub struct ExitInfo {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

impl TerminalEntry {
    fn snapshot_exit(&self) -> Option<ExitInfo> {
        self.exit.lock().expect("exit lock").clone()
    }

    /// The buffered output so far (lossy UTF-8) and the sticky truncated flag.
    /// Used by the TUI to render the pinned terminal pane.
    pub fn output_snapshot(&self) -> (String, bool) {
        let (bytes, truncated) = self.buffer.snapshot();
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    }

    /// The exit status, if the child has exited.
    pub fn exit_status(&self) -> Option<ExitInfo> {
        self.snapshot_exit()
    }

    /// The child pid, if known.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    fn fire_kill(&self) {
        // Take the sender out (one-shot) and fire it; the capture task turns
        // the instruction into an actual kill.
        if let Some(tx) = self.kill_tx.lock().expect("kill lock").take() {
            let _ = tx.send(());
        }
    }
}

impl OutputBuffer {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            inner: Mutex::new(Vec::new()),
            truncated: AtomicBool::new(false),
        }
    }

    fn push(&self, bytes: &[u8]) {
        let mut buf = self.inner.lock().expect("buffer lock");
        buf.extend_from_slice(bytes);
        if buf.len() > self.limit {
            let overflow = buf.len() - self.limit;
            buf.drain(0..overflow);
            self.truncated.store(true, Ordering::SeqCst);
        }
    }

    fn snapshot(&self) -> (Vec<u8>, bool) {
        let buf = self.inner.lock().expect("buffer lock");
        let snapshot = buf.clone();
        let truncated = self.truncated.load(Ordering::SeqCst);
        drop(buf);
        (snapshot, truncated)
    }
}

/// Session-scoped terminal table (terminalId -> entry).
#[derive(Clone)]
pub struct TerminalRegistry {
    inner: Arc<Mutex<HashMap<String, Arc<TerminalEntry>>>>,
    counter: Arc<AtomicU64>,
}

impl Default for TerminalRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            counter: Arc::new(AtomicU64::new(1)),
        }
    }

    fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        format!("{TERMINAL_PREFIX}{n}")
    }

    fn insert(&self, id: String, entry: Arc<TerminalEntry>) {
        self.inner.lock().expect("registry lock").insert(id, entry);
    }

    /// The entry for a live terminal, if present.
    pub fn get(&self, id: &str) -> Option<Arc<TerminalEntry>> {
        self.inner.lock().expect("registry lock").get(id).cloned()
    }

    fn take(&self, id: &str) -> Option<Arc<TerminalEntry>> {
        self.inner.lock().expect("registry lock").remove(id)
    }
}

/// Builds the five terminal handlers with default deadlines and the default
/// (unrestricted) policy.
pub fn handlers(
    table: SessionTable,
    registry: TerminalRegistry,
) -> Vec<(&'static str, MethodHandler)> {
    handlers_with_policy(
        table,
        registry,
        crate::acp::tools::policy::ToolPolicy::new(),
    )
}

/// Builds the five terminal handlers with default deadlines and an explicit
/// [`ToolPolicy`] (plan mode enforcement).
pub fn handlers_with_policy(
    table: SessionTable,
    registry: TerminalRegistry,
    policy: crate::acp::tools::policy::ToolPolicy,
) -> Vec<(&'static str, MethodHandler)> {
    handlers_with(
        table,
        registry,
        policy,
        DEFAULT_WAIT_TIMEOUT,
        DEFAULT_KILL_GRACE,
    )
}

/// Builds the five terminal handlers with an explicit [`ToolPolicy`], wait
/// deadline and kill grace period — used by tests to exercise the
/// kill-on-timeout path, and by the TUI to enforce plan mode. In plan mode
/// every terminal method is rejected (terminals can write to disk).
pub fn handlers_with(
    table: SessionTable,
    registry: TerminalRegistry,
    policy: crate::acp::tools::policy::ToolPolicy,
    wait_timeout: Duration,
    kill_grace: Duration,
) -> Vec<(&'static str, MethodHandler)> {
    let create = terminal_create(table.clone(), registry.clone());
    let output = terminal_output(registry.clone());
    let wait_for_exit = terminal_wait_for_exit(registry.clone(), wait_timeout, kill_grace);
    let kill = terminal_kill(registry.clone());
    let release = terminal_release(registry.clone());
    vec![
        ("terminal/create", gated(policy.clone(), create)),
        ("terminal/output", gated(policy.clone(), output)),
        (
            "terminal/wait_for_exit",
            gated(policy.clone(), wait_for_exit),
        ),
        ("terminal/kill", gated(policy.clone(), kill)),
        ("terminal/release", gated(policy, release)),
    ]
}

/// Wraps a handler so it is rejected while plan mode is on.
fn gated(policy: crate::acp::tools::policy::ToolPolicy, handler: MethodHandler) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let policy = policy.clone();
            let handler = handler.clone();
            Box::pin(async move {
                policy.check("terminal tools")?;
                handler(params).await
            })
        },
    )
}

fn terminal_create(table: SessionTable, registry: TerminalRegistry) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let table = table.clone();
            let registry = registry.clone();
            Box::pin(async move { create_impl(&table, &registry, &params).await })
        },
    )
}

fn terminal_output(registry: TerminalRegistry) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let registry = registry.clone();
            Box::pin(async move { output_impl(&registry, &params).await })
        },
    )
}

fn terminal_wait_for_exit(
    registry: TerminalRegistry,
    wait_timeout: Duration,
    kill_grace: Duration,
) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let registry = registry.clone();
            Box::pin(async move {
                wait_for_exit_impl(&registry, &params, wait_timeout, kill_grace).await
            })
        },
    )
}

fn terminal_kill(registry: TerminalRegistry) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let registry = registry.clone();
            Box::pin(async move { kill_impl(&registry, &params).await })
        },
    )
}

fn terminal_release(registry: TerminalRegistry) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let registry = registry.clone();
            Box::pin(async move { release_impl(&registry, &params).await })
        },
    )
}

fn find_entry(registry: &TerminalRegistry, params: &Value) -> Result<Arc<TerminalEntry>, String> {
    let session_id = params
        .get("sessionId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"sessionId\" parameter".to_string())?;
    let terminal_id = params
        .get("terminalId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"terminalId\" parameter".to_string())?;
    let entry = registry
        .get(terminal_id)
        .ok_or_else(|| "unknown terminalId".to_string())?;
    if entry.session_id != session_id {
        // Do not leak other sessions' terminals.
        return Err("unknown terminalId".to_string());
    }
    Ok(entry)
}

/// `terminal/create` → `{terminalId}`.
async fn create_impl(
    table: &SessionTable,
    registry: &TerminalRegistry,
    params: &Value,
) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"sessionId\" parameter".to_string())?;
    let root = table
        .get(session_id)
        .ok_or_else(|| "unknown session".to_string())?;

    let command = params
        .get("command")
        .and_then(|c| c.as_str())
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| "missing \"command\" parameter".to_string())?;

    let args = parse_args(params.get("args"))?;

    // cwd: defaults to the workspace root; confined to it.
    let cwd = match params.get("cwd") {
        Some(Value::String(raw)) if !raw.trim().is_empty() => {
            let p = Path::new(raw);
            let candidate = if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            };
            let candidate = normalize_lexical(&candidate);
            let root = normalize_lexical(&root);
            if !path_within(&root, &candidate) {
                return Err("path outside workspace".to_string());
            }
            candidate
        }
        Some(_) => return Err("\"cwd\" must be a string".to_string()),
        None => normalize_lexical(&root),
    };

    let cwd_exists = tokio::task::spawn_blocking({
        let cwd = cwd.clone();
        move || cwd.is_dir()
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?;
    if !cwd_exists {
        return Err(format!("cwd does not exist: {}", cwd.display()));
    }

    let env = parse_env(params.get("env"))?;

    let output_limit = match params.get("outputByteLimit") {
        Some(v) => {
            let n = v
                .as_i64()
                .or_else(|| v.as_u64().map(|u| u as i64))
                .ok_or_else(|| "\"outputByteLimit\" must be an integer".to_string())?;
            let n = if n < 1 { 1 } else { n as usize };
            n.min(MAX_OUTPUT_LIMIT)
        }
        None => DEFAULT_OUTPUT_LIMIT,
    };

    let mut cmd = Command::new(command);
    cmd.args(&args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Keep terminal children off Snail's console (see the design notes at the
    // top of this module): the console host renders interactive prompts
    // straight to the console device, bypassing the pipes above — a child
    // sharing our console would paint over the TUI.
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    for (key, value) in &env {
        cmd.env(key, value);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;

    let pid = child.id();
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    let entry = Arc::new(TerminalEntry {
        session_id: session_id.to_string(),
        pid,
        buffer: Arc::new(OutputBuffer::new(output_limit)),
        exit: Mutex::new(None),
        kill_tx: Mutex::new(Some(kill_tx)),
    });

    let terminal_id = registry.next_id();
    registry.insert(terminal_id.clone(), entry.clone());

    let capture_entry = entry.clone();
    tokio::spawn(async move {
        capture_and_wait(child, capture_entry, kill_rx).await;
    });

    Ok(json!({ "terminalId": terminal_id }))
}

/// Waits on the child and records the exit status (immediately — the drain
/// wait below must not delay the record past a waiter's grace period). The
/// kill instruction (via oneshot) replaces the natural wait — the child is
/// killed, then reaped.
async fn capture_and_wait(
    mut child: Child,
    entry: Arc<TerminalEntry>,
    kill_rx: oneshot::Receiver<()>,
) {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let stdout_buffer = entry.buffer.clone();
    let stdout_task = tokio::spawn(async move {
        if let Some(reader) = stdout.take() {
            drain_reader(reader, &stdout_buffer).await;
        }
    });

    let stderr_buffer = entry.buffer.clone();
    let stderr_task = tokio::spawn(async move {
        if let Some(reader) = stderr.take() {
            drain_reader(reader, &stderr_buffer).await;
        }
    });

    let pid = entry.pid;

    let status = tokio::select! {
        status = child.wait() => status,
        _ = kill_rx => {
            kill_child(&mut child, pid).await;
            child.wait().await
        }
    };

    // Record the exit as soon as it is known: after a kill, a surviving
    // grandchild can hold the pipes open, and the drain wait below must not
    // delay the exit record past wait_for_exit's grace period.
    let exit = match status {
        Ok(status) => exit_from_status(status),
        Err(_) => ExitInfo {
            exit_code: None,
            signal: None,
        },
    };
    *entry.exit.lock().expect("exit lock") = Some(exit);

    // Best-effort flush of the pipes (bounded: a grandchild holding a pipe
    // open cannot wedge the capture task — the readers keep draining in the
    // background until EOF regardless).
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, stdout_task).await;
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, stderr_task).await;
}

/// Drains a pipe into the shared buffer until EOF.
async fn drain_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: R,
    buffer: &Arc<OutputBuffer>,
) {
    let mut reader = BufReader::new(reader);
    let mut buf = [0u8; 4096];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buffer.push(&buf[..n]);
    }
}
/// `terminal/output` → `{output, truncated[, exitStatus]}`.
async fn output_impl(registry: &TerminalRegistry, params: &Value) -> Result<Value, String> {
    let entry = find_entry(registry, params)?;
    let (bytes, truncated) = entry.buffer.snapshot();
    let mut result = json!({
        "output": String::from_utf8_lossy(&bytes),
        "truncated": truncated,
    });
    if let Some(exit) = entry.snapshot_exit() {
        let mut exit_json = json!({});
        if let Some(code) = exit.exit_code {
            exit_json["exitCode"] = json!(code);
        }
        if let Some(signal) = &exit.signal {
            exit_json["signal"] = json!(signal);
        }
        result["exitStatus"] = exit_json;
    }
    Ok(result)
}

/// `terminal/wait_for_exit` → flat `{exitCode, signal?}` (killed via the
/// kill instruction after the deadline; errors only if the process refuses
/// to die).
async fn wait_for_exit_impl(
    registry: &TerminalRegistry,
    params: &Value,
    wait_timeout: Duration,
    kill_grace: Duration,
) -> Result<Value, String> {
    let entry = find_entry(registry, params)?;
    let exit = wait_exit(&entry, wait_timeout, kill_grace).await?;
    Ok(flat_exit_json(&exit))
}

/// Polls for the exit record until `timeout`; on deadline, fires the kill
/// instruction and waits up to `grace` more. Errors only if the process
/// refuses to die.
async fn wait_exit(
    entry: &TerminalEntry,
    timeout: Duration,
    grace: Duration,
) -> Result<ExitInfo, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(exit) = entry.snapshot_exit() {
            return Ok(exit);
        }
        if Instant::now() >= deadline {
            entry.fire_kill();
            let grace_deadline = Instant::now() + grace;
            loop {
                if let Some(exit) = entry.snapshot_exit() {
                    return Ok(exit);
                }
                if Instant::now() >= grace_deadline {
                    return Err("terminal did not exit after kill".to_string());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `terminal/kill` → `{}` (fire-and-forget: the capture task kills the child).
async fn kill_impl(registry: &TerminalRegistry, params: &Value) -> Result<Value, String> {
    let entry = find_entry(registry, params)?;
    entry.fire_kill();
    Ok(json!({}))
}

/// `terminal/release` → `{}`. Idempotent: unknown ids are a no-op.
async fn release_impl(registry: &TerminalRegistry, params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"sessionId\" parameter".to_string())?;
    let terminal_id = params
        .get("terminalId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"terminalId\" parameter".to_string())?;

    if let Some(entry) = registry.get(terminal_id) {
        if entry.session_id == session_id {
            entry.fire_kill();
            registry.take(terminal_id);
        }
    }
    Ok(json!({}))
}

/// Flattens the exit record into the `terminal/wait_for_exit` reply.
fn flat_exit_json(exit: &ExitInfo) -> Value {
    let mut result = json!({});
    if let Some(code) = exit.exit_code {
        result["exitCode"] = json!(code);
    }
    if let Some(signal) = &exit.signal {
        result["signal"] = json!(signal);
    }
    result
}

/// Maps a child's `ExitStatus` to [`ExitInfo`]. POSIX: prefer the signal name
/// (an exited-by-signal process reports no code); Windows: exit code only.
fn exit_from_status(status: std::process::ExitStatus) -> ExitInfo {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ExitInfo {
                exit_code: None,
                signal: Some(signal_name(signal)),
            };
        }
        return ExitInfo {
            exit_code: status.code(),
            signal: None,
        };
    }
    #[cfg(windows)]
    {
        return ExitInfo {
            exit_code: status.code(),
            signal: None,
        };
    }
    #[allow(unreachable_code)]
    ExitInfo {
        exit_code: None,
        signal: None,
    }
}

/// A small POSIX signal-name table (best effort; unknown numbers render as
/// `SIG{n}`). Known-values only — no platform-specific libc calls.
#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPOLL",
        31 => "SIGSYS",
        _ => return format!("SIG{sig}"),
    }
    .to_string()
}

/// Lexical prefix check (mirrors fs.rs): case-insensitive on Windows.
fn path_within(root: &Path, candidate: &Path) -> bool {
    #[cfg(windows)]
    {
        let root = root.to_string_lossy().to_lowercase();
        let candidate = candidate.to_string_lossy().to_lowercase();
        candidate == root || candidate.starts_with(&format!("{root}\\"))
    }
    #[cfg(not(windows))]
    {
        candidate == root || candidate.starts_with(root)
    }
}

fn parse_args(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        Some(Value::Array(items)) => {
            let mut args = Vec::new();
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err("\"args\" must be an array of strings".to_string());
                };
                args.push(s.to_string());
            }
            Ok(args)
        }
        Some(Value::Null) | None => Ok(Vec::new()),
        Some(_) => Err("\"args\" must be an array of strings".to_string()),
    }
}

/// Accepts the array form `[{"name": ..., "value": ...}, ...]` (what
/// Terrapin sends) and the object form `{"KEY": "value"}` defensively.
/// Non-string scalar values are stringified; anything else is rejected.
fn parse_env(v: Option<&Value>) -> Result<Vec<(String, String)>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => {
            let mut env = Vec::new();
            for (key, value) in map {
                let Some(value) = scalar_string(value) else {
                    return Err(format!("env value for \"{key}\" must be a string"));
                };
                env.push((key.clone(), value));
            }
            Ok(env)
        }
        Some(Value::Array(items)) => {
            let mut env = Vec::new();
            for item in items {
                let Some(name) = item.get("name").and_then(|n| n.as_str()) else {
                    return Err("env entries must be objects with a \"name\"".to_string());
                };
                let value = item
                    .get("value")
                    .and_then(scalar_string)
                    .ok_or_else(|| format!("env value for \"{name}\" must be a string"))?;
                env.push((name.to_string(), value));
            }
            Ok(env)
        }
        Some(_) => Err("\"env\" must be an object or an array of {name, value}".to_string()),
    }
}

fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Kills the child process tree: plain `Child::kill()` (SIGKILL on POSIX,
/// TerminateProcess on Windows) on POSIX; `taskkill /T /F /PID <pid>` on
/// Windows so grandchildren die too. Errors are ignored — the caller either
/// waited briefly or is only best-effort.
async fn kill_child(child: &mut Child, pid: Option<u32>) {
    // `pid` is only used on Windows (taskkill); POSIX kills via `Child::kill()`.
    #[cfg(not(windows))]
    let _ = pid;

    #[cfg(unix)]
    {
        let _ = child.kill().await;
    }
    #[cfg(windows)]
    {
        if let Some(pid) = pid {
            let taskkill = tokio::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            let _ = taskkill;
        }
        let _ = child.kill().await;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = child.kill().await;
    }
}
