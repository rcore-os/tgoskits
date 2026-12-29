//! Priority and location index for deliveries outside the hardware LRs.

use alloc::{vec, vec::Vec};

use super::QueuedDelivery;
use crate::{IntId, InterruptState, ListRegisterBacking, LpiId, Priority};

const PRIORITY_VALUES: usize = 256;
const BUCKETS: usize = 4 * PRIORITY_VALUES;
const BITMAP_WORDS: usize = BUCKETS / u64::BITS as usize;

#[derive(Clone, Copy, Default)]
struct Bucket {
    first: Option<usize>,
    last: Option<usize>,
}

#[derive(Clone, Copy)]
struct Node {
    delivery: QueuedDelivery,
    priority: Priority,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Growth prepared by the ITS control plane before taking the delivery lock.
pub(crate) struct DeliveryStorage {
    nodes: Vec<Option<Node>>,
    lpi_slots: Vec<(LpiId, usize)>,
}

impl DeliveryStorage {
    pub(super) fn reserve(slots: usize, lpis: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(slots),
            lpi_slots: Vec::with_capacity(lpis),
        }
    }
}

/// Fixed IDs map directly to slots. ITS installation assigns an LPI a stable
/// slot, even if a later registration sorts before it in the lookup table.
/// Links and bitmaps use only those slot indices and survive storage growth.
pub(super) struct DeliveryIndex {
    fixed_slots: usize,
    priority_shift: u32,
    storage: DeliveryStorage,
    buckets: Vec<Bucket>,
    ready: [u64; BITMAP_WORDS],
    ready_words: u16,
    pending: usize,
    active: usize,
    active_pending: usize,
}

impl DeliveryIndex {
    pub(super) fn new(spi_count: usize, priority_bits: u8) -> Self {
        let fixed_slots = 32 + spi_count;
        let priority_shift = u32::from(8 - priority_bits.clamp(1, 8));
        Self {
            fixed_slots,
            priority_shift,
            storage: DeliveryStorage {
                nodes: vec![None; fixed_slots],
                lpi_slots: Vec::new(),
            },
            buckets: vec![Bucket::default(); BUCKETS >> priority_shift],
            ready: [0; BITMAP_WORDS],
            ready_words: 0,
            pending: 0,
            active: 0,
            active_pending: 0,
        }
    }

    pub(super) fn slots(&self) -> usize {
        self.storage.nodes.len()
    }

    pub(super) fn can_install(&self, capacity: &DeliveryStorage, additional: usize) -> bool {
        capacity.nodes.capacity() >= self.slots() + additional
            && capacity.lpi_slots.capacity() >= self.storage.lpi_slots.len() + additional
    }

    pub(super) fn replace_storage(&mut self, storage: &mut DeliveryStorage) -> DeliveryStorage {
        core::mem::swap(&mut self.storage.nodes, &mut storage.nodes);
        core::mem::swap(&mut self.storage.lpi_slots, &mut storage.lpi_slots);
        self.storage.nodes.append(&mut storage.nodes);
        self.storage.lpi_slots.append(&mut storage.lpi_slots);
        DeliveryStorage {
            nodes: core::mem::take(&mut storage.nodes),
            lpi_slots: core::mem::take(&mut storage.lpi_slots),
        }
    }

    pub(super) fn install_lpi(&mut self, id: LpiId) {
        let index = self
            .lpi_position(id)
            .expect_err("new LPI must not have a delivery slot");
        let slot = self.slots();
        self.storage.nodes.push(None);
        self.storage.lpi_slots.insert(index, (id, slot));
    }

    fn lpi_position(&self, id: LpiId) -> Result<usize, usize> {
        self.storage
            .lpi_slots
            .binary_search_by_key(&id, |entry| entry.0)
    }

    fn slot(&self, intid: IntId) -> Option<usize> {
        match intid {
            IntId::Lpi(id) => Some(self.storage.lpi_slots[self.lpi_position(id).ok()?].1),
            _ => {
                let slot = intid.raw() as usize;
                (slot < self.fixed_slots).then_some(slot)
            }
        }
    }

    /// Buckets sort Pending before Active, then by effective priority and
    /// backing. The FIFO links preserve equal-priority insertion order.
    pub(super) fn rank(&self, delivery: QueuedDelivery, priority: Priority) -> usize {
        let active = usize::from(delivery.state() != InterruptState::Pending);
        let priority = usize::from(priority.raw());
        let software = usize::from(delivery.backing() == ListRegisterBacking::Software);
        (((active * PRIORITY_VALUES + priority) >> self.priority_shift) * 2) + software
    }

    pub(super) const fn pending(&self) -> usize {
        self.pending
    }

    pub(super) const fn has_pending(&self) -> bool {
        self.pending != 0 || self.active_pending != 0
    }

    pub(super) const fn has_active(&self) -> bool {
        self.active != 0
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.ready_words == 0
    }

    pub(super) fn get(&self, intid: IntId) -> Option<QueuedDelivery> {
        Some(self.storage.nodes[self.slot(intid)?]?.delivery)
    }

