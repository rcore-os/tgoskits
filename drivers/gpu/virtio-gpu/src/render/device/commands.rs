//! Managed resource, context, and command queue operations.

use alloc::{boxed::Box, vec::Vec};

use dma_api::{DmaDirection, DmaMapping};

use super::{
    GuestAccess, ReclaimedResource, Resource, ResourceKind, ResourceTeardownRequest,
    VirtIoGpuDevice, scanout_format,
};
use crate::{
    Error, GpuBox, ResourceCreate3d, ResourceCreateBlob,
    render::{
        BlobDescriptor, BufferDescriptor, BufferHandle, CapsetInfo, Completion, CompletionStatus,
        ContextHandle, DriverGeneric, GpuCapabilities, GpuError, GpuIdentity, GpuIrqEndpoint,
        HostMemoryRegion, PixelFormat, RenderDevice, Resource3d, Transfer3d, VirtGpuRender,
    },
};

impl DriverGeneric for VirtIoGpuDevice {
    fn name(&self) -> &str {
        &self.identity.device_name
    }
}

impl RenderDevice for VirtIoGpuDevice {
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
        let (backing, entries) =
            self.prepare_registered_backing(backing, size, DmaDirection::ToDevice)?;
        if let Err(error) = self
            .raw
            .resource_create_2d(id, width, height, device_format)
        {
            if !matches!(error, Error::DeviceRejected(_)) {
                self.cleanup_failed_create(id);
            }
            return Err(self.command_error(error));
        }
        // SAFETY: The mapping stays live through confirmed cleanup or moves
        // into the table. ATTACH does not read the bytes; subsequent fenced
        // uploads hold their own read leases.
        let attach = unsafe { self.raw.resource_attach_backing_segments(id, &entries) };
        self.finish_attach(
            handle,
            Resource {
                id,
                backing: Some(backing),
                kind: ResourceKind::TwoD(desc),
                attached: true,
            },
            attach,
        )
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
        if self.transactions.is_none() {
            if self.lost && !self.raw.is_reset() {
                // An ambiguous command can stop this owner without creating
                // a retirement job. Ask the worker to keep checking readback.
                return self.try_stop_dma().is_err();
            }
            if self.service_resource_teardowns().is_err() {
                return true;
            }
        }
        self.resource_teardown_deadline_ns().is_some()
    }

    fn take_reclaimed_resource(&mut self) -> Option<ReclaimedResource> {
        self.reclaim_one()
    }

    fn completion_status(&mut self, completion: Completion) -> Result<CompletionStatus, GpuError> {
        match completion {
            Completion::Complete => Ok(CompletionStatus::Complete),
            // A query must make progress on its own: deliver anything still
            // accumulated (a no-op after a well-formed transaction boundary)
            // and pump. This lets a caller observe fenced completions even
            // before the runtime publishes the device to the IRQ worker.
            Completion::Pending(fence) => {
                if !self.lost && !self.raw.is_reset() {
                    self.raw.ctrl_notify();
                    let progress = self.pump_render_completions();
                    if self.raw.fence_completed(fence.get()) {
                        return Ok(CompletionStatus::Complete);
                    }
                    if progress.is_ok() {
                        return Ok(CompletionStatus::Pending);
                    }
                }
                // A queue error closes admission but cannot signal a GEM
                // reservation. Only confirmed stop ends unobserved access.
                if self.try_stop_dma().is_ok() {
                    Err(GpuError::DeviceLost)
                } else {
                    Ok(CompletionStatus::Pending)
                }
            }
        }
    }

    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        self.irq_endpoint
            .take()
            .map(|endpoint| Box::new(endpoint) as Box<dyn GpuIrqEndpoint>)
    }

    fn service_pending(&mut self) -> Result<(), GpuError> {
        // Task-context completion service, per the IRQ endpoint contract: the
        // hard IRQ only acknowledges, so this is what recycles fire-and-forget
        // commands and records the fence completions that polling waiters
        // observe. Delivery is forced first as a safety net: a well-formed
        // consumer has already notified at its transaction boundary, so this
        // is a no-op unless a producer forgot (without it, a poll loop on
        // undelivered commands would never make progress).
        self.raw.ctrl_notify();
        self.pump_render_completions()?;
        if self.transactions.is_none() {
            // The display service owns configuration interrupts once selected.
            self.raw.take_display_change();
        }
        Ok(())
    }

    fn render(&mut self) -> Option<&mut dyn VirtGpuRender> {
        (self.raw.has_virgl() || self.raw.has_resource_blob()).then_some(self)
    }
}

