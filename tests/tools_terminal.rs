//! Direct terminal-handler tests: output buffering + truncation, exit-code
//! propagation, release idempotence, kill on timeout, stderr capture, env
//! merging, cwd confinement and (Windows-only) console detachment.
//! No fake agent involved — handlers are invoked directly with temp workspaces.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use snail::acp::tools::SessionTable;
use snail::acp::tools::terminal::{TerminalRegistry, handlers_with};

mod fixtures;
use fixtures::temp_dir;

type Handler = snail::acp::transport::MethodHandler;

fn table_in(workspace: &std::path::Path) -> SessionTable {
    let table = SessionTable::new();
    table.insert("sess", workspace);
    table
}

fn find_handler(handlers: &[(&'static str, Handler)], method: &str) -> Handler {
    handlers
        .iter()
        .find(|(m, _)| *m == method)
        .map(|(_, h)| h.clone())
        .expect("handler registered")
}

async fn call(handler: &Handler, params: Value) -> Result<Value, String> {
    handler(params).await
}

// ─── platform command helpers ────────────────────────────────────────────────

fn echo_cmd() -> (&'static str, Vec<&'static str>) {
    if cfg!(windows) {
        ("cmd", vec!["/c", "echo hello"])
    } else {
        ("sh", vec!["-c", "echo hello"])
    }
}

fn fail_cmd() -> (&'static str, Vec<&'static str>) {
    if cfg!(windows) {
        ("cmd", vec!["/c", "exit 3"])
    } else {
        ("sh", vec!["-c", "exit 3"])
    }
}

fn stderr_cmd() -> (&'static str, Vec<&'static str>) {
    if cfg!(windows) {
        ("cmd", vec!["/c", "echo oops >&2"])
    } else {
        ("sh", vec!["-c", "echo oops >&2"])
    }
}

fn sleep_cmd() -> (&'static str, Vec<&'static str>) {
    if cfg!(windows) {
        ("cmd", vec!["/c", "ping -n 31 127.0.0.1 >nul"])
    } else {
        ("sh", vec!["-c", "sleep 30"])
    }
}

/// Creates one session + registry and installs the five handlers.
fn setup(
    workspace: &std::path::Path,
    wait_timeout: Duration,
    kill_grace: Duration,
) -> (SessionTable, TerminalRegistry, Vec<(&'static str, Handler)>) {
    let table = table_in(workspace);
    let registry = TerminalRegistry::new();
    let handlers = handlers_with(
        table.clone(),
        registry.clone(),
        snail::acp::tools::ToolPolicy::new(),
        wait_timeout,
        kill_grace,
    );
    (table, registry, handlers)
}

async fn create_terminal(handlers: &[(&'static str, Handler)], workspace_name: &str) -> String {
    let create = find_handler(handlers, "terminal/create");
    let (command, args) = echo_cmd();
    let params = json!({"sessionId": "sess", "command": command, "args": args});
    let result = call(&create, params)
        .await
        .unwrap_or_else(|e| panic!("terminal/create failed for {workspace_name}: {e}"));
    result["terminalId"]
        .as_str()
        .expect("terminalId")
        .to_string()
}

#[tokio::test]
async fn create_wait_for_exit_returns_zero_exit_code() {
    let workspace = temp_dir("term-success");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));

    let terminal_id = create_terminal(&handlers, "success").await;

    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let result = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        result["exitCode"],
        json!(0),
        "unexpected result: {result:?}"
    );
}

#[tokio::test]
async fn failing_command_propagates_exit_code() {
    let workspace = temp_dir("term-fail");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");

    let (command, args) = fail_cmd();
    let result = call(
        &create,
        json!({"sessionId": "sess", "command": command, "args": args}),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();

    let result = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        result["exitCode"],
        json!(3),
        "unexpected result: {result:?}"
    );
}

#[tokio::test]
async fn output_captures_stdout() {
    let workspace = temp_dir("term-output");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));

    let terminal_id = create_terminal(&handlers, "output").await;

    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let _ = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();

    let output = find_handler(&handlers, "terminal/output");
    let result = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert!(
        result["output"].as_str().unwrap().contains("hello"),
        "unexpected output: {result:?}"
    );
    assert_eq!(result["truncated"], json!(false));
}

