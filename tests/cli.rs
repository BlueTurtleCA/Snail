//! Integration tests for the `snail` binary: `--version`, `--print` /
//! `--json` mode selection and stdout purity, and the non-TTY stdin
//! fallback. All tests are hermetic: the config file path and the server
//! command are forced through env vars, so the user's machine is never
//! consulted.

use std::process::Command;

/// Runs the binary with a hermetic environment: a config file override
/// pointing at nothing and a bogus server command, so no real agent can
/// ever start.
fn snail(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(args)
        .env("SNAIL_CONFIG", "definitely-not-a-real-snail-config.toml")
        .env(
            "SNAIL_ACP_SERVER_COMMAND",
            "definitely-not-a-real-snail-server-command",
        )
        .output()
        .expect("failed to run the `snail` binary")
}

#[test]
fn version_flag_prints_version() {
    let output = snail(&["--version"]);

    assert!(
        output.status.success(),
        "`snail --version` should exit successfully: {:?}",
        output.status
    );
    let stdout = String::from_utf8(output.stdout).expect("--version output should be UTF-8");
    assert!(
        stdout.contains("0.1.0"),
        "`snail --version` should print the crate version, got: {stdout:?}"
    );
}

#[test]
fn print_combined_with_subcommand_is_rejected() {
    let output = snail(&["--print", "hi", "acp", "ping"]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "--print combined with a subcommand should exit 2: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be combined"),
        "expected a mutual-exclusion error, got: {stderr}"
    );
}

#[test]
fn print_with_bad_server_command_exits_2_with_stdout_empty() {
    let output = snail(&["--print", "hello"]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "a failing server spawn should exit 2: {:?}",
        output.status
    );
    assert!(
        output.stdout.is_empty(),
        "--print must keep stdout pure (errors go to stderr), got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error"),
        "expected an error on stderr, got: {stderr}"
    );
}

#[test]
fn json_with_bad_server_command_exits_2_with_stdout_empty() {
    let output = snail(&["--json", "hello"]);

    assert_eq!(
        output.status.code(),
        Some(2),
        "a failing server spawn should exit 2: {:?}",
        output.status
    );
    assert!(
        output.stdout.is_empty(),
        "--json must keep stdout pure (errors go to stderr), got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn bare_snail_with_empty_stdin_prints_help_and_exits_0() {
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .env("SNAIL_CONFIG", "definitely-not-a-real-snail-config.toml")
        .env(
            "SNAIL_ACP_SERVER_COMMAND",
            "definitely-not-a-real-snail-server-command",
        )
        .stdin(std::process::Stdio::null())
        // Non-TTY stdout (piped) — this is the auto-fallback path.
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("failed to run the `snail` binary");

    assert_eq!(
        output.status.code(),
        Some(0),
        "bare snail with empty stdin should print help and exit 0: {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Usage"),
        "expected help output, got: {stdout}"
    );
}

#[test]
fn ui_subcommand_on_non_tty_stdout_is_rejected() {
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .args(["ui"])
        .env("SNAIL_CONFIG", "definitely-not-a-real-snail-config.toml")
        .env(
            "SNAIL_ACP_SERVER_COMMAND",
            "definitely-not-a-real-snail-server-command",
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("failed to run the `snail` binary");

    assert_eq!(
        output.status.code(),
        Some(2),
        "`snail ui` on non-TTY stdout should exit 2: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a TTY"),
        "expected a not-a-TTY error, got: {stderr}"
    );
}
