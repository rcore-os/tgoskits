//! Coordinate guest DMA without tying access to address registration.

use alloc::vec::Vec;
use core::num::NonZeroU64;

use dma_api::{DmaAccessId, DmaAccessPool, DmaDirection};
use virtio_drivers::transport::Transport;

use super::{GuestAccess, GuestBacking, Resource, ResourceKind, VirtIoGpuDevice};
use crate::{
    Error, VirtIoGpu,
    render::{Completion, ContextHandle, GpuError},
};

pub(super) struct RenderEpoch {
    access: DmaAccessId,
    // One reference per accepted command. Ticket order is not completion
    // order, in particular when a context uses more than one timeline.
    tickets: Vec<u64>,
}

impl Resource {
    // True only when this reservation starts an epoch.
    fn reserve_render_use(&mut self, pool: &mut DmaAccessPool) -> Result<bool, GpuError> {
        let Some(GuestBacking {
            mapping,
            access: GuestAccess::Commands(epoch),
        }) = &mut self.backing
        else {
            // Guest blobs are already continuously leased. Host resources and
            // imported scanouts do not have render-addressable guest backing.
            return Ok(false);
        };
        if let Some(epoch) = epoch {
            return epoch
                .tickets
                .try_reserve(1)
                .map(|()| false)
                .map_err(|_| GpuError::OutOfMemory);
        }
        let direction = match self.kind {
            ResourceKind::TwoD(_) => DmaDirection::ToDevice,
            ResourceKind::ThreeD(_) => DmaDirection::Bidirectional,
            _ => unreachable!("command backing belongs to an ordinary render resource"),
        };
        let mut tickets = Vec::new();
        tickets.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
        let access = pool
            .begin_access(mapping, direction)
            .map_err(super::map_render_dma_error)?;
        *epoch = Some(RenderEpoch { access, tickets });
        Ok(true)
    }

    fn render_epoch(&mut self) -> Option<&mut Option<RenderEpoch>> {
        match self.backing.as_mut()?.access {
            GuestAccess::Commands(ref mut epoch) => Some(epoch),
            GuestAccess::Persistent(_) => None,
        }
    }

    pub(super) fn render_in_flight(&self) -> bool {
        self.backing
            .as_ref()
            .is_some_and(|backing| matches!(backing.access, GuestAccess::Commands(Some(_))))
    }

    // All removed tickets have matching successful fenced responses.
    // Returns whether the epoch remains active.
    pub(super) fn reap_render_epoch<T: Transport>(
        &mut self,
        raw: &VirtIoGpu<T>,
        pool: &mut DmaAccessPool,
    ) -> bool {
        #[cfg(test)]
        crate::render_test::record_render_epoch_visit();

        if let Some(slot) = self.render_epoch()
            && let Some(epoch) = slot.as_mut()
        {
            epoch.tickets.retain(|&ticket| !raw.fence_completed(ticket));
            if !epoch.tickets.is_empty() {
                return true;
            }
            let epoch = slot.take().expect("empty epoch");
            // SAFETY: Every accepted command in this epoch returned its
            // own matching fence. No later command has borrowed it.
            unsafe { pool.retire_after_stop(&epoch.access) }.expect("live render epoch");
        }
        false
    }
}

impl<T: Transport> VirtIoGpuDevice<T> {
    pub(super) fn reap_render_completions(&mut self) {
        let completed = self.raw.ctrl.render_completions;
        if self.render_completions_seen == completed || self.render_dma.is_closed() {
            return;
        }
        self.live_render_epochs.retain(|key| {
            self.resources
                .get_mut(key)
                .expect("indexed live render resource")
                .reap_render_epoch(&self.raw, &mut self.render_dma)
        });
        self.reap_teardown_render_epochs();
        self.render_completions_seen = completed;
    }

    pub(super) fn submit_with_render_access(
        &mut self,
        resources: &[u64],
        submit: impl FnOnce(&mut VirtIoGpu<T>) -> Result<u64, Error>,
    ) -> Result<Completion, GpuError> {
        self.reap_render_completions();
        // Context attachments are unique, and a transfer has just one key.
        // At most one new live epoch can be added per key before admission.
        let live_before = self.live_render_epochs.len();
        self.live_render_epochs
            .try_reserve(resources.len())
            .map_err(|_| GpuError::OutOfMemory)?;
        for key in resources {
            let result = self
                .resources
                .get_mut(key)
                .expect("validated resource")
                .reserve_render_use(&mut self.render_dma);
            match result {
                Ok(true) => self.live_render_epochs.push(*key),
                Ok(false) => {}
                Err(error) => {
                    self.rollback_render_use(live_before);
                    return Err(error);
                }
            }
        }
        // The raw enqueue returns a ticket on either ring or FIFO admission.
        // An error means this particular command was not published.
        match submit(&mut self.raw) {
            Ok(ticket) => {
                for key in resources {
                    if let Some(Some(epoch)) = self
                        .resources
                        .get_mut(key)
                        .expect("validated resource")
                        .render_epoch()
                    {
                        epoch.tickets.push(ticket);
                    }
                }
                self.reap_render_completions();
                Ok(Completion::Pending(
                    NonZeroU64::new(ticket).expect("nonzero render ticket"),
                ))
            }
            Err(error) => {
                self.rollback_render_use(live_before);
                self.reap_render_completions();
                Err(super::map_error(error))
            }
        }
    }

    pub(super) fn submit_context(
        &mut self,
        context: ContextHandle,
        commands: &[u8],
        ring: Option<u8>,
    ) -> Result<Completion, GpuError> {
        let ctx_id = self.context_id(context)?;
        let owner = context.id().get();
        // The stream is opaque: include all the context's attachments, not
        // just the caller's most recent batch of attachments. In particular,
        // taking a fence does not imply that another ring has stopped.
        let mut resources = Vec::new();
        for &(_, key) in self.attachments.range((owner, 0)..=(owner, u64::MAX)) {
            if matches!(
                self.resources[&key].backing.as_ref().map(|b| &b.access),
                Some(GuestAccess::Commands(_))
            ) {
                resources
                    .try_reserve(1)
                    .map_err(|_| GpuError::OutOfMemory)?;
                resources.push(key);
            }
        }
        self.submit_with_render_access(&resources, |raw| match ring {
            Some(ring) => raw.submit_3d_ring(ctx_id, commands, ring),
            None => raw.submit_3d(ctx_id, commands),
        })
    }

    fn rollback_render_use(&mut self, live_before: usize) {
        // Only the keys added by this submission can have empty epochs.
        while self.live_render_epochs.len() > live_before {
            let key = self.live_render_epochs.pop().expect("new epoch key");
            let epoch = self
                .resources
                .get_mut(&key)
                .expect("indexed live render resource")
                .render_epoch()
                .and_then(Option::take)
                .expect("new epoch");
            // SAFETY: The tail epochs were created during reservation for
            // this command, and the command was not accepted.
            unsafe { self.retire_render_access(&epoch.access) };
        }
    }
}
