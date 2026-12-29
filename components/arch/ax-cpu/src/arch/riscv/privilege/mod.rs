//! Execution-privilege selection for the RISC-V backend.
//!
//! Shared trap, boot, interrupt and translation code reaches control state
//! only through this module. XLEN is an independent axis: each privilege
//! implementation consumes the width-specific layouts and assembly macros
//! instead of selecting a target architecture.

pub(crate) mod supervisor;

pub(crate) use current::*;
pub(crate) use supervisor as current;
