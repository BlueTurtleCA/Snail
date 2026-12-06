//! End-to-end checks for the status-bar git collector ([`snail::ui::git`])
//! against real repositories. Skipped when `git` is not on PATH.

use std::path::{Path, PathBuf};
use std::process::Command;

use snail::ui::git::{GitSummary, refresh};

mod fixtures;
use fixtures::temp_dir;

/// Removes a temp workspace when the test ends (best-effort).
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether `git` is usable (the repository tests skip without it).
fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Runs `git -C <dir> <args>`, panicking on failure.
fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The per-invocation identity flags: never touches the global config, and
/// disables signing so a user-wide `commit.gpgsign` cannot break the test.
fn commit_flags() -> &'static [&'static str] {
    &[
        "-c",
        "user.name=snail-test",
        "-c",
        "user.email=snail-test@example.com",
        "-c",
        "commit.gpgsign=false",
    ]
}

/// Commits everything staged in `dir` with the test identity.
fn commit(dir: &Path, message: &str) {
    let mut args = commit_flags().to_vec();
    args.extend(["commit", "-q", "-m", message]);
    git(dir, &args);
}

#[tokio::test]
async fn non_repo_workspace_has_no_summary() {
    if !git_available() {
        return;
    }
    let workspace = temp_dir("git-plain");
    let _cleanup = Cleanup(workspace.clone());
    assert!(refresh(&workspace).await.is_none());
}

#[tokio::test]
async fn summary_tracks_branch_and_changes() {
    if !git_available() {
        return;
    }
    let workspace = temp_dir("git-state");
    let _cleanup = Cleanup(workspace.clone());

    git(&workspace, &["init", "-q"]);
    std::fs::write(workspace.join("a.txt"), "hello\n").unwrap();
    git(&workspace, &["add", "a.txt"]);
    commit(&workspace, "init");
    git(&workspace, &["branch", "-M", "main"]);

    // Clean: the branch is the only token.
    let summary = refresh(&workspace).await.expect("repo summary");
    assert_eq!(
        summary,
        GitSummary {
            branch: Some("main".to_string()),
            ..Default::default()
        }
    );

    // Working-tree change + untracked file.
    std::fs::write(workspace.join("a.txt"), "hello\nworld\n").unwrap();
    std::fs::write(workspace.join("b.txt"), "new\n").unwrap();
    let summary = refresh(&workspace).await.unwrap();
    assert_eq!(summary.modified, 1);
    assert_eq!(summary.untracked, 1);
    // a.txt gained one line (b.txt is untracked, so it adds no lines here).
    assert_eq!(summary.added, 1);
    assert_eq!(summary.deleted, 0);
    // No upstream configured.
    assert_eq!(summary.ahead, None);
    assert_eq!(summary.behind, None);

    // Stage the change: it moves from modified to staged.
    git(&workspace, &["add", "a.txt"]);
    let summary = refresh(&workspace).await.unwrap();
    assert_eq!(summary.staged, 1);
    assert_eq!(summary.modified, 0);
    // Still counted vs HEAD (the staged change is not in HEAD yet).
    assert_eq!(summary.added, 1);
}

#[tokio::test]
async fn summary_reports_ahead_and_behind() {
    if !git_available() {
        return;
    }
    let origin = temp_dir("git-origin");
    let work = temp_dir("git-work");
    let other = temp_dir("git-other");
    let _cleanup_origin = Cleanup(origin.clone());
    let _cleanup_work = Cleanup(work.clone());
    let _cleanup_other = Cleanup(other.clone());
    let origin_path = origin.to_string_lossy().into_owned();

    // A local repo with one commit, published to a bare "origin" with
    // `main` tracked as the upstream.
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("a.txt"), "hello\n").unwrap();
    git(&work, &["add", "a.txt"]);
    commit(&work, "init");
    git(&work, &["branch", "-M", "main"]);
    git(&origin, &["init", "-q", "--bare"]);
    git(&work, &["remote", "add", "origin", &origin_path]);
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    // Point the bare repo's HEAD at `main` so clones check it out.
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    // In sync: both counts are zero (the indicator shows no arrows).
    let summary = refresh(&work).await.unwrap();
    assert_eq!(summary.ahead, Some(0));
    assert_eq!(summary.behind, Some(0));

    // One local-only commit → ahead by 1.
    std::fs::write(work.join("c.txt"), "local\n").unwrap();
    git(&work, &["add", "c.txt"]);
    commit(&work, "local");
    let summary = refresh(&work).await.unwrap();
    assert_eq!(summary.ahead, Some(1));
    assert_eq!(summary.behind, Some(0));

    // A second clone pushes to origin → after a fetch, `work` is both ahead
    // (its unpushed commit) and behind (origin's new commit).
    git(&other, &["clone", "-q", &origin_path, "."]);
    std::fs::write(other.join("b.txt"), "remote\n").unwrap();
    git(&other, &["add", "b.txt"]);
    commit(&other, "remote");
    git(&other, &["push", "-q", "origin", "main"]);
    git(&work, &["fetch", "-q", "origin"]);
    let summary = refresh(&work).await.unwrap();
    assert_eq!(summary.ahead, Some(1));
    assert_eq!(summary.behind, Some(1));
}
