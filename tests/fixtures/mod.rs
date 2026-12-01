//! Shared test fixtures.
//!
//! `mod fixtures;` in an integration test pulls in the fake ACP agent and
//! the client-side helper utilities.

pub mod fake_server;

pub use fake_server::{Behavior, spawn_fake};
