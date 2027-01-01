//! Each domain that supports MSI routing owns one sorted index. Taking the
//! older (ancestor) domain first serializes conflicting writes in either role.
//! IRQ readers only need the physical index, never the registry or provider.
use alloc::{sync::Arc, vec::Vec};

use ax_sync::RawSpinLock;

use super::ResolvedIrq;
use crate::irq::{HwIrq, IrqDomainId, IrqError, IrqId, domain};

/// The provider lock protects the allocation records used by validation.
/// Bind only newly reserved, masked vectors. PCI unmasks them after handler
/// installation and masks them before closing. A released vector stays masked.
pub(crate) trait RouteOwner {
    /// Check both numbers against the provider's allocations independently.
    /// The two indexes below decide whether those endpoints can form a pair.
    fn validate_route(&self, physical: IrqId, logical: IrqId) -> Result<(), IrqError>;

    fn bind_irq_route(&self, physical: IrqId, logical: IrqId) -> Result<(), IrqError> {
        self.validate_route(physical, logical)?;
        let (parent, leaf) = domain::route_pair(physical.domain, logical.domain)?;
        // Exact retries require neither allocation nor spare capacity.
        if let Some(existing) = leaf.parent(logical)? {
            return if existing == physical {
                Ok(())
            } else {
                Err(IrqError::Busy)
            };
        }
        let mut forward = parent.prepare_insert()?;
        let mut reverse = leaf.prepare_insert()?;
        let readers = Arc::new(());
        let mut p = parent.entries.lock_irqsave();
        let mut l = leaf.entries.lock_irqsave_nested(1);
        match (find(&p, physical.hwirq), find(&l, logical.hwirq)) {
            (Err(i), Err(j)) => {
                make_room(&mut p, &mut forward)?;
                make_room(&mut l, &mut reverse)?;
                p.insert(
                    i,
                    Entry {
                        key: physical.hwirq,
                        peer: logical,
                        readers: Some(readers),
                        closing: false,
                    },
                );
                l.insert(
                    j,
                    Entry {
                        key: logical.hwirq,
                        peer: physical,
                        readers: None,
                        closing: false,
                    },
                );
                Ok(())
            }
            (Ok(i), Ok(j)) if matches_pair(&p[i], &l[j], physical, logical) && !p[i].closing => {
                Ok(())
            }
            _ => Err(IrqError::Busy),
        }
    }

    /// Close both directions. Return false while a previously admitted IRQ
    /// still owns the route. The caller drops the provider lock before retrying.
    fn close_irq_route(&self, physical: IrqId, logical: IrqId) -> Result<bool, IrqError> {
        self.validate_route(physical, logical)?;
        let (parent, leaf) = domain::route_pair(physical.domain, logical.domain)?;
        let mut p = parent.entries.lock_irqsave();
        let mut l = leaf.entries.lock_irqsave_nested(1);
        let (i, j) = pair_indices(&p, &l, physical, logical)?;
        p[i].closing = true;
        l[j].closing = true;
        Ok(p[i].drained())
    }

    fn unbind_irq_route(&self, physical: IrqId, logical: IrqId) -> Result<(), IrqError> {
        // Allocation rollback can go straight to unbind for a never-enabled line.
        if !self.close_irq_route(physical, logical)? {
            return Err(IrqError::Busy);
        }
        let (parent, leaf) = domain::route_pair(physical.domain, logical.domain)?;
        let retired = {
            let mut p = parent.entries.lock_irqsave();
            let mut l = leaf.entries.lock_irqsave_nested(1);
            let (i, j) = pair_indices(&p, &l, physical, logical)?;
            if !p[i].closing || !p[i].drained() {
                return Err(IrqError::Busy);
            }
            (p.remove(i), l.remove(j))
        };
        drop(retired);
        Ok(())
    }
}

struct Entry {
    key: HwIrq,
    peer: IrqId,
    // Only forward entries admit readers. The sole Arc can be reclaimed
    // by a writer only after it has excluded new readers under this lock.
    readers: Option<Arc<()>>,
    closing: bool,
}

impl Entry {
    fn drained(&mut self) -> bool {
        self.readers.as_mut().and_then(Arc::get_mut).is_some()
    }
}

fn find(entries: &[Entry], key: HwIrq) -> Result<usize, usize> {
    entries.binary_search_by_key(&key, |entry| entry.key)
}

fn matches_pair(p: &Entry, l: &Entry, physical: IrqId, logical: IrqId) -> bool {
    p.readers.is_some() && l.readers.is_none() && p.peer == logical && l.peer == physical
}

fn pair_indices(
    p: &[Entry],
    l: &[Entry],
    physical: IrqId,
    logical: IrqId,
) -> Result<(usize, usize), IrqError> {
    let i = find(p, physical.hwirq).map_err(|_| IrqError::InvalidIrq)?;
    let j = find(l, logical.hwirq).map_err(|_| IrqError::InvalidIrq)?;
    matches_pair(&p[i], &l[j], physical, logical)
        .then_some((i, j))
        .ok_or(IrqError::InvalidIrq)
}

