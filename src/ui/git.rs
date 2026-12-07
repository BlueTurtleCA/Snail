//! The status-bar git indicator.
//!
//! Collects a small snapshot of the repository state at the workspace root
//! (branch, dirty-file counts, line churn, ahead/behind) by shelling out to
//! `git` — no git library needed. Everything is best-effort: when `git` is
//! not on PATH or the workspace is not a repository, [`refresh`] returns
//! `None` and the indicator simply does not render. Refreshes run off the
//! TUI event loop (see [`super::tui`]'s `GitTicker`) so a slow `git status`
//! never blocks input or drawing.

use std::path::Path;
use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::Span;

/// A single refresh may take at most this long before it is abandoned (a
/// hung `git` never stalls the indicator).
const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest branch label shown before it is truncated with an ellipsis.
const BRANCH_LABEL_MAX: usize = 24;

/// A compact snapshot of the repository state at the workspace root.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitSummary {
    /// Current branch name (`None` in detached HEAD).
    pub branch: Option<String>,
    /// Short HEAD hash (shown instead of the branch in detached HEAD).
    pub head: Option<String>,
    /// Files staged for commit.
    pub staged: u32,
    /// Files with unstaged changes.
    pub modified: u32,
    /// Untracked files.
    pub untracked: u32,
    /// Unmerged (conflicted) files.
    pub conflicts: u32,
    /// Lines added by tracked changes vs HEAD.
    pub added: u64,
    /// Lines deleted by tracked changes vs HEAD.
    pub deleted: u64,
    /// Commits ahead of the upstream branch (`None` without an upstream).
    pub ahead: Option<u32>,
    /// Commits behind the upstream branch (`None` without an upstream).
    pub behind: Option<u32>,
}

/// Collects a summary for `workspace`, or `None` when the workspace is not
/// a git repository (or `git` cannot be run at all).
pub async fn refresh(workspace: &Path) -> Option<GitSummary> {
    tokio::time::timeout(REFRESH_TIMEOUT, collect(workspace))
        .await
        .unwrap_or_default()
}

async fn collect(workspace: &Path) -> Option<GitSummary> {
    // Gate: not a repository (or no git) → nothing to show.
    git_output(workspace, &["rev-parse", "--git-dir"]).await?;

    let mut summary = GitSummary::default();

    // Branch — or the short HEAD hash when detached. An unborn branch (no
    // commits yet) still reports its name, which is all we need there.
    if let Some(output) = git_output(workspace, &["branch", "--show-current"]).await {
        let branch = output.trim();
        if branch.is_empty() {
            summary.head = git_output(workspace, &["rev-parse", "--short", "HEAD"])
                .await
                .map(|h| h.trim().to_string());
        } else {
            summary.branch = Some(branch.to_string());
        }
    }

    // Dirty-file counts (one porcelain line per file).
    if let Some(output) = git_output(
        workspace,
        &["status", "--porcelain", "--untracked-files=all"],
    )
    .await
    {
        let (staged, modified, untracked, conflicts) = parse_porcelain(&output);
        summary.staged = staged;
        summary.modified = modified;
        summary.untracked = untracked;
        summary.conflicts = conflicts;
    }

    // Line churn of tracked changes vs HEAD (staged + unstaged; untracked
    // files are counted above but contribute no lines here).
    if let Some(output) = git_output(workspace, &["diff", "HEAD", "--numstat"]).await {
        let (added, deleted) = parse_numstat(&output);
        summary.added = added;
        summary.deleted = deleted;
    }

    // Ahead/behind vs the upstream branch (absent without an upstream).
    if let Some(output) = git_output(
        workspace,
        &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
    )
    .await
    {
        if let Some((behind, ahead)) = parse_ahead_behind(&output) {
            summary.behind = Some(behind);
            summary.ahead = Some(ahead);
        }
    }

    Some(summary)
}

