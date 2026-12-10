//! Managed resource, context, and command queue operations.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::num::NonZeroU64;

use rdif_display::OutputId;
use virtio_drivers::{Hal, transport::Transport};

use super::{Resource, ResourceKind, VirtIoGpuDevice, map_error, read_output, scanout_format};
use crate::{
    Error, GpuBox, ResourceCreate3d, ResourceCreateBlob,
    legacy_display::DisplayEvent,
    render::{
        Backing, BlobDescriptor, BufferDescriptor, BufferHandle, CapsetInfo, Completion,
        CompletionStatus, ContextHandle, DriverGeneric, GpuCapabilities, GpuError, GpuIdentity,
        GpuIrqEndpoint, HostMemoryRegion, PixelFormat, RenderDevice, Resource3d, Transfer3d,
        VirtGpuRender,
    },
};

impl<H: Hal + 'static, T: Transport + Send + 'static> DriverGeneric for VirtIoGpuDevice<H, T> {
    fn name(&self) -> &str {
        &self.identity.device_name
    }
}

impl<H: Hal + 'static, T: Transport + Send + 'static> RenderDevice for VirtIoGpuDevice<H, T> {
    fn identity(&self) -> GpuIdentity {
        self.identity.clone()
    }

    fn capabilities(&self) -> GpuCapabilities {
        GpuCapabilities {
            dma_domain: self.dma_domain,
            supports_image_2d: true,
            supports_3d: self.raw.has_virgl(),
            supports_blob: self.raw.has_resource_blob(),
            supports_context_init: self.raw.has_context_init(),
        }
    }

    fn create_buffer(
        &mut self,
        desc: BufferDescriptor,
        backing: Arc<dyn Backing>,
    ) -> Result<BufferHandle, GpuError> {
        self.ensure_ready()?;
        let BufferDescriptor::Image2d {
            width,
            height,
            stride,
            format,
        } = desc
        else {
            return Err(GpuError::Unsupported);
        };
        let packed_stride = width.checked_mul(4).ok_or(GpuError::InvalidArgument)?;
        if stride != packed_stride
            || !matches!(format, PixelFormat::Xrgb8888 | PixelFormat::Argb8888)
        {
            return Err(GpuError::Unsupported);
        }
        let size = desc.required_len().ok_or(GpuError::InvalidArgument)?;
        self.validate_backing(backing.as_ref(), size)?;
        let (id, handle) = self.alloc_resource()?;
        let device_format = scanout_format(format).ok_or(GpuError::Unsupported)?;
        if let Err(error) = self
            .raw
            .resource_create_2d(id, width, height, device_format)
        {
            // A transport failure may arrive after the host accepted CREATE.
            // UNREF confirmation (or reset) closes that ambiguous lifetime.
            if !matches!(error, Error::DeviceRejected(_)) {
                if self.transactions.is_some() {
                    self.lost = true;
                    return Err(GpuError::DeviceLost);
                }
                self.cleanup_failed_create(id);
            }
            return Err(map_error(error));
        }
        if self.transactions.is_some() {
            let entries = self.validate_backing(backing.as_ref(), size)?;
            if backing.sync_for_device(0..size).is_err() {
                self.lost = true;
                return Err(GpuError::DeviceLost);
            }
            // Keep the owner before submitting the attachment: even a lost
            // response must leave the backing pinned until confirmed stop.
            self.resources.insert(
                handle.id().get(),
                Resource {
                    id,
                    backing: Some(backing),
                    kind: ResourceKind::TwoD(desc),
                    attached: false,
                },
            );
            // SAFETY: the table retains the backing on success and on
            // ambiguous failure; it is released only following stop proof.
            if unsafe { self.raw.attach_display_backing(id, &entries) }.is_err() {
                self.lost = true;
                return Err(GpuError::DeviceLost);
            }
            self.resources.get_mut(&handle.id().get()).unwrap().attached = true;
            return Ok(handle);
        }
        if let Err(error) = self.attach_backing(id, &backing, size) {
            self.cleanup_failed_create(id);
            return Err(error);
        }
        self.resources.insert(
            handle.id().get(),
            Resource {
                id,
                backing: Some(backing),
                kind: ResourceKind::TwoD(desc),
                attached: true,
            },
        );
        Ok(handle)
    }

    fn buffer_backing(&self, buffer: BufferHandle) -> Result<Option<Arc<dyn Backing>>, GpuError> {
        self.resource_id(buffer)?;
        self.resources
            .get(&buffer.id().get())
            .map(|resource| resource.backing.clone())
            .ok_or(GpuError::InvalidHandle)
    }

