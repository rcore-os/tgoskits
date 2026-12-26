#[cfg(feature = "verus")]
use vstd::prelude::*;
#[cfg(verus_only)]
use vstd::std_specs::cmp::PartialOrdSpec;

use crate::MemoryAddr;

/// A page-by-page iterator.
///
/// The page size is specified by the generic parameter `PAGE_SIZE`, which must
/// be a power of 2.
///
/// The address type is specified by the type parameter `A`.
///
/// # Examples
///
/// ```
/// use ax_memory_addr::PageIter;
///
/// let mut iter = PageIter::<0x1000, usize>::new(0x1000, 0x3000).unwrap();
/// assert_eq!(iter.next(), Some(0x1000));
/// assert_eq!(iter.next(), Some(0x2000));
/// assert_eq!(iter.next(), None);
///
/// assert!(PageIter::<0x1000, usize>::new(0x1000, 0x3001).is_none());
/// ```
#[cfg_attr(feature = "verus", verus_verify)]
pub struct PageIter<const PAGE_SIZE: usize, A>
where
    A: MemoryAddr,
{
    pub(super) start: A,
    pub(super) end: A,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<A, const PAGE_SIZE: usize> PageIter<PAGE_SIZE, A>
where
    A: MemoryAddr,
{
    /// Creates a new [`PageIter`].
    ///
    /// Returns `None` if `PAGE_SIZE` is not a power of 2, or `start` or `end`
    /// is not page-aligned.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_conversion_consistent::<A>(),
            ensures
                #[verifier::proof_note("page_iter_4k_construction_and_one_step")]
                crate::verification::page_iter_new_accepts(
                    PAGE_SIZE,
                    crate::verification::addr_to_usize(start),
                    crate::verification::addr_to_usize(end),
                    ret is Some,
                ),
                #[verifier::proof_note("page_iter_2m_construction_and_one_step")]
                crate::verification::page_iter_new_accepts(
                    PAGE_SIZE,
                    crate::verification::addr_to_usize(start),
                    crate::verification::addr_to_usize(end),
                    ret is Some,
                ),
                #[verifier::proof_note("page_iter_1g_construction_and_one_step")]
                crate::verification::page_iter_new_accepts(
                    PAGE_SIZE,
                    crate::verification::addr_to_usize(start),
                    crate::verification::addr_to_usize(end),
                    ret is Some,
                ),
                #[verifier::proof_note("page_iter_rejects_invalid_page_sizes")]
                crate::verification::page_iter_new_accepts(
                    PAGE_SIZE,
                    crate::verification::addr_to_usize(start),
                    crate::verification::addr_to_usize(end),
                    ret is Some,
                ),
                ret is Some ==> (
                    page_iter_start_value(&ret->0)
                        == crate::verification::addr_to_usize(start)
                    && page_iter_end_value(&ret->0)
                        == crate::verification::addr_to_usize(end)
                ),
        )
    )]
    pub fn new(start: A, end: A) -> Option<Self> {
        let valid_size = crate::is_power_of_two(PAGE_SIZE);
        if !valid_size {
            return None;
        }
        #[cfg(verus_only)]
        proof! {
            assert(valid_size == crate::verification::is_power_of_two(PAGE_SIZE));
        }
        let start_usize: usize = start.into();
        let end_usize: usize = end.into();
        #[cfg(verus_only)]
        proof! {
            assert(start_usize as int == crate::verification::addr_to_usize(start));
            assert(end_usize as int == crate::verification::addr_to_usize(end));
        }
        let start_aligned = crate::is_aligned(start_usize, PAGE_SIZE);
        let end_aligned = crate::is_aligned(end_usize, PAGE_SIZE);
        #[cfg(verus_only)]
        proof! {
            assert(start_aligned == (start_usize as int % PAGE_SIZE as int == 0));
            assert(end_aligned == (end_usize as int % PAGE_SIZE as int == 0));
        }
        if start_aligned && end_aligned {
            Some(Self { start, end })
        } else {
            None
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<A, const PAGE_SIZE: usize> Iterator for PageIter<PAGE_SIZE, A>
where
    A: MemoryAddr,
{
    type Item = A;

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("page_iter_4k_construction_and_one_step")]
                crate::verification::page_iter_next_postcondition(
                    crate::verification::addr_conversion_consistent::<A>(),
                    crate::verification::addr_ordering_consistent::<A>(),
                    page_iter_start_value(old(self)),
                    page_iter_end_value(old(self)),
                    page_iter_start_value(final(self)),
                    page_iter_end_value(final(self)),
                    PAGE_SIZE,
                    ret is Some,
                    crate::verification::option_addr_value(ret),
                ),
                #[verifier::proof_note("page_iter_2m_construction_and_one_step")]
                crate::verification::page_iter_next_postcondition(
                    crate::verification::addr_conversion_consistent::<A>(),
                    crate::verification::addr_ordering_consistent::<A>(),
                    page_iter_start_value(old(self)),
                    page_iter_end_value(old(self)),
                    page_iter_start_value(final(self)),
                    page_iter_end_value(final(self)),
                    PAGE_SIZE,
                    ret is Some,
                    crate::verification::option_addr_value(ret),
                ),
                #[verifier::proof_note("page_iter_1g_construction_and_one_step")]
                crate::verification::page_iter_next_postcondition(
                    crate::verification::addr_conversion_consistent::<A>(),
                    crate::verification::addr_ordering_consistent::<A>(),
                    page_iter_start_value(old(self)),
                    page_iter_end_value(old(self)),
                    page_iter_start_value(final(self)),
                    page_iter_end_value(final(self)),
                    PAGE_SIZE,
                    ret is Some,
                    crate::verification::option_addr_value(ret),
                ),
                #[verifier::proof_note("page_iter_rejects_invalid_page_sizes")]
                crate::verification::page_iter_next_postcondition(
                    crate::verification::addr_conversion_consistent::<A>(),
                    crate::verification::addr_ordering_consistent::<A>(),
                    page_iter_start_value(old(self)),
                    page_iter_end_value(old(self)),
                    page_iter_start_value(final(self)),
                    page_iter_end_value(final(self)),
                    PAGE_SIZE,
                    ret is Some,
                    crate::verification::option_addr_value(ret),
                ),
        )
    )]
    fn next(&mut self) -> Option<Self::Item> {
        let old_start = self.start;
        let old_end = self.end;
        let advance = old_start < old_end;
        if advance {
            let start_usize: usize = old_start.into();
            #[cfg(verus_only)]
            let end_usize: usize = old_end.into();
            // Aligned start < end guarantees start + PAGE_SIZE <= end, so this
            // cannot wrap for any iterator built through `new`.
            let next_usize = start_usize.wrapping_add(PAGE_SIZE);
            let next: A = next_usize.into();
            self.start = next;
            let result = Some(old_start);
            #[cfg(verus_only)]
            proof! {
                if crate::verification::addr_conversion_consistent::<A>() {
                    assert(start_usize as int == crate::verification::addr_to_usize(old_start));
                    assert(end_usize as int == crate::verification::addr_to_usize(old_end));
                    assert(next == crate::verification::usize_to_addr::<A>(next_usize));
                    assert(crate::verification::addr_to_usize(next) == next_usize as int);
                }
                if crate::verification::addr_conversion_consistent::<A>()
                    && crate::verification::addr_ordering_consistent::<A>()
                    && crate::verification::page_iter_state_valid(
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        PAGE_SIZE,
                    )
                {
                    crate::verification::lemma_addr_lt_matches(old_start, old_end);
                    assert(advance <==> crate::verification::ordering_is_lt(old_start.partial_cmp_spec(&old_end)));
                    assert(page_iter_start_value(old(self)) == start_usize as int);
                    assert(page_iter_end_value(old(self)) == end_usize as int);
                    crate::verification::lemma_next_page_fits(
                        start_usize as int, end_usize as int, PAGE_SIZE as int
                    );
                    assert(next_usize as int == start_usize as int + PAGE_SIZE as int);
                    crate::verification::lemma_aligned_add_page_preserves_alignment(
                        start_usize as int, PAGE_SIZE as int
                    );
                    assert(page_iter_start_value(&self) == next_usize as int);
                    assert(page_iter_end_value(&self) == end_usize as int);
                    assert(crate::verification::page_iter_step(
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                    assert(crate::verification::page_iter_state_valid(
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                    ));
                    assert(crate::verification::page_iter_next_postcondition(
                        true,
                        true,
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                }
            }
            result
        } else {
            let result = None;
            #[cfg(verus_only)]
            proof! {
                if crate::verification::addr_conversion_consistent::<A>()
                    && crate::verification::addr_ordering_consistent::<A>()
                    && crate::verification::page_iter_state_valid(
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        PAGE_SIZE,
                    )
                {
                    crate::verification::lemma_addr_lt_matches(old_start, old_end);
                    assert(advance <==> crate::verification::ordering_is_lt(old_start.partial_cmp_spec(&old_end)));
                    assert(page_iter_start_value(old(self)) == crate::verification::addr_to_usize(old_start));
                    assert(page_iter_end_value(old(self)) == crate::verification::addr_to_usize(old_end));
                    assert(page_iter_start_value(&self) == page_iter_start_value(old(self)));
                    assert(page_iter_end_value(&self) == page_iter_end_value(old(self)));
                    assert(crate::verification::page_iter_step(
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                    assert(crate::verification::page_iter_state_valid(
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                    ));
                    assert(crate::verification::page_iter_next_postcondition(
                        true,
                        true,
                        page_iter_start_value(old(self)),
                        page_iter_end_value(old(self)),
                        page_iter_start_value(&self),
                        page_iter_end_value(&self),
                        PAGE_SIZE,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                }
            }
            result
        }
    }
}

/// A page-by-page iterator with dynamic page size.
///
/// The address type is specified by the type parameter `A`.
///
/// # Examples
///
/// ```
/// use ax_memory_addr::DynPageIter;
///
/// let mut iter = DynPageIter::<usize>::new(0x1000, 0x3000, 0x1000).unwrap();
/// assert_eq!(iter.next(), Some(0x1000));
/// assert_eq!(iter.next(), Some(0x2000));
/// assert_eq!(iter.next(), None);
///
/// assert!(DynPageIter::<usize>::new(0x1000, 0x3001, 0x1000).is_none());
/// assert!(DynPageIter::<usize>::new(0x1000, 0x3000, 0x1001).is_none());
/// ```
#[cfg_attr(feature = "verus", verus_verify)]
pub struct DynPageIter<A>
where
    A: MemoryAddr,
{
    pub(super) start: A,
    pub(super) end: A,
    pub(super) page_size: usize,
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<A> DynPageIter<A>
where
    A: MemoryAddr,
{
    /// Creates a new [`DynPageIter`].
    ///
    /// Returns `None` if `page_size` is not a power of 2, or `start` or `end`
    /// is not page-aligned.
    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => requires
                crate::verification::addr_conversion_consistent::<A>(),
            ensures
                #[verifier::proof_note("dyn_page_iter_construction_and_one_step")]
                crate::verification::page_iter_new_accepts(
                    page_size,
                    crate::verification::addr_to_usize(start),
                    crate::verification::addr_to_usize(end),
                    ret is Some,
                ),
                ret is Some ==> (
                    dyn_page_iter_start_value(&ret->0)
                        == crate::verification::addr_to_usize(start)
                    && dyn_page_iter_end_value(&ret->0)
                        == crate::verification::addr_to_usize(end)
                    && dyn_page_iter_page_size(&ret->0) == page_size
                ),
        )
    )]
    pub fn new(start: A, end: A, page_size: usize) -> Option<Self> {
        let valid_size = crate::is_power_of_two(page_size);
        if !valid_size {
            return None;
        }
        #[cfg(verus_only)]
        proof! {
            assert(valid_size == crate::verification::is_power_of_two(page_size));
        }
        let start_usize: usize = start.into();
        let end_usize: usize = end.into();
        #[cfg(verus_only)]
        proof! {
            assert(start_usize as int == crate::verification::addr_to_usize(start));
            assert(end_usize as int == crate::verification::addr_to_usize(end));
        }
        let start_aligned = crate::is_aligned(start_usize, page_size);
        let end_aligned = crate::is_aligned(end_usize, page_size);
        #[cfg(verus_only)]
        proof! {
            assert(start_aligned == (start_usize as int % page_size as int == 0));
            assert(end_aligned == (end_usize as int % page_size as int == 0));
        }
        if start_aligned && end_aligned {
            Some(Self {
                start,
                end,
                page_size,
            })
        } else {
            None
        }
    }
}

#[cfg_attr(feature = "verus", verus_verify)]
impl<A> Iterator for DynPageIter<A>
where
    A: MemoryAddr,
{
    type Item = A;

    #[cfg_attr(
        feature = "verus",
        verus_spec(
            ret => ensures
                #[verifier::proof_note("dyn_page_iter_construction_and_one_step")]
                crate::verification::page_iter_next_postcondition(
                    crate::verification::addr_conversion_consistent::<A>(),
                    crate::verification::addr_ordering_consistent::<A>(),
                    dyn_page_iter_start_value(old(self)),
                    dyn_page_iter_end_value(old(self)),
                    dyn_page_iter_start_value(final(self)),
                    dyn_page_iter_end_value(final(self)),
                    dyn_page_iter_page_size(old(self)),
                    ret is Some,
                    crate::verification::option_addr_value(ret),
                ),
                dyn_page_iter_page_size(final(self))
                    == dyn_page_iter_page_size(old(self)),
        )
    )]
    fn next(&mut self) -> Option<Self::Item> {
        let old_start = self.start;
        let old_end = self.end;
        let page_size = self.page_size;
        let advance = old_start < old_end;
        if advance {
            let start_usize: usize = old_start.into();
            #[cfg(verus_only)]
            let end_usize: usize = old_end.into();
            // Aligned start < end guarantees start + page_size <= end, so this
            // cannot wrap for any iterator built through `new`.
            let next_usize = start_usize.wrapping_add(page_size);
            let next: A = next_usize.into();
            self.start = next;
            let result = Some(old_start);
            #[cfg(verus_only)]
            proof! {
                if crate::verification::addr_conversion_consistent::<A>() {
                    assert(start_usize as int == crate::verification::addr_to_usize(old_start));
                    assert(end_usize as int == crate::verification::addr_to_usize(old_end));
                    assert(next == crate::verification::usize_to_addr::<A>(next_usize));
                    assert(crate::verification::addr_to_usize(next) == next_usize as int);
                }
                if crate::verification::addr_conversion_consistent::<A>()
                    && crate::verification::addr_ordering_consistent::<A>()
                    && crate::verification::page_iter_state_valid(
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_page_size(old(self)),
                    )
                {
                    crate::verification::lemma_addr_lt_matches(old_start, old_end);
                    assert(advance <==> crate::verification::ordering_is_lt(old_start.partial_cmp_spec(&old_end)));
                    assert(dyn_page_iter_start_value(old(self)) == start_usize as int);
                    assert(dyn_page_iter_end_value(old(self)) == end_usize as int);
                    assert(dyn_page_iter_page_size(old(self)) == page_size);
                    crate::verification::lemma_next_page_fits(
                        start_usize as int, end_usize as int, page_size as int
                    );
                    assert(next_usize as int == start_usize as int + page_size as int);
                    crate::verification::lemma_aligned_add_page_preserves_alignment(
                        start_usize as int, page_size as int
                    );
                    assert(dyn_page_iter_start_value(&self) == next_usize as int);
                    assert(dyn_page_iter_end_value(&self) == end_usize as int);
                    assert(dyn_page_iter_page_size(&self) == page_size);
                    assert(crate::verification::page_iter_step(
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                    assert(crate::verification::page_iter_state_valid(
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                    ));
                    assert(crate::verification::page_iter_next_postcondition(
                        true,
                        true,
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                }
            }
            result
        } else {
            let result = None;
            #[cfg(verus_only)]
            proof! {
                if crate::verification::addr_conversion_consistent::<A>()
                    && crate::verification::addr_ordering_consistent::<A>()
                    && crate::verification::page_iter_state_valid(
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_page_size(old(self)),
                    )
                {
                    crate::verification::lemma_addr_lt_matches(old_start, old_end);
                    assert(advance <==> crate::verification::ordering_is_lt(old_start.partial_cmp_spec(&old_end)));
                    assert(dyn_page_iter_start_value(old(self)) == crate::verification::addr_to_usize(old_start));
                    assert(dyn_page_iter_end_value(old(self)) == crate::verification::addr_to_usize(old_end));
                    assert(dyn_page_iter_page_size(old(self)) == page_size);
                    assert(dyn_page_iter_start_value(&self) == dyn_page_iter_start_value(old(self)));
                    assert(dyn_page_iter_end_value(&self) == dyn_page_iter_end_value(old(self)));
                    assert(dyn_page_iter_page_size(&self) == page_size);
                    assert(crate::verification::page_iter_step(
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                    assert(crate::verification::page_iter_state_valid(
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                    ));
                    assert(crate::verification::page_iter_next_postcondition(
                        true,
                        true,
                        dyn_page_iter_start_value(old(self)),
                        dyn_page_iter_end_value(old(self)),
                        dyn_page_iter_start_value(&self),
                        dyn_page_iter_end_value(&self),
                        page_size,
                        result is Some,
                        crate::verification::option_addr_value(result),
                    ));
                }
            }
            result
        }
    }
}

#[cfg(all(feature = "verus", verus_only))]
verus! {
pub closed spec fn page_iter_start_value<const PAGE_SIZE: usize, A: crate::MemoryAddr>(
    iter: &crate::PageIter<PAGE_SIZE, A>,
) -> int {
    crate::verification::addr_to_usize(iter.start)
}

pub closed spec fn page_iter_end_value<const PAGE_SIZE: usize, A: crate::MemoryAddr>(
    iter: &crate::PageIter<PAGE_SIZE, A>,
) -> int {
    crate::verification::addr_to_usize(iter.end)
}

pub closed spec fn dyn_page_iter_start_value<A: crate::MemoryAddr>(
    iter: &crate::DynPageIter<A>,
) -> int {
    crate::verification::addr_to_usize(iter.start)
}

pub closed spec fn dyn_page_iter_end_value<A: crate::MemoryAddr>(
    iter: &crate::DynPageIter<A>,
) -> int {
    crate::verification::addr_to_usize(iter.end)
}

pub closed spec fn dyn_page_iter_page_size<A: crate::MemoryAddr>(
    iter: &crate::DynPageIter<A>,
) -> usize {
    iter.page_size
}

impl<A, const PAGE_SIZE: usize> vstd::std_specs::iter::IteratorSpecImpl
    for PageIter<PAGE_SIZE, A>
where
    A: MemoryAddr,
{
    open spec fn obeys_prophetic_iter_laws(&self) -> bool {
        false
    }

    #[verifier::prophetic]
    open spec fn remaining(&self) -> Seq<A> {
        Seq::empty()
    }

    #[verifier::prophetic]
    open spec fn produces(&self) -> Seq<bool> {
        Seq::empty()
    }

    open spec fn decrease(&self) -> Option<nat> {
        None
    }

    open spec fn peek(&self, index: int) -> Option<A> {
        None
    }
}

impl<A> vstd::std_specs::iter::IteratorSpecImpl for DynPageIter<A>
where
    A: MemoryAddr,
{
    open spec fn obeys_prophetic_iter_laws(&self) -> bool {
        false
    }

    #[verifier::prophetic]
    open spec fn remaining(&self) -> Seq<A> {
        Seq::empty()
    }

    #[verifier::prophetic]
    open spec fn produces(&self) -> Seq<bool> {
        Seq::empty()
    }

    open spec fn decrease(&self) -> Option<nat> {
        None
    }

    open spec fn peek(&self, index: int) -> Option<A> {
        None
    }
}
}
