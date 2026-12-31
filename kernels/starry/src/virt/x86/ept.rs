//! Intel 4-level EPT adapter for MM-authorized 4 KiB grants.
//! The EPT format and root owner come from `axaddrspace`.

use axaddrspace::EptPageTableMetadata;

use super::nested::{FOUR_LEVEL_GPA_LIMIT, NestedPageTable};
use crate::{StarryResult, virt::GuestTable};

pub(super) type Ept = NestedPageTable<EptPageTableMetadata>;

// SAFETY:
// 1. `Ept::empty` allocates a fresh, zeroed root page-table frame via
//    `PageTable::new(PagingAllocator)` that remains private and inactive
//    until `Stage2Root::prepare` finishes.
// 2. `EptPageTableMetadata` encodes exact R/W/X permissions and WB/UC memory
//    types with 4-level `STRICT_ADDRESS_WIDTH = true`, and `NestedPageTable`
//    rejects any GPA at or above `2^48` without silent truncation.
// 3. `PageTable::drop` frees only intermediate page-table frames allocated
//    from `PagingAllocator` and never frees borrowed user RAM frames.
// 4. Only 4 KiB leaves are installed, so unmapping never splits huge leaves,
//    never allocates, never sleeps, and never calls back into `crate::mm`.
unsafe impl GuestTable for Ept {
    fn empty() -> StarryResult<Self> {
        Self::with_gpa_limit(FOUR_LEVEL_GPA_LIMIT)
    }
}
