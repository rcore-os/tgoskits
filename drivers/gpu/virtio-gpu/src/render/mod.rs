//! VirtIO GPU resources, rendering, and protocol completion.
//!
//! A single [`VirtIoGpuDevice`] owns the transport, contexts and resource
//! mappings. Callers can share DMA memory through [`DmaAttachment`]; the device
//! retains it until it has confirmed that hardware can no longer use it.

mod device;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::num::NonZeroU64;

pub(crate) use device::TeardownStep;
pub use device::{
    ReclaimedResource, ResourceReclaimProof, ResourceTeardownRequest, VirtIoGpuDevice,
};
pub use dma_api::{DeviceDma, DmaAddr, DmaDomainId, DmaMapping, DmaSegment};
pub use rdif_base::DriverGeneric;

/// A device-visible mapping and the segments admitted for this exact GPU owner.
///
/// The mapping is retained as the access proof; segments are copied only as
/// the immutable device view used by the owner that created the mapping.
#[derive(Clone)]
pub struct DmaAttachment {
    mapping: Option<DmaMapping>,
    segments: Arc<[DmaSegment]>,
    len: usize,
    domain: DmaDomainId,
}

impl DmaAttachment {
    /// Builds an attachment from a mapping and the segments returned by its
    /// owner-specific attachment provider.
    ///
    /// # Safety
    /// `segments` must be the exact segments of `mapping`'s provider and must
    /// remain valid for the mapping lifetime.
    pub unsafe fn from_mapping(mapping: DmaMapping, segments: Vec<DmaSegment>) -> Self {
        let len = mapping.len().get();
        let domain = mapping.info().domain();
        Self {
            mapping: Some(mapping),
            segments: segments.into(),
            len,
            domain,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_segments(
        len: usize,
        domain: DmaDomainId,
        segments: Vec<DmaSegment>,
    ) -> Self {
        Self {
            mapping: None,
            segments: segments.into(),
            len,
            domain,
        }
    }

    /// Length in bytes of the attached buffer.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always reports `false`: an attachment describes a non-empty buffer.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// DMA domain that produced the attached segments.
    pub fn domain_id(&self) -> DmaDomainId {
        self.domain
    }

    /// Device-visible segments of the attachment, in logical byte order.
    pub fn segments(&self) -> &[DmaSegment] {
        &self.segments
    }

    /// Mapping held by the attachment, when it was built from one.
    pub fn mapping(&self) -> Option<&DmaMapping> {
        self.mapping.as_ref()
    }
}

/// Packed scanout pixel formats understood by GPU and display adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 16-bit packed pixel with 5 red, 6 green, and 5 blue bits.
    Rgb565,
    /// 24-bit packed pixel with red in bits 16..=23, green in 8..=15, and blue in 0..=7.
    Rgb888,
    /// 24-bit packed pixel with blue in bits 16..=23, green in 8..=15, and red in 0..=7.
    Bgr888,
    /// 32-bit pixel with red in bits 16..=23, green in 8..=15, blue in 0..=7,
    /// and an ignored top byte.
    Xrgb8888,
    /// 32-bit pixel with red in bits 16..=23, green in 8..=15, blue in 0..=7,
    /// and alpha in bits 24..=31.
    Argb8888,
    /// 32-bit pixel with blue in bits 16..=23, green in 8..=15, red in 0..=7,
    /// and an ignored top byte.
    Xbgr8888,
}

impl PixelFormat {
    /// Return the FourCC encoding of this format.
    pub const fn fourcc(self) -> rdif_image::FourCc {
        use rdif_image::FourCc;
        match self {
            Self::Rgb565 => FourCc::RGB565,
            Self::Rgb888 => FourCc::RGB888,
            Self::Bgr888 => FourCc::BGR888,
            Self::Xrgb8888 => FourCc::XRGB8888,
            Self::Argb8888 => FourCc::ARGB8888,
            Self::Xbgr8888 => FourCc::XBGR8888,
        }
    }

