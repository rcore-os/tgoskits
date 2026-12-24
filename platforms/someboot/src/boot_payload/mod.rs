//! Shared initramfs publication and ownership transfer.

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
    /// Inclusive physical start address of the archive bytes.
    pub start: usize,
    /// Exclusive physical end address of the archive bytes.
    pub end: usize,
    /// Whether complete pages of the archive can be reclaimed after use.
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
    /// Returns the physical range covering the archive's immutable bytes.
    pub fn range(&self) -> InitramfsRange {
        self.range
    }

    /// Borrows the archive bytes through the architecture's direct mapping.
    ///
    /// The returned slice remains valid for as long as this owner is alive.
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

pub(crate) fn complete_archive_pages(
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
    // Byte-only archives do not own the padding on either boundary page.
    let start = (range.start as u64).checked_next_multiple_of(PAGE_SIZE)?;
    let end = range.end as u64 & !(PAGE_SIZE - 1);
    (start < end).then(|| PhysicalRange::new(start, end - start))
}

pub(crate) fn archive_pages(range: InitramfsRange) -> Option<PhysicalRange> {
    complete_archive_pages(range, *OWNED)
}

#[cfg(all(feature = "efi-handoff", target_arch = "loongarch64"))]
pub(crate) fn reclaimable_archive_pages() -> Option<PhysicalRange> {
    archive_pages(boot_range()?)
}

/// Complete archive pages and the original inherited arena allocation, if any.
#[derive(Debug, PartialEq, Eq)]
pub struct InitramfsPages {
    /// Complete page-aligned physical range that can be returned to the
    /// general allocator.
    pub range: PhysicalRange,
    /// Original inherited arena allocation, when ownership was transferred
    /// from an earlier boot stage.
    pub inherited_allocation: Option<PhysicalRange>,
}

#[cfg(all(efi, target_arch = "loongarch64"))]
pub(crate) fn stage_inherited(start: usize, end: usize, allocation: PhysicalRange) {
    // SAFETY: the boot CPU records the validated allocation before publishing the archive.
    unsafe { OWNED.update(|owned| *owned = Some(allocation)) };
    stage_uefi(start, end);
}

/// Commit only the accepted plan, after acquiring its backing memory.
pub(crate) fn publish(archive: InitramfsRange) {
    assert!(archive.start < archive.end && PUBLISHED.is_none());
    #[cfg(efi)]
    if let Some(bytes) = take_staged_uefi() {
        assert_eq!(bytes, (archive.start, archive.end));
    }
    // SAFETY: the boot CPU publishes exactly once before any consumer can run.
    unsafe { PUBLISHED.update(|range| *range = Some(archive)) };
}

pub(crate) fn pending_archive() -> Option<InitramfsRange> {
    #[cfg(efi)]
    if let Some((start, end)) = staged_uefi() {
        return Some(InitramfsRange {
            start,
            end,
            reclaimable: true,
        });
    }
    None
}

/// Stage the bytes supplied by EFI or an inherited handoff. The accepted
/// memory plan determines whether any complete pages can be released.
#[cfg(efi)]
pub(crate) fn stage_uefi(start: usize, end: usize) {
    assert!(start < end && PENDING.is_none());
    // SAFETY: firmware and bootstrap run this stage on the boot CPU only.
    unsafe { PENDING.update(|range| *range = Some((start, end))) };
}

#[cfg(efi)]
pub(crate) fn staged_uefi() -> Option<(usize, usize)> {
    *PENDING
}

#[cfg(efi)]
pub(crate) fn take_staged_uefi() -> Option<(usize, usize)> {
    // SAFETY: only the boot CPU may transfer or discard a staged archive.
    unsafe { PENDING.update(Option::take) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_only_returns_complete_owned_pages() {
        let start = 4097;
        let end = 16383;
        let archive = Initramfs {
            range: InitramfsRange {
                start,
                end,
                reclaimable: true,
            },
            owned: None,
        };
        let allocation = PhysicalRange::new(4096, 3 * 4096);
        let inherited = Initramfs {
            range: archive.range(),
            owned: Some(allocation),
        };
        assert_eq!(
            inherited.finish(),
            Some(InitramfsPages {
                range: allocation,
                inherited_allocation: Some(allocation),
            })
        );
        for invalid in [
            PhysicalRange::new(4096, 8192),
            PhysicalRange::new(4097, 3 * 4096),
        ] {
            let inherited = Initramfs {
                range: archive.range(),
                owned: Some(invalid),
            };
            assert_eq!(inherited.finish(), None);
        }
        assert_eq!(
            archive.finish(),
            Some(InitramfsPages {
                range: PhysicalRange::new(8192, 4096),
                inherited_allocation: None,
            }),
        );
    }
}
