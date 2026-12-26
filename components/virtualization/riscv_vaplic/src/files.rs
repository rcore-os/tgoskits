//! Per-hart guest file ownership independent of the guest's APLIC topology.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::ImsicIdentity;

/// A host hart's validated, initially clean set of IMSIC guest pages.
/// Keep exactly one pool per hart until all producers have been quiesced.
pub struct GuestFiles {
    cpu: usize,
    supervisor_page: u64,
    max_id: u32,
    free: AtomicU64,
}

impl GuestFiles {
    /// Intersect a probed HGEIE mask with the firmware address geometry.
    /// `end` is the exclusive end of the containing MMIO range. The caller
    /// supplies the independently established guest file identity limit.
    pub fn new(
        cpu: usize,
        supervisor_page: u64,
        end: u64,
        guest_bits: u32,
        mask: u64,
        max_id: u32,
    ) -> Option<Self> {
        if !(1..=7).contains(&guest_bits) || !super::valid_limit(max_id) {
            return None;
        }
        let stride = 4096u64 << guest_bits;
        if supervisor_page & (stride - 1) != 0 {
            return None;
        }
        let pages = (end.checked_sub(supervisor_page)?.min(stride) / 4096).min(64);
        let available = mask & (1u64.checked_shl(pages as u32).unwrap_or(0).wrapping_sub(1)) & !1;
        (available != 0).then_some(Self {
            cpu,
            supervisor_page,
            max_id,
            free: AtomicU64::new(available),
        })
    }

    /// Reserve a compatible nonzero file. Acquire pairs with retirement only
    /// after the previous owner has fenced and cleared its hardware state.
    pub fn acquire(&self, required_max_id: u32) -> Option<GuestFile<'_>> {
        if required_max_id > self.max_id || !super::valid_limit(required_max_id) {
            return None;
        }
        let old = self
            .free
            .try_update(Ordering::Acquire, Ordering::Relaxed, |mask| {
                mask.checked_sub(1).map(|lower| mask & lower)
            })
            .ok()?;
        Some(GuestFile {
            pool: self,
            index: old.trailing_zeros(),
            max_id: required_max_id,
        })
    }
}

/// An exclusive guest interrupt file. Dropping it without explicit retirement
/// quarantines the slot: software lifetime alone cannot drain device writes.
#[must_use]
pub struct GuestFile<'a> {
    pool: &'a GuestFiles,
    index: u32,
    max_id: u32,
}

impl GuestFile<'_> {
    /// VGEIN is meaningful only on the hart that owns this file.
    pub fn index_on(&self, cpu: usize) -> Option<u32> {
        (self.pool.cpu == cpu).then_some(self.index)
    }

    /// Host physical address of the single leased doorbell page.
    pub fn page(&self) -> u64 {
        self.pool.supervisor_page + (u64::from(self.index) << 12)
    }

    /// Reject identities outside the capacity advertised to the guest.
    pub fn accepts(&self, id: ImsicIdentity) -> bool {
        id.get() <= self.max_id
    }

    /// Return a sanitized slot to its original hart.
    ///
    /// # Safety
    /// The owner must have retired the vCPU binding, revoked page mappings
    /// and routes, drained all writers (including in-flight MSIs), disabled
    /// host notifications and cleared all pending, enable and control state.
    pub unsafe fn release(self) {
        self.pool.free.fetch_or(1 << self.index, Ordering::Release);
    }
}