    pub(super) fn contains_slot(&self, intid: IntId) -> bool {
        self.slot(intid).is_some()
    }

    pub(super) fn push(&mut self, delivery: QueuedDelivery, priority: Priority, front: bool) {
        let slot = self.slot(delivery.intid()).expect("prepared delivery slot");
        debug_assert!(self.storage.nodes[slot].is_none());
        let rank = self.rank(delivery, priority);
        let bucket = &mut self.buckets[rank];
        let (prev, next) = if front {
            (None, bucket.first)
        } else {
            (bucket.last, None)
        };
        match prev {
            Some(prev) => self.storage.nodes[prev].as_mut().unwrap().next = Some(slot),
            None => bucket.first = Some(slot),
        }
        match next {
            Some(next) => self.storage.nodes[next].as_mut().unwrap().prev = Some(slot),
            None => bucket.last = Some(slot),
        }
        self.storage.nodes[slot] = Some(Node {
            delivery,
            priority,
            prev,
            next,
        });
        let word = rank / u64::BITS as usize;
        self.ready[word] |= 1 << (rank % u64::BITS as usize);
        self.ready_words |= 1 << word;
        self.count(delivery.state(), true);
    }

    fn count(&mut self, state: InterruptState, added: bool) {
        fn update(value: &mut usize, added: bool) {
            if added {
                *value += 1;
            } else {
                *value -= 1;
            }
        }
        match state {
            InterruptState::Pending => update(&mut self.pending, added),
            InterruptState::Active => update(&mut self.active, added),
            InterruptState::ActivePending => {
                update(&mut self.active, added);
                update(&mut self.active_pending, added);
            }
            InterruptState::Inactive => {}
        }
    }

    fn remove_slot(&mut self, slot: usize) -> Option<Node> {
        let node = self.storage.nodes[slot].take()?;
        let rank = self.rank(node.delivery, node.priority);
        let bucket = &mut self.buckets[rank];
        match node.prev {
            Some(prev) => self.storage.nodes[prev].as_mut().unwrap().next = node.next,
            None => bucket.first = node.next,
        }
        match node.next {
            Some(next) => self.storage.nodes[next].as_mut().unwrap().prev = node.prev,
            None => bucket.last = node.prev,
        }
        if bucket.first.is_none() {
            let word = rank / u64::BITS as usize;
            self.ready[word] &= !(1 << (rank % u64::BITS as usize));
            if self.ready[word] == 0 {
                self.ready_words &= !(1 << word);
            }
        }
        self.count(node.delivery.state(), false);
        Some(node)
    }

    pub(super) fn remove(&mut self, intid: IntId) -> Option<QueuedDelivery> {
        Some(self.remove_slot(self.slot(intid)?)?.delivery)
    }

    pub(super) fn update(
        &mut self,
        intid: IntId,
        update: impl FnOnce(&mut QueuedDelivery, &mut Priority),
    ) {
        let Some(slot) = self.slot(intid) else {
            return;
        };
        let Some(node) = self.storage.nodes[slot] else {
            return;
        };
        let mut delivery = node.delivery;
        let mut priority = node.priority;
        update(&mut delivery, &mut priority);
        if delivery.state() == InterruptState::Inactive {
            self.remove_slot(slot);
        } else if self.rank(delivery, priority) == self.rank(node.delivery, node.priority) {
            self.count(node.delivery.state(), false);
            self.count(delivery.state(), true);
            self.storage.nodes[slot] = Some(Node {
                delivery,
                priority,
                ..node
            });
        } else {
            self.remove_slot(slot);
            self.push(delivery, priority, false);
        }
    }

    fn first_from(&self, first: usize) -> Option<usize> {
        let word = first / u64::BITS as usize;
        let shift = first % u64::BITS as usize;
        let current = self.ready[word] & (u64::MAX << shift);
        if current != 0 {
            let bucket = word * u64::BITS as usize + current.trailing_zeros() as usize;
            return self.buckets[bucket].first;
        }
        // Widen so shifting past the final L0 word yields an empty mask.
        let next = u32::from(self.ready_words) & (u32::MAX << (word + 1));
        if next == 0 {
            return None;
        }
        let word = next.trailing_zeros() as usize;
        let bucket = word * u64::BITS as usize + self.ready[word].trailing_zeros() as usize;
        self.buckets[bucket].first
    }

    pub(super) fn best_pending(&self) -> Option<(QueuedDelivery, Priority)> {
        if self.pending == 0 {
            return None;
        }
        let node = self.storage.nodes[self.first_from(0)?]?;
        Some((node.delivery, node.priority))
    }

    pub(super) fn pop(&mut self) -> Option<(QueuedDelivery, Priority)> {
        let slot = self.first_from(0)?;
        let node = self.remove_slot(slot)?;
        Some((node.delivery, node.priority))
    }

    pub(super) fn pop_active(&mut self) -> Option<QueuedDelivery> {
        if self.active == 0 {
            return None;
        }
        let start = (PRIORITY_VALUES * 2) >> self.priority_shift;
        let slot = self.first_from(start)?;
        Some(self.remove_slot(slot)?.delivery)
    }
}
