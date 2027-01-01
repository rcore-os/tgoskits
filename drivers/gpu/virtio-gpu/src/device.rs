//! The virtio-gpu control device.

use alloc::{sync::Arc, vec::Vec};
use core::{
    hint::spin_loop,
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_virtio_transport::{Device, DeviceType, Interrupt, InterruptStatus};
use dma_api::{DeviceDma, DmaCoherency, DmaDomainId};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{
    BLOB_FLAG_USE_CROSS_DEVICE, BLOB_FLAG_USE_MASK, BLOB_MEM_GUEST, BLOB_MEM_HOST3D,
    BLOB_MEM_HOST3D_GUEST, BlobMemory, CapsetInfo, CursorCommand, CursorSubmission, Error,
    MAP_CACHE_MASK, OutputInfo, Rect, Resource2dFormat, ResourceCreate3d, ResourceCreateBlob,
    Transfer3d,
    ctrl::ControlQueue,
    cursor::CursorQueue,
    wire::{
        CONFIG_BLOB_ALIGNMENT, CONFIG_EVENTS_CLEAR, CONFIG_EVENTS_READ, CONFIG_NUM_SCANOUTS,
        CmdCtxCreate, CmdCtxResource, CmdGetCapset, CmdGetCapsetInfo, CmdResourceCreate3D,
        CmdResourceCreateBlob, CmdResourceMapBlob, CmdSubmit3D, CmdTransferHost3D, Command,
        CtrlHeader, Features, GPU_FLAG_FENCE, MemEntry, ResourceAttachBacking, ResourceCreate2D,
        ResourceFlush, RespCapsetInfo, RespDisplayInfo, RespMapInfo, SUPPORTED_FEATURES,
        SetScanout, SetScanoutBlob, TransferToHost2D, VIRTIO_GPU_EVENT_DISPLAY,
    },
};

const CONTROL_QUEUE: u16 = 0;

/// A device reset was requested, but status zero has not been observed.
///
/// Keep DMA and display resources alive; retry via [`VirtIoGpu::try_stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("virtio-gpu reset has not been confirmed")]
pub struct ResetUnconfirmed;

/// A device shared-memory region backing mappable blob resources.
///
/// Resolved from the PCI `SHARED_MEMORY_CFG` vendor capability by the
/// OS adapter (`VIRTIO_GPU_SHM_ID_HOST_VISIBLE`). Blob resources created with
/// `VIRTGPU_BLOB_FLAG_USE_MAPPABLE` are mapped at caller-chosen offsets inside
/// this window via [`VirtIoGpu::map_blob`], and userspace maps the same
/// guest-physical range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemRegion {
    /// Guest-physical base address of the shared memory BAR.
    pub phys_base: u64,
    /// Size of the window in bytes.
    pub length: u64,
}

/// Display control commands with an individually validated protocol result.
#[derive(Debug, Clone, Copy)]
pub enum DisplayControl {
    /// Copy guest backing into a host 2D resource before another queue uses it.
    Transfer2d {
        /// Region to transfer.
        rect: Rect,
        /// Byte offset into the resource backing.
        offset: u64,
        /// Device resource ID.
        resource_id: u32,
    },
    /// Bind a scanout or disable it using resource ID zero.
    SetScanout {
        /// Region to display, or empty when disabling.
        rect: Rect,
        /// Device scanout index.
        scanout_id: u32,
        /// Device resource ID, or zero.
        resource_id: u32,
    },
    /// Bind one packed plane of a blob resource.
    SetScanoutBlob {
        /// Region to display.
        rect: Rect,
        /// Full image width, before cropping.
        image_width: u32,
        /// Full image height, before cropping.
        image_height: u32,
        /// Device scanout index.
        scanout_id: u32,
        /// Device blob resource ID.
        resource_id: u32,
        /// VirtIO GPU pixel format.
        format: u32,
        /// Plane row pitch in bytes.
        stride: u32,
        /// Plane offset in bytes.
        offset: u32,
    },
    /// Flush changes in a resource to its scanouts.
    Flush {
        /// Region to flush.
        rect: Rect,
        /// Device resource ID.
        resource_id: u32,
    },
}

/// A VirtIO GPU with task-owned control and queue endpoints.
///
/// The driver covers the 2D display path and the virgl 3D path. Capabilities
/// that the device did not negotiate are rejected with [`Error::Unsupported`]
/// instead of being sent anyway.
///
/// # Submission model
///
/// Asynchronous commands batch until [`Self::ctrl_notify`]. Display tokens
/// retain their individual results. A render ticket completes only on a
/// matching successful response. A failed untracked command stops the
/// stream because later commands can depend on it. Blocking queries use
/// dedicated storage and may complete out of order with rendering.
pub struct VirtIoGpu {
    device: Device,
    dma: DeviceDma,
    config_pending: Arc<AtomicBool>,
    /// Queue carrying control commands, with the async submission state.
    pub(crate) ctrl: ControlQueue,
    cursor: Option<CursorQueue>,
    /// Next per-device fence ID for the wire, shared by all control paths.
    next_wire_fence: u64,
    /// Driver-local completion tickets, issued only for accepted render work.
    next_render_ticket: u64,
    /// Whether the VIRGL 3D feature was negotiated.
    has_virgl: bool,
    /// Whether `VIRTIO_GPU_F_RESOURCE_BLOB` was negotiated.
    has_resource_blob: bool,
    /// Whether `VIRTIO_GPU_F_CONTEXT_INIT` was negotiated.
    has_context_init: bool,
    /// The device-advertised blob alignment requirement, read from the
    /// config only when `VIRTIO_GPU_F_BLOB_ALIGNMENT` was negotiated.
    blob_alignment: Option<u32>,
    /// Device-advertised scanouts, capped to the protocol's sixteen entries.
    num_scanouts: u32,
    reset_requested: bool,
    reset_done: bool,
    /// Shared-memory region backing mappable blob resources, when the
    /// OS adapter resolved one from the bus (PCI `SHARED_MEMORY_CFG`).
    hostmem: Option<HostMemRegion>,
}

