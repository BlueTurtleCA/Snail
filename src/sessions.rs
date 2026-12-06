//! The snail-side session log: records sessions per workspace so they can be
//! resumed (`/resume`) or forgotten (`/forget`) across restarts.
//!
//! Persisted as TOML at `~/.snail/sessions.toml`. The log prunes itself on
//! every write: entries older than [`MAX_AGE`] are dropped, and at most
//! [`MAX_ENTRIES`] newest-by-last-use entries are kept — so it cannot balloon
//! even if the agent keeps its own history forever. `/forget <id>` removes a
//! single entry (and asks the agent to delete the session, best-effort).
//!
//! This is agent-agnostic on purpose: ACP has no "list sessions" method, so
//! snail tracks the ids it created/loaded itself rather than reading the
//! agent's storage.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum number of entries kept (newest-by-last-use; older ones prune).
pub const MAX_ENTRIES: usize = 50;
/// Entries whose last use is older than this are pruned (30 days).
pub const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// First prompts are stored truncated to this many chars.
const PROMPT_LIMIT: usize = 120;

/// One recorded session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// The agent's session id.
    pub id: String,
    /// The workspace the session was created/used in.
    pub workspace: String,
    /// The first prompt sent in the session (truncated, may be empty).
    pub first_prompt: String,
    /// Epoch millis when the session was first recorded.
    pub created_ms: u64,
    /// Epoch millis of the most recent use (record/touch).
    pub last_used_ms: u64,
}

/// The on-disk shape (`[[sessions]]` array of tables).
#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionLogFile {
    #[serde(default)]
    sessions: Vec<SessionEntry>,
}

/// The in-memory session log. `path: None` means "logging disabled" (no home
/// directory); every mutation is a no-op persist-wise but still updates
/// memory.
#[derive(Debug)]
pub struct SessionLog {
    path: Option<PathBuf>,
    entries: Vec<SessionEntry>,
}

impl SessionLog {
    /// The default log path: `~/.snail/sessions.toml` (None when the home
    /// directory cannot be determined).
    pub fn default_path() -> Option<PathBuf> {
        let home = dirs_home()?;
        Some(home.join(".snail").join("sessions.toml"))
    }