    /// Returns the packed storage size of one pixel in bytes.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb565 => 2,
            Self::Rgb888 | Self::Bgr888 => 3,
            Self::Xrgb8888 | Self::Argb8888 | Self::Xbgr8888 => 4,
        }
    }
}

/// Buffer allocation geometry requested from a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferDescriptor {
    /// Contiguous byte-addressed buffer.
    Linear {
        /// Buffer length in bytes; zero is invalid.
        size: usize,
    },
    /// Two-dimensional image with an explicit row stride and pixel format.
    Image2d {
        /// Image width in pixels; zero is invalid.
        width: u32,
        /// Image height in pixels; zero is invalid.
        height: u32,
        /// Row stride in bytes; must be at least `width * bytes_per_pixel`.
        stride: u32,
        /// Pixel format stored in each row.
        format: PixelFormat,
    },
}

impl BufferDescriptor {
    /// Minimum allocation size, including the last row's visible pixels.
    pub fn required_len(self) -> Option<usize> {
        match self {
            Self::Linear { size } => (size > 0).then_some(size),
            Self::Image2d {
                width,
                height,
                stride,
                format,
            } => {
                let range = rdif_image::packed_linear_range(
                    rdif_image::Size { width, height },
                    format.fourcc(),
                    rdif_image::PlaneLayout {
                        memory_index: 0,
                        offset: 0,
                        stride,
                    },
                    rdif_image::RowPadding::VisibleExtent,
                )
                .ok()?;
                usize::try_from(range.end).ok()
            }
        }
    }
}

/// A handle valid only on the device that created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferHandle(NonZeroU64);

impl BufferHandle {
    /// Creates a device-local buffer handle from a nonzero resource identifier.
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Returns the nonzero device-local resource identifier.
    pub const fn id(self) -> NonZeroU64 {
        self.0
    }
}

/// A context handle valid only on the device that created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContextHandle(NonZeroU64);

impl ContextHandle {
    /// Creates a device-local context handle from a nonzero identifier.
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Returns the nonzero device-local context identifier.
    pub const fn id(self) -> NonZeroU64 {
        self.0
    }
}

/// Completion of a submitted operation. `Complete` is a synchronous result:
/// either the device finished the operation, or it covers the operation by
/// queue ordering so that every later tracked completion subsumes it.
/// `Pending` carries the fence token for [`VirtGpuRender::wait_fence`] and
/// [`VirtGpuRender::fence_completed`].
///
/// The token is the completion proof for fenced fire-and-forget submissions
/// (`submit`, `transfer_from_host`): dropping it without
/// observing it releases the caller's share of the ordering proof, so the
/// compiler flags every discard — silence it with `let _ =` only where the
/// direction is intentionally fire-and-forget.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Completion {
    /// The operation completed, or is subsumed by a later observed completion.
    Complete,
    /// The operation has not completed; observe the fence before relying on it.
    ///
    /// The token is accepted by [`VirtGpuRender::wait_fence`] and
    /// [`VirtGpuRender::fence_completed`].
    Pending(
        /// Fence token that retires when this operation and everything ordered
        /// before it complete.
        NonZeroU64,
    ),
}

/// Result of a non-blocking query for a fence or completion token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    /// The submitted work has not completed yet.
    Pending,
    /// The fence retired, so all earlier ordered work is complete as well.
    Complete,
}

/// Work reported by one bounded GPU hard-IRQ invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuIrqEvent {
    /// Whether this invocation acknowledged an interrupt from the GPU.
    pub handled: bool,
    /// Whether task context should call [`RenderDevice::service_pending`].
    pub work_pending: bool,
}

/// Movable interrupt endpoint. It must never acquire the GPU control lock or
/// wait for a queue command; it only acknowledges a source and publishes work
/// for [`RenderDevice::service_pending`] in task context.
pub trait GpuIrqEndpoint: Send + Sync {
    /// Acknowledges the interrupt source and reports work for task context.
    fn handle_irq(&self) -> GpuIrqEvent;
}