#[derive(Clone)]
pub(crate) struct DynamicRoutes {
    domain: IrqDomainId,
    entries: Arc<RawSpinLock<Vec<Entry>>>,
}

impl DynamicRoutes {
    pub(crate) fn new(domain: IrqDomainId) -> Self {
        Self {
            domain,
            entries: Arc::new(RawSpinLock::new_initialized(Vec::new())),
        }
    }

    pub(crate) fn for_provider(parent: IrqDomainId, leaf: IrqDomainId) -> Result<Self, IrqError> {
        domain::enable_routes(leaf)?;
        domain::enable_routes(parent)
    }

    /// Called through the published controller reference even during teardown.
    pub(crate) fn resolve(&self, physical: IrqId) -> Option<ResolvedIrq> {
        if physical.domain != self.domain {
            return Some(ResolvedIrq::direct(physical));
        }
        let entries = self.entries.lock_irqsave();
        let Ok(i) = find(&entries, physical.hwirq) else {
            return Some(ResolvedIrq::direct(physical));
        };
        let entry = &entries[i];
        if entry.closing {
            return None;
        }
        let Some(readers) = &entry.readers else {
            return Some(ResolvedIrq::direct(physical));
        };
        Some(ResolvedIrq {
            id: entry.peer,
            _reader: Some(readers.clone()),
        })
    }

    pub(super) fn parent(&self, logical: IrqId) -> Result<Option<IrqId>, IrqError> {
        let entries = self.entries.lock_irqsave();
        let Ok(i) = find(&entries, logical.hwirq) else {
            return Ok(None);
        };
        // A bound physical input is not an independent registration key.
        // Only its final logical leaf may obtain a controller operation.
        if entries[i].closing || entries[i].readers.is_some() {
            return Err(IrqError::Busy);
        }
        Ok(Some(entries[i].peer))
    }

    fn prepare_insert(&self) -> Result<Vec<Entry>, IrqError> {
        let (len, capacity) = {
            let entries = self.entries.lock_irqsave();
            (entries.len(), entries.capacity())
        };
        let mut spare = Vec::new();
        if len == capacity {
            spare
                .try_reserve_exact(len.saturating_mul(2).max(4))
                .map_err(|_| IrqError::NoMemory)?;
        }
        Ok(spare)
    }
}

