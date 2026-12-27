//! Address-space page-table concurrency domains.
//!
//! VMA publication and page-table mutation have different sleep rules.  The
//! domain below allows independent single-stripe mutations and serializes
//! wider updates without nesting a lock per stripe. It does not own the hardware
//! page table; [`AddrSpace`](super::AddrSpace) remains the owner of the
//! materialized root.

use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_runtime::task::sync::{RawSpinRwLockIrqSaveReadGuard, RawSpinRwLockIrqSaveWriteGuard};
use heapless::Vec as InlineVec;

use crate::sync::{RawSpinLock, RawSpinLockGuard, RawSpinLockIrqSaveGuard, RawSpinRwLock};

/// Number of fixed PTE stripes.  A power of two keeps the index operation
/// cheap while making the lock order deterministic across architectures.
pub const PTE_STRIPE_COUNT: usize = 64;

/// Lock set for PTE updates and page-table structure updates.
pub struct PageTableDomain {
    range_gate: RawSpinRwLock<()>,
    stripes: [RawSpinLock<()>; PTE_STRIPE_COUNT],
    structure: RawSpinLock<()>,
}

impl PageTableDomain {
    pub fn new() -> Self {
        Self {
            range_gate: RawSpinRwLock::new(()),
            stripes: core::array::from_fn(|_| RawSpinLock::new(())),
            structure: RawSpinLock::new(()),
        }
    }

    /// Returns the stripe owning the base page containing `address`.
    pub fn stripe_index(&self, address: VirtAddr) -> usize {
        (address.as_usize() / PAGE_SIZE_4K) & (PTE_STRIPE_COUNT - 1)
    }

    fn stripe_probe_count(range: VirtAddrRange) -> usize {
        if range.is_empty() {
            return 0;
        }

        let first_page = range.start.align_down_4k();
        let covered_bytes = range.end.as_usize() - first_page.as_usize();
        let page_count =
            covered_bytes / PAGE_SIZE_4K + usize::from(!covered_bytes.is_multiple_of(PAGE_SIZE_4K));
        // Stripe ownership repeats after one complete stripe period. Once a
        // range spans that period, probing more pages cannot add another lock.
        page_count.min(PTE_STRIPE_COUNT)
    }

    /// Computes the ordered, de-duplicated stripes touched by a range.
    pub fn stripe_indices(&self, range: VirtAddrRange) -> InlineVec<usize, PTE_STRIPE_COUNT> {
        let probe_count = Self::stripe_probe_count(range);
        if probe_count == 0 {
            return InlineVec::new();
        }
        let mut result = InlineVec::new();
        let first_stripe = self.stripe_index(range.start.align_down_4k());
        for offset in 0..probe_count {
            if result
                .push((first_stripe + offset) & (PTE_STRIPE_COUNT - 1))
                .is_err()
            {
                unreachable!("stripe probe count is bounded by PTE_STRIPE_COUNT");
            }
        }
        result.sort_unstable();
        result
    }

    /// Excludes competing PTE updates over `range`.
    ///
    /// The returned cursor is intentionally a capability rather than a page
    /// table reference.  It can be held while a bounded PTE operation runs, but
    /// it does not expose any API for file I/O or user memory access.
    pub fn lock_range(&self, range: VirtAddrRange) -> PteStripeCursor<'_> {
        self.lock_ranges(core::slice::from_ref(&range))
    }

    /// Protects the union of all ranges, including both ends of a move.
    ///
    /// Take the structure lock first if needed. Decide the mode before
    /// acquisition: a writer excludes every single-stripe reader and other
    /// writers without upgrading or taking a second stripe.
    pub fn lock_ranges(&self, ranges: &[VirtAddrRange]) -> PteStripeCursor<'_> {
        let mut indices = InlineVec::<usize, PTE_STRIPE_COUNT>::new();
        for range in ranges {
            for index in self.stripe_indices(*range) {
                if !indices.contains(&index) && indices.push(index).is_err() {
                    unreachable!("there are only PTE_STRIPE_COUNT distinct stripes");
                }
            }
        }
        indices.sort_unstable();
        let guard = match indices.as_slice() {
            [] => PteGuard::Empty,
            [index] => {
                let gate = self.range_gate.read_irqsave();
                PteGuard::Single {
                    _stripe: self.stripes[*index].lock(),
                    _gate: gate,
                }
            }
            _ => PteGuard::Multiple {
                _gate: self.range_gate.write_irqsave(),
            },
        };
        PteStripeCursor {
            indices,
            _guard: guard,
        }
    }

    /// Acquires the independent structure lock used when intermediate page
    /// table nodes are attached or detached.
    pub fn lock_structure(&self) -> StructureCursor<'_> {
        StructureCursor {
            _guard: self.structure.lock_irqsave(),
        }
    }
}