/// Device capabilities and DMA domain advertised by a GPU backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCapabilities {
    /// DMA domain required for [`DmaAttachment`] objects passed to this device.
    pub dma_domain: DmaDomainId,
    /// Whether the device supports 2D image buffers.
    pub supports_image_2d: bool,
    /// Whether the device supports 3D resources, contexts, and command submission.
    pub supports_3d: bool,
    /// Whether the device supports blob resources.
    pub supports_blob: bool,
    /// Whether context creation accepts a nonzero capset selector.
    pub supports_context_init: bool,
}

/// Bus data sufficient for an OS to construct its own device identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusIdentity {
    /// Device on a PCI bus with a numeric PCI identity.
    Pci(
        /// Identifiers the function reports in its PCI configuration space.
        PciIdentity,
    ),
    /// Device enumerated from platform firmware or board description.
    Platform {
        /// Stable platform device name supplied by registration or firmware.
        name: String,
        /// Optional firmware compatible string used for driver matching.
        compatible: Option<String>,
    },
    /// Synthetic device without an enumerable bus identity.
    Virtual,
}

/// PCI vendor, device, subsystem, revision, and class identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciIdentity {
    /// 16-bit PCI vendor identifier.
    pub vendor: u16,
    /// 16-bit PCI device identifier.
    pub device: u16,
    /// 16-bit PCI subsystem vendor identifier.
    pub subsystem_vendor: u16,
    /// 16-bit PCI subsystem device identifier.
    pub subsystem_device: u16,
    /// 8-bit PCI revision identifier.
    pub revision: u8,
    /// PCI class code containing base class, subclass, and interface fields.
    pub class: u32,
}

/// Driver and bus identity used by the OS to publish a GPU device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuIdentity {
    /// Driver identifier, such as `virtio_gpu`.
    pub driver_name: String,
    /// Stable instance name supplied by device registration, such as
    /// `virtio-gpu0`. The operating system chooses how to expose it.
    pub device_name: String,
    /// Version reported by the GPU driver.
    pub driver_version: DriverVersion,
    /// Human-readable device description.
    pub description: String,
    /// Bus identity used by the operating system.
    pub bus: BusIdentity,
    /// Optional modalias string used for device matching and uevents.
    pub modalias: Option<String>,
}

/// Version reported by a GPU driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverVersion {
    /// Major version component.
    pub major: u32,
    /// Minor version component.
    pub minor: u32,
    /// Patch version component.
    pub patch: u32,
}

/// Failure returned by GPU resource, submission, and protocol operations.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuError {
    /// The requested format, capability, or operation is not supported.
    #[error("operation not supported")]
    /// The operation is not supported.
    Unsupported,
    /// The GPU device is not currently available.
    #[error("device is not available")]
    /// The device or requested facility is unavailable.
    NotAvailable,
    /// An argument, descriptor, or resource geometry is invalid.
    #[error("invalid argument")]
    /// The arguments do not satisfy the operation contract.
    InvalidArgument,
    /// A buffer or context handle is unknown or stale on this device.
    #[error("invalid or stale device handle")]
    /// The handle does not name a live object of this device.
    InvalidHandle,
    /// The device, queue, or resource is busy.
    #[error("device is busy")]
    /// The resource is still in use or submission capacity is exhausted.
    Busy,
    /// The device has not finished initialization or reset.
    #[error("device is not ready")]
    /// The device is not ready for the requested operation.
    NotReady,
    /// Memory allocation or DMA mapping failed.
    #[error("out of memory")]
    /// Storage or an allocation could not be reserved.
    OutOfMemory,
    /// Terminal failure: the driver has stopped all device access to caller
    /// backing, including work whose completion was still pending.
    #[error("device was lost")]
    DeviceLost,
    /// A bounded wait for a completion expired on a stalled device. The
    /// device itself stays usable; the caller may retry the wait.
    #[error("the device did not complete the waited-for work in time")]
    TimedOut,
    /// A transport or device I/O failure occurred.
    #[error("device I/O failed")]
    /// The device operation failed.
    Io,
}

