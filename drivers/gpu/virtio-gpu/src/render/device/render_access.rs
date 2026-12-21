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
    fn reserve_render_use(&mut self, pool: &mut DmaAccessPool) -> Result<(), GpuError> {
        let Some(GuestBacking {
            mapping,
            access: GuestAccess::Commands(epoch),
        }) = &mut self.backing
        else {
            // Guest blobs are already continuously leased. Host resources and
            // imported scanouts do not have render-addressable guest backing.
            return Ok(());
        };
        if let Some(epoch) = epoch {
            return epoch
                .tickets
                .try_reserve(1)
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
        Ok(())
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

    // All removed tickets must have matching successful fenced responses.
    pub(super) fn reap_render_epoch<T: Transport>(
        &mut self,
        raw: &VirtIoGpu<T>,
        pool: &mut DmaAccessPool,
    ) {
        if let Some(slot) = self.render_epoch()
            && let Some(epoch) = slot.as_mut()
        {
            epoch.tickets.retain(|&ticket| !raw.fence_completed(ticket));
            if epoch.tickets.is_empty() {
                let epoch = slot.take().expect("empty epoch");
                // SAFETY: Every accepted command in this epoch returned its
                // own matching fence. No later command has borrowed it.
                unsafe { pool.retire_after_stop(&epoch.access) }.expect("live render epoch");
            }
        }
    }
}

impl<T: Transport> VirtIoGpuDevice<T> {
    pub(super) fn reap_render_completions(&mut self) {
        let completed = self.raw.ctrl.render_completions;
        if self.render_completions_seen == completed || self.render_dma.is_closed() {
            return;
        }
        for resource in self.resources.values_mut() {
            resource.reap_render_epoch(&self.raw, &mut self.render_dma);
        }
        for job in &mut self.teardowns {
            job.resource
                .reap_render_epoch(&self.raw, &mut self.render_dma);
        }
        self.render_completions_seen = completed;
    }

    pub(super) fn submit_with_render_access(
        &mut self,
        resources: &[u64],
        submit: impl FnOnce(&mut VirtIoGpu<T>) -> Result<u64, Error>,
    ) -> Result<Completion, GpuError> {
        self.reap_render_completions();
        for (index, key) in resources.iter().enumerate() {
            let result = self
                .resources
                .get_mut(key)
                .expect("validated resource")
                .reserve_render_use(&mut self.render_dma);
            if let Err(error) = result {
                self.rollback_render_use(&resources[..index]);
                return Err(error);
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
                self.rollback_render_use(resources);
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

    fn rollback_render_use(&mut self, resources: &[u64]) {
        for key in resources {
            if let Some(slot) = self
                .resources
                .get_mut(key)
                .expect("validated resource")
                .render_epoch()
                && slot.as_ref().is_some_and(|epoch| epoch.tickets.is_empty())
            {
                let epoch = slot.take().expect("new epoch");
                // SAFETY: No command was accepted using this new epoch.
                unsafe { self.retire_render_access(&epoch.access) };
            }
        }
    }
}