impl VirtIoGpu {
    /// Initialises the VirtIO `device` and negotiates the feature set.
    ///
    /// `clock` must return monotonically increasing nanoseconds (for example
    /// a platform monotonic-time reader). It bounds the driver's blocking
    /// waits — `wait_fence` and the teardown drains — so a stalled or dead
    /// host unwedges the caller with [`Error::TimedOut`] after a fixed time
    /// instead of spinning forever under the consumer's global lock.
    ///
    /// `bind_dma` runs only after the device has proved that it uses guest
    /// physical addresses. It must bind this transport's coherent RAM windows.
    /// Request cursorq only when the adapter routes queue 1 notifications and
    /// completions. Queue support alone does not guarantee cursor image retirement.
    pub fn new(
        mut device: Device,
        clock: fn() -> u64,
        setup_cursor: bool,
        bind_dma: impl FnOnce() -> Result<DeviceDma, Error>,
    ) -> Result<Self, Error> {
        if device.device_type() != DeviceType::GPU {
            return Err(ax_virtio_transport::Error::InvalidDevice.into());
        }
        // Do not negotiate ACCESS_PLATFORM: backing uses coherent guest-physical addresses.
        let negotiated =
            Features::from_bits_truncate(device.negotiate(SUPPORTED_FEATURES.bits(), 0)?);
        let dma = bind_dma()?;
        if dma.info().domain() != DmaDomainId::Direct
            || dma.info().coherency() != DmaCoherency::Coherent
        {
            return Err(Error::Unsupported);
        }
        let num_scanouts = device.read_consistent(|device| device.read_u32(CONFIG_NUM_SCANOUTS))?;
        let has_virgl = negotiated.contains(Features::VIRGL);
        let has_resource_blob = negotiated.contains(Features::RESOURCE_BLOB);
        let has_context_init = negotiated.contains(Features::CONTEXT_INIT);
        // The alignment register only exists once the feature was negotiated.
        let blob_alignment = negotiated
            .contains(Features::BLOB_ALIGNMENT)
            .then(|| device.read_consistent(|device| device.read_u32(CONFIG_BLOB_ALIGNMENT)))
            .transpose()?;
        let event_idx = negotiated.contains(Features::RING_EVENT_IDX);
        let cursor = if setup_cursor && num_scanouts != 0 && !device.legacy() {
            CursorQueue::allocate(&mut device, &dma, event_idx)?
        } else {
            None
        };
        let config_pending = Arc::new(AtomicBool::new(false));
        let ctrl = ControlQueue::new(
            &mut device,
            CONTROL_QUEUE,
            &dma,
            negotiated.contains(Features::RING_INDIRECT_DESC),
            event_idx,
            clock,
        )?;
        log::info!(
            "virtio-gpu features: negotiated={negotiated:?}, has_virgl={has_virgl}, \
             has_resource_blob={has_resource_blob}, has_context_init={has_context_init}, \
             blob_alignment={blob_alignment:?}"
        );

        let mut gpu = Self {
            device,
            dma,
            config_pending,
            ctrl,
            cursor,
            next_wire_fence: 1,
            next_render_ticket: 1,
            has_virgl,
            has_resource_blob,
            has_context_init,
            blob_alignment,
            num_scanouts: num_scanouts.min(16),
            reset_requested: false,
            reset_done: false,
            hostmem: None,
        };
        if let Some(cursor) = &gpu.cursor {
            // SAFETY: the cursor was prepared on this device before either
            // queue was published, and the GPU retains its page until reset.
            unsafe { cursor.publish(&mut gpu.device) };
        }
        if let Err(error) = gpu.device.finish() {
            // A published queue cannot be released without stop proof, even
            // when initialization fails before handing the GPU to a caller.
            gpu.discard_unpublished();
            return Err(error.into());
        }
        Ok(gpu)
    }

    /// DMA capability bound to this device before either queue was published.
    pub fn dma(&self) -> &DeviceDma {
        &self.dma
    }

    /// Publishes the shared-memory region backing mappable blob resources.
    ///
    /// The OS adapter resolves the region from the bus capability before the
    /// device is registered; mapping requests before this call fail with
    /// [`Error::Unsupported`].
    pub fn attach_hostmem(&mut self, region: HostMemRegion) {
        self.hostmem = Some(region);
    }

    /// The shared-memory region backing mappable blob resources, if the bus
    /// exposed one.
    pub fn hostmem(&self) -> Option<HostMemRegion> {
        self.hostmem
    }

    /// The device-advertised blob alignment requirement, when
    /// `VIRTIO_GPU_F_BLOB_ALIGNMENT` was negotiated.
    pub fn blob_alignment(&self) -> Option<u32> {
        self.blob_alignment
    }

    /// Number of output slots exposed by this device.
    pub fn output_count(&self) -> u32 {
        self.num_scanouts
    }

    /// Reports whether this owner can currently submit cursorq commands.
    pub fn has_cursor_queue(&self) -> bool {
        !self.reset_requested
            && self.cursor.as_ref().is_some_and(CursorQueue::is_usable)
            && self.transport_ready()
    }

    /// Submits and notifies cursorq without waiting for controlq or a fence.
    ///
    /// A full queue returns [`Error::QueueBusy`] without accepting the command.
    /// Reclaim completions and retry in task context.
    pub fn cursor_submit(&mut self, command: CursorCommand) -> Result<CursorSubmission, Error> {
        self.check_cursor_transport()?;
        self.cursor
            .as_mut()
            .ok_or(Error::Unsupported)?
            .submit(command, self.num_scanouts)
    }

    /// Reclaims one consumed cursor descriptor in task context.
    ///
    /// Drain until `Ok(None)` on a shared queue interrupt. A returned ID
    /// proves command-buffer consumption, not vblank, scanout latch, or
    /// retirement of a display resource. An invalid used entry breaks the
    /// queue and requires reset.
    pub fn cursor_reclaim(&mut self) -> Result<Option<CursorSubmission>, Error> {
        self.check_cursor_transport()?;
        self.cursor.as_mut().ok_or(Error::Unsupported)?.reclaim()
    }

    #[cfg(feature = "render")]
    pub(crate) fn is_reset(&self) -> bool {
        self.reset_done
    }

    /// Reads the current connection and preferred rectangle for an output.
    pub fn output_info(&mut self, index: u32) -> Result<OutputInfo, Error> {
        if index >= self.num_scanouts {
            return Err(Error::InvalidParam);
        }
        let info = self.display_info()?;
        let mode = info.pmodes[index as usize];
        Ok(OutputInfo {
            rect: mode.rect,
            enabled: mode.enabled != 0,
        })
    }

    /// Transfers the sole destructive interrupt reader to an IRQ handler.
    pub fn take_interrupt(&mut self) -> Result<GpuInterrupt, Error> {
        Ok(GpuInterrupt {
            interrupt: self.device.take_interrupt()?,
            config_pending: Arc::clone(&self.config_pending),
        })
    }

    /// Handles a configuration hint in task context without re-reading the ISR.
    ///
    /// Only `VIRTIO_GPU_EVENT_DISPLAY` is cleared. An unreadable event register
    /// conservatively reports a display change, and a clear failure does not
    /// suppress the event.
    pub fn take_display_change(&mut self) -> bool {
        if !self.config_pending.swap(false, Ordering::AcqRel) {
            return false;
        }
        match self.device.read_u32(CONFIG_EVENTS_READ) {
            Ok(events) if events & VIRTIO_GPU_EVENT_DISPLAY != 0 => {
                let _ = self
                    .device
                    .write_u32(CONFIG_EVENTS_CLEAR, VIRTIO_GPU_EVENT_DISPLAY);
                true
            }
            Ok(_) => false,
            Err(_) => true,
        }
    }

