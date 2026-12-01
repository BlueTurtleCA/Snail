//! Snapshot of the fs/terminal agent→client tools.
//!
//! - [`fs`]: `fs/read_text_file` and `fs/write_text_file`, workspace-confined.
//! - [`terminal`]: `terminal/create`, `terminal/output`, `terminal/wait_for_exit`,
//!   `terminal/kill`, `terminal/release`.
//!
//! Both are wired into the ACP dispatcher by the caller (see `src/main.rs`)
//! via [`fs::handlers`] and [`terminal::handlers`].

pub mod fs;
pub mod terminal;

mod registry;

pub use registry::{SessionTable, normalize_absolute};
