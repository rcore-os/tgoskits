//! VirtIO GPU resources, rendering, and protocol completion.
//!
//! A single [`VirtIoGpuDevice`] owns the transport, contexts and resource
//! mappings. Callers can share DMA memory through [`Backing`]; the device
//! retains it until it has confirmed that hardware can no longer use it.

mod device;

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{num::NonZeroU64, ops::Range};

pub(crate) use device::TeardownStep;
pub use device::{
    ReclaimedResource, ResourceReclaimProof, ResourceTeardownRequest, VirtIoGpuDevice,
};
pub use dma_api::{DeviceDma, DmaAddr, DmaDomainId, DmaMapping, DmaSegment};
pub use rdif_base::DriverGeneric;

/// A device-visible allocation whose lifetime is shared with the caller.
///
/// # Safety
///
/// The segments must cover `len()` bytes in order, remain mapped in
/// `domain_id()` for this object's lifetime, and retain stable addresses.
/// No segment may be freed or remapped while a GPU or display device can read
/// it. Implementations must not create overlapping mutable CPU slices and
/// must honor the caller's exclusion of device writes. The sync calls transfer
/// cache ownership for the requested byte range; coherent memory may
/// implement them as no-ops. The driver must reject a backing from another DMA
/// domain or one too short for the requested resource.
pub unsafe trait Backing: Send + Sync {
    /// Length of the allocation in bytes.
    fn len(&self) -> usize;
    /// Whether the allocation is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// DMA domain in which the allocation is mapped.
    fn domain_id(&self) -> DmaDomainId;
    /// Ordered DMA segments covering the allocation.
    fn segments(&self) -> &[DmaSegment];
    /// Synchronize a byte range before access by the device.
    fn sync_for_device(&self, range: Range<usize>) -> Result<(), GpuError>;
    /// Synchronize a byte range before access by the CPU.
    fn sync_for_cpu(&self, range: Range<usize>) -> Result<(), GpuError>;

    /// Provide exclusive CPU access to a mappable allocation.
    ///
    /// # Safety
    ///
    /// The caller must confirm completion of every GPU operation that may
    /// write this backing, prevent new device writes for the callback's entire
    /// duration, and exclude all other CPU aliases, including user mappings,
    /// that could access the bytes while the mutable slice exists.
    unsafe fn with_cpu_bytes(&self, _access: &mut dyn FnMut(&mut [u8])) -> Result<(), GpuError> {
        Err(GpuError::Unsupported)
    }
}

/// Packed pixel formats accepted by the resource interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Packed `RGB565`.
    Rgb565,
    /// Packed `RGB888`.
    Rgb888,
    /// Packed `BGR888`.
    Bgr888,
    /// Packed `XRGB8888`.
    Xrgb8888,
    /// Packed `ARGB8888`.
    Argb8888,
    /// Packed `XBGR8888`.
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

    /// Return the number of bytes in one packed pixel.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb565 => 2,
            Self::Rgb888 | Self::Bgr888 => 3,
            Self::Xrgb8888 | Self::Argb8888 | Self::Xbgr8888 => 4,
        }
    }
}

/// Layout of a guest-backed resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferDescriptor {
    /// Linear byte buffer.
    Linear {
        /// Allocation size in bytes.
        size: usize,
    },
    /// Packed 2D image.
    Image2d {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Row pitch in bytes.
        stride: u32,
        /// Packed pixel format.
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
    /// Construct a token; the device verifies that it names a live entry.
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Return the opaque token, not the wire ID.
    pub const fn id(self) -> NonZeroU64 {
        self.0
    }
}

/// A context handle valid only on the device that created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContextHandle(NonZeroU64);

impl ContextHandle {
    /// Construct a token; the device verifies that it names a live entry.
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Return the opaque token, not the wire ID.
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
    /// No token to observe; see the operation contract for the ordering guarantee.
    Complete,
    /// Token for the outstanding operation.
    Pending(NonZeroU64),
}