impl VirtGpuRender for VirtIoGpuDevice {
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
            .map_err(|error| self.command_error(error))?;
        self.contexts.insert(handle.id().get(), id);
        Ok(handle)
    }

    fn destroy_context(&mut self, context: ContextHandle) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let id = self.context_id(context)?;
        let owner = context.id().get();
        // Retain every pair that the host may still use. A retry after Busy
        // resumes with the first pair not confirmed detached.
        while let Some(&(_, key)) = self
            .attachments
            .range((owner, 0)..=(owner, u64::MAX))
            .next()
        {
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
                    // attached resources. Do not report stop proof before
                    // reset, even when the closing file is waiting for it.
                    return Err(self.mark_lost());
                }
            }
            self.attachments.remove(&(owner, key));
        }
        match self.raw.ctx_destroy(id) {
            Ok(()) => {}
            Err(Error::QueueBusy) => return Err(GpuError::Busy),
            Err(_) => {
                return Err(self.mark_lost());
            }
        }
        // Deliver the teardown batch and drain: a closing file releases the
        // attached resources' backing right after this returns.
        self.confirm_drain()?;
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
                self.prepare_registered_backing(mapping, size, DmaDirection::Bidirectional)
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
            return Err(self.command_error(error));
        }
        let attach = if let Some((_, entries)) = &prepared {
            // SAFETY: The mapping remains live through attach and rollback
            // or moves into the table. Commands that access it are leased
            // before publication.
            unsafe { self.raw.resource_attach_backing_segments(id, entries) }
        } else {
            Ok(())
        };
        self.finish_attach(
            handle,
            Resource {
                id,
                attached: prepared.is_some(),
                backing: prepared.map(|(backing, _)| backing),
                kind: ResourceKind::ThreeD(desc),
            },
            attach,
        )
    }

    fn create_blob(
        &mut self,
        context: Option<ContextHandle>,
        desc: BlobDescriptor,
        backing: Option<DmaMapping>,
        initial_commands: &[u8],
        initial_completion: &mut Option<Completion>,
    ) -> Result<BufferHandle, GpuError> {
        *initial_completion = None;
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
            let (backing, entries) = self.prepare_blob_backing(mapping, size)?;
            (Some(backing), entries)
        } else {
            (None, Vec::new())
        };
        if !initial_commands.is_empty() {
            match self.submit_context(
                context.expect("validated host3d context"),
                initial_commands,
                None,
            ) {
                Ok(completion) => *initial_completion = Some(completion),
                Err(error) => {
                    if let Some(GuestAccess::Persistent(access)) =
                        backing.map(|backing| backing.access)
                    {
                        // SAFETY: The new blob's backing was not published.
                        unsafe { self.retire_render_access(&access) };
                    }
                    return Err(error);
                }
            }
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
        self.reap_render_completions();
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
                if let Some(GuestAccess::Persistent(access)) =
                    resource.backing.map(|backing| backing.access)
                {
                    // SAFETY: CREATE_BLOB was not published.
                    unsafe { self.retire_render_access(&access) };
                }
                Err(self.command_error(error))
            }
            // An ambiguous CREATE has already taken ownership of backing.
            // A bounded reset attempt must not return it without stop proof.
            Err(_) => Err(self.mark_lost()),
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
        let resource = &self.resources[&pair.1];
        if matches!(resource.kind, ResourceKind::TwoD(_)) {
            // Only explicit uploads prove read-only guest access. An opaque
            // render context cannot use the 2D resource's read-only lease.
            return Err(GpuError::Unsupported);
        }
        if let Some(backing) = &resource.backing
            && self
                .attachments
                .range((pair.0, 0)..=(pair.0, u64::MAX))
                .any(|&(_, key)| {
                    self.resources[&key]
                        .backing
                        .as_ref()
                        .is_some_and(|other| backing.mapping.shares_access_gate(&other.mapping))
                })
        {
            // A submit conservatively covers the entire context. Two write-
            // capable guest views in the same gate could never be leased
            // together, even with no command in flight.
            return Err(GpuError::Unsupported);
        }
        self.raw
            .ctx_attach_resource(ctx_id, resource_id)
            .map_err(|error| self.command_error(error))?;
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
        let result = self.raw.ctx_detach_resource(ctx_id, resource_id);
        self.reap_render_completions();
        // On rejection or an ambiguous completion keep the attachment in
        // the next submit's access set (or leave the broken queue closed).
        result.map_err(|error| self.command_error(error))?;
        self.attachments.remove(&pair);
        Ok(())
    }

    fn transfer_to_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        let command = self.transfer_command(transfer)?;
        self.submit_with_render_access(&[transfer.resource.id().get()], |raw| {
            raw.transfer_to_host_3d(command)
        })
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
        self.submit_with_render_access(&[transfer.resource.id().get()], |raw| {
            raw.transfer_from_host_3d(command)
        })
    }

    fn submit(&mut self, context: ContextHandle, commands: &[u8]) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        self.submit_context(context, commands, None)
    }

    fn wait_fence(&mut self, fence: u64) -> Result<(), GpuError> {
        self.ensure_ready()?;
        let result = self.raw.wait_fence(fence);
        self.reap_render_completions();
        result.map_err(|error| self.command_error(error))
    }

    fn fence_completed(&mut self, fence: u64) -> Result<bool, GpuError> {
        self.ensure_ready()?;
        // A poll must make progress on its own: deliver anything still
        // accumulated (a no-op after a well-formed transaction boundary) and
        // pump — responses only count once popped.
        self.raw.ctrl_notify();
        self.pump_render_completions()?;
        Ok(self.raw.fence_completed(fence))
    }

    fn ctrl_notify(&mut self) {
        self.raw.ctrl_notify();
    }

    fn capset_info(&mut self, index: u32) -> Result<CapsetInfo, GpuError> {
        self.ensure_ready()?;
        let info = self
            .raw
            .get_capset_info(index)
            .map_err(|error| self.command_error(error))?;
        Ok(CapsetInfo {
            id: info.capset_id,
            max_version: info.max_version,
            max_size: info.max_size,
        })
    }

    fn capset(&mut self, id: u32, version: u32, size: u32) -> Result<Vec<u8>, GpuError> {
        self.ensure_ready()?;
        self.raw
            .get_capset(id, version, size)
            .map_err(|error| self.command_error(error))
    }

    fn submit_ring(
        &mut self,
        context: ContextHandle,
        commands: &[u8],
        ring_idx: u8,
    ) -> Result<Completion, GpuError> {
        self.ensure_ready()?;
        self.submit_context(context, commands, Some(ring_idx))
    }

    fn map_blob(&mut self, resource: BufferHandle, offset: u64) -> Result<u32, GpuError> {
        self.ensure_ready()?;
        let resource_id = self.resource_id(resource)?;
        self.raw
            .map_blob(resource_id, offset)
            .map_err(|error| self.command_error(error))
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

impl VirtIoGpuDevice {
    fn finish_attach(
        &mut self,
        handle: BufferHandle,
        resource: Resource,
        attach: Result<(), Error>,
    ) -> Result<BufferHandle, GpuError> {
        if let Err(error) = attach {
            if !self.cleanup_failed_create(resource.id) {
                // No handle was returned, but the host may still have the
                // addresses. Keep the owner available for retry or isolation.
                self.resources.insert(handle.id().get(), resource);
            }
            return Err(self.command_error(error));
        }
        self.resources.insert(handle.id().get(), resource);
        Ok(handle)
    }

    fn pump_render_completions(&mut self) -> Result<(), GpuError> {
        let result = self.raw.pump_completions();
        self.reap_render_completions();
        result.map_err(|error| self.command_error(error))
    }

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
