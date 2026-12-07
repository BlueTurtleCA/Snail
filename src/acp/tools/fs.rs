//! `fs/read_text_file` and `fs/write_text_file` agent→client handlers.
//!
//! The agent supplies a path (absolute or relative), which is resolved
//! against the session's workspace root (recorded in [`SessionTable`] by
//! `AcpClient::new_session` / `load_session`). Reads are workspace-confined:
//! a path that escapes the root is rejected with `"path outside workspace"`.
//! Writes are not confined — agents may write outside the session root (the
//! plan-mode policy still rejects all writes in that mode).
//!
//! Reads are UTF-8 text, refuse binary content (null-byte sniff) and are
//! capped at 10 MB. Writes are atomic (temp file in the same directory +
//! rename; the target is removed first on Windows, where rename fails if the
//! target exists — a small documented non-atomic window). Writes do NOT
//! create parent directories implicitly. Terrapin sends absolute paths with
//! optional `line` (1-based start) and `limit` (line count) for reads; the
//! `start`/`end` line offsets are also accepted defensively for other clients.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::registry::{SessionTable, normalize_lexical};
use crate::acp::transport::{BoxFuture, MethodHandler};

/// Maximum file/content size in bytes (10 MB).
const MAX_BYTES: usize = 10 * 1024 * 1024;

/// How many bytes to sniff for null bytes before accepting the content.
const SNIFF_BYTES: usize = 8 * 1024;

/// Builds the two fs handlers (`fs/read_text_file`, `fs/write_text_file`)
/// with the default (unrestricted) policy.
pub fn handlers(table: SessionTable) -> Vec<(&'static str, MethodHandler)> {
    handlers_with(table, crate::acp::tools::policy::ToolPolicy::new())
}

/// Builds the two fs handlers with an explicit [`ToolPolicy`]. In plan mode
/// `fs/write_text_file` is rejected; reads stay available.
pub fn handlers_with(
    table: SessionTable,
    policy: crate::acp::tools::policy::ToolPolicy,
) -> Vec<(&'static str, MethodHandler)> {
    vec![
        ("fs/read_text_file", fs_read(table.clone())),
        ("fs/write_text_file", fs_write(table.clone(), policy)),
    ]
}

fn fs_read(table: SessionTable) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let table = table.clone();
            Box::pin(async move { read_impl(&table, &params).await })
        },
    )
}

fn fs_write(table: SessionTable, policy: crate::acp::tools::policy::ToolPolicy) -> MethodHandler {
    Arc::new(
        move |params: Value| -> BoxFuture<'static, Result<Value, String>> {
            let table = table.clone();
            let policy = policy.clone();
            Box::pin(async move {
                policy.check("file writes")?;
                write_impl(&table, &params).await
            })
        },
    )
}

/// Reads a file and returns `{"content": ...}`.
async fn read_impl(table: &SessionTable, params: &Value) -> Result<Value, String> {
    let (root, candidate) = confined_path(table, params)?;

    // Canonicalize the existing file and re-check confinement: this defeats
    // symlink escapes (a path inside the root whose real target is outside).
    let path = tokio::task::spawn_blocking({
        let candidate = candidate.clone();
        move || std::fs::canonicalize(&candidate)
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
    .map_err(|e| format!("cannot read file: {e}"))?;

    let canonical_root = tokio::task::spawn_blocking({
        let root = root.clone();
        move || std::fs::canonicalize(&root)
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
    .unwrap_or_else(|_| root.clone());

    if !path_within(&canonical_root, &path) {
        return Err("path outside workspace".to_string());
    }

    // Pre-check the size so a huge file is rejected before buffering it.
    let size = tokio::task::spawn_blocking({
        let path = path.clone();
        move || std::fs::metadata(&path)
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
    .map_err(|e| format!("cannot read file: {e}"))?
    .len();

    if size > MAX_BYTES as u64 {
        return Err(format!(
            "file too large: {size} bytes (limit is {MAX_BYTES} bytes)"
        ));
    }

    let bytes = tokio::task::spawn_blocking({
        let path = path.clone();
        move || std::fs::read(&path)
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?
    .map_err(|e| format!("cannot read file: {e}"))?;

    if bytes.iter().take(SNIFF_BYTES).any(|&b| b == 0) {
        return Err("file appears to be binary (null bytes in the first 8 KB)".to_string());
    }
    let text = String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".to_string())?;

    let (start, limit, end) = parse_offsets(params)?;
    let sliced = slice_content(&text, start, limit, end);

    Ok(json!({ "content": sliced }))
}

/// Writes content to a file atomically. Returns `{}`.
async fn write_impl(table: &SessionTable, params: &Value) -> Result<Value, String> {
    let (_root, path) = resolved_path(table, params)?;

    let content = match params.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("\"content\" must be a string".to_string()),
        None => return Err("missing \"content\" parameter".to_string()),
    };

    if content.len() > MAX_BYTES {
        return Err(format!(
            "content too large: {} bytes (limit is {MAX_BYTES} bytes)",
            content.len()
        ));
    }
    if content.as_bytes().contains(&0) {
        return Err("content appears to be binary (null bytes)".to_string());
    }

    let parent = path
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| "invalid path: has no parent directory".to_string())?;

    // Do NOT create parent directories implicitly.
    let parent_exists = tokio::task::spawn_blocking({
        let parent = parent.clone();
        move || parent.is_dir()
    })
    .await
    .map_err(|e| format!("internal error: {e}"))?;
    if !parent_exists {
        return Err(format!(
            "parent directory does not exist: {}",
            parent.display()
        ));
    }

    let bytes = content.as_bytes().to_vec();
    let result = tokio::task::spawn_blocking(move || atomic_write(&path, &bytes))
        .await
        .map_err(|e| format!("internal error: {e}"))?;
    result?;

    Ok(json!({}))
}

/// Writes `bytes` to `path` atomically: a temp file in the same directory,
/// then rename. On Windows the target is removed first (rename refuses to
/// overwrite an existing file), which leaves a small non-atomic window —
/// documented and deliberate.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "invalid path: has no parent directory".to_string())?;
    let file_name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file.tmp".to_string());
    let tmp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        next_temp_counter()
    ));

    std::fs::write(&tmp, bytes).map_err(|e| format!("failed to write temp file: {e}"))?;

    #[cfg(windows)]
    {
        // Windows refuses to rename over an existing file; remove it first.
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|e| format!("failed to remove existing target: {e}"))?;
        }
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to write file: {e}"));
    }
    Ok(())
}

fn next_temp_counter() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Resolves the agent-supplied path against the session's workspace root
/// without any confinement check. Returns `(root, candidate)`.
fn resolved_path(table: &SessionTable, params: &Value) -> Result<(PathBuf, PathBuf), String> {
    let session_id = params
        .get("sessionId")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing \"sessionId\" parameter".to_string())?;
    let root = table
        .get(session_id)
        .ok_or_else(|| "unknown session".to_string())?;

    let raw = params
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(|| "missing \"path\" parameter".to_string())?;

    let expanded = expand_tilde(raw);

    let p = Path::new(&expanded);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let candidate = normalize_lexical(&candidate);
    let root = normalize_lexical(&root);

    Ok((root, candidate))
}