/// Progress of a tracked operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    /// The tracked operation is still in flight.
    Pending,
    /// The tracked operation has completed.
    Complete,
}

/// Acknowledgement and deferred-work status from the interrupt endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuIrqEvent {
    /// Whether this device acknowledged an interrupt.
    pub handled: bool,
    /// Whether task-context service should run.
    pub work_pending: bool,
}

/// Movable interrupt endpoint. It must never acquire the GPU control lock or
/// wait for a queue command; it only acknowledges a source and publishes work
/// for [`RenderDevice::service_pending`] in task context.
pub trait GpuIrqEndpoint: Send + Sync {
    /// Acknowledge the interrupt source and report pending task-context work.
    fn handle_irq(&self) -> GpuIrqEvent;
}

/// Resource capabilities of the current VirtIO device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCapabilities {
    /// DMA domain of the resource backing.
    pub dma_domain: DmaDomainId,
    /// Whether the device can create 2D images.
    pub supports_image_2d: bool,
    /// Whether the device negotiated VirGL rendering.
    pub supports_3d: bool,
    /// Whether the device negotiated blob resources.
    pub supports_blob: bool,
    /// Whether context-init parameters were negotiated.
    pub supports_context_init: bool,
}

/// Bus data sufficient for an OS to construct its own device identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusIdentity {
    /// PCI transport.
    Pci(PciIdentity),
    /// Platform transport.
    Platform {
        /// Platform device name.
        name: String,
        /// Optional firmware compatible string.
        compatible: Option<String>,
    },
    /// Transport with no discoverable bus identity.
    Virtual,
}

/// PCI identification reported by the device binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciIdentity {
    /// PCI vendor ID.
    pub vendor: u16,
    /// PCI device ID.
    pub device: u16,
    /// Subsystem vendor ID.
    pub subsystem_vendor: u16,
    /// Subsystem device ID.
    pub subsystem_device: u16,
    /// PCI revision ID.
    pub revision: u8,
    /// Combined class, subclass and programming interface.
    pub class: u32,
}

/// Device identity used by the OS adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuIdentity {
    /// Driver name reported to the OS.
    pub driver_name: String,
    /// Stable instance name supplied by device registration, such as
    /// `virtio-gpu0`. The operating system chooses how to expose it.
    pub device_name: String,
    /// Version reported by the driver.
    pub driver_version: DriverVersion,
    /// Human-readable device description.
    pub description: String,
    /// Bus-specific device identity.
    pub bus: BusIdentity,
    /// Optional bus module alias.
    pub modalias: Option<String>,
}

/// Driver version reported to the OS adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverVersion {
    /// Major version.
    pub major: u32,
    /// Minor version.
    pub minor: u32,
    /// Patch version.
    pub patch: u32,
}

/// Failure of a managed VirtIO GPU operation.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuError {
    #[error("operation not supported")]
    /// The operation is not supported.
    Unsupported,
    #[error("device is not available")]
    /// The device or requested facility is unavailable.
    NotAvailable,
    #[error("invalid argument")]
    /// The arguments do not satisfy the operation contract.
    InvalidArgument,
    #[error("invalid or stale device handle")]
    /// The handle does not name a live object of this device.
    InvalidHandle,
    #[error("device is busy")]
    /// The resource is still in use or submission capacity is exhausted.
    Busy,
    #[error("device is not ready")]
    /// The device is not ready for the requested operation.
    NotReady,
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
    #[error("device I/O failed")]
    /// The device operation failed.
    Io,
}

/// GPU resource operations. Implementations validate every device-local
/// handle, including handles originating from another device or generation.
pub trait RenderDevice: DriverGeneric {
    /// Return the device and bus identity supplied at registration.
    fn identity(&self) -> GpuIdentity;
    /// Report the negotiated resource capabilities and DMA domain.
    fn capabilities(&self) -> GpuCapabilities;

