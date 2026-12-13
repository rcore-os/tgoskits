//! Shared initramfs publication and ownership transfer.

#[cfg(efi)]
use ranges_ext::RangeError;

#[cfg(efi)]
use crate::mem::{MemoryDescriptor, MemoryType, add_memory_descriptor};
use crate::{
    boot_cell::BootCell,
    boot_resources::{PAGE_SIZE, PhysicalRange},
};

static PUBLISHED: BootCell<Option<InitramfsRange>> = BootCell::new(None);
static CLAIMED: BootCell<bool> = BootCell::new(false);
static OWNED: BootCell<Option<PhysicalRange>> = BootCell::new(None);
#[cfg(efi)]
static PENDING: BootCell<Option<(usize, usize)>> = BootCell::new(None);

/// Physical host archive pinned until the runtime finishes unpacking it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitramfsRange {
    pub start: usize,
    pub end: usize,
    pub reclaimable: bool,
}

pub(crate) fn boot_range() -> Option<InitramfsRange> {
    *PUBLISHED
}

/// Transfers the boot archive to the platform's unique owner.
///
/// # Safety
/// Only the primary CPU may call this before enabling IRQs or starting SMP.
pub unsafe fn take_boot_initramfs() -> Option<Initramfs> {
    let range = boot_range()?;
    // SAFETY: the primary CPU exclusively owns the claim flag throughout this call.
    let available = unsafe { CLAIMED.update(|claimed| !core::mem::replace(claimed, true)) };
    available.then_some(Initramfs {
        range,
        owned: *OWNED,
    })
}

/// The unique archive owner. Byte borrows cannot outlive this value.
#[derive(Debug)]
pub struct Initramfs {
    range: InitramfsRange,
    owned: Option<PhysicalRange>,
}

impl Initramfs {
    pub fn range(&self) -> InitramfsRange {
        self.range
    }

    pub fn bytes(&self) -> &[u8] {
        let pointer = crate::mem::phys_to_virt(self.range.start);
        // SAFETY: publication validated and reserved these immutable bytes;
        // this sole owner pins them for the lifetime of the returned borrow.
        unsafe {
            core::slice::from_raw_parts(pointer.cast_const(), self.range.end - self.range.start)
        }
    }

    /// Consumes the archive owner and reports the complete pages it can release.
    pub fn finish(self) -> Option<InitramfsPages> {
        Some(InitramfsPages {
            range: complete_archive_pages(self.range, self.owned)?,
            inherited_allocation: self.owned,
        })
    }
}

fn complete_archive_pages(
    range: InitramfsRange,
    owned: Option<PhysicalRange>,
) -> Option<PhysicalRange> {
    if !range.reclaimable || range.start >= range.end {
        return None;
    }
    if let Some(allocation) = owned {
        let bytes = PhysicalRange::new(range.start as u64, (range.end - range.start) as u64);
        return (allocation.contains(bytes)
            && allocation.start.is_multiple_of(PAGE_SIZE)
            && allocation.len.is_multiple_of(PAGE_SIZE))
        .then_some(allocation);
    }
    range.interior_pages()
}

impl InitramfsRange {
    /// Byte-only archives do not own the padding on either boundary page.
    pub(crate) fn interior_pages(self) -> Option<PhysicalRange> {
        let start = (self.start as u64).checked_next_multiple_of(PAGE_SIZE)?;
        let end = self.end as u64 & !(PAGE_SIZE - 1);
        (start < end).then(|| PhysicalRange::new(start, end - start))
    }
}

/// Complete pages backed by the archive captured during this image's boot.
#[cfg(all(efi, target_arch = "loongarch64", feature = "efi-handoff"))]
pub(crate) fn reclaimable_archive_pages() -> Option<PhysicalRange> {
    complete_archive_pages(boot_range()?, *OWNED)
}

/// Complete archive pages and the original inherited arena allocation, if any.
#[derive(Debug, PartialEq, Eq)]
pub struct InitramfsPages {
    pub range: PhysicalRange,
    pub inherited_allocation: Option<PhysicalRange>,
}

#[cfg(all(efi, target_arch = "loongarch64"))]
pub(crate) fn publish_inherited(start: usize, end: usize, allocation: PhysicalRange) {
    // SAFETY: the boot CPU records the validated allocation before publishing the archive.
    unsafe { OWNED.update(|owned| *owned = Some(allocation)) };
    publish(start, end, true);
}

pub(crate) fn publish(start: usize, end: usize, reclaimable: bool) {
    assert!(start < end && PUBLISHED.is_none());
    // SAFETY: the boot CPU initializes the descriptor before any consumer can run.
    unsafe {
        PUBLISHED.update(|range| {
            *range = Some(InitramfsRange {
                start,
                end,
                reclaimable,
            });
        });
    }
}

/// Registers a UEFI loader allocation before ExitBootServices. It remains
/// invisible to the runtime until the final firmware map has reserved it.
#[cfg(efi)]
pub(crate) fn stage_uefi(start: usize, end: usize) {
    assert!(start < end && PENDING.is_none());
    // SAFETY: firmware and bootstrap run this stage on the boot CPU only.
    unsafe { PENDING.update(|range| *range = Some((start, end))) };
}

#[cfg(efi)]
pub(crate) fn reserve_staged_uefi() -> Result<(), RangeError<MemoryDescriptor>> {
    let Some((start, end)) = staged_uefi() else {
        return Ok(());
    };
    let reservation = MemoryDescriptor::new_aligned(
        start,
        end - start,
        MemoryType::BootData,
        crate::consts::PAGE_SIZE,
    );
    add_memory_descriptor(reservation)?;
    publish(start, end, true);
    Ok(())
}

#[cfg(efi)]
pub(crate) fn staged_uefi() -> Option<(usize, usize)> {
    *PENDING
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_claim_is_unique_and_only_returns_complete_owned_pages() {
        let start = 4097;
        let end = 16383;
        let range = InitramfsRange {
            start,
            end,
            reclaimable: true,
        };
        let allocation = PhysicalRange::new(4096, 3 * 4096);
        assert_eq!(
            complete_archive_pages(range, Some(allocation)),
            Some(allocation)
        );
        for invalid in [
            PhysicalRange::new(4096, 8192),
            PhysicalRange::new(4097, 3 * 4096),
        ] {
            assert_eq!(complete_archive_pages(range, Some(invalid)), None);
        }
        publish(start, end, true);
        // SAFETY: this test is the sole initializer and consumer of the archive.
        let archive = unsafe { take_boot_initramfs() }.unwrap();
        assert_eq!(archive.range().start, start);
        assert!(unsafe { take_boot_initramfs() }.is_none());
        assert_eq!(
            archive.finish(),
            Some(InitramfsPages {
                range: PhysicalRange::new(8192, 4096),
                inherited_allocation: None,
            }),
        );
    }
}