/// Resolves the agent-supplied path and rejects anything outside the session's
/// workspace root. Returns `(root, candidate)`.
fn confined_path(table: &SessionTable, params: &Value) -> Result<(PathBuf, PathBuf), String> {
    let (root, candidate) = resolved_path(table, params)?;
    if !path_within(&root, &candidate) {
        return Err("path outside workspace".to_string());
    }
    Ok((root, candidate))
}

/// `~` / `~/...` expansion (the agent may send tilde paths). Absolute-only;
/// `~user` is not expanded.
fn expand_tilde(path: &str) -> String {
    if !(path == "~" || path.starts_with("~/") || path.starts_with("~\\")) {
        return path.to_string();
    }
    let Some(home) = home_dir() else {
        return path.to_string();
    };
    if path == "~" {
        return home.display().to_string();
    }
    let rest = &path[2..];
    normalize_lexical(&home.join(rest)).display().to_string()
}

fn home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key) {
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    None
}

/// Lexical prefix check — case-insensitive on Windows (the leaf filesystem is
/// case-insensitive) and literal otherwise.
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

/// Parses `line`/`start` (1-based integer, clamped >= 1), `limit` (line
/// count) and `end` (1-based inclusive) from the params.
fn parse_offsets(params: &Value) -> Result<(usize, Option<usize>, Option<usize>), String> {
    let line = params.get("line").or_else(|| params.get("start"));
    let start = match line {
        Some(v) => {
            let n = v
                .as_i64()
                .or_else(|| v.as_u64().map(|u| u as i64))
                .ok_or_else(|| "\"line\"/\"start\" must be an integer".to_string())?;
            if n < 1 { 1 } else { n as usize }
        }
        None => 1,
    };
    let limit = match params.get("limit") {
        Some(v) => {
            let n = v
                .as_i64()
                .or_else(|| v.as_u64().map(|u| u as i64))
                .ok_or_else(|| "\"limit\" must be an integer".to_string())?;
            if n < 1 { None } else { Some(n as usize) }
        }
        None => None,
    };
    let end = match params.get("end") {
        Some(v) => {
            let n = v
                .as_i64()
                .or_else(|| v.as_u64().map(|u| u as i64))
                .ok_or_else(|| "\"end\" must be an integer".to_string())?;
            if n < 1 { None } else { Some(n as usize) }
        }
        None => None,
    };
    Ok((start, limit, end))
}

/// Slices `text` to a line range, mirroring Terrapin's `readLocalTextFile`:
/// CRLF normalized, split on `\n`, 1-based inclusive start/end, empty result
/// when the range is empty or out of range, joined with `\n`.
fn slice_content(text: &str, start: usize, limit: Option<usize>, end: Option<usize>) -> String {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    if start > lines.len() {
        return String::new();
    }
    let effective_end = match (end, limit) {
        (Some(end), _) => end.min(lines.len()),
        (None, Some(limit)) => start
            .saturating_add(limit.saturating_sub(1))
            .min(lines.len()),
        (None, None) => lines.len(),
    };
    if effective_end < start {
        return String::new();
    }

    let start_idx = start - 1;
    let end_idx = effective_end - 1; // inclusive
    lines[start_idx..=end_idx].join("\n")
}
