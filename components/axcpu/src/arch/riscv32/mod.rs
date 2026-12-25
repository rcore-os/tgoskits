//! RV32 machine-mode CPU operations.

pub(crate) mod asm;
pub(crate) mod barrier;
pub(crate) mod boot;
pub(crate) mod cache;
pub(crate) mod context;
pub(crate) mod interrupt;
pub(crate) mod paging;
pub(crate) mod registers;
pub(crate) mod timer;
pub(crate) mod trap;

pub(crate) const TLB_RANGE_PAGE_LIMIT: usize = 64;
