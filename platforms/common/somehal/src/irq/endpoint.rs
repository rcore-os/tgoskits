//! Immutable per-CPU endpoint tables.
//!
//! Architecture backends collect CPU-local interrupt endpoints while probing.
//! The builder accepts one endpoint per logical CPU slot and freezes into a
//! read-only table before any hard-IRQ path can observe it. A bound slot is
//! never replaced, so a duplicate controller cannot silently win a CPU.

use alloc::{boxed::Box, vec::Vec};

/// Failure to bind one endpoint into a CPU slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CpuEndpointBindError {
    /// The logical CPU index does not fit the table.
    CpuOutOfRange { cpu_idx: usize },
    /// The slot already holds an endpoint.
    AlreadyBound { cpu_idx: usize },
}

/// Build-time table of CPU endpoints.
///
/// Only probing/finalizing code holds a builder. Once frozen, callers can only
/// read the table; there is no mutable accessor or writable slice view.
pub(crate) struct CpuEndpointsBuilder<T> {
    entries: Vec<Option<T>>,
}

impl<T> CpuEndpointsBuilder<T> {
    /// Creates a table with one empty slot per logical CPU.
    pub(crate) fn new(cpu_count: usize) -> Self {
        Self {
            entries: (0..cpu_count).map(|_| None).collect(),
        }
    }

    /// Binds `endpoint` to an empty CPU slot.
    ///
    /// An out-of-range index or an already-bound slot returns an error without
    /// modifying the existing endpoint.
    pub(crate) fn bind(&mut self, cpu_idx: usize, endpoint: T) -> Result<(), CpuEndpointBindError> {
        let slot = self
            .entries
            .get_mut(cpu_idx)
            .ok_or(CpuEndpointBindError::CpuOutOfRange { cpu_idx })?;
        if slot.is_some() {
            return Err(CpuEndpointBindError::AlreadyBound { cpu_idx });
        }
        *slot = Some(endpoint);
        Ok(())
    }

    #[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
    pub(crate) fn is_bound(&self, cpu_idx: usize) -> bool {
        self.entries.get(cpu_idx).is_some_and(Option::is_some)
    }

    /// Freezes the collected slots into an immutable table.
    pub(crate) fn freeze(self) -> CpuEndpoints<T> {
        CpuEndpoints {
            entries: self.entries.into_boxed_slice(),
        }
    }
}

/// Frozen per-CPU endpoint table.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct CpuEndpoints<T> {
    entries: Box<[Option<T>]>,
}

impl<T> CpuEndpoints<T> {
    /// Returns the endpoint bound to `cpu_idx`, if any.
    pub(crate) fn get(&self, cpu_idx: usize) -> Option<&T> {
        self.entries.get(cpu_idx).and_then(Option::as_ref)
    }

    /// Returns the number of CPU slots, including empty slots.
    #[cfg(any(test, target_arch = "riscv64"))]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
impl<T> CpuEndpoints<T> {
    /// Converts bound logical indices, never hardware context ordinals.
    pub(crate) fn bound_cpus(&self) -> Result<super::CpuMask, super::IrqError> {
        super::CpuMask::try_from_cpus(self.iter().map(|(cpu, _)| super::CpuId(cpu)))
    }

    /// Returns whether at least one slot holds an endpoint.
    ///
    /// A table sized for the logical CPU count can still have every slot
    /// unbound; that is not a usable topology.
    pub(crate) fn has_bound(&self) -> bool {
        self.entries.iter().any(Option::is_some)
    }

    /// Iterates over bound slots in logical CPU order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (usize, &T)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(cpu_idx, endpoint)| endpoint.as_ref().map(|endpoint| (cpu_idx, endpoint)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use ax_lazyinit::OnceLock;

    use super::*;

    #[test]
    fn bind_rejects_out_of_range_cpu_without_growing_the_table() {
        let mut builder = CpuEndpointsBuilder::new(2);

        assert_eq!(
            builder.bind(2, 42),
            Err(CpuEndpointBindError::CpuOutOfRange { cpu_idx: 2 })
        );
        let table = builder.freeze();
        assert_eq!(table.len(), 2);
        assert!(table.get(2).is_none());
    }

    #[test]
    fn sparse_mask_rejects_an_unrepresentable_endpoint() {
        let mut builder = CpuEndpointsBuilder::new(super::super::CpuMask::CAPACITY + 1);
        builder.bind(1, 7).unwrap();
        builder.bind(super::super::CpuMask::CAPACITY, 3).unwrap();
        assert_eq!(
            builder.freeze().bound_cpus(),
            Err(super::super::IrqError::InvalidCpu)
        );
    }

    #[test]
    fn bound_slot_is_never_replaced() {
        let mut builder = CpuEndpointsBuilder::new(1);
        builder.bind(0, 7).unwrap();

        assert_eq!(
            builder.bind(0, 9),
            Err(CpuEndpointBindError::AlreadyBound { cpu_idx: 0 })
        );
        assert_eq!(builder.freeze().get(0), Some(&7));
    }

    #[test]
    fn freeze_preserves_empty_slots_and_iteration_order() {
        let mut builder = CpuEndpointsBuilder::new(3);
        builder.bind(0, 10).unwrap();
        builder.bind(2, 30).unwrap();

        let table = builder.freeze();

        // A reader must not see a published value while the initializer is
        // still running. This is the publication guarantee `OnceLock` provides
        // and `StaticCell::init` did not: it set its ready flag before writing.
        let cell = OnceLock::new();
        let initializer_entered = Barrier::new(2);
        let release_initializer = Barrier::new(2);
        std::thread::scope(|scope| {
            let cell = &cell;
            let initializer_entered = &initializer_entered;
            let release_initializer = &release_initializer;
            scope.spawn(move || {
                cell.call_once(|| {
                    initializer_entered.wait();
                    release_initializer.wait();
                    table
                });
            });

            initializer_entered.wait();
            // Read before release, but assert after release so a defective
            // implementation fails instead of leaving the initializer blocked.
            let unpublished_while_initializing = cell.get().is_none();
            release_initializer.wait();
            assert!(
                unpublished_while_initializing,
                "OnceLock published a value while its initializer was paused"
            );
        });

        let table = cell.get().expect("initializer must publish the table");
        assert!(table.has_bound());
        assert_eq!(table.get(0), Some(&10));
        assert_eq!(table.get(1), None);
        assert_eq!(table.get(2), Some(&30));
        assert_eq!(table.iter().collect::<Vec<_>>(), vec![(0, &10), (2, &30)]);
    }

    #[test]
    fn cpu_sized_table_without_bindings_has_no_bound_endpoint() {
        let table = CpuEndpointsBuilder::<u8>::new(4).freeze();

        assert!(!table.has_bound());
        assert!(table.iter().next().is_none());
    }
}