    /// Returns the device's current display resolution in pixels.
    pub fn resolution(&mut self) -> Result<(u32, u32), Error> {
        let info = self.output_info(0)?;
        Ok((info.rect.width, info.rect.height))
    }

    // --- 2D resource and scanout commands ---

    /// Create a 2D resource and wait for the host to confirm it.
    pub fn resource_create_2d(
        &mut self,
        resource_id: u32,
        width: u32,
        height: u32,
        format: Resource2dFormat,
    ) -> Result<(), Error> {
        let token = self.enqueue_display_create(resource_id, width, height, format)?;
        self.wait_display_resource(token)
    }

    /// Accept a display command without blocking. The token must be consumed
    /// via [`Self::take_display_result`] even when the operation fails.
    /// Call [`Self::ctrl_notify`] after batching, then service completions with
    /// [`Self::pump_completions`]. Queue admission does not imply completion.
    pub fn submit_display_control(
        &mut self,
        control: DisplayControl,
    ) -> Result<crate::ControlToken, Error> {
        match control {
            DisplayControl::Transfer2d {
                rect,
                offset,
                resource_id,
            } => self.enqueue_display_fenced(Command::TRANSFER_TO_HOST_2D, None, |header| {
                TransferToHost2D {
                    header,
                    rect,
                    offset,
                    resource_id,
                    _padding: 0,
                }
            }),
            DisplayControl::SetScanout {
                rect,
                scanout_id,
                resource_id,
            } => self.enqueue_display_fenced(Command::SET_SCANOUT, None, |header| SetScanout {
                header,
                rect,
                scanout_id,
                resource_id,
            }),
            DisplayControl::SetScanoutBlob {
                rect,
                image_width,
                image_height,
                scanout_id,
                resource_id,
                format,
                stride,
                offset,
            } => {
                if !self.has_resource_blob {
                    return Err(Error::Unsupported);
                }
                self.enqueue_display_fenced(Command::SET_SCANOUT_BLOB, None, |header| {
                    SetScanoutBlob {
                        header,
                        rect,
                        scanout_id,
                        resource_id,
                        width: image_width,
                        height: image_height,
                        format,
                        _padding: 0,
                        strides: [stride, 0, 0, 0],
                        offsets: [offset, 0, 0, 0],
                    }
                })
            }
            DisplayControl::Flush { rect, resource_id } => {
                self.enqueue_display_fenced(Command::RESOURCE_FLUSH, None, |header| ResourceFlush {
                    header,
                    rect,
                    resource_id,
                    _padding: 0,
                })
            }
        }
    }

    /// Attaches device-visible ranges to a resource in their supplied order.
    /// Waits for the host to confirm the attachment.
    ///
    /// # Safety
    ///
    /// All ranges must remain allocated and mapped until confirmed detach,
    /// unref or reset, even if the attachment response is lost. The caller
    /// must exclude conflicting access for as long as the host can access
    /// the bytes. For ordinary transfer backing, where ATTACH only registers
    /// addresses, the caller may coordinate access per fenced command.
    pub unsafe fn resource_attach_backing_segments(
        &mut self,
        resource_id: u32,
        segments: &[BlobMemory],
    ) -> Result<(), Error> {
        // SAFETY: the caller retains all ranges through teardown.
        let token = unsafe { self.enqueue_display_attach(resource_id, segments) }?;
        self.wait_display_resource(token)
    }

    pub(crate) fn enqueue_display_create(
        &mut self,
        resource_id: u32,
        width: u32,
        height: u32,
        format: Resource2dFormat,
    ) -> Result<crate::ControlToken, Error> {
        self.enqueue_display_fenced(Command::RESOURCE_CREATE_2D, None, |header| {
            ResourceCreate2D {
                header,
                resource_id,
                format,
                width,
                height,
            }
        })
    }

    /// # Safety
    ///
    /// Retain all registered ranges through detach, unref or reset.
    /// Coordinate conflicting access as in resource_attach_backing_segments.
    pub(crate) unsafe fn enqueue_display_attach(
        &mut self,
        resource_id: u32,
        segments: &[BlobMemory],
    ) -> Result<crate::ControlToken, Error> {
        let (nr_entries, data) = encode_backing_segments(segments)?;
        self.enqueue_display_fenced(Command::RESOURCE_ATTACH_BACKING, Some(&data), |header| {
            ResourceAttachBacking {
                header,
                resource_id,
                nr_entries,
            }
        })
    }

    #[cfg(feature = "render")]
    pub(crate) fn enqueue_display_detach(
        &mut self,
        resource_id: u32,
    ) -> Result<crate::ControlToken, Error> {
        self.enqueue_teardown(resource_id, crate::render::TeardownStep::Detach)
    }

    #[cfg(feature = "render")]
    pub(crate) fn unref_display_resource(&mut self, resource_id: u32) -> Result<(), Error> {
        let token = self.enqueue_display_unref(resource_id)?;
        self.wait_display_resource(token)
    }

    #[cfg(feature = "render")]
    pub(crate) fn enqueue_display_unref(
        &mut self,
        resource_id: u32,
    ) -> Result<crate::ControlToken, Error> {
        self.enqueue_teardown(resource_id, crate::render::TeardownStep::Unref)
    }

    #[cfg(feature = "render")]
    pub(crate) fn enqueue_teardown(
        &mut self,
        resource_id: u32,
        step: crate::render::TeardownStep,
    ) -> Result<crate::ControlToken, Error> {
        use crate::render::TeardownStep;

        let command = match step {
            TeardownStep::Unmap => Command::RESOURCE_UNMAP_BLOB,
            TeardownStep::Detach => Command::RESOURCE_DETACH_BACKING,
            TeardownStep::Unref => Command::RESOURCE_UNREF,
        };
        self.enqueue_display_fenced(command, None, |header| crate::wire::ResourceRelease {
            header,
            resource_id,
            _padding: 0,
        })
    }

    #[cfg(feature = "render")]
    pub(crate) fn teardown_ready(&self) -> bool {
        !self.reset_requested && self.transport_ready()
    }

    // --- 3D (virgl) commands ---

    /// Whether the device negotiated virgl 3D support.
    pub fn has_virgl(&self) -> bool {
        self.has_virgl
    }