    /// On failure the device must not retain `backing` or publish a resource.
    /// A successful resource retains its backing until the retirement worker has
    /// confirmed it is no longer referenced by hardware, contexts or scanout.
    fn create_buffer(
        &mut self,
        desc: BufferDescriptor,
        backing: Arc<dyn Backing>,
    ) -> Result<BufferHandle, GpuError>;

    /// Obtain a shared reference for CPU mapping or an OS-owned handle.
    /// Host-only resources return `None`; unknown handles return an error.
    fn buffer_backing(&self, buffer: BufferHandle) -> Result<Option<Arc<dyn Backing>>, GpuError>;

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

/// Device-reported capability set descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    /// Capability set identifier.
    pub id: u32,
    /// Highest available version.
    pub max_version: u32,
    /// Maximum capability data size in bytes.
    pub max_size: u32,
}

/// Parameters of the VirtIO `RESOURCE_CREATE_3D` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resource3d {
    /// Protocol texture target.
    pub target: u32,
    /// Protocol image format.
    pub format: u32,
    /// Renderer binding flags.
    pub bind: u32,
    /// Base image width.
    pub width: u32,
    /// Base image height.
    pub height: u32,
    /// Base image depth.
    pub depth: u32,
    /// Number of array layers.
    pub array_size: u32,
    /// Last mipmap level.
    pub last_level: u32,
    /// Sample count.
    pub samples: u32,
    /// Resource flags.
    pub flags: u32,
}

/// Parameters of a VirtIO blob allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobDescriptor {
    /// VirtIO blob memory class.
    pub memory: u32,
    /// VirtIO blob usage flags.
    pub flags: u32,
    /// Blob size in bytes.
    pub size: u64,
    /// Protocol blob ID.
    pub id: u64,
}

/// Region of a 3D resource to transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferBox {
    /// X origin.
    pub x: u32,
    /// Y origin.
    pub y: u32,
    /// Z origin.
    pub z: u32,
    /// Width of the region.
    pub width: u32,
    /// Height of the region.
    pub height: u32,
    /// Depth of the region.
    pub depth: u32,
}

/// Managed resource transfer between the guest and host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer3d {
    /// Resource being transferred.
    pub resource: BufferHandle,
    /// Context owning the transfer.
    pub context: ContextHandle,
    /// Region to transfer.
    pub box_: TransferBox,
    /// Byte offset in the backing.
    pub offset: u64,
    /// Resource mipmap level.
    pub level: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Layer stride in bytes.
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

    /// Create a named context with the requested VirtIO context-init value.
    fn create_context(&mut self, name: &str, context_init: u32) -> Result<ContextHandle, GpuError>;
    /// Destroy the context and release its resource attachments. On an
    /// ambiguous failure, retain backing until the device can no longer DMA.
    fn destroy_context(&mut self, context: ContextHandle) -> Result<(), GpuError>;
    /// Create a VirtIO 3D resource, optionally with guest backing.
    fn create_resource_3d(
        &mut self,
        desc: Resource3d,
        backing: Option<Arc<dyn Backing>>,
    ) -> Result<BufferHandle, GpuError>;
    /// Create a blob in the requested memory class, optionally in a context.
    fn create_blob(
        &mut self,
        context: Option<ContextHandle>,
        desc: BlobDescriptor,
        backing: Option<Arc<dyn Backing>>,
        initial_commands: &[u8],
    ) -> Result<BufferHandle, GpuError>;
    /// Make a resource available to a context.
    fn attach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError>;
    /// Remove a resource from a context.
    fn detach_resource(
        &mut self,
        context: ContextHandle,
        resource: BufferHandle,
    ) -> Result<(), GpuError>;
    /// Queue a guest-to-host transfer for the given resource region.
    fn transfer_to_host(&mut self, transfer: Transfer3d) -> Result<Completion, GpuError>;
    /// Queue a host-to-guest transfer for the given resource region.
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
    /// Query the device capability set at this index.
    fn capset_info(&mut self, index: u32) -> Result<CapsetInfo, GpuError>;
    /// Read a capability set with the requested ID, version, and size.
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
