//! Single assignment of the wall-clock offset relative to the platform timer.

#[cfg(target_has_atomic = "64")]
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_has_atomic = "64")]
static EPOCH_OFFSET_NANOS: AtomicU64 = AtomicU64::new(u64::MAX);
#[cfg(not(target_has_atomic = "64"))]
static EPOCH_OFFSET_NANOS: ax_lazyinit::LazyInit<u64> = ax_lazyinit::LazyInit::new();

/// Publishes the first wall-clock offset relative to the monotonic platform clock.
pub fn try_init_epoch_offset(epoch_time_nanos: u64) -> bool {
    let boot_offset = epoch_time_nanos.saturating_sub(ax_plat::time::monotonic_time_nanos());
    #[cfg(target_has_atomic = "64")]
    {
        EPOCH_OFFSET_NANOS
            .compare_exchange(u64::MAX, boot_offset, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    #[cfg(not(target_has_atomic = "64"))]
    {
        // The offset is immutable once published. Only initializers can wait
        // on one another, so exclude local IRQ re-entry during publication.
        let _irq = ax_sync::IrqSaveGuard::new();
        if boot_offset == u64::MAX {
            return !EPOCH_OFFSET_NANOS.is_inited();
        }
        EPOCH_OFFSET_NANOS.call_once(|| boot_offset).is_some()
    }
}

#[cfg(any(not(target_arch = "riscv32"), feature = "esp-idf"))]
pub(crate) fn offset() -> u64 {
    #[cfg(not(target_has_atomic = "64"))]
    return EPOCH_OFFSET_NANOS.get().copied().unwrap_or(0);
    #[cfg(target_has_atomic = "64")]
    match EPOCH_OFFSET_NANOS.load(Ordering::Acquire) {
        u64::MAX => 0,
        offset => offset,
    }
}