    /// Loads the log from `path` (missing or corrupt file → empty log).
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str::<SessionLogFile>(&text).ok())
            .map(|file| file.sessions)
            .unwrap_or_default();
        Self {
            path: Some(path),
            entries,
        }
    }

    /// A log with no file (mutations stay in memory; nothing is persisted).
    pub fn disabled() -> Self {
        Self {
            path: None,
            entries: Vec::new(),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// All entries (unsorted).
    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    /// Records (or refreshes) a session. `now_ms` is epoch millis.
    pub fn record(&mut self, id: &str, workspace: &Path, now_ms: u64) {
        let workspace = workspace.to_string_lossy().to_string();
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(entry) => {
                entry.workspace = workspace;
                entry.last_used_ms = now_ms;
            }
            None => self.entries.push(SessionEntry {
                id: id.to_string(),
                workspace,
                first_prompt: String::new(),
                created_ms: now_ms,
                last_used_ms: now_ms,
            }),
        }
        self.prune_and_save(now_ms);
    }

    /// Marks a session as used now; sets `first_prompt` when the entry has
    /// none yet and the prompt is non-empty. Creates the entry if unknown.
    pub fn touch(&mut self, id: &str, workspace: &Path, prompt: &str, now_ms: u64) {
        let prompt: String = prompt.chars().take(PROMPT_LIMIT).collect();
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(entry) => {
                entry.last_used_ms = now_ms;
                if entry.first_prompt.is_empty() && !prompt.trim().is_empty() {
                    entry.first_prompt = prompt;
                }
            }
            None => {
                let workspace = workspace.to_string_lossy().to_string();
                self.entries.push(SessionEntry {
                    id: id.to_string(),
                    workspace,
                    first_prompt: if prompt.trim().is_empty() {
                        String::new()
                    } else {
                        prompt
                    },
                    created_ms: now_ms,
                    last_used_ms: now_ms,
                });
            }
        }
        self.prune_and_save(now_ms);
    }

    /// Removes an entry (and persists the change); returns whether it was
    /// present.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        if self.entries.len() != before {
            self.save();
            return true;
        }
        false
    }

    /// Removes every entry for `workspace` (and persists the change); returns
    /// the removed ids.
    pub fn remove_workspace(&mut self, workspace: &Path) -> Vec<String> {
        let removed: Vec<String> = self
            .entries
            .iter()
            .filter(|e| workspace_matches(&e.workspace, workspace))
            .map(|e| e.id.clone())
            .collect();
        let before = self.entries.len();
        self.entries
            .retain(|e| !workspace_matches(&e.workspace, workspace));
        if self.entries.len() != before {
            self.save();
        }
        removed
    }

    /// The newest-first entries for `workspace`, at most `limit`.
    pub fn recent(&self, workspace: &Path, limit: usize) -> Vec<&SessionEntry> {
        let mut matching: Vec<&SessionEntry> = self
            .entries
            .iter()
            .filter(|e| workspace_matches(&e.workspace, workspace))
            .collect();
        matching.sort_by_key(|e| std::cmp::Reverse(e.last_used_ms));
        matching.truncate(limit);
        matching
    }

    /// The newest-first *resumable* entries for `workspace`, at most `limit`.
    /// A session counts as resumable only when it has a recorded first
    /// prompt — a session that never received one has no history to restore —
    /// and is not `current_id`, the session already open (resuming it would
    /// be a no-op). Both `/resume` and `/forget` list and resolve against
    /// this one view, so their indices always correspond; `/forget all`
    /// remains the way to clear everything recorded for the workspace.
    pub fn resumable(
        &self,
        workspace: &Path,
        current_id: Option<&str>,
        limit: usize,
    ) -> Vec<&SessionEntry> {
        let mut matching: Vec<&SessionEntry> = self
            .entries
            .iter()
            .filter(|e| workspace_matches(&e.workspace, workspace))
            .filter(|e| !e.first_prompt.trim().is_empty())
            .filter(|e| current_id != Some(e.id.as_str()))
            .collect();
        matching.sort_by_key(|e| std::cmp::Reverse(e.last_used_ms));
        matching.truncate(limit);
        matching
    }

    /// Prunes by age and count, then persists.
    fn prune_and_save(&mut self, now_ms: u64) {
        prune(&mut self.entries, now_ms);
        self.save();
    }

    /// Persists the log atomically (temp file + rename). No-op when disabled.
    fn save(&self) {
        let Some(path) = &self.path else { return };
        let file = SessionLogFile {
            sessions: self.entries.clone(),
        };
        let Ok(text) = toml::to_string(&file) else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let tmp = path.with_extension("toml.tmp");
        if std::fs::write(&tmp, text).is_err() {
            return;
        }
        #[cfg(windows)]
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Drops entries older than [`MAX_AGE_MS`], then keeps only the
/// [`MAX_ENTRIES`] newest-by-last-use. Pure, so tests drive the clock.
pub fn prune(entries: &mut Vec<SessionEntry>, now_ms: u64) {
    entries.retain(|e| now_ms.saturating_sub(e.last_used_ms) <= MAX_AGE_MS);
    if entries.len() > MAX_ENTRIES {
        entries.sort_by_key(|e| std::cmp::Reverse(e.last_used_ms));
        entries.truncate(MAX_ENTRIES);
    }
}

/// What `/resume <arg>` resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    /// No argument: show the recent list.
    List,
    /// A resolved session id.
    Id(String),
    /// Unresolvable; carries the message to show the user.
    Error(String),
}

/// Resolves the `/resume` argument against the workspace's recent sessions:
/// - no argument → [`ResumeTarget::List`]
/// - all digits → 1-based index into `recent` (newest first)
/// - otherwise → case-insensitive id prefix match (unique only)
pub fn resolve_resume(arg: Option<&str>, recent: &[&SessionEntry]) -> ResumeTarget {
    let Some(arg) = arg.map(str::trim).filter(|a| !a.is_empty()) else {
        return ResumeTarget::List;
    };
    if let Ok(index) = arg.parse::<usize>() {
        return match recent.get(index.wrapping_sub(1)) {
            Some(entry) => ResumeTarget::Id(entry.id.clone()),
            None => ResumeTarget::Error(format!("no session #{index} in the recent list")),
        };
    }
    let matches: Vec<&SessionEntry> = recent
        .iter()
        .copied()
        .filter(|e| {
            e.id.to_ascii_lowercase()
                .starts_with(&arg.to_ascii_lowercase())
        })
        .collect();
    match matches.len() {
        0 => ResumeTarget::Error(format!("no session matching '{arg}'")),
        1 => ResumeTarget::Id(matches[0].id.clone()),
        n => ResumeTarget::Error(format!("'{arg}' is ambiguous ({n} sessions match)")),
    }
}