    fn release_buffer(&mut self, buffer: BufferHandle) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let key = buffer.id().get();
        let id = self.resource_id(buffer)?;
        if self.resource_is_held(buffer) {
            return Err(GpuError::Busy);
        }
        if self.transactions.is_some() && matches!(self.resources[&key].kind, ResourceKind::TwoD(_))
        {
            if self.resources[&key].attached {
                let result = self.raw.detach_display_backing(id);
                self.confirm_display_resource(result)?;
                self.resources.get_mut(&key).unwrap().attached = false;
            }
            let result = self.raw.unref_display_resource(id);
            self.confirm_display_resource(result)?;
            self.resources.remove(&key);
            return Ok(Completion::Complete);
        }
        if self.resources[&key].attached {
            match self.raw.resource_detach_backing(id) {
                Ok(()) => {}
                // The host is draining but the queue is momentarily exhausted;
                // nothing was sent, so the caller can retry the release.
                Err(Error::QueueBusy) => return Err(GpuError::Busy),
                Err(_) => {
                    // Without a confirmed detach the host may still DMA backing.
                    self.mark_lost();
                    return Err(GpuError::DeviceLost);
                }
            }
            self.resources.get_mut(&key).unwrap().attached = false;
        }
        // The UNREF submission carries its own completion proof: the caller
        // observes the returned token outside the device lock before freeing
        // the backing (the used ring is FIFO, so the unref's pop implies
        // every earlier command's pop too; the command is unfenced on the
        // wire like Linux's `virtio_gpu_cmd_resource_unref`, so a host that
        // merely answers it — even with an error — still pops it). A
        // submission failure is ambiguous — reset stops all DMA before the
        // caller can release the backing.
        match self.raw.resource_unref(id) {
            Ok(fence) => {
                // The fence counter starts at 1 and only increases, so the
                // token always fits the NonZeroU64 the completion carries.
                let fence = NonZeroU64::new(fence).expect("fence ids start at 1 and only increase");
                self.resources.remove(&key);
                Ok(Completion::Pending(fence))
            }
            Err(Error::QueueBusy) => Err(GpuError::Busy),
            Err(_) => {
                self.mark_lost();
                Err(GpuError::DeviceLost)
            }
        }
    }

    fn completion_status(&mut self, completion: Completion) -> Result<CompletionStatus, GpuError> {
        self.ensure_ready()?;
        match completion {
            Completion::Complete => Ok(CompletionStatus::Complete),
            // A query must make progress on its own: deliver anything still
            // accumulated (a no-op after a well-formed transaction boundary)
            // and pump — the high-water mark only advances when completed
            // entries are popped. This is what lets a caller with no service
            // path at all (a registration-time rollback, before the runtime
            // publishes the device and the IRQ worker can pump) still
            // observe its own fenced submissions complete.
            Completion::Pending(fence) => {
                self.raw.ctrl_notify();
                self.raw.pump_completions().map_err(map_error)?;
                Ok(if self.raw.fence_completed(fence.get()) {
                    CompletionStatus::Complete
                } else {
                    CompletionStatus::Pending
                })
            }
        }
    }

    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        self.irq_endpoint.take()
    }

    fn service_pending(&mut self) -> Result<(), GpuError> {
        // Task-context completion service, per the IRQ endpoint contract: the
        // hard IRQ only acknowledges, so this is what recycles fire-and-forget
        // commands and moves the fence high-water mark the polling waiters
        // observe. Delivery is forced first as a safety net: a well-formed
        // consumer has already notified at its transaction boundary, so this
        // is a no-op unless a producer forgot (without it, a poll loop on
        // undelivered commands would never make progress).
        self.raw.ctrl_notify();
        self.raw.pump_completions().map_err(map_error)?;
        if self.transactions.is_some() {
            return Ok(());
        }
        let event = self.raw.ack_interrupt();
        self.display_change_pending |= event.display_changed;
        if self.display_change_pending {
            for index in 0..self.outputs.len() {
                let output = read_output(&mut self.raw, index as u32).map_err(map_error)?;
                if output != self.outputs[index] {
                    self.outputs[index] = output;
                    let event = DisplayEvent::OutputChanged(OutputId::new(index as u32));
                    if !self.events.contains(&event) {
                        self.events.push_back(event);
                    }
                }
            }
            self.display_change_pending = false;
        }
        Ok(())
    }

    fn render(&mut self) -> Option<&mut dyn VirtGpuRender> {
        (self.raw.has_virgl() || self.raw.has_resource_blob()).then_some(self)
    }
}

