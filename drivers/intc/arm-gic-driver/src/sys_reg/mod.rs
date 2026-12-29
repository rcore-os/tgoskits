// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// GICv3 System Register definitions

#[macro_use]
mod macros;

// ICC (Interrupt Controller CPU interface) registers
/// CPU-interface (ICC) system registers and their read/write accessors.
#[macro_use]
pub mod icc;

// ICH (Interrupt Controller Hypervisor) registers
/// Hypervisor-interface (ICH) system registers and their read/write accessors.
#[macro_use]
pub mod ich;

// Re-export all ICC registers
pub use icc::*;
// Re-export all ICH registers
pub use ich::*;
