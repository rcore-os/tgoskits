use ax_memory_addr::MemoryAddr;
#[cfg(feature = "verus")]
use vstd::prelude::*;

/// Underlying operations to do when manipulating mappings within the specific
/// [`MemoryArea`](crate::MemoryArea).
///
/// The backend can be different for different memory areas. e.g., for linear
/// mappings, the target physical address is known when it is added to the page
/// table. For lazy mappings, an empty mapping needs to be added to the page
/// table to trigger a page fault.
///
/// # Verification assumptions
///
/// The Verus contracts verify `MemorySet` metadata transitions and the
/// proof-time sequence of calls made to this backend, but treat backend
/// internals as trusted obligations:
///
/// - `map`, `unmap`, and `protect` may return `false` after partial writes.
///   The backend must provide the inverse operations used on compensation
///   paths: `unmap` after a failed `map`/`extend_area`/rollback install,
///   `protect` with the previous flags during reverse-order protection
///   rollback, and `map` when restoring clipped old areas after an
///   overlapping `map` failure. `clear` and `unmap` failures are not
///   compensated by `MemorySet`: they retain the authoritative metadata and
///   report `BadState`/`NeedsRepair`, so the caller may need external
///   quarantine or repair.
/// - `split`, `shrink_left`, `shrink_right`, and `Clone` must preserve
///   ownership and the address correspondence of retained subranges. Verus
///   proves the surrounding metadata ranges and flags, not backend-internal
///   ownership transfer.
/// - `validate_map`, `validate_unmap`, and `validate_protect` must be
///   read-only with respect to page tables and shared mutation context.
///   `MemorySet::map` invokes `validate_map` only on the non-overlapping path;
///   overlapping replacement runs the unmap preflight/commit path instead.
/// - `MutationContext` is shared by all backend calls in one logical
///   transaction; its consistency and resource cleanup are backend
///   responsibilities.
#[cfg_attr(feature = "verus", verus_verify)]
pub trait MappingBackend: Clone {
    /// The address type used in the memory area.
    type Addr: MemoryAddr;
    /// The flags type used in the memory area.
    type Flags: Copy;
    /// Per-mutation state that must be shared by all page-table operations in
    /// one logical mapping transaction.
    type MutationContext;
    /// The page table type used in the memory area.
    type PageTable;

    /// What to do when mapping a region within the area with the given flags.
    fn map(
        &self,
        start: Self::Addr,
        size: usize,
        flags: Self::Flags,
        context: &mut Self::MutationContext,
        page_table: &mut Self::PageTable,
    ) -> bool;

    /// Read-only validation for a fresh mapping operation. Backends that can
    /// inspect conflicts or allocation requirements should override this hook.
    /// `MemorySet::map` invokes it on the non-overlapping path before writing
    /// page-table entries; overlapping replacements intentionally skip it and
    /// use the unmap preflight/commit path, matching the documented production
    /// branch.
    fn validate_map(
        &self,
        _start: Self::Addr,
        _size: usize,
        _flags: Self::Flags,
        _page_table: &Self::PageTable,
    ) -> bool {
        true
    }

    /// What to do when unmaping a memory region within the area.
    fn unmap(
        &self,
        start: Self::Addr,
        size: usize,
        context: &mut Self::MutationContext,
        page_table: &mut Self::PageTable,
    ) -> bool;

    /// Preflights mapping shape and resource ownership for [`Self::unmap`].
    ///
    /// The page table is not mutated between this preflight and commit. A
    /// backend that can predict rejection from mapping shape or owned
    /// resources must override this method. The commit can still fail because
    /// of concurrent external state or resource pressure; in that case earlier
    /// disjoint subranges may already be unmapped, while `MemorySet` retains
    /// all area metadata and backend owners so the caller can quarantine and
    /// retry the published mutation.
    fn validate_unmap(
        &self,
        _start: Self::Addr,
        _size: usize,
        _page_table: &Self::PageTable,
    ) -> bool {
        true
    }

    /// Validate a protection update before applying it.  This mirrors
    /// [`Self::validate_unmap`] and is optional for legacy backends.
    fn validate_protect(
        &self,
        _start: Self::Addr,
        _size: usize,
        _new_flags: Self::Flags,
        _page_table: &Self::PageTable,
    ) -> bool {
        true
    }

    /// What to do when changing access flags.
    fn protect(
        &self,
        start: Self::Addr,
        size: usize,
        new_flags: Self::Flags,
        context: &mut Self::MutationContext,
        page_table: &mut Self::PageTable,
    ) -> bool;

    /// Splits the backend into two backends at the given alignment difference.
    fn split(&mut self, align_diff: usize) -> Option<Self>;

    /// Shrinks the backend from the left by the given size.
    ///
    /// The backend start address is increased by `shrink_size`.
    fn shrink_left(&mut self, _shrink_size: usize) -> bool {
        true
    }

    /// Shrinks the backend from the right by the given size.
    ///
    /// The backend end address is decreased by `shrink_size`.
    fn shrink_right(&mut self, _shrink_size: usize) -> bool {
        true
    }
}