    /// Whether the device negotiated `VIRTIO_GPU_F_RESOURCE_BLOB`.
    ///
    /// Blob resources are what makes host-visible memory and dma-buf sharing
    /// (PRIME) possible. Note that a plain `GUEST` blob only needs this
    /// feature, not VIRGL; only `HOST3D` blobs need a rendering context.
    pub fn has_resource_blob(&self) -> bool {
        self.has_resource_blob
    }

    /// Whether the device negotiated `VIRTIO_GPU_F_CONTEXT_INIT`.
    ///
    /// Linux reports this as `has_context_init` in
    /// `virtgpu_getparam_ioctl()`; Mesa uses it to decide between the
    /// context-init protocol (a capset ID in `CTX_CREATE`) and the legacy
    /// VIRGL path. This is the actual negotiation result and is independent of
    /// `has_virgl`.
    pub fn has_context_init(&self) -> bool {
        self.has_context_init
    }

    /// Queries capset metadata by index, starting at 0.
    pub fn get_capset_info(&mut self, capset_index: u32) -> Result<CapsetInfo, Error> {
        self.require_virgl()?;
        let response: RespCapsetInfo = self.request(CmdGetCapsetInfo {
            header: CtrlHeader::with_type(Command::GET_CAPSET_INFO),
            capset_index,
            _padding: 0,
        })?;
        response.header.check_type(Command::OK_CAPSET_INFO)?;
        Ok(CapsetInfo {
            capset_id: response.capset_id,
            max_version: response.capset_max_version,
            max_size: response.capset_max_size,
        })
    }

    /// Retrieves the capset data for `capset_id` and `version`.
    ///
    /// `size` is the upper bound from [`VirtIoGpu::get_capset_info`]. Only the
    /// bytes the device actually wrote are returned, and a `size` that would not
    /// fit the receive buffer is rejected with [`Error::ResponseTooLarge`]
    /// rather than truncated.
    pub fn get_capset(
        &mut self,
        capset_id: u32,
        version: u32,
        size: u32,
    ) -> Result<Vec<u8>, Error> {
        self.require_virgl()?;
        let header_len = size_of::<CtrlHeader>();
        let capacity = self.ctrl.sync_response().len().saturating_sub(header_len);
        if size as usize > capacity {
            return Err(Error::ResponseTooLarge);
        }

        let (header, used_len): (CtrlHeader, usize) = self.request_with_len(CmdGetCapset {
            header: CtrlHeader::with_type(Command::GET_CAPSET),
            capset_id,
            capset_version: version,
        })?;
        header.check_type(Command::OK_CAPSET)?;

        // `size` is only an upper bound: slice by the bytes the device actually
        // wrote so stale receive-buffer contents never leak into the blob.
        let start = header_len;
        let end = used_len.clamp(start, start + size as usize);
        Ok(self.ctrl.sync_response()[start..end].to_vec())
    }

    /// Creates a 3D rendering context.
    ///
    /// `context_init` carries the capset ID that selects the context protocol
    /// (0 for virgl1, 2 for virgl2). `name` is a debug label the host may show;
    /// it is truncated to 64 bytes. Fire-and-forget (Linux
    /// `virtio_gpu_cmd_context_create` doesn't wait): every later command for
    /// this context is enqueued after it on the same ring.
    ///
    /// The context-init protocol is only available when the device negotiated
    /// `VIRTIO_GPU_F_CONTEXT_INIT`, so a non-zero `context_init` on a device
    /// without it is rejected with [`Error::Unsupported`] instead of being sent.
    /// The legacy `context_init == 0` path still works whenever VIRGL was
    /// negotiated.
    pub fn ctx_create(&mut self, ctx_id: u32, name: &str, context_init: u32) -> Result<(), Error> {
        self.require_virgl()?;
        if context_init != 0 && !self.has_context_init {
            return Err(Error::Unsupported);
        }
        let mut cmd = CmdCtxCreate {
            header: CtrlHeader::with_type_and_ctx(Command::CTX_CREATE, ctx_id),
            nlen: 0,
            context_init,
            debug_name: [0u8; 64],
        };
        let bytes = name.as_bytes();
        let nlen = bytes.len().min(cmd.debug_name.len());
        cmd.debug_name[..nlen].copy_from_slice(&bytes[..nlen]);
        cmd.nlen = nlen as u32;
        self.ctrl.enqueue(&cmd, None, 0).map(|_| ())
    }

    /// Destroys a 3D rendering context. Fire-and-forget (Linux
    /// `virtio_gpu_cmd_context_destroy` doesn't wait).
    pub fn ctx_destroy(&mut self, ctx_id: u32) -> Result<(), Error> {
        self.require_virgl()?;
        self.ctrl
            .enqueue(
                &CtrlHeader::with_type_and_ctx(Command::CTX_DESTROY, ctx_id),
                None,
                0,
            )
            .map(|_| ())
    }

    /// Attaches a resource to a rendering context. Fire-and-forget (Linux
    /// `virtio_gpu_cmd_ctx_attach_resource` doesn't wait); see the
    /// [`VirtIoGpu`] submission-model docs for the ordering argument.
    pub fn ctx_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> Result<(), Error> {
        self.require_virgl()?;
        self.ctrl
            .enqueue(
                &CmdCtxResource {
                    header: CtrlHeader::with_type_and_ctx(Command::CTX_ATTACH_RESOURCE, ctx_id),
                    resource_id,
                    _padding: 0,
                },
                None,
                0,
            )
            .map(|_| ())
    }

    /// Detaches a resource from a rendering context and waits for its own
    /// matching fenced success reply. Enqueue or drain alone does not prove
    /// that the host removed the attachment.
    pub fn ctx_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> Result<(), Error> {
        self.require_virgl()?;
        let wire = self.wire_fence()?;
        let request = CmdCtxResource {
            header: CtrlHeader::with_fence(Command::CTX_DETACH_RESOURCE, ctx_id, wire),
            resource_id,
            _padding: 0,
        };
        let token = self.ctrl.enqueue_tracked(&request, None)?;
        self.next_wire_fence = wire + 1;
        self.wait_display_resource(token)
    }

    /// Creates a 3D resource such as a texture, render target or buffer.
    /// Fire-and-forget (Linux `virtio_gpu_cmd_resource_create_3d` doesn't
    /// wait); see the [`VirtIoGpu`] submission-model docs for the ordering
    /// argument.
    pub fn resource_create_3d(&mut self, params: ResourceCreate3d) -> Result<(), Error> {
        self.require_virgl()?;
        self.ctrl
            .enqueue(
                &CmdResourceCreate3D {
                    header: CtrlHeader::with_type_and_ctx(
                        Command::RESOURCE_CREATE_3D,
                        params.ctx_id,
                    ),
                    resource_id: params.resource_id,
                    target: params.target,
                    format: params.format,
                    bind: params.bind,
                    width: params.width,
                    height: params.height,
                    depth: params.depth,
                    array_size: params.array_size,
                    last_level: params.last_level,
                    nr_samples: params.nr_samples,
                    flags: params.flags,
                    _padding: 0,
                },
                None,
                0,
            )
            .map(|_| ())
    }

