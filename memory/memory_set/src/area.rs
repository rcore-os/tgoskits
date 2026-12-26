use core::fmt;

use ax_memory_addr::{AddrRange, MemoryAddr};
#[cfg(feature = "verus")]
use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::std_specs::cmp::PartialOrdSpec;

use crate::{MappingBackend, MappingError, MappingResult};

#[cfg(verus_only)]
verus! {
pub closed spec fn area_range<B: MappingBackend>(
    area: &MemoryArea<B>,
) -> AddrRange<B::Addr> {
    area.va_range
}

pub closed spec fn area_start<B: MappingBackend>(area: &MemoryArea<B>) -> B::Addr {
    area.va_range.start
}

pub closed spec fn area_end<B: MappingBackend>(area: &MemoryArea<B>) -> B::Addr {
    area.va_range.end
}

pub open spec fn area_start_value<B: MappingBackend>(area: &MemoryArea<B>) -> int {
    ax_memory_addr::verification::addr_to_usize(area_start(area))
}

pub open spec fn area_end_value<B: MappingBackend>(area: &MemoryArea<B>) -> int {
    ax_memory_addr::verification::addr_to_usize(area_end(area))
}

pub closed spec fn area_flags<B: MappingBackend>(area: &MemoryArea<B>) -> B::Flags {
    area.flags
}

pub closed spec fn area_reported_flags<B: MappingBackend>(
    area: &MemoryArea<B>,
) -> B::Flags {
    area.reported_flags
}

pub closed spec fn area_max_flags<B: MappingBackend>(area: &MemoryArea<B>) -> B::Flags {
    area.max_flags
}

pub closed spec fn area_backend<B: MappingBackend>(area: &MemoryArea<B>) -> B {
    area.backend
}

pub open spec fn area_size<B: MappingBackend>(area: &MemoryArea<B>) -> usize
    recommends
        ax_memory_addr::verification::addr_laws::<B::Addr>(),
{
    let start: int = area_start_value(area);
    let end: int = area_end_value(area);
    if start <= end {
        (end - start) as usize
    } else {
        0
    }
}

pub open spec fn area_valid<B: MappingBackend>(area: &MemoryArea<B>) -> bool {
    ax_memory_addr::verification::addr_laws::<B::Addr>()
        && area_start_value(area) < area_end_value(area)
}

pub open spec fn area_same_metadata<B: MappingBackend>(
    before: &MemoryArea<B>,
    after: &MemoryArea<B>,
) -> bool {
    area_start_value(before) == area_start_value(after)
        && area_end_value(before) == area_end_value(after)
        && area_flags(before) == area_flags(after)
        && area_reported_flags(before) == area_reported_flags(after)
        && area_max_flags(before) == area_max_flags(after)
}

pub open spec fn area_subrange<B: MappingBackend>(
    area: &MemoryArea<B>,
    start: B::Addr,
    size: usize,
) -> bool {
    ax_memory_addr::verification::addr_laws::<B::Addr>()
        && area_start_value(area)
            <= ax_memory_addr::verification::addr_to_usize(start)
        && ax_memory_addr::verification::addr_to_usize(start) + size as int
            <= area_end_value(area)
}

pub open spec fn area_grow_right_request<B: MappingBackend>(
    area: &MemoryArea<B>,
    additional_size: usize,
) -> bool {
    additional_size > 0
        && area_end_value(area) % (ax_memory_addr::PAGE_SIZE_4K as int) == 0
        && additional_size as int % (ax_memory_addr::PAGE_SIZE_4K as int) == 0
}

pub proof fn lemma_memory_area_obeys_clone_eq<B: MappingBackend>()
    requires
        vstd::pervasive::obeys_clone_eq::<B::Addr>(),
        vstd::pervasive::obeys_clone_eq::<B::Flags>(),
        vstd::pervasive::obeys_clone_eq::<B>(),
        vstd::pervasive::obeys_clone_eq::<AddrRange<B::Addr>>(),
    ensures
        vstd::pervasive::obeys_clone_eq::<MemoryArea<B>>(),
{
    assert forall|a: MemoryArea<B>, b: MemoryArea<B>|
        #[trigger] vstd::pervasive::cloned(a, b) implies a == b
    by {
        if vstd::pervasive::strictly_cloned(a, b) {
            assert(vstd::prelude::call_ensures(
                <MemoryArea<B> as Clone>::clone,
                (&a,),
                b,
            ));
            assert(vstd::pervasive::cloned(a.va_range, b.va_range));
            assert(vstd::pervasive::cloned(a.flags, b.flags));
            assert(vstd::pervasive::cloned(a.reported_flags, b.reported_flags));
            assert(vstd::pervasive::cloned(a.max_flags, b.max_flags));
            assert(vstd::pervasive::cloned(a.backend, b.backend));
            assert(a.va_range == b.va_range);
            assert(a.flags == b.flags);
            assert(a.reported_flags == b.reported_flags);
            assert(a.max_flags == b.max_flags);
            assert(a.backend == b.backend);
        }
    };
}

pub closed spec fn memory_area_spec<B: MappingBackend>(
    va_range: AddrRange<B::Addr>,
    flags: B::Flags,
    reported_flags: B::Flags,
    max_flags: B::Flags,
    backend: B,
) -> MemoryArea<B> {
    MemoryArea {
        va_range,
        flags,
        reported_flags,
        max_flags,
        backend,
    }
}

pub proof fn lemma_memory_area_spec<B: MappingBackend>(
    va_range: AddrRange<B::Addr>,
    flags: B::Flags,
    reported_flags: B::Flags,
    max_flags: B::Flags,
    backend: B,
)
    ensures
        area_start_value(&memory_area_spec(
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        )) == ax_memory_addr::verification::addr_to_usize(va_range.start),
        area_end_value(&memory_area_spec(
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        )) == ax_memory_addr::verification::addr_to_usize(va_range.end),
        area_flags(&memory_area_spec(
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        )) == flags,
        area_reported_flags(&memory_area_spec(
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        )) == reported_flags,
        area_max_flags(&memory_area_spec(
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        )) == max_flags,
{
}

} // verus!

