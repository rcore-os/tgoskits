//! Processor capabilities supplied by the architecture backend.

pub mod barrier;
pub mod context;
pub mod interrupt;
pub mod local;
pub mod paging;
pub mod trap;

pub use context::KernelTlsBase;