// A concurrent insert may consume the prepared capacity. Refuse to grow in
// the critical section. The caller drops old buffers after both guards.
fn make_room(entries: &mut Vec<Entry>, spare: &mut Vec<Entry>) -> Result<(), IrqError> {
    if entries.len() == entries.capacity() {
        if spare.capacity() <= entries.len() {
            return Err(IrqError::Busy);
        }
        spare.append(entries);
        core::mem::swap(entries, spare);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use rdrive::DeviceId;

    use super::*;
    use crate::irq::{IrqDomainKind, parent_irq_for_leaf, register_child, register_root};

    struct Allocations([IrqId; 5]);

    impl RouteOwner for Allocations {
        fn validate_route(&self, physical: IrqId, logical: IrqId) -> Result<(), IrqError> {
            (self.0.contains(&physical) && self.0.contains(&logical))
                .then_some(())
                .ok_or(IrqError::InvalidIrq)
        }
    }

    fn hierarchy() -> Allocations {
        domain::reset_for_test();
        let root = register_root(DeviceId::new(), IrqDomainKind::AArch64Gic, None).unwrap();
        let middle = register_child(DeviceId::new(), root, IrqDomainKind::MsiParent, None).unwrap();
        let leaf = register_child(DeviceId::new(), middle, IrqDomainKind::PciMsix, None).unwrap();
        DynamicRoutes::for_provider(root, leaf).unwrap();
        domain::enable_routes(middle).unwrap();
        Allocations([
            IrqId::new(root, HwIrq(8192)),
            IrqId::new(middle, HwIrq(7)),
            IrqId::new(leaf, HwIrq(0)),
            IrqId::new(root, HwIrq(8193)),
            IrqId::new(leaf, HwIrq(1)),
        ])
    }

    #[test]
    fn irq_routes_resolve_parent_lpi_to_leaf_irq_and_can_be_removed() {
        let _guard = domain::TEST_LOCK.lock().unwrap();
        let owner = hierarchy();
        let [parent, middle, leaf, other_parent, other_leaf] = owner.0;
        let resolve = |id: IrqId| domain::routes(id.domain).unwrap().resolve(id).unwrap().id;
        for (first, second) in [
            ((parent, middle), (middle, leaf)),
            ((middle, leaf), (parent, middle)),
        ] {
            owner.bind_irq_route(first.0, first.1).unwrap();
            assert_eq!(
                owner.bind_irq_route(second.0, second.1),
                Err(IrqError::Busy)
            );
            assert_eq!(resolve(first.0), first.1);
            assert_eq!(parent_irq_for_leaf(first.1), Some(first.0));
            owner.unbind_irq_route(first.0, first.1).unwrap();
        }
        assert_eq!(resolve(parent), parent);
        owner.bind_irq_route(parent, leaf).unwrap();
        // Another MSI provider shares the existing root. Reopening a
        // route table cannot replace the live mapping or destroy a spare
        // backend under the domain lock.
        let again = DynamicRoutes::for_provider(parent.domain, leaf.domain).unwrap();
        assert_eq!(again.resolve(parent).unwrap().id, leaf);
        assert_eq!(owner.bind_irq_route(parent, leaf), Ok(()));
        assert_eq!(
            owner.bind_irq_route(parent, other_leaf),
            Err(IrqError::Busy)
        );
        assert_eq!(
            owner.bind_irq_route(other_parent, leaf),
            Err(IrqError::Busy)
        );
        assert_eq!(
            owner.unbind_irq_route(parent, other_leaf),
            Err(IrqError::InvalidIrq)
        );
        assert_eq!(resolve(parent), leaf);
        assert_eq!(parent_irq_for_leaf(leaf), Some(parent));
        owner.unbind_irq_route(parent, leaf).unwrap();
        assert_eq!(resolve(parent), parent);
        assert_eq!(parent_irq_for_leaf(leaf), None);
        assert_eq!(
            owner.unbind_irq_route(parent, leaf),
            Err(IrqError::InvalidIrq)
        );
    }

    #[test]
    fn rejects_invalid_endpoints_and_non_ancestors_before_publication() {
        let _guard = domain::TEST_LOCK.lock().unwrap();
        let mut owner = hierarchy();
        let [root, _, leaf, _, sibling] = owner.0;
        let other = register_root(DeviceId::new(), IrqDomainKind::X86Msi, None).unwrap();
        domain::enable_routes(other).unwrap();
        let foreign = IrqId::new(other, root.hwirq);
        owner.0[3] = foreign;
        for (p, l) in [
            (root, root),
            (leaf, sibling),
            (leaf, root),
            (foreign, leaf),
            (IrqId::new(root.domain, HwIrq(9)), leaf),
            (root, IrqId::new(leaf.domain, HwIrq(42))),
            (IrqId::new(IrqDomainId(600), root.hwirq), leaf),
        ] {
            assert_eq!(owner.bind_irq_route(p, l), Err(IrqError::InvalidIrq));
        }
        assert_eq!(parent_irq_for_leaf(leaf), None);
    }

    #[test]
    fn control_cannot_outlive_a_recycled_vector() {
        let _guard = domain::TEST_LOCK.lock().unwrap();
        let owner = hierarchy();
        let [parent, _, leaf, _, next] = owner.0;
        owner.bind_irq_route(parent, leaf).unwrap();
        // The physical number is already owned by the leaf. Registering
        // another descriptor for it would alias the same controller route.
        let physical_control = crate::irq::route::with_control_target(parent, Ok);
        crate::irq::route::with_control_target(leaf, |target| {
            assert_eq!(target, parent);
            assert_eq!(owner.close_irq_route(parent, leaf), Ok(false));
            assert_eq!(owner.bind_irq_route(parent, next), Err(IrqError::Busy));
            Ok(())
        })
        .unwrap();
        owner.unbind_irq_route(parent, leaf).unwrap();
        owner.bind_irq_route(parent, next).unwrap();
        assert_eq!(parent_irq_for_leaf(leaf), None);
        assert_eq!(parent_irq_for_leaf(next), Some(parent));
        owner.unbind_irq_route(parent, next).unwrap();
        drop(_guard);
        assert_eq!(physical_control, Err(IrqError::Busy));
    }

    #[test]
    fn closing_excludes_new_readers_and_drains_the_original_dispatch() {
        let _guard = domain::TEST_LOCK.lock().unwrap();
        let owner = hierarchy();
        let [physical, _, logical, _, replacement] = owner.0;
        let routes = domain::routes(physical.domain).unwrap();
        owner.bind_irq_route(physical, logical).unwrap();
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                let active = routes.resolve(physical);
                let context = crate::host_sync::last_acquire_context();
                barrier.wait();
                barrier.wait();
                assert_eq!(context, Some(ax_sync::context::CONTEXT_PREEMPT_IRQSAVE));
                assert_eq!(active.unwrap().id, logical);
            });
            barrier.wait();
            let drained = owner.close_irq_route(physical, logical);
            let excluded = routes.resolve(physical).is_none();
            let unbind = owner.unbind_irq_route(physical, logical);
            let rebind = owner.bind_irq_route(physical, replacement);
            // Release the reader before assertions so a regression cannot
            // leave either participant waiting at the second barrier.
            barrier.wait();
            assert_eq!(drained, Ok(false));
            assert!(excluded);
            assert_eq!(unbind, Err(IrqError::Busy));
            assert_eq!(rebind, Err(IrqError::Busy));
        });
        owner.unbind_irq_route(physical, logical).unwrap();
        owner.bind_irq_route(physical, replacement).unwrap();
        assert_eq!(routes.resolve(physical).unwrap().id, replacement);
        assert_eq!(parent_irq_for_leaf(logical), None);
        assert_eq!(parent_irq_for_leaf(replacement), Some(physical));
    }
}