/// A short human-friendly age: "just now", "5m ago", "3h ago", "2d ago".
pub fn age_label(age_ms: u64) -> String {
    const MINUTE_MS: u64 = 60 * 1000;
    const HOUR_MS: u64 = 60 * MINUTE_MS;
    const DAY_MS: u64 = 24 * HOUR_MS;
    if age_ms < MINUTE_MS {
        "just now".to_string()
    } else if age_ms < HOUR_MS {
        format!("{}m ago", age_ms / MINUTE_MS)
    } else if age_ms < DAY_MS {
        format!("{}h ago", age_ms / HOUR_MS)
    } else {
        format!("{}d ago", age_ms / DAY_MS)
    }
}

/// Workspace equality: OS-aware path comparison (case-insensitive and
/// separator-tolerant on Windows).
fn workspace_matches(stored: &str, workspace: &Path) -> bool {
    Path::new(stored) == workspace
}

fn dirs_home() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                return Some(PathBuf::from(value));
            }
        }
    }
    None
}

/// Epoch millis now.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, workspace: &str, last_used_ms: u64) -> SessionEntry {
        SessionEntry {
            id: id.to_string(),
            workspace: workspace.to_string(),
            first_prompt: String::new(),
            created_ms: 0,
            last_used_ms,
        }
    }

    #[test]
    fn prune_drops_old_entries() {
        let mut entries = vec![entry("old", "/ws", 0), entry("fresh", "/ws", MAX_AGE_MS)];
        // One millisecond past the age limit drops `old`; `fresh` (age 1)
        // survives. An entry exactly at the limit survives — the age must
        // exceed the limit.
        prune(&mut entries, MAX_AGE_MS + 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "fresh");
    }

    #[test]
    fn prune_caps_at_max_entries_keeping_newest() {
        let mut entries: Vec<SessionEntry> = (0..MAX_ENTRIES + 10)
            .map(|i| entry(&format!("s{i}"), "/ws", i as u64))
            .collect();
        prune(&mut entries, (MAX_ENTRIES + 20) as u64);
        assert_eq!(entries.len(), MAX_ENTRIES);
        // The newest (largest last_used) survive.
        assert!(
            entries
                .iter()
                .any(|e| e.id == format!("s{}", MAX_ENTRIES + 9))
        );
        assert!(!entries.iter().any(|e| e.id == "s0"));
    }

    #[test]
    fn resolve_lists_without_arg() {
        assert_eq!(resolve_resume(None, &[]), ResumeTarget::List);
        assert_eq!(resolve_resume(Some("  "), &[]), ResumeTarget::List);
    }

    #[test]
    fn resolve_digit_index_is_one_based_newest_first() {
        let newest = entry("newest", "/ws", 3);
        let older = entry("older", "/ws", 2);
        let oldest = entry("oldest", "/ws", 1);
        let recent: Vec<&SessionEntry> = vec![&newest, &older, &oldest];
        assert_eq!(
            resolve_resume(Some("1"), &recent),
            ResumeTarget::Id("newest".into())
        );
        assert_eq!(
            resolve_resume(Some("3"), &recent),
            ResumeTarget::Id("oldest".into())
        );
        assert!(matches!(
            resolve_resume(Some("4"), &recent),
            ResumeTarget::Error(_)
        ));
    }

    #[test]
    fn resolve_prefix_must_be_unique() {
        let abc1 = entry("abc-123", "/ws", 2);
        let def = entry("def-456", "/ws", 1);
        let mut recent: Vec<&SessionEntry> = vec![&abc1, &def];
        assert_eq!(
            resolve_resume(Some("abc"), &recent),
            ResumeTarget::Id("abc-123".into())
        );
        assert!(matches!(
            resolve_resume(Some("zzz"), &recent),
            ResumeTarget::Error(_)
        ));
        let abc2 = entry("abc-789", "/ws", 0);
        recent.push(&abc2);
        assert!(matches!(
            resolve_resume(Some("abc"), &recent),
            ResumeTarget::Error(msg) if msg.contains("ambiguous")
        ));
    }

    #[test]
    fn age_labels() {
        assert_eq!(age_label(0), "just now");
        assert_eq!(age_label(59_999), "just now");
        assert_eq!(age_label(5 * 60 * 1000), "5m ago");
        assert_eq!(age_label(3 * 60 * 60 * 1000), "3h ago");
        assert_eq!(age_label(2 * 24 * 60 * 60 * 1000), "2d ago");
    }

    #[test]
    fn round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("snail-sessions-{}-rt", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.toml");

        let mut log = SessionLog::load(&path);
        log.record("s1", Path::new("/ws"), 100);
        log.touch("s1", Path::new("/ws"), "fix the bug", 200);
        assert_eq!(log.entries().len(), 1);

        let mut reloaded = SessionLog::load(&path);
        assert_eq!(reloaded.entries().len(), 1);
        let e = &reloaded.entries()[0];
        assert_eq!(e.id, "s1");
        assert_eq!(e.first_prompt, "fix the bug");
        assert_eq!(e.last_used_ms, 200);

        assert!(reloaded.remove("s1"));
        assert!(!reloaded.remove("s1"));
        let reloaded = SessionLog::load(&path);
        assert!(reloaded.entries().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_loads_empty() {
        let dir =
            std::env::temp_dir().join(format!("snail-sessions-{}-corrupt", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.toml");
        std::fs::write(&path, "this is not valid toml {{{").unwrap();
        let log = SessionLog::load(&path);
        assert!(log.entries().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_filters_by_workspace_newest_first() {
        let mut log = SessionLog::disabled();
        log.record("a", Path::new("/ws/one"), 1);
        log.record("b", Path::new("/ws/two"), 2);
        log.record("c", Path::new("/ws/one"), 3);
        let recent = log.recent(Path::new("/ws/one"), 10);
        let ids: Vec<&str> = recent.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["c", "a"]);
    }

    #[test]
    fn resumable_skips_blank_and_current_sessions() {
        let mut log = SessionLog::disabled();
        // `record` alone leaves an entry with no prompt: not resumable.
        log.record("blank", Path::new("/ws"), 1);
        log.touch("older", Path::new("/ws"), "first", 2);
        // The open session: resumable in principle, but resuming it is a
        // no-op, so it must not show up in its own /resume list.
        log.record("current", Path::new("/ws"), 3);
        log.touch("current", Path::new("/ws"), "hello", 4);
        // A whitespace-only prompt is not history either.
        log.record("spaces", Path::new("/ws"), 5);
        log.touch("spaces", Path::new("/ws"), "   ", 6);
        log.touch("newer", Path::new("/ws"), "second", 7);

        let ids: Vec<&str> = log
            .resumable(Path::new("/ws"), Some("current"), 10)
            .iter()
            .map(|e| e.id.as_str())
            .collect();
        // Newest-first, blanks and the current session excluded.
        assert_eq!(ids, ["newer", "older"]);
        // With no current session, the blanks are still the only exclusion
        // (newest-first: newer=7, current=4, older=2).
        let ids: Vec<&str> = log
            .resumable(Path::new("/ws"), None, 10)
            .iter()
            .map(|e| e.id.as_str())
            .collect();
        assert_eq!(ids, ["newer", "current", "older"]);
        // The raw view still lists every recorded entry (the log is the
        // source of truth; `/forget all` can clear it wholesale).
        assert_eq!(log.recent(Path::new("/ws"), 10).len(), 5);
    }

    #[test]
    fn remove_workspace_drops_only_that_workspace() {
        let mut log = SessionLog::disabled();
        log.record("a", Path::new("/ws/one"), 1);
        log.record("b", Path::new("/ws/two"), 2);
        log.record("c", Path::new("/ws/one"), 3);

        let mut removed = log.remove_workspace(Path::new("/ws/one"));
        removed.sort();
        assert_eq!(removed, ["a", "c"]);
        // The other workspace's entry survives.
        assert_eq!(log.entries().len(), 1);
        assert_eq!(log.entries()[0].id, "b");

        // Removing an unknown workspace is a no-op.
        assert!(log.remove_workspace(Path::new("/ws/three")).is_empty());
    }
}
