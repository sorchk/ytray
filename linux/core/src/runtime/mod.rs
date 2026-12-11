//! Browser runtime discovery and management.
//!
//! The `discovery` module locates the browser executables that are installed
//! on the host and turns them into [`discovery::BrowserRuntime`] values the
//! rest of the core crate (and the Tauri shell) can work with.

pub mod discovery;
pub mod installer;
pub mod mirror;