#[tokio::test]
async fn output_captures_stderr() {
    let workspace = temp_dir("term-stderr");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let output = find_handler(&handlers, "terminal/output");

    let (command, args) = stderr_cmd();
    let result = call(
        &create,
        json!({"sessionId": "sess", "command": command, "args": args}),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();

    let _ = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();

    let result = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert!(
        result["output"].as_str().unwrap().contains("oops"),
        "unexpected output: {result:?}"
    );
}

#[tokio::test]
async fn rolling_buffer_truncates_at_limit() {
    let workspace = temp_dir("term-trunc");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let output = find_handler(&handlers, "terminal/output");

    let line = format!("echo {}", "x".repeat(200));
    let args: Vec<String> = if cfg!(windows) {
        vec!["/c".to_string(), line]
    } else {
        vec!["-c".to_string(), line]
    };
    let command = if cfg!(windows) { "cmd" } else { "sh" };

    let result = call(
        &create,
        json!({
            "sessionId": "sess",
            "command": command,
            "args": args,
            "outputByteLimit": 50,
        }),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();

    let _ = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();

    let result = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        result["truncated"],
        json!(true),
        "expected truncated: {result:?}"
    );
    let out = result["output"].as_str().unwrap();
    assert!(
        out.len() <= 50,
        "expected <= 50 bytes, got {}: {result:?}",
        out.len()
    );
    assert!(out.contains('x'), "rolling buffer keeps the tail: {out:?}");
    // The buffer holds the *last* 50 bytes: the tail of the long line plus the newline.
    assert!(
        out.ends_with("\r\n") || out.ends_with("\n"),
        "tail ends with newline: {out:?}"
    );
}

#[tokio::test]
async fn wait_for_exit_on_already_exited_process_returns_immediately() {
    let workspace = temp_dir("term-immediate");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));

    let terminal_id = create_terminal(&handlers, "immediate").await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let start = Instant::now();
    let result = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "wait took too long"
    );
    assert_eq!(
        result["exitCode"],
        json!(0),
        "unexpected result: {result:?}"
    );
}

