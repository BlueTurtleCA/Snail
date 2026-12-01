//! Session → workspace root table shared by the fs and terminal handlers.
//!
//! `AcpClient::new_session` (and `load_session` when a cwd is provided)
//! records the absolute path of the workspace root per session. The fs/terminal
//! handlers resolve agent-supplied paths against that root, which is what makes
//! the workspace boundary enforceable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Shared, cloneable table of `sessionId -> workspace root`.
///
/// The table is cheap to clone (the inner map is reference counted); each
/// handler closure holds its own clone.
#[derive(Clone)]
pub struct SessionTable {
    inner: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl Default for SessionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionTable {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Records (or replaces) the workspace root for a session.
    ///
    /// The root is absolutized (resolved against the process current directory)
    /// and lexically normalized so prefix comparisons are reliable.
    pub fn insert(&self, session_id: &str, root: impl AsRef<Path>) {
        let root = normalize_absolute(root.as_ref());
        let mut guard = self.inner.lock().expect("session table lock");
        guard.insert(session_id.to_string(), root);
    }

    /// The workspace root for a session, or `None` if the session was never
    /// registered (the agent never called `session/new` with this id).
    pub fn get(&self, session_id: &str) -> Option<PathBuf> {
        let guard = self.inner.lock().expect("session table lock");
        guard.get(session_id).cloned()
    }

    /// Removes a session (best-effort cleanup; `terminal/release` does not
    /// remove terminal entries this way, but tests and future plan code may).
    #[allow(dead_code)]
    pub fn remove(&self, session_id: &str) {
        let mut guard = self.inner.lock().expect("session table lock");
        guard.remove(session_id);
    }
}

/// Resolves `path` to an absolute, lexically normalized path.
///
/// Uses [`std::path::absolute`] for the resolution and `Components` for
/// lexical normalization (`.` dropped, `..` popped, keeping a trailing root).
pub fn normalize_absolute(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_lexical(&abs)
}

/// Lexically normalizes an absolute path: drops `.` components and pops
/// `..` components. Anything above the root is re-rooted (the caller's
/// confinement check is responsible for rejecting those).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    // `pop` on an empty/root-only path is a no-op and leaves the root behind.
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_is_lexical_normalized() {
        let p = normalize_absolute(Path::new("."));
        assert!(p.is_absolute());

        let p = normalize_absolute(Path::new("./a/b/../c"));
        assert!(p.ends_with("c"), "normalized path ends with c: {p:?}");
        assert!(
            p.as_os_str().to_string_lossy().contains("a"),
            "keeps the a directory: {p:?}"
        );
    }

    #[test]
    fn lexical_normalization_pops_dot_dot() {
        // On all platforms a normalized path never contains `..`.
        let p = normalize_lexical(Path::new("/a/b/../c/../d"));
        assert_eq!(p, PathBuf::from("/a/d"));

        let p = normalize_lexical(Path::new("/a/b/./c"));
        assert_eq!(p, PathBuf::from("/a/b/c"));
    }

    #[test]
    fn insert_and_get_roundtrip() {
        let table = SessionTable::new();
        table.insert("sess-1", Path::new("."));
        let root = table.get("sess-1").expect("session present");
        assert!(root.is_absolute());
        assert!(table.get("nope").is_none());
    }
}
