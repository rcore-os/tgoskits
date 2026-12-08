//! Ownership of the host archive after the primary boot handoff.

use ax_sync::RawSpinLock;

use crate::PhysicalRange;

static ARCHIVE: RawSpinLock<Option<someboot::Initramfs>> = RawSpinLock::new(None);
static RECLAIMED: RawSpinLock<Option<PhysicalRange>> = RawSpinLock::new(None);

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
    *RECLAIMED.lock_irqsave()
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

/// One-shot confirmation of a transfer into the general allocator.
#[derive(Debug)]
pub struct InitramfsReclaim(PhysicalRange);

impl InitramfsReclaim {
    fn from_pages(pages: someboot::InitramfsPages) -> Option<Self> {
        let range = pages.range;
        let range = if let Some(resource) = pages.inherited_allocation.and_then(|allocation| {
            // SAFETY: finishing consumed the unique archive owner and ended its byte borrows.
            unsafe { super::boot_resources::retire_archive(allocation) }
        }) {
            log::info!("host initramfs returned to resource arena");
            let end = range.end()?;
            let start = range.start.max(resource.end()?);
            if start >= end {
                return None;
            }
            PhysicalRange::new(start, end - start)
        } else {
            range
        };
        Some(Self(range))
    }

    pub fn range(&self) -> PhysicalRange {
        self.0
    }

    /// # Safety
    /// The caller must have transferred this entire range to the allocator.
    pub unsafe fn complete(self) {
        *RECLAIMED.lock_irqsave() = Some(self.0);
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