/// A memory area represents a continuous range of virtual memory with the same
/// flags.
///
/// The target physical memory frames are determined by [`MappingBackend`] and
/// may not be contiguous.
#[derive(Clone)]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct MemoryArea<B: MappingBackend> {
    va_range: AddrRange<B::Addr>,
    flags: B::Flags,
    reported_flags: B::Flags,
    max_flags: B::Flags,
    backend: B,
}

impl<B: MappingBackend> MemoryArea<B> {
    /// Fallible counterpart of [`Self::new`].  New code that receives
    /// untrusted address/length pairs should use this constructor so an
    /// overflow is represented as a mapping error instead of a panic.
    pub fn try_new(
        start: B::Addr,
        size: usize,
        flags: B::Flags,
        backend: B,
    ) -> MappingResult<Self> {
        Self::try_new_with_reported_flags(start, size, flags, flags, backend)
    }

    /// Fallible constructor with separate operational and reported flags.
    pub fn try_new_with_reported_flags(
        start: B::Addr,
        size: usize,
        flags: B::Flags,
        reported_flags: B::Flags,
        backend: B,
    ) -> MappingResult<Self> {
        let va_range = ax_memory_addr::AddrRange::try_from_start_size(start, size)
            .ok_or(MappingError::InvalidParam)?;
        if va_range.is_empty() {
            return Err(MappingError::InvalidParam);
        }
        Ok(Self {
            va_range,
            flags,
            reported_flags,
            max_flags: flags,
            backend,
        })
    }

    /// Creates a new memory area.
    ///
    /// # Panics
    ///
    /// Panics if `start + size` overflows.
    pub fn new(start: B::Addr, size: usize, flags: B::Flags, backend: B) -> Self {
        Self::new_with_reported_flags(start, size, flags, flags, backend)
    }

    /// Creates a new memory area with separate backend and reported flags.
    ///
    /// `flags` are used for page-table/backend operations. `reported_flags`
    /// are metadata exposed through introspection interfaces such as procfs.
    ///
    /// # Panics
    ///
    /// Panics if `start + size` overflows.
    pub fn new_with_reported_flags(
        start: B::Addr,
        size: usize,
        flags: B::Flags,
        reported_flags: B::Flags,
        backend: B,
    ) -> Self {
        Self {
            va_range: AddrRange::from_start_size(start, size),
            flags,
            reported_flags,
            max_flags: flags,
            backend,
        }
    }

