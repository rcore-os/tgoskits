//! Slot-level backends that keep one ivshmem lane inside one session.
//!
//! Both directions share one [`IvshmemSessionGuard`]: the incarnation pair
//! selected at connect time plus the published epoch of each side. Every entry
//! point validates that guard once, so a rebuilt peer or an out-of-window cursor
//! becomes a hard error instead of an empty-looking ring.

use core::{mem::offset_of, sync::atomic::Ordering};

#[cfg(test)]
use crate::IVC_SLOT_SIZE;
use crate::{
    IVC_MESSAGE_HEADER_SIZE, IVSHMEM_RING_CAPACITY,
    ivshmem::{IvshmemLocalChannel, IvshmemMessageHeaderLayout, IvshmemPeerChannel},
    ring::IvcSlotError,
};

/// The session identity and epoch pair that one connected lane accepted.
///
/// The guard is `Copy`, so the sender and receiver endpoints each hold their own
/// handle to the same immutable expectations. It never mutates shared memory by
/// itself; only the access methods do.
#[derive(Clone, Copy)]
pub(crate) struct IvshmemSessionGuard<'a> {
    local: IvshmemLocalChannel<'a>,
    peer: IvshmemPeerChannel<'a>,
    local_incarnation: u32,
    peer_incarnation: u32,
    local_epoch: u64,
    peer_epoch: u64,
}

impl<'a> IvshmemSessionGuard<'a> {
    pub(crate) const fn new(
        local: IvshmemLocalChannel<'a>,
        peer: IvshmemPeerChannel<'a>,
        local_incarnation: u32,
        peer_incarnation: u32,
        local_epoch: u64,
        peer_epoch: u64,
    ) -> Self {
        Self {
            local,
            peer,
            local_incarnation,
            peer_incarnation,
            local_epoch,
            peer_epoch,
        }
    }

    /// Rejects the observation unless both sides still publish this session.
    ///
    /// A peer that rebuilds its slot returns to incarnation `1` while the epoch
    /// changes and the surviving cursors fall outside one ring window. Checking
    /// all three facts keeps such a peer from being mistaken for the original
    /// session that also started at incarnation `1`.
    pub(crate) fn validate(self) -> Result<(), IvcSlotError> {
        let local_header = self.local.read_session().ok_or(IvcSlotError::SessionLost)?;
        let peer_header = self.peer.read_session().ok_or(IvcSlotError::SessionLost)?;
        if local_header.incarnation != self.local_incarnation
            || peer_header.incarnation != self.peer_incarnation
            || local_header.peer_incarnation != self.peer_incarnation
            || peer_header.peer_incarnation != self.local_incarnation
            || !local_header.acknowledged()
            || !peer_header.acknowledged()
            || local_header.local_epoch != self.local_epoch
            || peer_header.local_epoch != self.peer_epoch
        {
            return Err(IvcSlotError::SessionLost);
        }
        pending_slots(local_header.tx_tail, peer_header.rx_head)?;
        pending_slots(peer_header.tx_tail, local_header.rx_head)?;
        Ok(())
    }
}

pub(crate) struct IvshmemSlotProducer<'a> {
    session: IvshmemSessionGuard<'a>,
}

impl<'a> IvshmemSlotProducer<'a> {
    pub(crate) const fn new(session: IvshmemSessionGuard<'a>) -> Self {
        Self { session }
    }

    /// Returns the free slot count or the reason the count is unusable.
    ///
    /// A lost session or an out-of-window peer cursor is reported here instead
    /// of being flattened to zero free slots, which would leave a producer in
    /// permanent backpressure instead of failing its write.
    pub(crate) fn available_slots(&self) -> Result<usize, IvcSlotError> {
        self.session.validate()?;
        let tail = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, tx_tail),
            Ordering::Relaxed,
        );
        let head = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, rx_head));
        let pending = pending_slots(tail, head)?;
        Ok(IVSHMEM_RING_CAPACITY - pending)
    }

    /// Reports whether this lane can still accept a publication.
    pub(crate) fn check_health(&self) -> Result<(), IvcSlotError> {
        self.session.validate()
    }

    #[cfg(test)]
    pub(crate) fn try_push_slot(&mut self, slot: &[u8; IVC_SLOT_SIZE]) -> Result<(), IvcSlotError> {
        self.session.validate()?;
        let tail = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, tx_tail),
            Ordering::Relaxed,
        );
        let head = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, rx_head));
        if pending_slots(tail, head)? >= IVSHMEM_RING_CAPACITY {
            return Err(IvcSlotError::Full);
        }

        let slot_index = tail as usize % IVSHMEM_RING_CAPACITY;
        self.session.local.write_slot(slot_index, slot);
        self.session.local.store(
            offset_of!(IvshmemMessageHeaderLayout, tx_tail),
            tail.wrapping_add(1),
            Ordering::Release,
        );
        Ok(())
    }

    pub(crate) fn try_push_frame(
        &mut self,
        header: &[u8; IVC_MESSAGE_HEADER_SIZE],
        fragment: &[u8],
    ) -> Result<(), IvcSlotError> {
        // One validation per publication keeps the hot path bounded. The frame
        // is visible to the peer only through the Release store of `tx_tail`
        // below, and every receive path revalidates the session before it
        // accepts bytes, so a reset that starts after this check cannot publish
        // a frame into the next generation: that generation resets both cursors
        // and the peer's endpoints belong to the old incarnation only.
        self.session.validate()?;
        let tail = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, tx_tail),
            Ordering::Relaxed,
        );
        let head = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, rx_head));
        if pending_slots(tail, head)? >= IVSHMEM_RING_CAPACITY {
            return Err(IvcSlotError::Full);
        }

        let slot_index = tail as usize % IVSHMEM_RING_CAPACITY;
        self.session
            .local
            .write_slot_frame(slot_index, header, fragment);
        self.session.local.store(
            offset_of!(IvshmemMessageHeaderLayout, tx_tail),
            tail.wrapping_add(1),
            Ordering::Release,
        );
        Ok(())
    }
}