    /// Enqueues a fenced transfer from guest memory to the host and returns
    /// its completion ticket without waiting. Use this transfer's own fence
    /// before permitting conflicting access to the guest backing.
    pub fn transfer_to_host_3d(&mut self, params: Transfer3d) -> Result<u64, Error> {
        self.transfer_3d(Command::TRANSFER_TO_HOST_3D, params)
    }

    /// Returns a ticket for a fenced host-to-guest transfer. The caller
    /// waits for this ticket and synchronizes the backing before reading it.
    pub fn transfer_from_host_3d(&mut self, params: Transfer3d) -> Result<u64, Error> {
        let completion = self.transfer_3d(Command::TRANSFER_FROM_HOST_3D, params)?;
        self.ctrl_notify();
        Ok(completion)
    }

    fn transfer_3d(&mut self, command: Command, params: Transfer3d) -> Result<u64, Error> {
        self.require_virgl()?;
        let wire = self.wire_fence()?;
        self.enqueue_render(
            &CmdTransferHost3D {
                header: CtrlHeader::with_fence(command, params.ctx_id, wire),
                box_: params.box_,
                offset: params.offset,
                resource_id: params.resource_id,
                level: params.level,
                stride: params.stride,
                layer_stride: params.layer_stride,
            },
            None,
            wire,
        )
    }

    /// Submits a virgl command stream to a rendering context and returns the
    /// driver-local completion ticket.
    ///
    /// `cmds` is the encoded stream produced by the Mesa virgl Gallium driver
    /// in userspace and is sent as a second buffer next to the `SUBMIT_3D`
    /// header. The submit is fire-and-forget: it returns as soon as the stream
    /// is enqueued, not when rendering has finished. The command carries
    /// `VIRTIO_GPU_FLAG_FENCE` with a separate wire ID, so the host pops the used
    /// entry corresponding to the local ticket only
    /// when the virgl fence fires, i.e. after the host finished decoding and
    /// executing the batch (Linux fences every EXECBUFFER; `virtio_gpu_init_submit`,
    /// virtgpu_submit.c). Block on [`VirtIoGpu::wait_fence`] (which also
    /// delivers the batch) or poll [`VirtIoGpu::fence_completed`] alongside
    /// [`VirtIoGpu::ctrl_notify`] before reading back anything the batch
    /// renders. Mirrors Linux `virtio_gpu_cmd_submit` (enqueue-and-return).
    pub fn submit_3d(&mut self, ctx_id: u32, cmds: &[u8]) -> Result<u64, Error> {
        self.require_virgl()?;
        if !cmds.len().is_multiple_of(size_of::<u32>()) {
            return Err(Error::InvalidParam);
        }
        let size = u32::try_from(cmds.len()).map_err(|_| Error::Overflow)?;
        let wire = self.wire_fence()?;
        let req = CmdSubmit3D {
            header: CtrlHeader::with_fence(Command::SUBMIT_3D, ctx_id, wire),
            size,
            _padding: 0,
        };
        self.enqueue_render(&req, Some(cmds), wire)
    }

    /// Ring-aware variant of [`VirtIoGpu::submit_3d`] for contexts that
    /// declare command rings (venus and other ring-based capsets).
    ///
    /// The header sets `VIRTIO_GPU_FLAG_INFO_RING_IDX` next to the fence flag
    /// so the host retires the wire fence on the named ring's timeline
    /// (`virtio_gpu_fence_emit`). Semantics otherwise match
    /// [`VirtIoGpu::submit_3d`].
    pub fn submit_3d_ring(&mut self, ctx_id: u32, cmds: &[u8], ring_idx: u8) -> Result<u64, Error> {
        self.require_virgl()?;
        if !cmds.len().is_multiple_of(size_of::<u32>()) {
            return Err(Error::InvalidParam);
        }
        let size = u32::try_from(cmds.len()).map_err(|_| Error::Overflow)?;
        let wire = self.wire_fence()?;
        let req = CmdSubmit3D {
            header: CtrlHeader::with_fence_ring(Command::SUBMIT_3D, ctx_id, wire, ring_idx),
            size,
            _padding: 0,
        };
        self.enqueue_render(&req, Some(cmds), wire)
    }

    /// Maps a host-3D blob resource into the shared-memory window at
    /// `offset` (blocking, Linux `virtio_gpu_cmd_resource_map_blob`).
    ///
    /// The caller owns offset allocation inside the region published by
    /// [`VirtIoGpu::attach_hostmem`] — the host does not choose it. Returns
    /// the device-reported `map_info` (`VIRTIO_GPU_MAP_CACHE_*` bits), which
    /// tells userspace whether the mapping may be cached.
    pub fn map_blob(&mut self, resource_id: u32, offset: u64) -> Result<u32, Error> {
        if !self.has_resource_blob || self.hostmem.is_none() {
            return Err(Error::Unsupported);
        }
        let resp: RespMapInfo = self
            .request(CmdResourceMapBlob {
                header: CtrlHeader::with_type(Command::RESOURCE_MAP_BLOB),
                resource_id,
                _padding: 0,
                offset,
            })
            .inspect_err(|error| {
                // Unlike queries, MAP can expose a caller-owned BAR slot. Do
                // not return it after an ambiguous response until DMA stops.
                if matches!(error, Error::DeviceLost) {
                    self.reset();
                }
            })?;
        resp.header
            .check_type(Command::OK_MAP_INFO)
            .map_err(|_| Error::InvalidResponse)?;
        Ok(resp.map_info & MAP_CACHE_MASK)
    }

