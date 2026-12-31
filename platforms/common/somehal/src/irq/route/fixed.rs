//! Immutable one-to-one routes between two boot domains.
use alloc::{boxed::Box, vec::Vec};

use crate::irq::{HwIrq, IrqDomainId, IrqError, IrqId, domain};

struct Index {
    domain: IrqDomainId,
    entries: Box<[(HwIrq, IrqId)]>,
}

impl Index {
    fn freeze(domain: IrqDomainId, mut entries: Vec<(HwIrq, IrqId)>) -> Result<Self, IrqError> {
        entries.sort_unstable_by_key(|(key, _)| *key);
        // Repeating the exact pair is harmless. A remaining duplicate key
        // would instead route one endpoint to two different peers.
        entries.dedup();
        if entries.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(IrqError::Busy);
        }
        Ok(Self {
            domain,
            entries: entries.into_boxed_slice(),
        })
    }

    fn get(&self, irq: IrqId) -> Option<IrqId> {
        if self.domain != irq.domain {
            return None;
        }
        let i = self
            .entries
            .binary_search_by_key(&irq.hwirq, |(key, _)| *key)
            .ok()?;
        Some(self.entries[i].1)
    }
}

pub(crate) struct FixedRoutes {
    forward: Index,
    reverse: Index,
}

impl FixedRoutes {
    /// Both IRQ numbers come from the controller's checked line conversion.
    pub(crate) fn freeze(
        physical: IrqDomainId,
        logical: IrqDomainId,
        lines: impl IntoIterator<Item = Result<(HwIrq, HwIrq), IrqError>>,
    ) -> Result<Self, IrqError> {
        domain::check_ancestor(physical, logical)?;
        let mut forward = Vec::new();
        let mut reverse = Vec::new();
        for pair in lines {
            let (source, target) = pair?;
            forward.push((source, IrqId::new(logical, target)));
            reverse.push((target, IrqId::new(physical, source)));
        }
        Ok(Self {
            forward: Index::freeze(physical, forward)?,
            reverse: Index::freeze(logical, reverse)?,
        })
    }

    pub(crate) fn resolve(&self, physical: IrqId) -> IrqId {
        self.forward.get(physical).unwrap_or(physical)
    }

    pub(crate) fn parent(&self, logical: IrqId) -> Option<IrqId> {
        self.reverse.get(logical)
    }
}

#[cfg(test)]
mod tests {
    use rdrive::DeviceId;

    use super::*;
    use crate::irq::{IrqDomainKind, register_child, register_root};

    #[test]
    fn frozen_routes_preserve_unmapped_vectors_and_reject_aliases() {
        let _guard = domain::TEST_LOCK.lock().unwrap();
        domain::reset_for_test();
        let parent = register_root(DeviceId::new(), IrqDomainKind::LoongArchEioIntc, None).unwrap();
        let leaf = register_child(
            DeviceId::new(),
            parent,
            IrqDomainKind::LoongArchPchPic,
            None,
        )
        .unwrap();
        let line = |a, b| Ok((HwIrq(a), HwIrq(b)));
        let routes = FixedRoutes::freeze(
            parent,
            leaf,
            [line(25, 1), line(28, 4), line(24, 0), line(25, 1)],
        )
        .expect("an identical physical/logical pair is idempotent");
        let physical = IrqId::new(parent, HwIrq(25));
        let logical = IrqId::new(leaf, HwIrq(1));
        assert_eq!(routes.resolve(physical), logical);
        assert_eq!(routes.parent(logical), Some(physical));
        let unbound = IrqId::new(parent, HwIrq(1));
        assert_eq!(routes.resolve(unbound), unbound);
        assert_eq!(routes.parent(unbound), None);
        assert!(matches!(
            FixedRoutes::freeze(leaf, parent, [line(4, 0)]),
            Err(IrqError::InvalidIrq)
        ));
        for conflict in [line(4, 1), line(5, 0)] {
            assert!(matches!(
                FixedRoutes::freeze(parent, leaf, [line(4, 0), conflict]),
                Err(IrqError::Busy)
            ));
        }
    }
}
