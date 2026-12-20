//! Ownership of the host archive after the primary boot handoff.

use core::num::NonZeroUsize;

use ax_sync::RawSpinLock;

use crate::PhysicalRange;

static ARCHIVE: RawSpinLock<Option<someboot::Initramfs>> = RawSpinLock::new(None);
static TERMINAL: RawSpinLock<Option<TerminalDisposition>> = RawSpinLock::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reclaimed {
    range: PhysicalRange,
    managed: NonZeroUsize,
}

/// Terminal outcome of the one-shot archive page transfer.
///
/// The pending state exists only as the unique [`InitramfsReclaim`] credential.
/// After the boot attempt finishes, this records either allocator acceptance as
/// `Transferred`, or a non-transferred terminal state as `Retained`. A retained
/// archive is never retried in this boot stage and its inherited resource-pool
/// record is not a retry credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalDisposition {
    Transferred(Reclaimed),
    Retained(PhysicalRange),
}

fn record_terminal(disposition: TerminalDisposition) {
    *TERMINAL.lock_irqsave() = Some(disposition);
}

/// # Safety
/// The bound primary CPU calls once before enabling interrupts or starting any secondary.
pub(crate) unsafe fn initialize() {
    // SAFETY: the primary boot entry is the only holder and runs with IRQs masked.
    let mut slot = unsafe { ARCHIVE.lock_raw() };
    // SAFETY: the boot entry guarantees exclusive access to the archive handoff.
    *slot = unsafe { someboot::take_boot_initramfs() };
}

pub fn initramfs_range() -> Option<someboot::InitramfsRange> {
    ARCHIVE
        .lock_irqsave()
        .as_ref()
        .map(someboot::Initramfs::range)
}

pub fn take_initramfs_range() -> Option<Initramfs> {
    ARCHIVE.lock_irqsave().take().map(Initramfs)
}

pub fn reclaimed_initramfs() -> Option<PhysicalRange> {
    let disposition = *TERMINAL.lock_irqsave();
    match disposition {
        Some(TerminalDisposition::Transferred(receipt)) => Some(receipt.range),
        _ => None,
    }
}

#[derive(Debug)]
pub struct Initramfs(someboot::Initramfs);

impl Initramfs {
    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    pub fn finish(self) -> Option<InitramfsReclaim> {
        InitramfsReclaim::from_pages(self.0.finish()?)
    }
}

/// Pending, one-shot ownership of complete archive pages.
///
/// This value is the unique pending transfer credential. The boot stage tries
/// the transfer once: [`Self::complete`] consumes it after the allocator
/// accepts the range, while [`Self::retain`] or dropping it records a terminal
/// retained state without retiring any inherited resource-pool allocation.
#[must_use = "call complete() after allocator acceptance or retain() to record terminal retention"]
#[derive(Debug)]
pub struct InitramfsReclaim {
    pages: someboot::InitramfsPages,
    pending: bool,
}

impl InitramfsReclaim {
    fn from_pages(mut pages: someboot::InitramfsPages) -> Option<Self> {
        if let Some(allocation) = pages.inherited_allocation {
            match super::boot_resources::archive_tail(allocation) {
                Ok(Some(tail)) => pages.range = tail,
                Ok(None) => {
                    // SAFETY: finish consumed the sole owner and there is no
                    // allocator transfer to wait for. All pages stay in the pool.
                    let result = unsafe { super::boot_resources::retire_archive(allocation) };
                    if let Err(error) = result {
                        log::warn!(
                            "host initramfs retained: failed to retire inherited allocation: \
                             {error}"
                        );
                    } else {
                        log::info!("host initramfs returned to resource arena");
                    }
                    record_terminal(TerminalDisposition::Retained(allocation));
                    return None;
                }
                Err(error) => {
                    log::warn!("host initramfs retained: {error}");
                    record_terminal(TerminalDisposition::Retained(pages.range));
                    return None;
                }
            }
        }
        Some(Self {
            pages,
            pending: true,
        })
    }

    pub fn range(&self) -> PhysicalRange {
        self.pages.range
    }

    fn retained_range(&self) -> PhysicalRange {
        self.pages.inherited_allocation.unwrap_or(self.pages.range)
    }