    /// Creates a blob resource such as host-visible memory or a dma-buf.
    /// Fire-and-forget (Linux `virtio_gpu_cmd_resource_create_blob` doesn't
    /// wait).
    ///
    /// The parameters are validated before anything is sent:
    ///
    /// * `blob_mem` must be one of [`BLOB_MEM_GUEST`], [`BLOB_MEM_HOST3D`] or
    ///   [`BLOB_MEM_HOST3D_GUEST`];
    /// * `size` must be non-zero;
    /// * `blob_flags` may only set the low three, defined
    ///   `VIRTGPU_BLOB_FLAG_USE_*` bits, and cross-device blobs are rejected
    ///   because the required UUID feature is not negotiated ([`Error::Unsupported`]);
    /// * `GUEST` and `HOST3D_GUEST` blobs must pass a non-empty `mem_entries`
    ///   whose lengths are each non-zero, whose `paddr + length` ranges do not
    ///   wrap the 64-bit address space, and whose lengths sum (checked) to at
    ///   least `size`;
    /// * `HOST3D` blobs must pass no guest backing at all.
    ///
    /// # Safety
    ///
    /// For `GUEST` and `HOST3D_GUEST` blobs the device reads and writes the
    /// guest memory at the addresses in the entries. The caller must guarantee
    /// that every range is valid device-accessible memory and stays allocated
    /// and free of concurrent access for as long as the blob resource exists,
    /// until confirmed resource retirement or reset. The ranges
    /// must also cover `size` bytes in total: a blob larger than its backing
    /// would let the device reach past the end of the provided ranges.
    /// `HOST3D` blobs must pass no entries at all.
    pub unsafe fn resource_create_blob(
        &mut self,
        params: ResourceCreateBlob<'_>,
    ) -> Result<(), Error> {
        if !self.has_resource_blob {
            return Err(Error::Unsupported);
        }

        // Only the low three `VIRTGPU_BLOB_FLAG_USE_*` bits are defined; any
        // other bit is a caller bug, not something the device should see.
        if params.blob_flags & !BLOB_FLAG_USE_MASK != 0 {
            return Err(Error::InvalidParam);
        }
        // This crate neither negotiates `VIRTIO_GPU_F_RESOURCE_UUID` nor
        // implements `RESOURCE_ASSIGN_UUID`, so a cross-device blob cannot be
        // honoured. Reject it instead of forwarding a flag the device would
        // accept without the guest ever being able to name the host blob.
        if params.blob_flags & BLOB_FLAG_USE_CROSS_DEVICE != 0 {
            return Err(Error::Unsupported);
        }
        if params.size == 0 {
            return Err(Error::InvalidParam);
        }

        let guest_backed = match params.blob_mem {
            BLOB_MEM_GUEST => true,
            BLOB_MEM_HOST3D_GUEST => true,
            BLOB_MEM_HOST3D => false,
            _ => return Err(Error::InvalidParam),
        };
        let host3d = matches!(params.blob_mem, BLOB_MEM_HOST3D | BLOB_MEM_HOST3D_GUEST);
        if host3d && !self.has_virgl {
            return Err(Error::Unsupported);
        }

        if guest_backed {
            let mut total: u64 = 0;
            for entry in params.mem_entries {
                if entry.length == 0 {
                    return Err(Error::InvalidParam);
                }
                // The device reads and writes `paddr..paddr + length`; a
                // wrapped extent would name a range unrelated to the caller's
                // backing.
                entry
                    .paddr
                    .checked_add(u64::from(entry.length))
                    .ok_or(Error::Overflow)?;
                total = total
                    .checked_add(u64::from(entry.length))
                    .ok_or(Error::Overflow)?;
            }
            // A blob larger than its backing would let the device reach past
            // the end of the provided ranges, so require the ranges to cover
            // `size` bytes. An empty slice sums to zero and fails this check.
            if total < params.size {
                return Err(Error::InvalidParam);
            }
        } else if !params.mem_entries.is_empty() {
            // `HOST3D` blobs are backed by host memory and must carry no guest
            // ranges; virglrenderer rejects a nonzero `num_iovs`.
            return Err(Error::InvalidParam);
        }

        let nr_entries = u32::try_from(params.mem_entries.len()).map_err(|_| Error::Overflow)?;
        let capacity = params
            .mem_entries
            .len()
            .checked_mul(size_of::<MemEntry>())
            .ok_or(Error::Overflow)?;
        let mut data = Vec::with_capacity(capacity);
        for entry in params.mem_entries {
            data.extend_from_slice(
                MemEntry {
                    addr: entry.paddr,
                    length: entry.length,
                    padding: 0,
                }
                .as_bytes(),
            );
        }

        self.ctrl
            .enqueue(
                &CmdResourceCreateBlob {
                    header: CtrlHeader::with_type_and_ctx(
                        Command::RESOURCE_CREATE_BLOB,
                        params.ctx_id,
                    ),
                    resource_id: params.resource_id,
                    blob_mem: params.blob_mem,
                    blob_flags: params.blob_flags,
                    nr_entries,
                    blob_id: params.blob_id,
                    size: params.size,
                },
                (!data.is_empty()).then_some(&data),
                0,
            )
            .map(|_| ())
    }

    // --- Completion and fence API ---

    /// Delivers all fire-and-forget control commands accumulated since the
    /// last kick with a single MMIO write — Linux `virtio_gpu_notify()` at the
    /// transaction boundary.
    ///
    /// This is what delivers every command enqueued since the last notify —
    /// a transaction that enqueues fire-and-forget commands and never calls
    /// this leaves them undelivered (the Linux DRM ioctls carry the same
    /// obligation, discharged by their end-of-ioctl `virtio_gpu_notify()`).
    /// No-op when nothing has accumulated.
    pub fn ctrl_notify(&mut self) {
        self.ctrl.notify();
    }

    /// Pop and reclaim every used control-queue entry currently available.
    ///
    /// Recycles the descriptors, records individual fence completions, and logs
    /// device-side error responses. This is the counterpart of Linux's
    /// IRQ-driven `virtio_gpu_dequeue_ctrl_func`; call it from the task-context
    /// service path and/or from the polling wait paths. Entries belonging to
    /// an in-flight blocking command are left for their waiter.
    ///
    /// # Errors
    ///
    /// Returns [`Error::QueueBroken`] after the device was reset or the queue
    /// observed a foreign completion; the queue is then unusable.
    pub fn pump_completions(&mut self) -> Result<(), Error> {
        self.ctrl.pump_completions()
    }

    /// Block until the response for `fence_id` has been popped from the
    /// control queue. Other tickets may finish out of order. Bounded by the
    /// wait timeout — see [`VirtIoGpu::new`].
    ///
    /// Also delivers fire-and-forget commands accumulated since the last kick
    /// before waiting — the fenced entry itself may not have reached the host
    /// yet (the consumer's boundary [`VirtIoGpu::ctrl_notify`] may not have
    /// run).
    pub fn wait_fence(&mut self, fence_id: u64) -> Result<(), Error> {
        self.ctrl.wait_fence(fence_id)
    }

    /// Block until every enqueued command — fire-and-forget and synchronous
    /// alike — has been popped from the queue, and everything parked has been
    /// re-added and popped too. Teardown paths use this as the completion
    /// proof before handing device-accessible memory back to its owner.
    ///
    /// Bounded by the wait timeout: on [`Error::TimedOut`] the host is
    /// unrecoverably stalled and memory released after this error may race a
    /// device that is still (or was never) done — callers that cannot accept
    /// that race must reset the device instead (see [`VirtIoGpu::reset`]).
    pub fn wait_idle(&mut self) -> Result<(), Error> {
        self.ctrl.wait_idle()
    }

