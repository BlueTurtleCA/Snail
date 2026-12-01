//! The tool timeline: newest-first list of tool calls with per-call status
//! and, for terminal calls, a pinned output pane.

use std::collections::VecDeque;

/// The status of a tool call as reported by the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    InProgress,
    Completed,
    Failed,
    Cancelled,
    /// Anything else the agent reported (kept for display).
    Other(String),
}

impl ToolStatus {
    /// Maps the agent's raw status string to a typed status.
    pub fn from_raw(raw: &str) -> Self {
        match raw.to_lowercase().as_str() {
            "in_progress" | "pending" | "started" => ToolStatus::InProgress,
            "completed" | "complete" | "success" | "done" => ToolStatus::Completed,
            "failed" | "error" | "failure" => ToolStatus::Failed,
            "cancelled" | "canceled" => ToolStatus::Cancelled,
            other => ToolStatus::Other(other.to_string()),
        }
    }

    /// A single-character status marker.
    pub fn marker(&self) -> &'static str {
        match self {
            ToolStatus::InProgress => "~ ",
            ToolStatus::Completed => "+ ",
            ToolStatus::Failed => "x ",
            ToolStatus::Cancelled => "- ",
            ToolStatus::Other(_) => ". ",
        }
    }
}

/// One tool call (or two if it was updated).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolEntry {
    /// The agent's tool-call id.
    pub id: String,
    /// Agent-provided name (e.g. `run_command`).
    pub name: String,
    /// Human-readable title (usually the command line).
    pub title: String,
    pub status: ToolStatus,
    /// Embedded terminal id (when the call embeds a terminal).
    pub terminal_id: Option<String>,
}

impl ToolEntry {
    /// The one-line summary shown in the timeline.
    pub fn summary(&self) -> String {
        let label = if self.title.is_empty() {
            self.name.clone()
        } else {
            self.title.clone()
        };
        format!("{}{}", self.status.marker(), label)
    }
}

/// The bounded list of recent tool calls (oldest first).
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    entries: VecDeque<ToolEntry>,
    limit: usize,
}

impl Timeline {
    /// Create an empty timeline keeping at most `limit` entries (newest stay
    /// at the back; the oldest are dropped).
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    /// Add or replace a tool call. Replacing means the call was already
    /// known (e.g. a second notification for the same id).
    pub fn upsert_call(
        &mut self,
        id: &str,
        name: &str,
        title: &str,
        status: &str,
        terminal_id: Option<String>,
    ) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            if !name.is_empty() {
                entry.name = name.to_string();
            }
            if !title.is_empty() {
                entry.title = title.to_string();
            }
            entry.status = ToolStatus::from_raw(status);
            if terminal_id.is_some() {
                entry.terminal_id = terminal_id;
            }
            return;
        }
        self.entries.push_back(ToolEntry {
            id: id.to_string(),
            name: name.to_string(),
            title: title.to_string(),
            status: ToolStatus::from_raw(status),
            terminal_id,
        });
        self.trim();
    }

    /// Apply a `tool_call_update` notification.
    pub fn apply_update(&mut self, id: &str, title: Option<&str>, status: &str) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            if let Some(title) = title {
                if !title.is_empty() {
                    entry.title = title.to_string();
                }
            }
            entry.status = ToolStatus::from_raw(status);
            return;
        }
        // Unknown id: create a minimal entry so the update is not lost.
        self.entries.push_back(ToolEntry {
            id: id.to_string(),
            name: String::new(),
            title: title.unwrap_or("").to_string(),
            status: ToolStatus::from_raw(status),
            terminal_id: None,
        });
        self.trim();
    }

    /// The newest entry, if any.
    pub fn newest(&self) -> Option<&ToolEntry> {
        self.entries.back()
    }

    /// The newest entry carrying a terminal id (for the pinned output pane).
    pub fn pinned_terminal(&self) -> Option<&ToolEntry> {
        self.entries.iter().rev().find(|e| e.terminal_id.is_some())
    }

    /// All entries in display order (oldest first).
    pub fn entries(&self) -> impl Iterator<Item = &ToolEntry> {
        self.entries.iter()
    }

    /// The number of tracked entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The configured limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Whether the timeline is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn trim(&mut self) {
        while self.entries.len() > self.limit {
            self.entries.pop_front();
        }
    }
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new(20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_creates_and_updates_in_place() {
        let mut tl = Timeline::new(5);
        tl.upsert_call(
            "c1",
            "run_command",
            "ls -la",
            "in_progress",
            Some("term-1".into()),
        );
        assert_eq!(tl.len(), 1);
        tl.upsert_call("c1", "", "", "completed", None);
        assert_eq!(tl.len(), 1);
        let entry = tl.newest().unwrap();
        assert_eq!(entry.status, ToolStatus::Completed);
        assert_eq!(entry.terminal_id.as_deref(), Some("term-1"));
    }

    #[test]
    fn updates_unknown_id_create_an_entry() {
        let mut tl = Timeline::new(5);
        tl.apply_update("c9", Some("done"), "completed");
        assert_eq!(tl.len(), 1);
        assert_eq!(tl.newest().unwrap().status, ToolStatus::Completed);
    }

    #[test]
    fn limit_drops_the_oldest_entries() {
        let mut tl = Timeline::new(3);
        for i in 0..6 {
            tl.upsert_call(&format!("c{i}"), "run_command", "cmd", "in_progress", None);
        }
        assert_eq!(tl.len(), 3);
        let ids: Vec<&str> = tl.entries().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["c3", "c4", "c5"]);
    }

    #[test]
    fn pinned_terminal_prefers_the_newest_terminal_call() {
        let mut tl = Timeline::new(5);
        tl.upsert_call("c1", "terminal_output", "no term", "in_progress", None);
        tl.upsert_call(
            "c2",
            "terminal_create",
            "embed",
            "in_progress",
            Some("term-7".into()),
        );
        assert_eq!(tl.pinned_terminal().unwrap().id, "c2");
    }

    #[test]
    fn status_mapping() {
        assert_eq!(ToolStatus::from_raw("in_progress"), ToolStatus::InProgress);
        assert_eq!(ToolStatus::from_raw("completed"), ToolStatus::Completed);
        assert_eq!(ToolStatus::from_raw("failed"), ToolStatus::Failed);
        assert_eq!(ToolStatus::from_raw("cancelled"), ToolStatus::Cancelled);
        assert!(matches!(
            ToolStatus::from_raw("weird"),
            ToolStatus::Other(_)
        ));
    }
}
