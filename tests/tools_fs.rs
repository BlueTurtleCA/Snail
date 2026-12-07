//! Direct fs-handler tests: confinement, atomic write, size caps, UTF-8,
//! binary sniff, line-range slicing, and no implicit parent creation.
//! No fake agent involved — handlers are invoked directly with temp workspaces.

use serde_json::{Value, json};
use snail::acp::tools::SessionTable;
use snail::acp::tools::fs;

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

// ─── read ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn read_returns_full_content() {
    let workspace = temp_dir("read-full");
    std::fs::write(workspace.join("a.txt"), "hello\nworld\n").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let result = call(&read, json!({"sessionId": "sess", "path": "a.txt"}))
        .await
        .unwrap();
    assert_eq!(result["content"], "hello\nworld\n");
}

#[tokio::test]
async fn read_accepts_absolute_path_inside_workspace() {
    let workspace = temp_dir("read-abs");
    std::fs::write(workspace.join("b.txt"), "absolute").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");
    let abs = workspace.join("b.txt").display().to_string();

    let result = call(&read, json!({"sessionId": "sess", "path": abs}))
        .await
        .unwrap();
    assert_eq!(result["content"], "absolute");
}

#[tokio::test]
async fn read_rejects_escape_dot_dot() {
    let workspace = temp_dir("read-escape");
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "../escape.txt"}))
        .await
        .expect_err("escape must be rejected");
    assert_eq!(err, "path outside workspace");
}

#[tokio::test]
async fn read_rejects_absolute_path_outside_workspace() {
    let workspace = temp_dir("read-outside");
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let outside = workspace
        .parent()
        .unwrap()
        .join("snail-outside-test-file.txt");
    let abs = outside.display().to_string();

    let err = call(&read, json!({"sessionId": "sess", "path": abs}))
        .await
        .expect_err("outside absolute must be rejected");
    assert_eq!(err, "path outside workspace");
}

#[cfg(unix)]
#[tokio::test]
async fn read_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let root = temp_dir("read-symlink");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "top secret").unwrap();
    symlink(&secret, workspace.join("link.txt")).unwrap();

    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "link.txt"}))
        .await
        .expect_err("symlink escape must be rejected");
    assert_eq!(err, "path outside workspace");
}

#[tokio::test]
async fn read_rejects_binary_file() {
    let workspace = temp_dir("read-binary");
    std::fs::write(workspace.join("bin.txt"), b"abc\0def").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "bin.txt"}))
        .await
        .expect_err("binary must be rejected");
    assert!(err.contains("binary"), "unexpected error: {err}");
}

#[tokio::test]
async fn read_rejects_invalid_utf8() {
    let workspace = temp_dir("read-utf8");
    std::fs::write(workspace.join("bad.txt"), [0xFF, 0xFE, 0xFD]).unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "bad.txt"}))
        .await
        .expect_err("invalid UTF-8 must be rejected");
    assert!(err.contains("UTF-8"), "unexpected error: {err}");
}

#[tokio::test]
async fn read_rejects_oversized_file() {
    let workspace = temp_dir("read-big");
    let big = vec![b'x'; 11 * 1024 * 1024];
    std::fs::write(workspace.join("big.txt"), &big).unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "big.txt"}))
        .await
        .expect_err("oversized file must be rejected");
    assert!(err.contains("too large"), "unexpected error: {err}");
}

#[tokio::test]
async fn read_missing_file_is_an_error() {
    let workspace = temp_dir("read-missing");
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess", "path": "nope.txt"}))
        .await
        .expect_err("missing file must be an error");
    assert!(err.contains("cannot read file"), "unexpected error: {err}");
}

#[tokio::test]
async fn read_unknown_session_is_an_error() {
    let workspace = temp_dir("read-unknown-session");
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "nope", "path": "a.txt"}))
        .await
        .expect_err("unknown session must be an error");
    assert_eq!(err, "unknown session");
}

#[tokio::test]
async fn read_missing_path_is_an_error() {
    let workspace = temp_dir("read-missing-path");
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let err = call(&read, json!({"sessionId": "sess"}))
        .await
        .expect_err("missing path must be an error");
    assert!(err.contains("path"), "unexpected error: {err}");
}

#[tokio::test]
async fn read_line_slice_with_line_and_limit() {
    let workspace = temp_dir("read-slice-limit");
    std::fs::write(workspace.join("lines.txt"), "a1\nb2\nc3\nd4\ne5\n").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let result = call(
        &read,
        json!({"sessionId": "sess", "path": "lines.txt", "line": 2, "limit": 2}),
    )
    .await
    .unwrap();
    assert_eq!(result["content"], "b2\nc3");
}

#[tokio::test]
async fn read_line_slice_with_start_and_end() {
    let workspace = temp_dir("read-slice-end");
    std::fs::write(workspace.join("lines.txt"), "a1\nb2\nc3\nd4\ne5\n").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let result = call(
        &read,
        json!({"sessionId": "sess", "path": "lines.txt", "start": 2, "end": 3}),
    )
    .await
    .unwrap();
    assert_eq!(result["content"], "b2\nc3");
}

