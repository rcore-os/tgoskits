//! Private non-sleeping synchronization used by scheduler internals.

mod irq;
mod irq_ticket;
mod preempt;
mod raw;

use core::sync::atomic::{Ordering, compiler_fence, fence};

pub(crate) use irq::*;
pub(crate) use irq_ticket::*;
pub(crate) use preempt::*;
pub(crate) use raw::*;

/// Provides Linux `smp_mb__after_spinlock()` ordering after a scheduler lock.
///
/// TSO architectures obtain the required RCsc ordering from the atomic lock
/// acquisition itself. Weakly ordered architectures need an explicit full
/// barrier after acquire when another scheduler CPU can observe the switch.
/// A fixed AArch64 uniprocessor topology needs only compiler ordering, as in
/// Linux arm64 UP. RISC-V retains its existing hardware barrier on every
/// topology.
#[inline(always)]
pub(crate) fn smp_mb_after_spinlock(has_multiple_cpus: bool) {
    if cfg!(any(target_arch = "riscv32", target_arch = "riscv64"))
        || (cfg!(target_arch = "aarch64") && has_multiple_cpus)
    {
        fence(Ordering::SeqCst);
    } else {
        compiler_fence(Ordering::SeqCst);
    }
}