pub(crate) struct IvshmemSlotConsumer<'a> {
    session: IvshmemSessionGuard<'a>,
}

impl<'a> IvshmemSlotConsumer<'a> {
    pub(crate) const fn new(session: IvshmemSessionGuard<'a>) -> Self {
        Self { session }
    }

    #[cfg(test)]
    pub(crate) fn try_peek_slot(
        &mut self,
        output: &mut [u8; IVC_SLOT_SIZE],
    ) -> Result<bool, IvcSlotError> {
        self.try_peek_slot_at(0, output)
    }

    /// Returns whether a frame is queued, or why the queue is unusable.
    ///
    /// Reporting the error instead of `false` keeps a corrupted cursor window
    /// from looking like an idle ring that the receiver would poll forever.
    pub(crate) fn has_pending_slots(&self) -> Result<bool, IvcSlotError> {
        self.session.validate()?;
        let head = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            Ordering::Relaxed,
        );
        let tail = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, tx_tail));
        pending_slots(tail, head).map(|pending| pending != 0)
    }

    /// Reports whether this lane can still hand out queued frames.
    pub(crate) fn check_health(&self) -> Result<(), IvcSlotError> {
        self.session.validate()
    }

    #[cfg(test)]
    fn try_peek_slot_at(
        &self,
        offset: usize,
        output: &mut [u8; IVC_SLOT_SIZE],
    ) -> Result<bool, IvcSlotError> {
        self.session.validate()?;
        let head = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            Ordering::Relaxed,
        );
        let tail = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, tx_tail));
        let pending = pending_slots(tail, head)?;
        if offset >= IVSHMEM_RING_CAPACITY || offset >= pending {
            return Ok(false);
        }

        let slot_index = head.wrapping_add(offset as u32) as usize % IVSHMEM_RING_CAPACITY;
        self.session.peer.read_slot(slot_index, output);
        Ok(true)
    }

    pub(crate) fn try_peek_header_at(
        &self,
        offset: usize,
        output: &mut [u8; IVC_MESSAGE_HEADER_SIZE],
    ) -> Result<bool, IvcSlotError> {
        self.session.validate()?;
        let head = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            Ordering::Relaxed,
        );
        let tail = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, tx_tail));
        let pending = pending_slots(tail, head)?;
        if offset >= IVSHMEM_RING_CAPACITY || offset >= pending {
            return Ok(false);
        }

        let slot_index = head.wrapping_add(offset as u32) as usize % IVSHMEM_RING_CAPACITY;
        self.session.peer.read_slot_bytes(slot_index, 0, output);
        Ok(true)
    }

    pub(crate) fn try_copy_fragment(&mut self, output: &mut [u8]) -> Result<(), IvcSlotError> {
        self.session.validate()?;
        let head = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            Ordering::Relaxed,
        );
        let tail = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, tx_tail));
        if pending_slots(tail, head)? == 0 {
            return Err(IvcSlotError::CursorOutOfRange {
                producer: tail,
                consumer: head,
            });
        }

        let slot_index = head as usize % IVSHMEM_RING_CAPACITY;
        self.session
            .peer
            .read_slot_bytes(slot_index, IVC_MESSAGE_HEADER_SIZE, output);
        Ok(())
    }

    pub(crate) fn pop_slot(&mut self) -> Result<(), IvcSlotError> {
        self.session.validate()?;
        let head = self.session.local.load(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            Ordering::Relaxed,
        );
        let tail = self
            .session
            .peer
            .load_acquire(offset_of!(IvshmemMessageHeaderLayout, tx_tail));
        if pending_slots(tail, head)? == 0 {
            return Err(IvcSlotError::CursorOutOfRange {
                producer: tail,
                consumer: head,
            });
        }
        self.session.local.store(
            offset_of!(IvshmemMessageHeaderLayout, rx_head),
            head.wrapping_add(1),
            Ordering::Release,
        );
        Ok(())
    }
}

fn pending_slots(producer: u32, consumer: u32) -> Result<usize, IvcSlotError> {
    let pending = producer.wrapping_sub(consumer);
    if pending > IVSHMEM_RING_CAPACITY as u32 {
        return Err(IvcSlotError::CursorOutOfRange { producer, consumer });
    }
    Ok(pending as usize)
}