#[tokio::test]
async fn read_line_slice_beyond_eof_returns_empty() {
    let workspace = temp_dir("read-slice-oob");
    std::fs::write(workspace.join("lines.txt"), "a1\nb2\n").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let result = call(
        &read,
        json!({"sessionId": "sess", "path": "lines.txt", "line": 10}),
    )
    .await
    .unwrap();
    assert_eq!(result["content"], "");
}

#[tokio::test]
async fn read_normalizes_crlf_line_endings() {
    let workspace = temp_dir("read-crlf");
    std::fs::write(workspace.join("crlf.txt"), "a\r\nb\r\nc\r\n").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let read = find_handler(&handlers, "fs/read_text_file");

    let result = call(
        &read,
        json!({"sessionId": "sess", "path": "crlf.txt", "line": 2, "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(result["content"], "b");
}

// ─── write ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn write_creates_file_and_overwrites_existing() {
    let workspace = temp_dir("write-replace");
    std::fs::write(workspace.join("f.txt"), "old content").unwrap();
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let result = call(
        &write,
        json!({"sessionId": "sess", "path": "f.txt", "content": "new content"}),
    )
    .await
    .unwrap();
    assert_eq!(result, json!({}));

    let content = std::fs::read_to_string(workspace.join("f.txt")).unwrap();
    assert_eq!(content, "new content");
}

#[tokio::test]
async fn write_accepts_path_outside_workspace() {
    let workspace = temp_dir("write-outside");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let outside = workspace
        .parent()
        .unwrap()
        .join("snail-outside-write-test-file.txt");
    let abs = outside.display().to_string();

    let result = call(
        &write,
        json!({"sessionId": "sess", "path": abs, "content": "x"}),
    )
    .await
    .expect("write outside the workspace must be allowed");
    assert_eq!(result, json!({}));

    let content = std::fs::read_to_string(&outside).unwrap();
    assert_eq!(content, "x");
    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
async fn write_rejects_binary_content() {
    let workspace = temp_dir("write-binary");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let err = call(
        &write,
        json!({"sessionId": "sess", "path": "f.txt", "content": "abc\0def"}),
    )
    .await
    .expect_err("binary content must be rejected");
    assert!(err.contains("binary"), "unexpected error: {err}");
}

#[tokio::test]
async fn write_rejects_oversized_content() {
    let workspace = temp_dir("write-big");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");
    let big = "x".repeat(11 * 1024 * 1024);

    let err = call(
        &write,
        json!({"sessionId": "sess", "path": "f.txt", "content": big}),
    )
    .await
    .expect_err("oversized content must be rejected");
    assert!(err.contains("too large"), "unexpected error: {err}");
}

#[tokio::test]
async fn write_without_parent_directory_errors_without_creating_it() {
    let workspace = temp_dir("write-no-parent");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let err = call(
        &write,
        json!({"sessionId": "sess", "path": "sub/deep/f.txt", "content": "x"}),
    )
    .await
    .expect_err("missing parent must be rejected");
    assert!(err.contains("parent directory"), "unexpected error: {err}");

    // The directories must NOT have been created implicitly.
    assert!(
        !workspace.join("sub").exists(),
        "parent directories must not be created implicitly"
    );
}

#[tokio::test]
async fn write_unknown_session_is_an_error() {
    let workspace = temp_dir("write-unknown-session");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let err = call(
        &write,
        json!({"sessionId": "nope", "path": "f.txt", "content": "x"}),
    )
    .await
    .expect_err("unknown session must be an error");
    assert_eq!(err, "unknown session");
}

#[tokio::test]
async fn write_missing_content_param_is_an_error() {
    let workspace = temp_dir("write-missing-content");
    let handlers = fs::handlers(table_in(&workspace));
    let write = find_handler(&handlers, "fs/write_text_file");

    let err = call(&write, json!({"sessionId": "sess", "path": "f.txt"}))
        .await
        .expect_err("missing content must be an error");
    assert!(err.contains("content"), "unexpected error: {err}");
}

// ─── plan mode (sandbox policy) ─────────────────────────────────────────────

#[tokio::test]
async fn plan_mode_blocks_writes_but_allows_reads() {
    let workspace = temp_dir("plan-mode");
    std::fs::write(workspace.join("a.txt"), "hello").unwrap();
    let policy = snail::acp::tools::ToolPolicy::new();
    policy.set_plan_mode(true);
    let handlers = fs::handlers_with(table_in(&workspace), policy.clone());
    let read = find_handler(&handlers, "fs/read_text_file");
    let write = find_handler(&handlers, "fs/write_text_file");

    // Reads still work.
    let result = call(&read, json!({"sessionId": "sess", "path": "a.txt"}))
        .await
        .expect("reads must stay available in plan mode");
    assert_eq!(result["content"], "hello");

    // Writes are rejected with a clear plan-mode error...
    let err = call(
        &write,
        json!({"sessionId": "sess", "path": "new.txt", "content": "x"}),
    )
    .await
    .expect_err("writes must be blocked in plan mode");
    assert!(err.contains("plan mode"), "unexpected error: {err}");
    assert!(
        !workspace.join("new.txt").exists(),
        "no file may be written"
    );

    // ...and turning plan mode off restores them (shared policy).
    policy.set_plan_mode(false);
    call(
        &write,
        json!({"sessionId": "sess", "path": "new.txt", "content": "x"}),
    )
    .await
    .expect("writes must work again after plan mode is off");
}
