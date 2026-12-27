//! Process, thread, and group-exit signal operations re-exported at one
//! stable module boundary.

mod group_exit;
mod process;
mod thread;

/// Tracks one coordinated process-group exit operation.
pub use group_exit::GroupExit;
pub use process::*;
pub use thread::*;