    /// Creates an area with an explicit maximum permission envelope.
    pub fn new_with_permissions(
        start: B::Addr,
        size: usize,
        flags: B::Flags,
        reported_flags: B::Flags,
        max_flags: B::Flags,
        backend: B,
    ) -> Self {
        Self {
            va_range: AddrRange::from_start_size(start, size),
            flags,
            reported_flags,
            max_flags,
            backend,
        }
    }

    /// Fallible constructor with an explicit maximum permission envelope.
    ///
    /// This is the constructor used at syscall boundaries.  The older
    /// infallible constructors remain available for trusted boot-time
    /// mappings, but user supplied `start + size` pairs must not be allowed to
    /// wrap through `AddrRange::from_start_size`.
    pub fn try_new_with_permissions(
        start: B::Addr,
        size: usize,
        flags: B::Flags,
        reported_flags: B::Flags,
        max_flags: B::Flags,
        backend: B,
    ) -> MappingResult<Self> {
        let va_range =
            AddrRange::try_from_start_size(start, size).ok_or(MappingError::InvalidParam)?;
        if va_range.is_empty() {
            return Err(MappingError::InvalidParam);
        }
        Ok(Self {
            va_range,
            flags,
            reported_flags,
            max_flags,
            backend,
        })
    }

    /// Returns the virtual address range.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures
            ret.start == area_start(self) && ret.end == area_end(self)
        )
    )]
    pub const fn va_range(&self) -> AddrRange<B::Addr> {
        self.va_range
    }

    /// Returns the memory flags, e.g., the permission bits.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => result == area_flags(self),
                },
        )
    )]
    pub const fn flags(&self) -> B::Flags {
        self.flags
    }

    /// Returns the permission flags reported to user-visible introspection.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => result == area_reported_flags(self),
                },
        )
    )]
    pub const fn reported_flags(&self) -> B::Flags {
        self.reported_flags
    }

    /// Returns the maximum permissions retained for this mapping.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => result == area_max_flags(self),
                },
        )
    )]
    pub const fn max_flags(&self) -> B::Flags {
        self.max_flags
    }

    /// Returns the start address of the memory area.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => result == area_start(self),
                },
        )
    )]
    pub const fn start(&self) -> B::Addr {
        self.va_range.start
    }

    /// Returns the end address of the memory area.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => result == area_end(self),
                },
        )
    )]
    pub const fn end(&self) -> B::Addr {
        self.va_range.end
    }

    /// Returns the size of the memory area.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
                area_start_value(self) <= area_end_value(self),
            ensures
                #[verifier::proof_note("memory_area_size_matches_address_view")]
                match ret {
                    result => {
                        &&& result == area_size(self)
                        &&& result as int
                            == area_end_value(self) - area_start_value(self)
                    },
                },
        )
    )]
    pub fn size(&self) -> usize {
        self.va_range.size()
    }

    /// Returns the mapping backend of the memory area.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("memory_area_metadata_getters_match_fields")]
                match ret {
                    result => *result == area_backend(self),
                },
        )
    )]
    pub const fn backend(&self) -> &B {
        &self.backend
    }
}