/// GPU resource operations. Implementations validate every device-local
/// handle, including handles originating from another device or generation.
pub trait RenderDevice: DriverGeneric {
    /// Returns the driver and bus identity for this GPU.
    fn identity(&self) -> GpuIdentity;
    /// Returns the capabilities and DMA domain advertised by this GPU.
    fn capabilities(&self) -> GpuCapabilities;

    /// On failure the device must not retain `backing` or publish a resource.
    /// A successful resource retains its backing until the retirement worker has
    /// confirmed it is no longer referenced by hardware, contexts or scanout.
    fn create_buffer(
        &mut self,
        desc: BufferDescriptor,
        backing: Arc<DmaAttachment>,
    ) -> Result<BufferHandle, GpuError>;

    /// Obtain a shared reference for CPU mapping or an OS-owned handle.
    /// Host-only resources return `None`; unknown handles return an error.
    fn buffer_backing(&self, buffer: BufferHandle) -> Result<Option<Arc<DmaAttachment>>, GpuError>;

    /// Transfer the resource and any BAR slot to the device worker. Rejection
    /// returns the unmodified request for retry. Acceptance closes the handle.
    ///
    /// # Safety
    /// End all render, context, CPU and display uses first. If a blob has a
    /// host mapping, pass its exact reservation and never reuse that slot
    /// before the returned ownership is reclaimed or device stop is confirmed.
    unsafe fn release_buffer(
        &mut self,
        request: ResourceTeardownRequest,
    ) -> Result<(), (GpuError, ResourceTeardownRequest)>;

    /// Advance retirements without blocking. The display service already
    /// advances these jobs when transactional display is active.
    fn service_retirements(&mut self) -> bool;

    /// Return a completed owner once. Drop it outside the device lock.
    fn take_reclaimed_resource(&mut self) -> Option<ReclaimedResource>;

    /// Reports whether a fenced submission is complete. Like
    /// [`VirtGpuRender::fence_completed`], implementations advance their
    /// completion view first (deliver the accumulated batch and pump), so a
    /// caller with no other service path still observes its own fenced
    /// submissions complete.
    ///
    /// `DeviceLost` ends every outstanding completion for this device.
    fn completion_status(&mut self, completion: Completion) -> Result<CompletionStatus, GpuError>;

    /// Take the single independently movable IRQ endpoint, if present.
    fn take_irq_endpoint(&mut self) -> Option<Box<dyn GpuIrqEndpoint>> {
        None
    }

    /// Drain published IRQ work and advance completions in task context.
    fn service_pending(&mut self) -> Result<(), GpuError> {
        Ok(())
    }

    /// Protocol extension, present when 3D rendering or blob resources were
    /// negotiated. Individual methods may return `Unsupported`.
    fn render(&mut self) -> Option<&mut dyn VirtGpuRender> {
        None
    }
}

/// Metadata for one 3D capability set exposed by the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    /// Capset identifier, such as 1 for virgl, 2 for virgl2, or 4 for venus.
    pub id: u32,
    /// Highest capset version supported for this identifier.
    pub max_version: u32,
    /// Maximum capset data size in bytes.
    pub max_size: u32,
}

/// Parameters for creating a 3D resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource3d {
    /// Pipe texture target (`PIPE_TEXTURE_*`).
    pub target: u32,
    /// Pipe pixel format (`PIPE_FORMAT_*`).
    pub format: u32,
    /// Pipe binding flags (`PIPE_BIND_*`).
    pub bind: u32,
    /// Width in pixels, or bytes for buffer resources.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Depth for 3D textures.
    pub depth: u32,
    /// Number of array layers.
    pub array_size: u32,
    /// Highest mipmap level index, equal to the level count minus one.
    pub last_level: u32,
    /// Number of multisampling samples.
    pub samples: u32,
    /// Resource flags (`VIRTIO_GPU_RESOURCE_FLAG_*`).
    pub flags: u32,
}

