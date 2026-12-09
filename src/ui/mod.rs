//! The interactive terminal UI (Plan 04).
//!
//! The modules are deliberately split so the state machines are pure and
//! unit-testable:
//! - [`viewport`]: the scrollable message list (pure).
//! - [`header`]: the header line (pure rendering).
//! - [`git`]: the status-bar repository summary (collector + formatting).
//! - [`input`]: the multiline input buffer (pure).
//! - [`markdown`]: assistant Markdown -> styled span rows (pure).
//! - [`timeline`]: the tool-call timeline (pure).
//! - [`app`]: the state machine tying it all together (pure).
//! - [`render`]: ratatui widgets (rendering only).
//! - [`tui`]: the crossterm event loop driving the app (I/O).
//! - [`notify`]: the turn-end notification emitter (bell / OSC / toast).
//! - [`animation`]: the startup animation (pure math + draw; the orchestrator
//!   in `main` runs it concurrently with the spawn/initialize work).

pub mod animation;
pub mod app;
pub mod git;
pub(crate) mod guard;
pub mod header;
pub mod input;
pub mod markdown;
pub mod notify;
pub mod paste;
pub mod render;
pub mod timeline;
pub mod tui;
pub mod viewport;

pub use app::{App, SlashAction, SlashCommand};
pub use input::InputArea;
pub use timeline::{Timeline, ToolEntry, ToolStatus};
pub use viewport::{Line, Viewport};
