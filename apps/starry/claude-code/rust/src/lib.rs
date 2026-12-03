//! Claude Code harness library for StarryOS and Linux hosts.
//!
//! The binary crate wires these modules into the `run` (non-interactive) and
//! `tui` (interactive) entry points; the integration tests exercise the same
//! public API on both Linux and StarryOS guests.

pub mod agent;
pub mod api;
pub mod history;
pub mod tools;
pub mod tui;
