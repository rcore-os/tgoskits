//! Temporarily withdraw a linear allocation from the canonical host mapping.

use core::mem::ManuallyDrop;

use ax_alloc::{OwnedPages, PageSegment};
use ax_hal::paging::{ArchPagingMeta, LeafReplacementScratch, RevokedLeafExtent};

use super::{
    DIRECT_MAP_WRITE_BACK_FLAGS, DirectMapState, MmError, MmResult, MovableScratch,
    SwitchDirection, SwitchOutcome, platform_ready, publish_write_back_contents_for_device,
    run_size, transition_direct_map, verify_free_ram_run,
};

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
        let mut scratch = MovableScratch(LeafReplacementScratch::new());
        scratch
            .0
            .try_reserve(segment.page_count.get())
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
                self.access = Access::Withdrawn { extent, scratch };
                Ok(())
            }
            SwitchOutcome::NotStarted(error) => {
                self.access = Access::Host;
                Err(error)
            }
            SwitchOutcome::Unconfirmed(error) => Err(error),
        }
    }

    /// Restores the canonical write-back leaves without allocating.
    ///
    /// # Safety
    ///
    /// The external owner must have stopped every CPU and DMA access, retired
    /// its translations on all CPUs, and completed any required cache cleaning
    /// and invalidation. These conditions must hold through the entire call.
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
                // directories since withdrawal. The caller has retired external
                // mappings and cache state. No host access is published yet.
                Some(unsafe {
                    table.restore_whole_leaves(extent, DIRECT_MAP_WRITE_BACK_FLAGS, &mut scratch.0)
                })
            },
        );
        match outcome {
            SwitchOutcome::Applied => {
                self.access = Access::Host;
                Ok(())
            }
            SwitchOutcome::NotStarted(error) | SwitchOutcome::Unconfirmed(error) => Err(error),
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
