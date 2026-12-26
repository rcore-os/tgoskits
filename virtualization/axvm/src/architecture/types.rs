//! Owned architecture-neutral device exit records.

pub(crate) use axvm_execution::{MmioReadExit, MmioWriteExit};

#[derive(Clone, Copy, Debug)]
pub(crate) struct HypercallExit {
    pub(crate) nr: u64,
    pub(crate) args: [u64; 6],
}
