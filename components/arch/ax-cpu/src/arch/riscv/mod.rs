//! Shared RISC-V backend with independent privilege and XLEN selection.
//!
//! Common trap, context, boot, barrier, cache, timer, paging and translation
//! flow lives here. XLEN controls only layouts, assembly word operations and
//! page-table encodings; the execution privilege lives under `privilege` and
//! owns its CSRs, trap-return form and assembly control macros.

#[macro_use]
pub(crate) mod privilege;

#[macro_use]
mod macros;

pub(crate) mod asm;
pub(crate) mod barrier;
pub(crate) mod boot;
pub(crate) mod cache;
pub(crate) mod capability;
pub(crate) mod context;
pub(crate) mod entry;
pub(crate) mod interrupt;
pub(crate) mod local_state;
pub(crate) mod mmu;
pub(crate) mod paging;
pub(crate) mod registers;
pub(crate) mod timer;
pub(crate) mod trap;
#[cfg(feature = "uspace")]
pub mod uspace;

#[cfg(all(target_pointer_width = "32", feature = "virtualization"))]
compile_error!("riscv32 ax-cpu backend does not implement the hypervisor extension");

#[cfg(target_pointer_width = "64")]
pub(crate) mod riscv64;

#[cfg(all(target_pointer_width = "64", feature = "virtualization"))]
pub(crate) use riscv64::virtualization;

// Preserve the native local-invalidation cost threshold.
pub(crate) const TLB_RANGE_PAGE_LIMIT: usize = 64;

// Legacy RISC-V fixups use a section base; the other formats use each field.
#[cfg(feature = "exception-table")]
pub(crate) const EX_TABLE_RELATIVE_TO_START: bool = true;
