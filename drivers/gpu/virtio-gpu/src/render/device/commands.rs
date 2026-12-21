//! Managed resource, context, and command queue operations.

use alloc::{boxed::Box, vec::Vec};
use core::num::NonZeroU64;

use dma_api::{DmaDirection, DmaMapping};
use virtio_drivers::transport::Transport;

use super::{
    ReclaimedResource, Resource, ResourceKind, ResourceTeardownRequest, VirtIoGpuDevice, map_error,
    scanout_format,
};
use crate::{
    Error, GpuBox, ResourceCreate3d, ResourceCreateBlob,
    render::{
        BlobDescriptor, BufferDescriptor, BufferHandle, CapsetInfo, Completion, CompletionStatus,
        ContextHandle, DriverGeneric, GpuCapabilities, GpuError, GpuIdentity, GpuIrqEndpoint,
        HostMemoryRegion, PixelFormat, RenderDevice, Resource3d, Transfer3d, VirtGpuRender,
    },
};

impl<T: Transport + Send + 'static> DriverGeneric for VirtIoGpuDevice<T> {
    fn name(&self) -> &str {
        &self.identity.device_name
    }
}

impl<T: Transport + Send + 'static> RenderDevice for VirtIoGpuDevice<T> {
    fn identity(&self) -> GpuIdentity {
        self.identity.clone()
    }

    fn capabilities(&self) -> GpuCapabilities {
        GpuCapabilities {
            dma_domain: self.display_dma.info().domain(),
            supports_image_2d: true,
            supports_3d: self.raw.has_virgl(),
            supports_blob: self.raw.has_resource_blob(),
            supports_context_init: self.raw.has_context_init(),
        }
    }

    fn create_buffer(
        &mut self,
        desc: BufferDescriptor,
        backing: DmaMapping,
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
        let device_format = scanout_format(format).ok_or(GpuError::Unsupported)?;
        let (id, handle) = self.alloc_resource()?;
        let (backing, entries) = self.prepare_backing(backing, size, DmaDirection::ToDevice)?;
        if let Err(error) = self
            .raw
            .resource_create_2d(id, width, height, device_format)
        {
            if !matches!(error, Error::DeviceRejected(_)) {
                self.cleanup_failed_create(id);
            }
            // SAFETY: CREATE_2D does not publish guest backing addresses.
            unsafe { self.retire_render_access(&backing.access) };
            return Err(map_error(error));
        }
        // SAFETY: The local owner stays live through confirmed cleanup on
        // failure and moves into the resource table on success.
        if let Err(error) = unsafe { self.raw.resource_attach_backing_segments(id, &entries) } {
            self.cleanup_failed_create(id);
            // SAFETY: Fenced UNREF or confirmed reset ended access.
            unsafe { self.retire_render_access(&backing.access) };
            return Err(map_error(error));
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

    fn buffer_backing(&self, buffer: BufferHandle) -> Result<Option<DmaMapping>, GpuError> {
        self.resource_id(buffer)?;
        self.resources
            .get(&buffer.id().get())
            .map(|resource| {
                resource
                    .backing
                    .as_ref()
                    .map(|backing| backing.mapping.clone())
            })
            .ok_or(GpuError::InvalidHandle)
    }

    unsafe fn release_buffer(
        &mut self,
        request: ResourceTeardownRequest,
    ) -> Result<(), (GpuError, ResourceTeardownRequest)> {
        // SAFETY: The caller transferred all outstanding owners. Fenced
        // responses make no additional assumptions about the renderer.
        unsafe { self.begin_resource_teardown(request) }
    }

    fn service_retirements(&mut self) -> bool {
        if self.teardowns.is_empty() {
            return false;
        }
        if self.transactions.is_none() && self.service_resource_teardowns().is_err() {
            return true;
        }
        self.resource_teardown_deadline_ns().is_some()
    }

    fn take_reclaimed_resource(&mut self) -> Option<ReclaimedResource> {
        self.reclaim_one()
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
        if self.transactions.is_none() {
            // The display service owns configuration interrupts once selected.
            self.raw.ack_interrupt();
        }
        Ok(())
    }

    fn render(&mut self) -> Option<&mut dyn VirtGpuRender> {
        (self.raw.has_virgl() || self.raw.has_resource_blob()).then_some(self)
    }
}

impl<T: Transport> VirtGpuRender for VirtIoGpuDevice<T> {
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
        backing: Option<DmaMapping>,
    ) -> Result<BufferHandle, GpuError> {
        self.ensure_ready()?;
        if !self.raw.has_virgl() {
            return Err(GpuError::Unsupported);
        }
        let (id, handle) = self.alloc_resource()?;
        let prepared = backing
            .map(|mapping| {
                let size = mapping.len().get();
                self.prepare_backing(mapping, size, DmaDirection::Bidirectional)
            })
            .transpose()?;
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
            if let Some((backing, _)) = prepared {
                // SAFETY: CREATE_3D does not publish guest backing addresses.
                unsafe { self.retire_render_access(&backing.access) };
            }
            return Err(map_error(error));
        }
        if let Some((backing, entries)) = &prepared
            // SAFETY: The live lease covers the entries through attach and
            // any rollback; the resource retains it on success.
            && let Err(error) = unsafe { self.raw.resource_attach_backing_segments(id, entries) }
        {
            self.cleanup_failed_create(id);
            // SAFETY: Fenced UNREF or confirmed reset ended access.
            unsafe { self.retire_render_access(&backing.access) };
            return Err(map_error(error));
        }
        let attached = prepared.is_some();
        self.resources.insert(
            handle.id().get(),
            Resource {
                id,
                backing: prepared.map(|(backing, _)| backing),
                kind: ResourceKind::ThreeD(desc),
                attached,
            },
        );
        Ok(handle)
    }

    fn create_blob(
        &mut self,
        context: Option<ContextHandle>,
        desc: BlobDescriptor,
        backing: Option<DmaMapping>,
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
        let (id, handle) = self.alloc_resource()?;
        let (backing, segments) = if let Some(mapping) = backing {
            let (backing, entries) =
                self.prepare_backing(mapping, size, DmaDirection::Bidirectional)?;
            (Some(backing), entries)
        } else {
            (None, Vec::new())
        };
        if !initial_commands.is_empty()
            && let Err(error) = self.raw.submit_3d(ctx_id, initial_commands)
        {
            if let Some(backing) = backing {
                // SAFETY: The guest backing was not sent with SUBMIT_3D.
                unsafe { self.retire_render_access(&backing.access) };
            }
            return Err(map_error(error));
        }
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
                let resource = self
                    .resources
                    .remove(&handle.id().get())
                    .expect("just inserted");
                if let Some(backing) = resource.backing {
                    // SAFETY: CREATE_BLOB was not published.
                    unsafe { self.retire_render_access(&backing.access) };
                }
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
        if matches!(
            self.resources[&transfer.resource.id().get()].kind,
            ResourceKind::TwoD(_)
        ) {
            // A 2D upload attachment admits device reads, not writes to guest memory.
            return Err(GpuError::Unsupported);
        }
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

impl<T: Transport> VirtIoGpuDevice<T> {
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
