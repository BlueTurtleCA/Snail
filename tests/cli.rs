//! Integration tests for the `snail` binary.
//!
//! One trivial placeholder test for now (Plan 01); real integration tests
//! arrive with Plans 02–05.

use std::process::Command;

#[test]
fn version_flag_prints_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_snail"))
        .arg("--version")
        .output()
        .expect("failed to run the `snail` binary");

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