/// Runs `git <args>` in `workspace` and returns its stdout, or `None` when
/// git is unavailable or the command fails.
async fn git_output(workspace: &Path, args: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(workspace)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Parses `git status --porcelain` output into per-category file counts,
/// returned as `(staged, modified, untracked, conflicts)`. Each file counts
/// once, in priority order: conflict, staged, modified, untracked (so a
/// staged-and-then-modified file `MM` counts as staged only).
fn parse_porcelain(status: &str) -> (u32, u32, u32, u32) {
    let mut staged = 0;
    let mut modified = 0;
    let mut untracked = 0;
    let mut conflicts = 0;
    for line in status.lines() {
        // Entry format: `XY <path>` — two status chars, a space, then the path.
        let Some(xy) = line.get(..2) else {
            continue;
        };
        if xy == "??" {
            untracked += 1;
        } else if is_conflict(xy) {
            conflicts += 1;
        } else if !xy.starts_with(' ') {
            staged += 1;
        } else if !xy.ends_with(' ') {
            modified += 1;
        }
    }
    (staged, modified, untracked, conflicts)
}

/// Whether a two-char porcelain status marks an unmerged (conflicted) path:
/// any pair containing `U`, plus `DD` (both deleted) and `AA` (both added).
fn is_conflict(xy: &str) -> bool {
    xy.contains('U') || xy == "DD" || xy == "AA"
}

/// Sums `git diff --numstat` lines (`<added>\t<deleted>\t<path>`); binary
/// files show `-` and contribute nothing.
fn parse_numstat(numstat: &str) -> (u64, u64) {
    let mut added = 0;
    let mut deleted = 0;
    for line in numstat.lines() {
        let mut cols = line.split('\t');
        let (Some(added_col), Some(deleted_col)) = (cols.next(), cols.next()) else {
            continue;
        };
        added += added_col.trim().parse::<u64>().unwrap_or(0);
        deleted += deleted_col.trim().parse::<u64>().unwrap_or(0);
    }
    (added, deleted)
}

/// Parses `git rev-list --left-right --count @{upstream}...HEAD` output:
/// `<behind>\t<ahead>` (left = upstream-only commits, right = HEAD-only).
fn parse_ahead_behind(counts: &str) -> Option<(u32, u32)> {
    let mut cols = counts.split('\t');
    let behind = cols.next()?.trim().parse().ok()?;
    let ahead = cols.next()?.trim().parse().ok()?;
    Some((behind, ahead))
}

/// The status-bar rendering: one span per token, space-separated, starting
/// with a dimmed `Git: ` label. Tokens shown:
///
/// ```text
/// Git: main ✓2 *3 ?1 !1 +120/-45 ↑2 ↓1
/// ```
///
/// - branch (cyan), or `@<hash>` when detached (yellow)
/// - `!N` conflicts (red), `✓N` staged (green), `*N` unstaged (yellow),
///   `?N` untracked (dark gray)
/// - `+A/-D` lines changed vs HEAD (dark gray)
/// - `↑A` commits ahead (cyan), `↓B` commits behind (yellow)
pub fn status_spans(summary: &GitSummary) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled("Git: ", Color::DarkGray)];

    // Branch, or the short hash when detached.
    let (label, color) = match summary.branch.as_deref() {
        Some(branch) => (truncate_label(branch), Color::Cyan),
        None => (
            summary
                .head
                .as_deref()
                .map(|h| format!("@{h}"))
                .unwrap_or_else(|| "detached".to_string()),
            Color::Yellow,
        ),
    };
    spans.push(Span::styled(label, Style::default().fg(color)));

    // Dirty-file counts (only the non-zero ones).
    if summary.conflicts > 0 {
        spans.push(spaced_token(format!("!{}", summary.conflicts), Color::Red));
    }
    if summary.staged > 0 {
        spans.push(spaced_token(format!("✓{}", summary.staged), Color::Green));
    }
    if summary.modified > 0 {
        spans.push(spaced_token(
            format!("*{}", summary.modified),
            Color::Yellow,
        ));
    }
    if summary.untracked > 0 {
        spans.push(spaced_token(
            format!("?{}", summary.untracked),
            Color::DarkGray,
        ));
    }

    // Line churn vs HEAD.
    if summary.added > 0 || summary.deleted > 0 {
        spans.push(spaced_token(
            format!("+{}/-{}", summary.added, summary.deleted),
            Color::DarkGray,
        ));
    }

    // Ahead/behind vs upstream (hidden when in sync or without an upstream).
    if let Some(ahead) = summary.ahead.filter(|n| *n > 0) {
        spans.push(spaced_token(format!("↑{ahead}"), Color::Cyan));
    }
    if let Some(behind) = summary.behind.filter(|n| *n > 0) {
        spans.push(spaced_token(format!("↓{behind}"), Color::Yellow));
    }

    spans
}

