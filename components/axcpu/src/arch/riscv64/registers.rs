// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Architecture register images.

pub use riscv::register::sstatus::{self, FS, Sstatus};

#[cfg(kernel_tls)]
pub use super::asm::{read_thread_pointer, write_thread_pointer};
pub use super::{
    super::riscv_registers::*,
    context::FpState,
    local_state::{CpuEntryState, TaskEntryState},
};

/// Reads supervisor scratch without interpreting its software-owned contents.
#[inline]
pub fn read_sscratch() -> usize {
    let value;
    // SAFETY: privileged code may read this CSR; no pointer is followed.
    unsafe { core::arch::asm!("csrr {}, sscratch", out(reg) value, options(nostack)) };
    value
}

/// Installs supervisor scratch.
///
/// # Safety
/// The caller must exclude supervisor trap entry until the new scratch value
/// agrees with the installed entry convention. Any referenced memory must
/// remain alive for the complete interval in which the register is installed.
#[inline]
pub unsafe fn write_sscratch(value: usize) {
    // SAFETY: the caller excludes entry and owns the new scratch binding.
    unsafe { core::arch::asm!("csrw sscratch, {}", in(reg) value, options(nostack)) };
}
