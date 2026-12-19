//! Ownership of the host archive after the primary boot handoff.

use core::num::NonZeroUsize;

use ax_sync::RawSpinLock;

use crate::PhysicalRange;

static ARCHIVE: RawSpinLock<Option<someboot::Initramfs>> = RawSpinLock::new(None);
static RECLAIMED: RawSpinLock<Option<Reclaimed>> = RawSpinLock::new(None);

#[derive(Clone, Copy)]
struct Reclaimed {
    range: PhysicalRange,
    managed: NonZeroUsize,
}

/// # Safety
/// The bound primary CPU calls once before enabling interrupts or starting any secondary.
pub(crate) unsafe fn initialize() {
    // SAFETY: the primary boot entry is the only holder and runs with IRQs masked.
    let mut slot = unsafe { ARCHIVE.lock_raw() };
    // SAFETY: the boot entry guarantees exclusive access to the archive handoff.
    *slot = unsafe { someboot::take_boot_initramfs() };
}

/// Returns the physical range of the retained host initramfs archive, if one
/// was supplied at boot and has not yet been transferred.
pub fn initramfs_range() -> Option<someboot::InitramfsRange> {
    ARCHIVE
        .lock_irqsave()
        .as_ref()
        .map(someboot::Initramfs::range)
}

/// Transfers unique ownership of the retained host initramfs archive.
///
/// Returns `None` if no archive was supplied or ownership was already taken.
pub fn take_initramfs_range() -> Option<Initramfs> {
    ARCHIVE.lock_irqsave().take().map(Initramfs)
}

/// Returns the physical range of initramfs pages already transferred to the
/// general allocator, if the transfer has been confirmed.
pub fn reclaimed_initramfs() -> Option<PhysicalRange> {
    RECLAIMED
        .lock_irqsave()
        .as_ref()
        .map(|receipt| receipt.range)
}

#[derive(Debug)]
/// Unique owner of the boot-provided host initramfs archive bytes.
pub struct Initramfs(someboot::Initramfs);

impl Initramfs {
    /// Borrows the immutable archive bytes through the direct physical map.
    pub fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    /// Consumes the archive owner and returns the page-aligned range that can
    /// be transferred to the general allocator.
    ///
    /// Returns `None` when the archive is not reclaimable or contains no
    /// complete reclaimable pages.
    pub fn finish(self) -> Option<InitramfsReclaim> {
        InitramfsReclaim::from_pages(self.0.finish()?)
    }
}

/// One-shot confirmation of a transfer into the general allocator.
#[derive(Debug)]
pub struct InitramfsReclaim(someboot::InitramfsPages);

impl InitramfsReclaim {
    fn from_pages(mut pages: someboot::InitramfsPages) -> Option<Self> {
        if let Some(allocation) = pages.inherited_allocation {
            match super::boot_resources::archive_tail(allocation) {
                Ok(Some(tail)) => pages.range = tail,
                Ok(None) => {
                    // SAFETY: finish consumed the sole owner and there is no
                    // allocator transfer to wait for. All pages stay in the pool.
                    unsafe { super::boot_resources::retire_archive(allocation) };
                    log::info!("host initramfs returned to resource arena");
                    return None;
                }
                Err(error) => {
                    log::warn!("host initramfs retained: {error}");
                    return None;
                }
            }
        }
        Some(Self(pages))
    }

    /// Returns the page-aligned physical range eligible for allocator reuse.
    pub fn range(&self) -> PhysicalRange {
        self.0.range
    }

    /// Commits the transfer, including the allocator's metadata and padding.
    ///
    /// # Safety
    /// The caller must have transferred this entire range to the allocator
    /// and pass the managed byte count returned by that insertion.
    pub unsafe fn complete(self, managed: NonZeroUsize) {
        if let Some(allocation) = self.0.inherited_allocation {
            // SAFETY: the one-shot token pins the original slot until the
            // caller has transferred all pages outside retained capacity.
            unsafe { super::boot_resources::retire_archive(allocation) };
        }
        let receipt = Reclaimed {
            range: self.0.range,
            managed,
        };
        *RECLAIMED.lock_irqsave() = Some(receipt);
        log::info!(
            "host initramfs reclaimed {} of {} complete archive bytes",
            receipt.managed,
            receipt.range.len
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_archive_reclaim_is_never_reported_as_transferred() {
        let range = PhysicalRange::new(0x2000, 0x1000);
        {
            let reclaim = InitramfsReclaim::from_pages(someboot::InitramfsPages {
                range,
                inherited_allocation: None,
            })
            .expect("complete archive pages are eligible for transfer");
            assert_eq!(reclaim.range(), range);
            assert_eq!(reclaimed_initramfs(), None);
        }
        assert_eq!(reclaimed_initramfs(), None);
    }
}