impl Default for PageTableDomain {
    fn default() -> Self {
        Self::new()
    }
}

/// Proof that the requested stripes are protected as one operation.
pub struct PteStripeCursor<'a> {
    indices: InlineVec<usize, PTE_STRIPE_COUNT>,
    _guard: PteGuard<'a>,
}

enum PteGuard<'a> {
    Empty,
    Single {
        // Fields drop in declaration order. Release the stripe before the
        // read guard permits a range writer and restores the entry IRQ state.
        _stripe: RawSpinLockGuard<'a, ()>,
        _gate: RawSpinRwLockIrqSaveReadGuard<'a, ()>,
    },
    Multiple {
        _gate: RawSpinRwLockIrqSaveWriteGuard<'a, ()>,
    },
}

impl PteStripeCursor<'_> {
    pub fn stripe_indices(&self) -> &[usize] {
        &self.indices
    }
}

/// Capability for page-table intermediate-node operations.
pub struct StructureCursor<'a> {
    _guard: RawSpinLockIrqSaveGuard<'a, ()>,
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn stripe_lock_order_is_stable_and_unique() {
        let domain = PageTableDomain::new();
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(0x1000), 0x20_0000);
        let cursor = domain.lock_range(range);
        assert!(
            cursor
                .stripe_indices()
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );
        assert!(!cursor.stripe_indices().is_empty());
    }

    #[test]
    fn one_page_only_takes_one_stripe() {
        let domain = PageTableDomain::new();
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(0x4000), PAGE_SIZE_4K);
        let cursor = domain.lock_range(range);
        assert_eq!(cursor.stripe_indices(), &[4]);
        assert!(domain.range_gate.try_write_irqsave().is_none());
        assert!(domain.stripes[4].try_lock().is_none());
        assert!(domain.stripes[5].try_lock().is_some());
        drop(cursor);
        assert!(domain.range_gate.try_write_irqsave().is_some());
    }

    #[test]
    fn huge_lazy_range_has_bounded_stripe_probe_count() {
        let range = VirtAddrRange::from_start_size(VirtAddr::from_usize(0x1000), 1usize << 40);

        assert_eq!(
            PageTableDomain::stripe_probe_count(range),
            PTE_STRIPE_COUNT,
            "stripe discovery must not inspect more than one complete stripe period",
        );

        let domain = PageTableDomain::new();
        assert!(
            domain
                .stripe_indices(range)
                .iter()
                .copied()
                .eq(0..PTE_STRIPE_COUNT)
        );
    }

    #[test]
    fn unaligned_empty_range_takes_no_stripe() {
        let address = VirtAddr::from_usize(0x1234);
        let range = VirtAddrRange::new(address, address);

        assert_eq!(PageTableDomain::stripe_probe_count(range), 0);
        assert!(PageTableDomain::new().stripe_indices(range).is_empty());
    }
}

#[cfg(all(test, axtest))]
mod axtests {
    use ax_runtime::hal::cpu::interrupt::irqs_enabled;

    use super::*;

    #[axtest::axtest]
    fn dropping_multiple_pte_stripes_restores_irq_state() {
        assert!(irqs_enabled(), "axtest must enter with local IRQs enabled");
        let domain = PageTableDomain::new();
        {
            let cursor = domain.lock_range(VirtAddrRange::from_start_size(
                VirtAddr::from_usize(0),
                PAGE_SIZE_4K * 2,
            ));
            assert_eq!(cursor.stripe_indices(), &[0, 1]);
            assert!(domain.range_gate.try_read_irqsave().is_none());
            assert!(!irqs_enabled());
        }
        assert!(
            irqs_enabled(),
            "dropping a range guard must restore the entry IRQ state"
        );
    }
}