    /// Consumes the pending credential and commits the accepted transfer.
    ///
    /// This retires the inherited resource-pool allocation only after the
    /// caller has obtained an allocator acceptance receipt for every offered
    /// page. Success is recorded as the terminal transferred state with the
    /// accepted range and managed byte count. The transfer is one-shot.
    ///
    /// # Safety
    /// The caller must have transferred this entire range to the allocator
    /// and pass the managed byte count returned by that insertion.
    pub unsafe fn complete(mut self, managed: NonZeroUsize) {
        self.pending = false;
        let range = self.pages.range;
        if let Some(allocation) = self.pages.inherited_allocation {
            // SAFETY: the one-shot token pins the original slot until the
            // caller has transferred all pages outside retained capacity.
            if let Err(error) = unsafe { super::boot_resources::retire_archive(allocation) } {
                log::warn!(
                    "host initramfs transferred but failed to retire inherited allocation: {error}"
                );
            }
        }
        let receipt = Reclaimed { range, managed };
        record_terminal(TerminalDisposition::Transferred(receipt));
        log::info!(
            "host initramfs reclaimed {} of {} complete archive bytes",
            receipt.managed,
            receipt.range.len
        );
    }

    /// Consumes the pending credential after the allocator declined the range.
    ///
    /// Any inherited resource-pool allocation stays live and is not retired;
    /// its record is kept for ownership traceability and to prevent reuse. The
    /// boot stage does not retry the transfer, so that live record is not a
    /// retry credential. The terminal state is recorded distinctly from a
    /// committed transfer and the public receipt remains `None`.
    pub fn retain(mut self) {
        self.pending = false;
        record_terminal(TerminalDisposition::Retained(self.retained_range()));
    }
}

impl Drop for InitramfsReclaim {
    fn drop(&mut self) {
        if self.pending {
            self.pending = false;
            record_terminal(TerminalDisposition::Retained(self.retained_range()));
            log::warn!(
                "host initramfs reclaim abandoned without commit; complete pages remain retained"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn isolated() -> MutexGuard<'static, ()> {
        let guard = TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *TERMINAL.lock_irqsave() = None;
        guard
    }

    fn terminal_state() -> Option<TerminalDisposition> {
        *TERMINAL.lock_irqsave()
    }

    #[test]
    fn abandoned_archive_reclaim_records_retention_without_receipt() {
        let _guard = isolated();
        let range = PhysicalRange::new(0x2000, 0x1000);
        {
            let reclaim = InitramfsReclaim::from_pages(someboot::InitramfsPages {
                range,
                inherited_allocation: None,
            })
            .expect("complete archive pages are eligible for transfer");
            assert_eq!(reclaim.range(), range);
            assert_eq!(reclaimed_initramfs(), None);
            assert_eq!(terminal_state(), None);
        }
        assert_eq!(reclaimed_initramfs(), None);
        assert_eq!(terminal_state(), Some(TerminalDisposition::Retained(range)));
    }

    #[test]
    fn retained_archive_reclaim_consumes_token_without_receipt() {
        let _guard = isolated();
        let allocation = PhysicalRange::new(0x4000, 0x2000);
        let reclaim = InitramfsReclaim::from_pages(someboot::InitramfsPages {
            range: allocation,
            inherited_allocation: Some(allocation),
        })
        .expect("inherited complete pages are eligible for transfer");
        assert_eq!(reclaim.range(), allocation);
        assert_eq!(terminal_state(), None);
        reclaim.retain();
        assert_eq!(reclaimed_initramfs(), None);
        assert_eq!(
            terminal_state(),
            Some(TerminalDisposition::Retained(allocation))
        );
    }

    #[test]
    fn completed_archive_reclaim_records_transferred_receipt() {
        let _guard = isolated();
        let range = PhysicalRange::new(0x8000, 0x3000);
        let reclaim = InitramfsReclaim::from_pages(someboot::InitramfsPages {
            range,
            inherited_allocation: None,
        })
        .expect("complete archive pages are eligible for transfer");
        assert_eq!(terminal_state(), None);
        let managed = NonZeroUsize::new(0x2000).expect("nonzero managed size");
        // SAFETY: the test commits that the allocator accepted this exact range.
        unsafe { reclaim.complete(managed) };
        assert_eq!(reclaimed_initramfs(), Some(range));
        assert_eq!(
            terminal_state(),
            Some(TerminalDisposition::Transferred(Reclaimed {
                range,
                managed
            }))
        );
    }
}