#[tokio::test]
async fn kill_on_timeout_kills_the_process() {
    let workspace = temp_dir("term-kill");
    // 150 ms deadline + 1 s grace.
    let (_table, _registry, handlers) = setup(
        &workspace,
        Duration::from_millis(150),
        Duration::from_secs(1),
    );
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");

    let (command, args) = sleep_cmd();
    let result = call(
        &create,
        json!({"sessionId": "sess", "command": command, "args": args}),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();

    let start = Instant::now();
    let result = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await;
    let elapsed = start.elapsed();

    // The wait must return (successfully) shortly after firing the kill.
    assert!(
        elapsed < Duration::from_secs(15),
        "kill wait took too long: {elapsed:?}"
    );
    let result = result.expect("wait_for_exit should report the kill");
    assert!(
        result.get("signal").is_some() || result.get("exitCode").is_some(),
        "expected a signal or exit code: {result:?}"
    );
}

#[tokio::test]
async fn release_is_idempotent_and_removes_the_entry() {
    let workspace = temp_dir("term-release");
    let (_table, registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));

    let terminal_id = create_terminal(&handlers, "release").await;

    let release = find_handler(&handlers, "terminal/release");
    let first = call(
        &release,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert_eq!(first, json!({}));
    assert!(registry.get(&terminal_id).is_none(), "entry must be freed");

    // Second release is a no-op, still succeeds.
    let second = call(
        &release,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert_eq!(second, json!({}));

    // Output on a released terminal errors.
    let output = find_handler(&handlers, "terminal/output");
    let err = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .expect_err("released terminal must not answer");
    assert!(
        err.contains("unknown terminalId"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn output_unknown_terminal_id_is_an_error() {
    let workspace = temp_dir("term-unknown");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let output = find_handler(&handlers, "terminal/output");

    let err = call(
        &output,
        json!({"sessionId": "sess", "terminalId": "term-9999"}),
    )
    .await
    .expect_err("unknown terminal must error");
    assert_eq!(err, "unknown terminalId");
}

#[tokio::test]
async fn env_is_merged_over_process_environment() {
    let workspace = temp_dir("term-env");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let output = find_handler(&handlers, "terminal/output");

    let args: Vec<String> = if cfg!(windows) {
        vec!["/c".to_string(), "echo %SNAIL_TEST_ENV_VAR%".to_string()]
    } else {
        vec!["-c".to_string(), "echo $SNAIL_TEST_ENV_VAR".to_string()]
    };
    let command = if cfg!(windows) { "cmd" } else { "sh" };

    let result = call(
        &create,
        json!({
            "sessionId": "sess",
            "command": command,
            "args": args,
            "env": { "SNAIL_TEST_ENV_VAR": "hello-123" },
        }),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();

    let _ = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();

    let result = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    assert!(
        result["output"].as_str().unwrap().contains("hello-123"),
        "unexpected output: {result:?}"
    );
}

#[tokio::test]
async fn cwd_confinement_blocks_parent_escape() {
    let workspace = temp_dir("term-cwd-escape");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");

    let err = call(
        &create,
        json!({"sessionId": "sess", "command": "sh", "args": ["-c", "echo hi"], "cwd": ".."}),
    )
    .await
    .expect_err("parent escape must be rejected");
    assert_eq!(err, "path outside workspace");
}

#[tokio::test]
async fn cwd_must_exist() {
    let workspace = temp_dir("term-cwd-missing");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");

    let err = call(
        &create,
        json!({"sessionId": "sess", "command": "sh", "args": ["-c", "echo hi"], "cwd": "missing-dir"}),
    )
    .await
    .expect_err("missing cwd must be an error");
    assert!(
        err.contains("cwd does not exist"),
        "unexpected error: {err}"
    );
}

// ─── plan mode (sandbox policy) ─────────────────────────────────────────────

#[tokio::test]
async fn plan_mode_blocks_all_terminal_calls() {
    let workspace = temp_dir("plan-mode-terminal");
    let table = table_in(&workspace);
    let registry = TerminalRegistry::new();
    let policy = snail::acp::tools::ToolPolicy::new();
    policy.set_plan_mode(true);
    let handlers = handlers_with(
        table,
        registry,
        policy,
        Duration::from_secs(5),
        Duration::from_secs(1),
    );

    let (command, args) = echo_cmd();
    for method in [
        "terminal/create",
        "terminal/output",
        "terminal/wait_for_exit",
        "terminal/kill",
        "terminal/release",
    ] {
        let handler = find_handler(&handlers, method);
        let err = call(
            &handler,
            json!({"sessionId": "sess", "command": command, "args": args, "terminalId": "t-1"}),
        )
        .await
        .expect_err("terminal call must be blocked in plan mode");
        assert!(
            err.contains("plan mode"),
            "{method}: unexpected error: {err}"
        );
    }
}

#[tokio::test]
async fn plan_mode_off_restores_terminal_calls() {
    let workspace = temp_dir("plan-mode-terminal-off");
    let (_table, _registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    // setup() uses an unrestricted policy; a plain create must work.
    let terminal_id = create_terminal(&handlers, "off").await;
    assert!(!terminal_id.is_empty());
}

/// Windows regression test for the TUI-overwrite bug: terminal children must
/// not share the test process's console. The console host renders interactive
/// prompts (PowerShell `Read-Host`, `-Confirm` confirmations) straight to the
/// console device, bypassing the redirected stdio pipes — a child that shares
/// Snail's console paints over the TUI. `GetConsoleProcessList` returns the
/// pids sharing the caller's console; the test process's pid must not appear
/// in the child's list.
#[cfg(windows)]
#[tokio::test]
async fn child_does_not_share_the_parents_console() {
    let workspace = temp_dir("term-console-detach");
    let (_table, registry, handlers) =
        setup(&workspace, Duration::from_secs(120), Duration::from_secs(5));
    let create = find_handler(&handlers, "terminal/create");
    let wait = find_handler(&handlers, "terminal/wait_for_exit");
    let output = find_handler(&handlers, "terminal/output");

    let script = "Add-Type -Namespace N -Name K -MemberDefinition '[System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] public static extern int GetConsoleProcessList(uint[] p, uint c);'; $a = [uint[]]::new(16); $null = [N.K]::GetConsoleProcessList($a, 16); ($a | Where-Object { $_ -ne 0 }) -join ' '";
    let result = call(
        &create,
        json!({
            "sessionId": "sess",
            "command": "powershell.exe",
            "args": ["-NoProfile", "-NonInteractive", "-Command", script],
        }),
    )
    .await
    .unwrap();
    let terminal_id = result["terminalId"].as_str().unwrap().to_string();
    let child_pid = registry.get(&terminal_id).and_then(|entry| entry.pid());

    let _ = call(
        &wait,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();

    let result = call(
        &output,
        json!({"sessionId": "sess", "terminalId": terminal_id}),
    )
    .await
    .unwrap();
    let out = result["output"].as_str().unwrap();
    let pids: Vec<u32> = out
        .split_whitespace()
        .filter_map(|token| token.parse().ok())
        .collect();

    // No console anywhere (e.g. a CI runner without one): nothing to share,
    // the check is vacuous.
    if pids.is_empty() {
        return;
    }

    // Sanity: the child's own pid must be listed (the API worked).
    if let Some(child_pid) = child_pid {
        assert!(
            pids.contains(&child_pid),
            "GetConsoleProcessList did not list the child pid {child_pid}: {out:?}"
        );
    }
    assert!(
        !pids.contains(&std::process::id()),
        "the child shares the parent's console (pids: {pids:?}) — its interactive \
         prompts would paint over the TUI; output was {out:?}"
    );
}