    /// Non-blocking fence query: has the response for `fence_id` been popped?
    ///
    /// Only reflects batches that have actually been delivered to the host; a
    /// consumer that only polls must ensure delivery itself (e.g.
    /// [`VirtIoGpu::ctrl_notify`] at the transaction boundary, or a
    /// [`VirtIoGpu::wait_fence`]). Only popped entries count, so without a
    /// service path calling [`VirtIoGpu::pump_completions`] the poll loop must
    /// call it itself. The
    /// counterpart of Linux `dma_resv_test_signaled` in the NOWAIT probe of
    /// `virtio_gpu_wait_ioctl` (virtgpu_ioctl.c).
    pub fn fence_completed(&self, fence_id: u64) -> bool {
        self.ctrl.fence_completed(fence_id)
    }

    fn check_cursor_transport(&self) -> Result<(), Error> {
        if self.reset_requested {
            return Err(Error::DeviceLost);
        }
        if self.cursor.is_none() {
            return Err(Error::Unsupported);
        }
        if !self.transport_ready() {
            return Err(Error::DeviceLost);
        }
        Ok(())
    }

    fn transport_ready(&self) -> bool {
        self.device.is_running()
    }

    /// Each token retains the result of its own wire command.
    fn enqueue_display_fenced<Req: IntoBytes + Immutable>(
        &mut self,
        command: Command,
        data: Option<&[u8]>,
        request: impl FnOnce(CtrlHeader) -> Req,
    ) -> Result<crate::ControlToken, Error> {
        let wire = self.wire_fence()?;
        let req = request(CtrlHeader::with_fence(command, 0, wire));
        let token = self.ctrl.enqueue_tracked(&req, data)?;
        self.next_wire_fence = wire + 1;
        Ok(token)
    }

    fn wait_display_resource(&mut self, token: crate::ControlToken) -> Result<(), Error> {
        self.ctrl_notify();
        loop {
            let progress = self.pump_completions();
            let result = self.take_display_result(token)?;
            if result.is_some() {
                return Ok(());
            }
            progress?;
            spin_loop();
        }
    }

    /// Take the terminal result once, or return `Ok(None)` if still pending.
    /// Failure does not establish that the device stopped accessing memory.
    pub fn take_display_result(&mut self, token: crate::ControlToken) -> Result<Option<()>, Error> {
        self.ctrl.take_control_result(token)
    }

    /// Rejects 3D commands when virgl was not negotiated.
    ///
    /// Every 3D command is undefined without the feature and the host would
    /// reject it, so the driver fails early with a domain error.
    fn require_virgl(&self) -> Result<(), Error> {
        if self.has_virgl {
            Ok(())
        } else {
            Err(Error::Unsupported)
        }
    }

    /// Issues a local ticket only after acceptance. Commands with a wire
    /// fence also consume the ID used to build the request, including when
    /// accepted into the parking FIFO. Neither counter advances on rejection.
    fn enqueue_render<Req: IntoBytes + Immutable>(
        &mut self,
        req: &Req,
        data: Option<&[u8]>,
        wire: u64,
    ) -> Result<u64, Error> {
        let completion = self.next_render_ticket;
        let next = completion.checked_add(1).ok_or(Error::Overflow)?;
        self.ctrl.enqueue(req, data, completion)?;
        self.next_render_ticket = next;
        self.next_wire_fence = wire + 1;
        Ok(completion)
    }

    /// `GET_DISPLAY_INFO`, validated.
    pub(crate) fn display_info(&mut self) -> Result<RespDisplayInfo, Error> {
        let info: RespDisplayInfo =
            self.request(CtrlHeader::with_type(Command::GET_DISPLAY_INFO))?;
        info.header.check_type(Command::OK_DISPLAY_INFO)?;
        Ok(info)
    }

    // --- Command plumbing ---

    /// Sends a command and returns the parsed response.
    fn request<Req, Rsp>(&mut self, req: Req) -> Result<Rsp, Error>
    where
        Req: IntoBytes + Immutable,
        Rsp: FromBytes,
    {
        Ok(self.request_with_len(req)?.0)
    }

    /// Like [`VirtIoGpu::request`], but also reports how many bytes the device
    /// wrote into the receive buffer.
    ///
    /// The request is copied into the long-lived control send buffer before it
    /// is submitted (see the field's documentation for why the copy is not
    /// optional), and only the copied bytes are handed to the queue: exposing
    /// the whole page would present the untouched tail as part of the command.
    fn request_with_len<Req, Rsp>(&mut self, req: Req) -> Result<(Rsp, usize), Error>
    where
        Req: IntoBytes + Immutable,
        Rsp: FromBytes,
    {
        let (req_len, fence_id) = self.prepare_request(&req)?;
        let used_len = match self.ctrl.request_sync(req_len) {
            Ok(len) => len as usize,
            Err(_) => {
                // A query borrows only the queue buffers. Block reuse now,
                // and let the owner retain them until reset is confirmed.
                let _ = self.try_stop();
                return Err(Error::DeviceLost);
            }
        };
        // The queue accepted the request. If it failed to return a used
        // entry, the error path above stops this owner instead of reusing it.
        self.next_wire_fence = fence_id + 1;
        let response = self.finish_request(used_len, fence_id)?;
        Ok((response, used_len))
    }

    fn prepare_request<Req: IntoBytes + Immutable>(
        &mut self,
        req: &Req,
    ) -> Result<(usize, u64), Error> {
        if self.reset_requested {
            return Err(Error::DeviceLost);
        }
        let req_len = copy_request_into(self.ctrl.sync_request()?, req)?;
        if req_len < size_of::<CtrlHeader>() {
            return Err(Error::InvalidParam);
        }
        let fence_id = self.wire_fence()?;
        // Every synchronous operation reports synchronous completion. VirtIO
        // GPU may otherwise return a used response before host processing
        // ends.
        self.ctrl.sync_request()?[4..8].copy_from_slice(&GPU_FLAG_FENCE.to_le_bytes());
        self.ctrl.sync_request()?[8..16].copy_from_slice(&fence_id.to_le_bytes());
        Ok((req_len, fence_id))
    }

    fn finish_request<Rsp: FromBytes>(
        &mut self,
        used_len: usize,
        fence_id: u64,
    ) -> Result<Rsp, Error> {
        let header = match self.check_fence_response(used_len, fence_id) {
            Ok(header) => header,
            Err(_) => {
                // A used descriptor alone does not prove that a control
                // command has stopped accessing its backing.
                let _ = self.try_stop();
                return Err(Error::DeviceLost);
            }
        };
        if let Some(error) = header.rejection() {
            return Err(error);
        }
        self.parse_response(used_len)
    }