/// Parameters for creating a blob resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobDescriptor {
    /// Blob memory class (`VIRTIO_GPU_BLOB_MEM_*`).
    pub memory: u32,
    /// Blob usage flags (`VIRTGPU_BLOB_FLAG_USE_*`).
    pub flags: u32,
    /// Resource size in bytes.
    pub size: u64,
    /// Host blob identifier for host-3D resources; zero when unused.
    pub id: u64,
}

/// Sub-region of a 3D resource transferred to or from the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferBox {
    /// X offset within the resource, in pixels or texels.
    pub x: u32,
    /// Y offset within the resource, in pixels or texels.
    pub y: u32,
    /// Z offset within the resource, in pixels or texels.
    pub z: u32,
    /// Width of the transferred region, in pixels or texels.
    pub width: u32,
    /// Height of the transferred region, in pixels or texels.
    pub height: u32,
    /// Depth of the transferred region, in pixels or texels.
    pub depth: u32,
}

/// Parameters for a 3D transfer between guest memory and host storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer3d {
    /// Resource to transfer; must belong to this device.
    pub resource: BufferHandle,
    /// Rendering context that issues the transfer.
    pub context: ContextHandle,
    /// Sub-region to transfer.
    pub box_: TransferBox,
    /// Byte offset within the resource.
    pub offset: u64,
    /// Mipmap level to transfer.
    pub level: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Stride between array or 3D layers in bytes.
    pub layer_stride: u32,
}

/// Optional 3D rendering operations. The GPU still owns every returned
/// resource; the OS adapter translates Linux driver UAPI outside this trait.
pub trait VirtGpuRender {
    /// Translate an owned resource into the ID embedded in this device's
    /// guest command stream. Reject a handle from another device or one that
    /// has already been released. This ID is not a generic GPU handle.
    fn command_resource_id(&self, resource: BufferHandle) -> Result<u32, GpuError>;

    /// Translate a context into the ID expected by the guest command stream.
    fn command_context_id(&self, context: ContextHandle) -> Result<u32, GpuError>;