/// A token prefixed with its separating space.
fn spaced_token(text: String, color: Color) -> Span<'static> {
    Span::styled(format!(" {text}"), Style::default().fg(color))
}

/// Truncates a branch label to [`BRANCH_LABEL_MAX`] chars, adding an
/// ellipsis when cut.
fn truncate_label(s: &str) -> String {
    if s.chars().count() <= BRANCH_LABEL_MAX {
        return s.to_string();
    }
    let mut out: String = s.chars().take(BRANCH_LABEL_MAX - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plain text of the rendered spans.
    fn text(summary: &GitSummary) -> String {
        status_spans(summary)
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }

    #[test]
    fn porcelain_counts_each_file_once() {
        let status = [
            "M  staged.txt",
            " M unstaged.txt",
            "A  added.txt",
            "D  deleted.txt",
            "R  renamed.txt",
            "?? untracked.txt",
            "UU conflict.txt",
            "DD both-deleted.txt",
            "MM staged-and-modified.txt",
        ]
        .join("\n");
        // MM counts as staged only (priority order).
        assert_eq!(parse_porcelain(&status), (5, 1, 1, 2));
    }

    #[test]
    fn porcelain_ignores_malformed_lines() {
        assert_eq!(parse_porcelain(""), (0, 0, 0, 0));
        // A line too short to carry a status pair is skipped.
        assert_eq!(parse_porcelain("x\n?? ok.txt"), (0, 0, 1, 0));
    }

    #[test]
    fn numstat_sums_lines_and_skips_binary() {
        let numstat = "10\t2\tfoo.rs\n-\t-\timage.png\n3\t0\tbar.rs\n";
        assert_eq!(parse_numstat(numstat), (13, 2));
    }

    #[test]
    fn ahead_behind_parses_counts() {
        // Left (upstream-only) = behind, right (HEAD-only) = ahead.
        assert_eq!(parse_ahead_behind("2\t5\n"), Some((2, 5)));
        assert_eq!(parse_ahead_behind("0\t0"), Some((0, 0)));
        assert_eq!(parse_ahead_behind("garbage"), None);
    }

    #[test]
    fn spans_render_all_tokens() {
        let summary = GitSummary {
            branch: Some("main".to_string()),
            staged: 2,
            untracked: 1,
            conflicts: 1,
            added: 120,
            deleted: 45,
            ahead: Some(3),
            behind: Some(1),
            ..Default::default()
        };
        assert_eq!(text(&summary), "Git: main !1 ✓2 ?1 +120/-45 ↑3 ↓1");
    }

    #[test]
    fn clean_repo_is_just_the_branch() {
        let summary = GitSummary {
            branch: Some("main".to_string()),
            ..Default::default()
        };
        assert_eq!(text(&summary), "Git: main");
    }

    #[test]
    fn in_sync_hides_arrows() {
        let summary = GitSummary {
            branch: Some("main".to_string()),
            ahead: Some(0),
            behind: Some(0),
            ..Default::default()
        };
        assert_eq!(text(&summary), "Git: main");
    }

    #[test]
    fn detached_head_shows_hash() {
        let summary = GitSummary {
            head: Some("a1b2c3d".to_string()),
            ..Default::default()
        };
        assert_eq!(text(&summary), "Git: @a1b2c3d");
    }

    #[test]
    fn long_branch_is_truncated() {
        let summary = GitSummary {
            branch: Some("feature/a-very-long-branch-name-here".to_string()),
            ..Default::default()
        };
        let rendered = text(&summary);
        assert!(rendered.ends_with('…'), "missing ellipsis: {rendered}");
        assert_eq!(
            rendered.chars().count(),
            "Git: ".chars().count() + BRANCH_LABEL_MAX
        );
    }
}