impl<B: MappingBackend> MemoryArea<B> {
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
            ensures
                #[verifier::proof_note("memory_area_replace_backend_preserves_metadata")]
                match ret {
                    result => {
                        &&& result == area_backend(&old(self))
                        &&& area_backend(final(self)) == backend
                        &&& area_start_value(final(self))
                            == area_start_value(&old(self))
                        &&& area_end_value(final(self))
                            == area_end_value(&old(self))
                        &&& area_flags(final(self)) == area_flags(&old(self))
                        &&& area_reported_flags(final(self))
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(final(self))
                            == area_max_flags(&old(self))
                    },
                },
        )
    )]
    pub(crate) fn replace_backend(&mut self, mut backend: B) -> B {
        core::mem::swap(&mut self.backend, &mut backend);
        backend
    }

    /// Changes backend/page-table flags and reported flags together.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            requires
                ax_memory_addr::verification::addr_laws::<B::Addr>(),
            ensures
                #[verifier::proof_note("memory_area_set_flags_updates_both_flag_views")]
                match () {
                    () => {
                        &&& area_flags(final(self)) == new_flags
                        &&& area_reported_flags(final(self)) == new_reported_flags
                        &&& area_start_value(final(self))
                            == area_start_value(&old(self))
                        &&& area_end_value(final(self))
                            == area_end_value(&old(self))
                        &&& area_max_flags(final(self)) == area_max_flags(&old(self))
                    },
                },
        )
    )]
    pub(crate) fn set_flags_with_reported_flags(
        &mut self,
        new_flags: B::Flags,
        new_reported_flags: B::Flags,
    ) {
        self.flags = new_flags;
        self.reported_flags = new_reported_flags;
    }

    /// Maps the whole memory area in the page table.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_map_area_metadata_unchanged")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn map_area(
        &self,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        if self
            .backend
            .map(self.start(), self.size(), self.flags, context, page_table)
        {
            Ok(())
        } else {
            Err(MappingError::BadState)
        }
    }

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_validate_map_metadata_unchanged")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn validate_map(&self, page_table: &B::PageTable) -> MappingResult {
        if self
            .backend
            .validate_map(self.start(), self.size(), self.flags, page_table)
        {
            Ok(())
        } else {
            Err(MappingError::BadState)
        }
    }

    /// Unmaps the whole memory area in the page table.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_unmap_area_preserves_metadata_result_shape")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn unmap_area(
        &self,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        self.unmap_range(self.start(), self.size(), context, page_table)
    }

    /// Unmaps a sub-range without changing this area's metadata.
    ///
    /// Callers use this to complete the fallible backend transition before
    /// committing a split or key change in the containing memory set.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
                area_subrange(self, start, size),
            ensures
                #[verifier::proof_note("memory_area_unmap_range_preserves_metadata_result_shape")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn unmap_range(
        &self,
        start: B::Addr,
        size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(not(verus_only))]
        debug_assert!(
            self.va_range
                .contains_range(AddrRange::from_start_size(start, size))
        );
        if self.backend.unmap(start, size, context, page_table) {
            Ok(())
        } else {
            Err(MappingError::BadState)
        }
    }

    /// Preflights an unmap sub-range without changing page-table or metadata.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
                area_subrange(self, start, size),
            ensures
                #[verifier::proof_note("memory_area_validate_unmap_range_preserves_metadata_result_shape")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn validate_unmap_range(
        &self,
        start: B::Addr,
        size: usize,
        page_table: &B::PageTable,
    ) -> MappingResult {
        #[cfg(not(verus_only))]
        debug_assert!(
            self.va_range
                .contains_range(AddrRange::from_start_size(start, size))
        );
        if self.backend.validate_unmap(start, size, page_table) {
            Ok(())
        } else {
            Err(MappingError::BadState)
        }
    }

    /// Changes page-table flags for a sub-range without changing metadata.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
                area_subrange(self, start, size),
            ensures
                #[verifier::proof_note("memory_area_protect_range_preserves_metadata_result_shape")]
                match ret {
                    Ok(()) => area_same_metadata(self, self),
                    Err(MappingError::BadState) => {
                        area_same_metadata(self, self)
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn protect_range(
        &self,
        start: B::Addr,
        size: usize,
        new_flags: B::Flags,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(not(verus_only))]
        debug_assert!(
            self.va_range
                .contains_range(AddrRange::from_start_size(start, size))
        );
        if self
            .backend
            .protect(start, size, new_flags, context, page_table)
        {
            Ok(())
        } else {
            Err(MappingError::BadState)
        }
    }

    /// Shrinks the memory area at the left side without touching the page
    /// table.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_shrink_left_metadata_preserves_right_subrange")]
                match ret {
                    Ok(()) => {
                        &&& area_start_value(final(self))
                            == area_end_value(&old(self)) - new_size as int
                        &&& area_end_value(final(self)) == area_end_value(&old(self))
                        &&& area_size(final(self)) == new_size
                        &&& area_flags(final(self)) == area_flags(&old(self))
                        &&& area_reported_flags(final(self))
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(final(self)) == area_max_flags(&old(self))
                        &&& new_size > 0
                        &&& (new_size as int)
                            < area_end_value(&old(self)) - area_start_value(&old(self))
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& (new_size == 0 || (new_size as int)
                            >= area_end_value(&old(self)) - area_start_value(&old(self)))
                    },
                    Err(MappingError::BadState) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& new_size > 0
                        &&& (new_size as int)
                            < area_end_value(&old(self)) - area_start_value(&old(self))
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn shrink_left_metadata(&mut self, new_size: usize) -> MappingResult {
        if new_size == 0 || new_size >= self.size() {
            return Err(MappingError::InvalidParam);
        }

        let old_size = self.size();
        let unmap_size = old_size - new_size;
        let new_start = self
            .va_range
            .start
            .checked_add(unmap_size)
            .ok_or(MappingError::InvalidParam)?;
        if !self.backend.shrink_left(unmap_size) {
            return Err(MappingError::BadState);
        }
        self.va_range.start = new_start;
        Ok(())
    }

    /// Shrinks the memory area at the right side without touching the page
    /// table.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_shrink_right_metadata_preserves_left_subrange")]
                match ret {
                    Ok(()) => {
                        &&& area_start_value(final(self)) == area_start_value(&old(self))
                        &&& area_end_value(final(self))
                            == area_start_value(&old(self)) + new_size as int
                        &&& area_size(final(self)) == new_size
                        &&& area_flags(final(self)) == area_flags(&old(self))
                        &&& area_reported_flags(final(self))
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(final(self)) == area_max_flags(&old(self))
                        &&& new_size > 0
                        &&& (new_size as int)
                            < area_end_value(&old(self)) - area_start_value(&old(self))
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& (new_size == 0 || (new_size as int)
                            >= area_end_value(&old(self)) - area_start_value(&old(self)))
                    },
                    Err(MappingError::BadState) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& new_size > 0
                        &&& (new_size as int)
                            < area_end_value(&old(self)) - area_start_value(&old(self))
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn shrink_right_metadata(&mut self, new_size: usize) -> MappingResult {
        if new_size == 0 || new_size >= self.size() {
            return Err(MappingError::InvalidParam);
        }
        let old_size = self.size();
        let unmap_size = old_size - new_size;

        let new_end = self
            .va_range
            .end
            .checked_sub(unmap_size)
            .ok_or(MappingError::InvalidParam)?;
        if !self.backend.shrink_right(unmap_size) {
            return Err(MappingError::BadState);
        }
        self.va_range.end = new_end;
        Ok(())
    }

    /// Inverse of [`shrink_right`]: extends the end by `additional_size`
    /// and maps the new region via the backend.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_grow_right_commits_only_after_backend_map")]
                match ret {
                    Ok(()) => {
                        &&& area_grow_right_request(&old(self), additional_size)
                        &&& (area_end_value(&old(self)) + additional_size as int)
                            <= ax_memory_addr::verification::usize_max_as_int()
                        &&& area_start_value(final(self)) == area_start_value(&old(self))
                        &&& area_end_value(final(self))
                            == area_end_value(&old(self)) + (additional_size as int)
                        &&& (area_size(final(self)) as int)
                            == area_size(&old(self)) as int + (additional_size as int)
                        &&& area_flags(final(self)) == area_flags(&old(self))
                        &&& area_reported_flags(final(self))
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(final(self)) == area_max_flags(&old(self))
                    },
                    Err(MappingError::InvalidParam) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& (!area_grow_right_request(&old(self), additional_size)
                            || (area_end_value(&old(self)) + additional_size as int)
                                > ax_memory_addr::verification::usize_max_as_int())
                    },
                    Err(MappingError::BadState) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& area_grow_right_request(&old(self), additional_size)
                        &&& (area_end_value(&old(self)) + additional_size as int)
                            <= ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(MappingError::NeedsRepair) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& area_grow_right_request(&old(self), additional_size)
                        &&& (area_end_value(&old(self)) + additional_size as int)
                            <= ax_memory_addr::verification::usize_max_as_int()
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn grow_right(
        &mut self,
        additional_size: usize,
        context: &mut B::MutationContext,
        page_table: &mut B::PageTable,
    ) -> MappingResult {
        #[cfg(verus_only)]
        proof_decl! {
            let ghost old_start_value: int = area_start_value(&self);
            let ghost old_end_value: int = area_end_value(&self);
            let ghost old_size_int: int = area_size(&self) as int;
        }
        let end_aligned = self.end().is_aligned_4k();
        let size_aligned = additional_size.is_multiple_of(ax_memory_addr::PAGE_SIZE_4K);
        if additional_size == 0 || !end_aligned || !size_aligned {
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_is_power_of_two_4k();
                assert(area_grow_right_request(&self, additional_size)
                    ==> additional_size > 0 && end_aligned && size_aligned);
            }
            return Err(MappingError::InvalidParam);
        }
        #[cfg(verus_only)]
        proof! {
            ax_memory_addr::verification::lemma_is_power_of_two_4k();
            assert(end_aligned == (area_end_value(&self)
                % (ax_memory_addr::PAGE_SIZE_4K as int) == 0));
            assert(size_aligned == (additional_size as int
                % (ax_memory_addr::PAGE_SIZE_4K as int) == 0));
            assert(area_end_value(&old(self)) == area_end_value(&self));
            assert(area_grow_right_request(&old(self), additional_size));
        }
        let map_start = self.end();
        let new_end = self
            .va_range
            .end
            .checked_add(additional_size)
            .ok_or(MappingError::InvalidParam)?;
        #[cfg(verus_only)]
        proof! {
            assert(area_end_value(&old(self)) + additional_size as int
                <= ax_memory_addr::verification::usize_max_as_int());
        }
        if !self
            .backend
            .validate_map(map_start, additional_size, self.flags, page_table)
        {
            return Err(MappingError::BadState);
        }
        if !self
            .backend
            .map(map_start, additional_size, self.flags, context, page_table)
        {
            // A backend is allowed to materialize a prefix before reporting
            // failure.  Use its inverse while the original metadata is still
            // intact; if that inverse cannot prove a full cleanup, expose the
            // indeterminate state instead of returning a recoverable error.
            let cleanup_ok = self
                .backend
                .unmap(map_start, additional_size, context, page_table);
            let outcome = if cleanup_ok {
                MappingError::BadState
            } else {
                MappingError::NeedsRepair
            };
            #[cfg(verus_only)]
            proof! {
                assert(outcome == MappingError::BadState <==> cleanup_ok);
                assert(outcome == MappingError::NeedsRepair <==> !cleanup_ok);
            }
            return Err(outcome);
        }
        self.va_range.end = new_end;
        #[cfg(verus_only)]
        proof! {
            assert(area_start_value(&self) == old_start_value);
            assert(area_end_value(&self) == old_end_value + additional_size as int);
            assert(area_size(&self) as int == old_size_int + additional_size as int);
        }
        Ok(())
    }

    /// Splits the memory area at the given position.
    ///
    /// The original memory area is shrunk to the left part, and the right part
    /// is returned.
    ///
    /// Returns `None` if the given position is not in the memory area, or one
    /// of the parts is empty after splitting.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                area_valid(self),
            ensures
                #[verifier::proof_note("memory_area_split_preserves_subrange_mapping")]
                match ret {
                    Ok(Some(new_area)) => {
                        &&& area_start_value(&old(self))
                            < ax_memory_addr::verification::addr_to_usize(pos)
                        &&& ax_memory_addr::verification::addr_to_usize(pos)
                            < area_end_value(&old(self))
                        &&& area_start_value(final(self)) == area_start_value(&old(self))
                        &&& area_end_value(final(self))
                            == ax_memory_addr::verification::addr_to_usize(pos)
                        &&& area_size(final(self)) as int
                            == ax_memory_addr::verification::addr_to_usize(pos)
                                - area_start_value(&old(self))
                        &&& area_flags(final(self)) == area_flags(&old(self))
                        &&& area_reported_flags(final(self))
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(final(self)) == area_max_flags(&old(self))
                        &&& area_start_value(&new_area)
                            == ax_memory_addr::verification::addr_to_usize(pos)
                        &&& area_end_value(&new_area) == area_end_value(&old(self))
                        &&& area_size(&new_area) as int
                            == area_end_value(&old(self))
                                - ax_memory_addr::verification::addr_to_usize(pos)
                        &&& area_flags(&new_area) == area_flags(&old(self))
                        &&& area_reported_flags(&new_area)
                            == area_reported_flags(&old(self))
                        &&& area_max_flags(&new_area) == area_max_flags(&old(self))
                        &&& area_size(final(self)) as int + area_size(&new_area) as int
                            == area_size(&old(self)) as int
                    },
                    Ok(None) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& (ax_memory_addr::verification::addr_to_usize(pos)
                                <= area_start_value(&old(self))
                            || ax_memory_addr::verification::addr_to_usize(pos)
                                >= area_end_value(&old(self)))
                    },
                    Err(MappingError::BadState) => {
                        &&& area_same_metadata(&old(self), final(self))
                        &&& area_start_value(&old(self))
                            < ax_memory_addr::verification::addr_to_usize(pos)
                        &&& ax_memory_addr::verification::addr_to_usize(pos)
                            < area_end_value(&old(self))
                    },
                    Err(_) => false,
                },
        )
    )]
    pub(crate) fn split(&mut self, pos: B::Addr) -> MappingResult<Option<Self>> {
        let start_before_pos = self.start() < pos;
        let pos_before_end = pos < self.end();
        if start_before_pos && pos_before_end {
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    area_start(&self),
                    pos,
                );
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    pos,
                    area_end(&self),
                );
                assert(start_before_pos
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        area_start(&self).partial_cmp_spec(&pos)
                    ));
                assert(pos_before_end
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        pos.partial_cmp_spec(&area_end(&self))
                    ));
                assert(area_start_value(&self)
                    < ax_memory_addr::verification::addr_to_usize(pos));
                assert(ax_memory_addr::verification::addr_to_usize(pos)
                    < area_end_value(&self));
            }
            let align_diff = pos.sub_addr(self.start());

            let right = self
                .backend
                .split(align_diff)
                .ok_or(MappingError::BadState)?;

            let new_size_opt = self.end().checked_sub_addr(pos);
            #[cfg(verus_only)]
            proof! {
                assert(ax_memory_addr::verification::checked_sub_addr_matches(
                    area_end(&self),
                    pos,
                    new_size_opt,
                ));
                assert(new_size_opt is Some);
            }
            let _new_size = new_size_opt.ok_or(MappingError::InvalidParam)?;
            let new_area = Self {
                va_range: AddrRange {
                    start: pos,
                    end: self.va_range.end,
                },
                flags: self.flags,
                reported_flags: self.reported_flags,
                max_flags: self.max_flags,
                backend: right,
            };
            self.va_range.end = pos;
            #[cfg(verus_only)]
            proof! {
                assert(area_start_value(&self) < area_end_value(&self));
                assert(area_start_value(&new_area)
                    < area_end_value(&new_area));
                assert(area_size(&self) as int
                    + area_size(&new_area) as int == area_size(&old(self)) as int);
            }
            Ok(Some(new_area))
        } else {
            #[cfg(verus_only)]
            proof! {
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    area_start(&self),
                    pos,
                );
                ax_memory_addr::verification::lemma_addr_lt_matches(
                    pos,
                    area_end(&self),
                );
                assert(start_before_pos
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        area_start(&self).partial_cmp_spec(&pos)
                    ));
                assert(pos_before_end
                    <==> ax_memory_addr::verification::ordering_is_lt(
                        pos.partial_cmp_spec(&area_end(&self))
                    ));
                if !start_before_pos {
                    assert(ax_memory_addr::verification::addr_to_usize(pos)
                        <= area_start_value(&self));
                }
                if !pos_before_end {
                    assert(ax_memory_addr::verification::addr_to_usize(pos)
                        >= area_end_value(&self));
                }
            }
            Ok(None)
        }
    }
}

impl<B: MappingBackend> fmt::Debug for MemoryArea<B>
where
    B::Addr: fmt::Debug,
    B::Flags: fmt::Debug + Copy,
{
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("MemoryArea")
            .field("va_range", &self.va_range)
            .field("flags", &self.flags)
            .field("reported_flags", &self.reported_flags)
            .field("max_flags", &self.max_flags)
            .finish()
    }
}
