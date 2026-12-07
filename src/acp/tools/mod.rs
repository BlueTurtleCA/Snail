//! Snapshot of the fs/terminal agent→client tools.
//!
//! - [`fs`]: `fs/read_text_file` and `fs/write_text_file`; reads are
//!   workspace-confined, writes are not.
//! - [`terminal`]: `terminal/create`, `terminal/output`, `terminal/wait_for_exit`,
//!   `terminal/kill`, `terminal/release`.
//! - [`ToolPolicy`]: the shared sandbox flag (plan mode) the handlers consult.
//!
//! Both are wired into the ACP dispatcher by the caller (see `src/main.rs`)
//! via [`fs::handlers`] and [`terminal::handlers`].

pub mod fs;
pub mod policy;
pub mod terminal;

mod registry;

pub use policy::ToolPolicy;
pub use registry::{SessionTable, normalize_absolute};