impl<H: Hal, T: Transport> VirtGpuRender for VirtIoGpuDevice<H, T> {
    fn command_resource_id(&self, resource: BufferHandle) -> Result<u32, GpuError> {
        self.resource_id(resource)
    }

    fn command_context_id(&self, context: ContextHandle) -> Result<u32, GpuError> {
        self.context_id(context)
    }

    fn create_context(&mut self, name: &str, context_init: u32) -> Result<ContextHandle, GpuError> {
        self.ensure_ready()?;
        let (id, handle) = self.alloc_context()?;
        self.raw
            .ctx_create(id, name, context_init)
            .map_err(map_error)?;
        self.contexts.insert(handle.id().get(), id);
        Ok(handle)
    }

    fn destroy_context(&mut self, context: ContextHandle) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let id = self.context_id(context)?;
        let owner = context.id().get();
        // Detach every attachment first (fire-and-forget), removing each pair
        // from the table as its command is accepted so a retry after `Busy`
        // never re-sends a detach.
        let attached: Vec<u64> = self
            .attachments
            .iter()
            .filter(|(ctx, _)| *ctx == owner)
            .map(|(_, resource)| *resource)
            .collect();
        for key in attached {
            let resource_id = self
                .resources
                .get(&key)
                .map(|resource| resource.id)
                .ok_or(GpuError::InvalidHandle)?;
            match self.raw.ctx_detach_resource(id, resource_id) {
                Ok(()) => {}
                Err(Error::QueueBusy) => return Err(GpuError::Busy),
                Err(_) => {
                    // The teardown is ambiguous; the host may still use the
                    // attached resources. Stop DMA before their backing can be
                    // released by a closing file.
                    self.mark_lost();
                    return Err(GpuError::DeviceLost);
                }
            }
            self.attachments.remove(&(owner, key));
        }
        match self.raw.ctx_destroy(id) {
            Ok(()) => {}
            Err(Error::QueueBusy) => return Err(GpuError::Busy),
            Err(_) => {
                self.mark_lost();
                return Err(GpuError::DeviceLost);
            }
        }
        // Deliver the teardown batch and drain: a closing file releases the
        // attached resources' backing right after this returns.
        self.confirm_drain()?;
        // Destroying a context also removes its resource attachments.
        self.attachments.retain(|(ctx, _)| *ctx != owner);
        self.contexts.remove(&owner);
        Ok(())
    }

    fn create_resource_3d(
        &mut self,
        desc: Resource3d,
        backing: Option<Arc<dyn Backing>>,
    ) -> Result<BufferHandle, GpuError> {
        self.ensure_ready()?;
        if !self.raw.has_virgl() {
            return Err(GpuError::Unsupported);
        }
        if let Some(backing) = &backing {
            self.validate_backing(backing.as_ref(), backing.len())?;
        }
        let (id, handle) = self.alloc_resource()?;
        if let Err(error) = self.raw.resource_create_3d(ResourceCreate3d {
            ctx_id: 0,
            resource_id: id,
            target: desc.target,
            format: desc.format,
            bind: desc.bind,
            width: desc.width,
            height: desc.height,
            depth: desc.depth,
            array_size: desc.array_size,
            last_level: desc.last_level,
            nr_samples: desc.samples,
            flags: desc.flags,
        }) {
            if !matches!(error, Error::DeviceRejected(_)) {
                self.cleanup_failed_create(id);
            }
            return Err(map_error(error));
        }
        if let Some(backing) = &backing
            && let Err(error) = self.attach_backing(id, backing, backing.len())
        {
            self.cleanup_failed_create(id);
            return Err(error);
        }
        self.resources.insert(
            handle.id().get(),
            Resource {
                id,
                backing: backing.clone(),
                kind: ResourceKind::ThreeD(desc),
                attached: backing.is_some(),
            },
        );
        Ok(handle)
    }

    fn create_blob(
        &mut self,
        context: Option<ContextHandle>,
        desc: BlobDescriptor,
        backing: Option<Arc<dyn Backing>>,
        initial_commands: &[u8],
    ) -> Result<BufferHandle, GpuError> {
        self.ensure_ready()?;
        let ctx_id = context
            .map(|handle| self.context_id(handle))
            .transpose()?
            .unwrap_or(0);
        let guest_backed = matches!(
            desc.memory,
            crate::BLOB_MEM_GUEST | crate::BLOB_MEM_HOST3D_GUEST
        );
        let host3d = matches!(
            desc.memory,
            crate::BLOB_MEM_HOST3D | crate::BLOB_MEM_HOST3D_GUEST
        );
        if desc.size == 0
            || !matches!(
                desc.memory,
                crate::BLOB_MEM_GUEST | crate::BLOB_MEM_HOST3D | crate::BLOB_MEM_HOST3D_GUEST
            )
            || desc.flags & !crate::BLOB_FLAG_USE_MASK != 0
            || (host3d && ctx_id == 0)
            || (guest_backed != backing.is_some())
            || (!host3d && !initial_commands.is_empty())
        {
            return Err(GpuError::InvalidArgument);
        }
        if desc.flags & crate::BLOB_FLAG_USE_CROSS_DEVICE != 0
            || (host3d && !self.raw.has_virgl())
            || !self.raw.has_resource_blob()
        {
            return Err(GpuError::Unsupported);
        }
        let size = usize::try_from(desc.size).map_err(|_| GpuError::InvalidArgument)?;
        let segments = if let Some(backing) = &backing {
            self.validate_backing(backing.as_ref(), size)?
        } else {
            Vec::new()
        };
        if !initial_commands.is_empty() {
            self.raw
                .submit_3d(ctx_id, initial_commands)
                .map_err(map_error)?;
        }
        if let Some(backing) = &backing {
            backing.sync_for_device(0..size)?;
        }
        let (id, handle) = self.alloc_resource()?;
        self.resources.insert(
            handle.id().get(),
            Resource {
                id,
                backing,
                kind: ResourceKind::Blob(desc),
                attached: false,
            },
        );
        // SAFETY: The resource table owns the backing before publication.
        // The validated segments cover the requested size. If publication
        // cannot be ruled out, a confirmed reset must precede backing release.
        let result = unsafe {
            self.raw.resource_create_blob(ResourceCreateBlob {
                ctx_id,
                resource_id: id,
                blob_mem: desc.memory,
                blob_flags: desc.flags,
                size: desc.size,
                blob_id: desc.id,
                mem_entries: &segments,
            })
        };
        match result {
            Ok(()) => Ok(handle),
            Err(
                error @ (Error::Unsupported
                | Error::InvalidParam
                | Error::Overflow
                | Error::QueueBusy),
            ) => {
                // Validation or queue admission failed before this CREATE
                // could be published.
                self.resources.remove(&handle.id().get());
                Err(map_error(error))
            }
            Err(_) => {
                // An unfenced UNREF used entry cannot prove that DMA has
                // stopped. Native service owns reset and retains the backing
                // until it confirms stop, even when no IRQ arrives.
                if self.transactions.is_some() {
                    self.lost = true;
                } else {
                    // Legacy GEM teardown treats DeviceLost as stop proof.
                    // Until that path is removed, wait for confirmed reset
                    // before returning it, including on a stalled device.
                    self.mark_lost();
                }
                Err(GpuError::DeviceLost)
            }
        }
    }

    fn attach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let ctx_id = self.context_id(context)?;
        let resource_id = self.resource_id(resource)?;
        let pair = (context.id().get(), resource.id().get());
        if self.attachments.contains(&pair) {
            return Err(GpuError::Busy);
        }
        self.raw
            .ctx_attach_resource(ctx_id, resource_id)
            .map_err(map_error)?;
        self.attachments.insert(pair);
        Ok(())
    }

    fn detach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let ctx_id = self.context_id(context)?;
        let resource_id = self.resource_id(resource)?;
        let pair = (context.id().get(), resource.id().get());
        if !self.attachments.contains(&pair) {
            return Err(GpuError::InvalidHandle);
        }
        self.raw
            .ctx_detach_resource(ctx_id, resource_id)
            .map_err(map_error)?;
        self.attachments.remove(&pair);
        Ok(())
    }

    fn transfer_to_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let command = self.transfer_command(transfer)?;
        if let Some(backing) = &self.resources[&transfer.resource.id().get()].backing {
            backing.sync_for_device(0..backing.len())?;
        }
        self.raw.transfer_to_host_3d(command).map_err(map_error)?;
        // Fire-and-forget, exactly like Linux `virtio_gpu_cmd_transfer_to_host_3d`
        // (this direction carries no fence): there is no completion token, and
        // strict ring ordering subsumes the transfer into every later fence on
        // the same queue. The caller delivers the batch with
        // [`VirtGpuRender::ctrl_notify`] at its transaction boundary.
        Ok(Completion::Complete)
    }

    fn transfer_from_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let command = self.transfer_command(transfer)?;
        // Fenced fire-and-forget: the guest data becomes readable once the
        // returned fence is observed, and only then may the backing be
        // synced for the CPU. Syncing here — before the wait that moved out
        // of the device lock — would race the host write.
        let fence = self.raw.transfer_from_host_3d(command).map_err(map_error)?;
        let fence = NonZeroU64::new(fence).expect("fence ids start at 1 and only increase");
        Ok(Completion::Pending(fence))
    }

    fn submit(&mut self, context: ContextHandle, commands: &[u8]) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let ctx_id = self.context_id(context)?;
        let fence = self.raw.submit_3d(ctx_id, commands).map_err(map_error)?;
        // The fence counter starts at 1 and only increases, so a submit's
        // token always fits the NonZeroU64 the completion carries.
        let fence = NonZeroU64::new(fence).expect("fence ids start at 1 and only increase");
        Ok(Completion::Pending(fence))
    }

    fn wait_fence(&mut self, fence: u64) -> Result<(), GpuError> {
        self.ensure_ready()?;
        self.raw.wait_fence(fence).map_err(map_error)
    }

    fn fence_completed(&mut self, fence: u64) -> Result<bool, GpuError> {
        self.ensure_ready()?;
        // A poll must make progress on its own: deliver anything still
        // accumulated (a no-op after a well-formed transaction boundary) and
        // pump — the high-water mark only advances when completed entries are
        // popped.
        self.raw.ctrl_notify();
        self.raw.pump_completions().map_err(map_error)?;
        Ok(self.raw.fence_completed(fence))
    }

    fn ctrl_notify(&mut self) {
        self.raw.ctrl_notify();
    }

    fn capset_info(&mut self, index: u32) -> Result<CapsetInfo, GpuError> {
        self.ensure_ready()?;
        let info = self.raw.get_capset_info(index).map_err(map_error)?;
        Ok(CapsetInfo {
            id: info.capset_id,
            max_version: info.max_version,
            max_size: info.max_size,
        })
    }

    fn capset(&mut self, id: u32, version: u32, size: u32) -> Result<Vec<u8>, GpuError> {
        self.ensure_ready()?;
        self.raw.get_capset(id, version, size).map_err(map_error)
    }

    fn submit_ring(
        &mut self,
        context: ContextHandle,
        commands: &[u8],
        ring_idx: u8,
    ) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let ctx_id = self.context_id(context)?;
        let fence = self
            .raw
            .submit_3d_ring(ctx_id, commands, ring_idx)
            .map_err(map_error)?;
        let fence = NonZeroU64::new(fence).expect("fence ids start at 1 and only increase");
        Ok(Completion::Pending(fence))
    }

    fn map_blob(&mut self, resource: BufferHandle, offset: u64) -> Result<u32, GpuError> {
        self.ensure_ready()?;
        let resource_id = self.resource_id(resource)?;
        self.raw.map_blob(resource_id, offset).map_err(map_error)
    }

    fn unmap_blob(&mut self, resource: BufferHandle) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let resource_id = self.resource_id(resource)?;
        self.raw.unmap_blob(resource_id).map_err(map_error)
    }

    fn host_memory_region(&self) -> Option<HostMemoryRegion> {
        self.raw.hostmem().map(|region| HostMemoryRegion {
            base: region.phys_base,
            length: region.length,
        })
    }

    fn blob_alignment(&self) -> Option<u32> {
        self.raw.blob_alignment()
    }
}

impl<H: Hal, T: Transport> VirtIoGpuDevice<H, T> {
    fn transfer_command(&self, transfer: Transfer3d) -> Result<crate::Transfer3d, GpuError> {
        let ctx_id = self.context_id(transfer.context)?;
        let resource_id = self.resource_id(transfer.resource)?;
        Ok(crate::Transfer3d {
            ctx_id,
            resource_id,
            box_: GpuBox {
                x: transfer.box_.x,
                y: transfer.box_.y,
                z: transfer.box_.z,
                w: transfer.box_.width,
                h: transfer.box_.height,
                d: transfer.box_.depth,
            },
            offset: transfer.offset,
            level: transfer.level,
            stride: transfer.stride,
            layer_stride: transfer.layer_stride,
        })
    }
}
