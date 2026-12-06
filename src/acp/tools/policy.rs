//! The shared tool sandbox policy.
//!
//! Plan mode turns the client-side tools into a read-only sandbox: file
//! reads (and web fetches, which the agent does server-side) stay available,
//! while anything that can write to disk — `fs/write_text_file` and the
//! `terminal/*` family — is rejected with a clear error the agent can see.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Shared, cloneable sandbox policy (cheap to clone: one refcount).
#[derive(Clone, Default)]
pub struct ToolPolicy {
    plan_mode: Arc<AtomicBool>,
}

impl ToolPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Turns plan mode on or off (cheap; safe from any task).
    pub fn set_plan_mode(&self, on: bool) {
        self.plan_mode.store(on, Ordering::Relaxed);
    }

    /// Whether plan mode (the read-only sandbox) is active.
    pub fn plan_mode(&self) -> bool {
        self.plan_mode.load(Ordering::Relaxed)
    }

    /// Rejects `what` (a human-readable tool description) when plan mode is
    /// on; otherwise allows it.
    pub fn check(&self, what: &str) -> Result<(), String> {
        if self.plan_mode() {
            Err(format!("plan mode is on: {what} is disabled"))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_mode_defaults_off_and_toggles() {
        let policy = ToolPolicy::new();
        assert!(!policy.plan_mode());
        policy.set_plan_mode(true);
        assert!(policy.plan_mode());
        policy.set_plan_mode(false);
        assert!(!policy.plan_mode());
    }

    #[test]
    fn check_rejects_writes_only_in_plan_mode() {
        let policy = ToolPolicy::new();
        assert!(policy.check("file writes").is_ok());
        policy.set_plan_mode(true);
        let err = policy.check("file writes").unwrap_err();
        assert!(err.contains("plan mode"), "unexpected error: {err}");
        assert!(err.contains("file writes"), "unexpected error: {err}");
    }

    #[test]
    fn clones_share_the_same_flag() {
        let policy = ToolPolicy::new();
        let clone = policy.clone();
        policy.set_plan_mode(true);
        assert!(clone.plan_mode());
    }
}