    /// The classic virgl callback only reports a uint32_t. Keep even IDs
    /// sent to the 64-bit context callback in this common per-device sequence.
    /// The u64 counter can represent exhaustion without wrapping to zero.
    fn wire_fence(&self) -> Result<u64, Error> {
        u32::try_from(self.next_wire_fence)
            .map(u64::from)
            .map_err(|_| Error::Overflow)
    }

    fn check_fence_response(&self, used_len: usize, fence_id: u64) -> Result<CtrlHeader, Error> {
        if used_len > self.ctrl.sync_response().len() {
            return Err(Error::ResponseTooLarge);
        }
        if used_len < size_of::<CtrlHeader>() {
            return Err(Error::InvalidResponse);
        }
        let (header, _) = CtrlHeader::read_from_prefix(&self.ctrl.sync_response()[..used_len])
            .map_err(|_| Error::InvalidResponse)?;
        header.check_fence(fence_id)?;
        Ok(header)
    }

    /// Validates the response length and parses `Rsp` from exactly the bytes the
    /// device wrote.
    ///
    /// `used_len` is the number of bytes the device reported for the response.
    /// It must fit in the receive buffer and be large enough to hold `Rsp`; a
    /// larger or smaller value is rejected before any parsing, so stale bytes
    /// left over in the receive buffer are never interpreted as a response.
    fn parse_response<Rsp: FromBytes>(&self, used_len: usize) -> Result<Rsp, Error> {
        if used_len > self.ctrl.sync_response().len() {
            return Err(Error::ResponseTooLarge);
        }
        if used_len < size_of::<Rsp>() {
            return Err(Error::InvalidResponse);
        }
        let (response, _) = Rsp::read_from_prefix(&self.ctrl.sync_response()[..used_len])
            .map_err(|_| Error::InvalidResponse)?;
        Ok(response)
    }

    // No external backing has been attached. If reset fails, isolate the
    // whole unpublished owner, including its register mapping and both queues.
    fn discard_unpublished(mut self) {
        if let Err(error) = self.try_stop() {
            log::error!("virtio-gpu: {error}; retaining unpublished DMA");
            core::mem::forget(self);
        }
    }

    /// Stops all host DMA before returning to a caller that releases backing.
    ///
    /// Legacy callers rely on return as stop proof. This waits indefinitely
    /// if hardware never acknowledges reset. New owners should use
    /// [`Self::try_stop`] and retain DMA on failure.
    pub fn reset(&mut self) {
        if let Err(error) = self.try_stop() {
            log::error!("virtio-gpu: {error}; holding DMA until reset completes");
            while !self.device.reset_complete() {
                spin_loop();
            }
            self.finish_reset();
        }
    }

    /// Requests whole-device reset and checks for status zero with a bounded
    /// number of reads. Both queues stop accepting work immediately, but a
    /// returned error is not hardware stop proof.
    ///
    /// Only `Ok(())` proves reset. On failure, keep this device and external
    /// backing alive and retry. Unresolved display controls report
    /// [`Error::DeviceLost`] via [`Self::take_display_result`] even if reset
    /// is unconfirmed. Pending cursor commands are not reported consumed.
    /// This owner cannot restart, including after a successful reset.
    pub fn try_stop(&mut self) -> Result<(), ResetUnconfirmed> {
        self.stop_with(|device| device.reset().is_ok())
    }

    /// Like `try_stop`, but reads status at most once so a task can retry
    /// without waiting under the owner lock.
    #[cfg(feature = "render")]
    pub(crate) fn poll_stop(&mut self) -> Result<(), ResetUnconfirmed> {
        self.stop_with(Device::reset_complete)
    }

    fn stop_with(
        &mut self,
        confirm: impl FnOnce(&mut Device) -> bool,
    ) -> Result<(), ResetUnconfirmed> {
        if self.reset_done {
            return Ok(());
        }
        if !self.reset_requested {
            self.reset_requested = true;
            self.ctrl.block();
            self.device.request_reset();
        }
        if !confirm(&mut self.device) {
            return Err(ResetUnconfirmed);
        }
        self.finish_reset();
        Ok(())
    }

    fn finish_reset(&mut self) {
        self.cursor = None;
        self.ctrl.invalidate();
        self.reset_done = true;
    }
}

/// Sole GPU interrupt reader, independent of the control and queue owners.
pub struct GpuInterrupt {
    interrupt: Interrupt,
    config_pending: Arc<AtomicBool>,
}

impl GpuInterrupt {
    /// Acknowledges this source once and records any configuration hint.
    ///
    /// The returned status is a work hint, not evidence of command completion.
    pub fn ack(&mut self) -> InterruptStatus {
        let status = self.interrupt.ack();
        if status.contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT) {
            self.config_pending.store(true, Ordering::Release);
        }
        status
    }
}

impl Drop for VirtIoGpu {
    fn drop(&mut self) {
        // Confirm that the device stopped DMA before dropping queue memory
        // and any backing retained by the RDIF owner. The reset also
        // invalidates the control queue, so fire-and-forget commands still in
        // flight are dropped rather than waited for: a caller that hands
        // device-accessible memory to async commands must confirm every
        // relevant command completed before releasing it without reset.
        self.reset();
    }
}

fn encode_backing_segments(segments: &[BlobMemory]) -> Result<(u32, Vec<u8>), Error> {
    if segments.is_empty() {
        return Err(Error::InvalidParam);
    }
    let nr_entries = u32::try_from(segments.len()).map_err(|_| Error::Overflow)?;
    let capacity = segments
        .len()
        .checked_mul(size_of::<MemEntry>())
        .ok_or(Error::Overflow)?;
    let mut data = Vec::with_capacity(capacity);
    for segment in segments {
        if segment.length == 0 {
            return Err(Error::InvalidParam);
        }
        segment
            .paddr
            .checked_add(u64::from(segment.length))
            .ok_or(Error::Overflow)?;
        data.extend_from_slice(
            MemEntry {
                addr: segment.paddr,
                length: segment.length,
                padding: 0,
            }
            .as_bytes(),
        );
    }
    Ok((nr_entries, data))
}

/// Copies `req` into `buf` and returns the length of the request, which is the
/// number of leading bytes of `buf` that carry it.
///
/// The single size check lives here so both control-queue entry points reject an
/// oversized request with [`Error::RequestTooLarge`] instead of truncating it.
fn copy_request_into<Req: IntoBytes + Immutable>(
    buf: &mut [u8],
    req: &Req,
) -> Result<usize, Error> {
    let bytes = req.as_bytes();
    if bytes.len() > buf.len() {
        return Err(Error::RequestTooLarge);
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    Ok(bytes.len())
}