    /// Creates a 3D rendering context with a debug `name`.
    ///
    /// `context_init` is zero for legacy virgl or a capset identifier when
    /// context-init support is available. On failure no context handle is created.
    fn create_context(&mut self, name: &str, context_init: u32) -> Result<ContextHandle, GpuError>;
    /// Destroy the context and release its resource attachments. On an
    /// ambiguous failure, retain backing until the device can no longer DMA.
    fn destroy_context(&mut self, context: ContextHandle) -> Result<(), GpuError>;
    /// Creates a 3D resource with `desc`, optionally attaching guest `backing`.
    ///
    /// On failure the backend publishes no handle and retains no reference to
    /// `backing`. On success the returned handle owns the resource until release.
    fn create_resource_3d(
        &mut self,
        desc: Resource3d,
        backing: Option<Arc<DmaAttachment>>,
    ) -> Result<BufferHandle, GpuError>;
    /// Creates a blob resource in `context`, optionally attaching `backing`.
    ///
    /// When `initial_commands` is nonempty, the backend submits it before
    /// creating the blob. Context, backing, and command requirements depend on
    /// the memory class in `desc`; on failure no handle or backing is published.
    fn create_blob(
        &mut self,
        context: Option<ContextHandle>,
        desc: BlobDescriptor,
        backing: Option<Arc<DmaAttachment>>,
        initial_commands: &[u8],
    ) -> Result<BufferHandle, GpuError>;
    /// Attaches `resource` to `context` for use by that context's commands.
    ///
    /// Returns `Busy` if the resource is already attached, or `InvalidHandle`
    /// for an unknown or stale handle.
    fn attach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError>;
    /// Detaches `resource` from `context`.
    ///
    /// Returns `InvalidHandle` when the pair is not currently attached.
    fn detach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError>;
    /// Queues a transfer from guest backing into host-visible storage.
    ///
    /// The transfer is ordered with later commands on the context and follows
    /// fire-and-forget semantics; deliver the batch with
    /// [`VirtGpuRender::ctrl_notify`] at the transaction boundary.
    fn transfer_to_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError>;
    /// Queues a transfer from host-visible storage into guest backing.
    ///
    /// Observe the returned completion, then synchronize the backing for CPU
    /// access before reading the transferred bytes.
    fn transfer_from_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError>;
    /// Submits a command stream and returns its fence token without waiting
    /// for the device (Linux `virtio_gpu_cmd_submit`). The submit is ordered
    /// behind everything submitted before it on the same device.
    fn submit(&mut self, context: ContextHandle, commands: &[u8]) -> Result<Completion, GpuError>;
    /// Blocks until the fence (and everything ordered before it) completed on
    /// the device. Task context only. A stalled device returns
    /// [`GpuError::TimedOut`] and stays usable.
    fn wait_fence(&mut self, fence: u64) -> Result<(), GpuError>;
    /// Whether the fence (and everything ordered before it) already
    /// completed. Implementations advance their completion view first, so a
    /// caller that only polls still observes progress.
    fn fence_completed(&mut self, fence: u64) -> Result<bool, GpuError>;
    /// Delivers the fire-and-forget commands accumulated in the current
    /// transaction, mirroring Linux `virtio_gpu_notify()` at the end of a DRM
    /// ioctl. Every transaction that enqueued commands must end with this;
    /// a wait (`wait_fence`) delivers the batch itself when it must.
    fn ctrl_notify(&mut self);
    /// Returns metadata for the capset at zero-based `index`.
    ///
    /// Returns an error when the index is out of range or 3D is unavailable.
    fn capset_info(&mut self, index: u32) -> Result<CapsetInfo, GpuError>;
    /// Fetches capset data for `id` and `version`, bounded by `size` bytes.
    ///
    /// Returns only the bytes written by the device, never unused buffer capacity.
    /// Returns an error when the capset is unavailable or cannot fit `size`.
    fn capset(&mut self, id: u32, version: u32, size: u32) -> Result<Vec<u8>, GpuError>;
    /// Submits a command stream on a named command ring (venus-style
    /// ring-based contexts). Semantics match [`VirtGpuRender::submit`]; the fence
    /// retires on the named ring's timeline. The default ignores the ring
    /// index and delegates to [`VirtGpuRender::submit`], which fits devices whose
    /// host retires every fence in submission order.
    fn submit_ring(
        &mut self,
        context: ContextHandle,
        commands: &[u8],
        ring_idx: u8,
    ) -> Result<Completion, GpuError> {
        let _ = ring_idx;
        self.submit(context, commands)
    }
    /// Maps a host-3D blob resource into the device shared-memory window at
    /// caller-chosen `offset` (Linux `virtio_gpu_cmd_resource_map_blob`).
    /// Returns the device-reported cache hint (`VIRTIO_GPU_MAP_CACHE_*`).
    /// Only available when the device negotiated blob resources and the OS
    /// adapter resolved a shared-memory region.
    fn map_blob(&mut self, resource: BufferHandle, offset: u64) -> Result<u32, GpuError> {
        let _ = (resource, offset);
        Err(GpuError::Unsupported)
    }
    /// The shared-memory window backing mappable blob resources, if the bus
    /// exposed one. `base` is the guest-physical address userspace maps.
    fn host_memory_region(&self) -> Option<HostMemoryRegion> {
        None
    }
    /// The device-advertised blob alignment requirement, when the device
    /// offered and the driver negotiated `VIRTIO_GPU_F_BLOB_ALIGNMENT`.
    /// Blob sizes and `RESOURCE_MAP_BLOB` offsets must be multiples of it.
    fn blob_alignment(&self) -> Option<u32> {
        None
    }
}

/// A device shared-memory region backing mappable blob resources
/// (virtio-gpu `SHARED_MEMORY_CFG` / `VIRTIO_GPU_SHM_ID_HOST_VISIBLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostMemoryRegion {
    /// Guest-physical base address userspace maps.
    pub base: u64,
    /// Size of the window in bytes.
    pub length: u64,
}
