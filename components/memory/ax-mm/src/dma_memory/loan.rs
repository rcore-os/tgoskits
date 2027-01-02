//! Temporarily withdraw a linear allocation from the canonical host mapping.

use core::mem::ManuallyDrop;

use ax_alloc::{OwnedPages, PageSegment};

use super::{
    DIRECT_MAP_WRITE_BACK_FLAGS, DirectMapState, MmError, MmResult, MovableScratch,
    SwitchDirection, SwitchOutcome, kernel_aspace, kernel_aspace_initialized, platform_ready,
    preflight_direct_map_run, publish_write_back_contents_for_device, run_size,
    transition_direct_map, verify_free_ram_run,
};
use crate::paging::{ArchPagingMeta, LeafReplacementScratch, RevokedLeafExtent};

enum Access {
    Host,
    Withdrawn {
        extent: RevokedLeafExtent<ArchPagingMeta>,
        scratch: MovableScratch,
    },
    Quarantined,
}

/// Owns an allocation whose host direct map can be withdrawn for an external
/// owner. Dropping a withdrawn or unconfirmed allocation never frees its pages.
pub struct LoanablePages {
    pages: ManuallyDrop<OwnedPages>,
    segment: PageSegment,
    access: Access,
}

impl LoanablePages {
    /// Retains all allocation blocks, including any unpublished rounding.
    pub fn new(pages: OwnedPages) -> MmResult<Self> {
        let segment = pages.linear_extent().ok_or(MmError::InvalidInput(
            "direct-map loan requires a linear allocation",
        ))?;
        Ok(Self {
            pages: ManuallyDrop::new(pages),
            segment,
            access: Access::Host,
        })
    }

    /// Whether the canonical host mapping is available.
    pub fn host_accessible(&self) -> bool {
        matches!(self.access, Access::Host)
    }

    /// Cleans and invalidates the host lines, then withdraws every covered leaf.
    ///
    /// # Safety
    ///
    /// The caller must have stopped all access to these pages and retired every
    /// usable alias except the canonical host mapping. It must exclude host
    /// accesses and new aliases until a confirmed restore. Only a successful
    /// withdrawal permits publishing the allocation to another owner.
    pub unsafe fn withdraw(&mut self) -> MmResult {
        if !self.host_accessible() {
            return Err(MmError::BadState("host mapping is unavailable"));
        }
        platform_ready()?;
        let segment = self.segment;
        let size = run_size(segment)?;
        verify_free_ram_run(segment.physical_start, size)?;
        if !kernel_aspace_initialized() {
            return Err(MmError::BadState("kernel address space is not initialized"));
        }
        // A guest can span gigabytes of large leaves. Size the reservation
        // from the actual walk, then revalidate under the transaction lock.
        // A concurrent change requiring more slots fails before the break.
        let leaves = preflight_direct_map_run(
            &kernel_aspace().lock_irqsave(),
            segment,
            size,
            DIRECT_MAP_WRITE_BACK_FLAGS,
        )
        .map_err(|error| error.into_mm_error())?;
        let mut scratch = MovableScratch(LeafReplacementScratch::new());
        scratch
            .0
            .try_reserve(leaves)
            .map_err(|_| MmError::NoMemory)?;
        let mut withdrawn = None;
        // A failed or interrupted break must never release the backing.
        self.access = Access::Quarantined;
        let outcome = transition_direct_map(
            segment,
            size,
            SwitchDirection::FromWriteBack,
            DirectMapState::Withdrawn,
            |table| {
                // SAFETY: the range record excludes conflicting mappings. The
                // live-root preflight verified complete canonical WB leaves;
                // the caller has quiesced every user before cache maintenance.
                let result = unsafe {
                    table.revoke_whole_leaves(
                        segment.virtual_start,
                        segment.physical_start,
                        size,
                        &mut scratch.0,
                        || {
                            publish_write_back_contents_for_device(
                                segment.virtual_start.as_usize(),
                                size,
                            )
                        },
                    )
                };
                Some(result.map(|extent| withdrawn = Some(extent)))
            },
        );
        match outcome {
            SwitchOutcome::Applied => {
                let extent = withdrawn.ok_or(MmError::BadState("missing direct-map withdrawal"))?;
                log::info!("withdrew host WB mapping: {extent:?}");
                self.access = Access::Withdrawn { extent, scratch };
                Ok(())
            }
            SwitchOutcome::NotStarted(error) => {
                self.access = Access::Host;
                Err(error.into_mm_error())
            }
            SwitchOutcome::Unconfirmed(error) => Err(error),
        }
    }

    /// Restores the canonical write-back leaves without allocating.
    ///
    /// # Safety
    ///
    /// The external owner must have stopped every CPU and DMA access, retired
    /// its translations on all CPUs, and completed any non-coherent ownership
    /// transfers. Remaining dirty lines must be normal write-back data in the
    /// host coherency domain. These conditions must hold through the call.
    pub unsafe fn restore(&mut self) -> MmResult {
        let size = run_size(self.segment)?;
        let (extent, mut scratch) = match core::mem::replace(&mut self.access, Access::Quarantined)
        {
            Access::Withdrawn { extent, scratch } => (extent, scratch),
            previous => {
                self.access = previous;
                return Err(MmError::BadState("no withdrawn mapping to restore"));
            }
        };
        let outcome = transition_direct_map(
            self.segment,
            size,
            SwitchDirection::ToWriteBack,
            DirectMapState::Withdrawn,
            |table| {
                // SAFETY: the range record has protected the same root and
                // directories since withdrawal. No external mappings remain
                // and no host access is published yet.
                Some(unsafe {
                    table.restore_whole_leaves(extent, DIRECT_MAP_WRITE_BACK_FLAGS, &mut scratch.0)
                })
            },
        );
        match outcome {
            SwitchOutcome::Applied => {
                // The restored VA is private to this owner until this call
                // returns. Drain the coherent guest lines through it before
                // the host can read the bytes or return them to the allocator.
                publish_write_back_contents_for_device(self.segment.virtual_start.as_usize(), size);
                self.access = Access::Host;
                Ok(())
            }
            SwitchOutcome::NotStarted(error) => Err(error.into_mm_error()),
            SwitchOutcome::Unconfirmed(error) => Err(error),
        }
    }
}

impl Drop for LoanablePages {
    fn drop(&mut self) {
        if self.host_accessible() {
            // SAFETY: only the initial WB state and a confirmed restore permit
            // this unique owner to release the allocation, once during drop.
            unsafe { ManuallyDrop::drop(&mut self.pages) };
        }
    }
}
