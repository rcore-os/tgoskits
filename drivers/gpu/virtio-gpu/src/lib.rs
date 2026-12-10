//! Focused VirtIO GPU protocol core for the TGOSKits display, virgl and venus
//! paths.
//!
//! The crate implements the part of the virtio-gpu control protocol that the
//! current display stack drives:
//!
//! * the 2D display path: `GET_DISPLAY_INFO`, `RESOURCE_CREATE_2D`,
//!   `RESOURCE_ATTACH_BACKING` / `RESOURCE_DETACH_BACKING`, `SET_SCANOUT`,
//!   `SET_SCANOUT_BLOB`, `RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB`,
//!   `TRANSFER_TO_HOST_2D`, `RESOURCE_FLUSH` and `RESOURCE_UNREF`,
//! * the virgl 3D path: `GET_CAPSET_INFO`, `GET_CAPSET`, `CTX_CREATE` /
//!   `CTX_DESTROY` / `CTX_ATTACH_RESOURCE` / `CTX_DETACH_RESOURCE`,
//!   `RESOURCE_CREATE_3D`, `TRANSFER_TO_HOST_3D`, `TRANSFER_FROM_HOST_3D`,
//!   `SUBMIT_3D` and `RESOURCE_CREATE_BLOB`, and
//! * the venus 3D surface: `RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB` against
//!   the host-visible shared memory BAR, `SET_SCANOUT_BLOB`, and fenced
//!   submissions whose responses the host defers until the fence retires.
//!
//! The independent cursor queue provides hardware cursor commands and
//! descriptor consumption evidence. Image lifetime and display transactions
//! are the responsibility of the display owner.
//!
//! Transport access and the control virtqueue use the `virtio-drivers` surface
//! ([`virtio_drivers::Hal`], [`virtio_drivers::Transport`],
//! [`virtio_drivers::queue::VirtQueue`]). The cursor split ring validates
//! the entire 32-bit used descriptor ID before reclaiming command memory.
//!
//! # Two faces, one device
//!
//! OS kernels drive the 2D/virgl commands through their display adapter and
//! the venus commands through the rdif `VirglOps` face. Both reach the same
//! control queue: a second driver on the same device would keep private
//! avail/used indices and corrupt the queue, so the crate owns one transport
//! and serializes on it.
//!
//! The crate is `#![no_std]` and only needs `alloc`. It has no dependency on
//! `rdrive`, StarryOS, ArceOS or the Linux DRM UAPI. The optional `rdif`
//! feature implements the OS-independent GPU and display capabilities over
//! the same protocol object.
//!
//! The control queue runs in the Linux virtio_gpu submission model (see the
//! `ctrl` module): fire-and-forget commands enqueue and return immediately,
//! blocking commands keep waiting for the device's answer, and the two mix
//! freely because the used ring is FIFO.
//!
//! # Safety
//!
//! Commands that hand a raw guest-physical address to the device are `unsafe`.
//! The compiler cannot prove that such a range stays allocated, stays exclusive
//! and is large enough while the device owns it, so the caller has to. The exact
//! contract is documented on each method.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

mod ctrl;
mod cursor;
mod device;
mod dma;
mod error;
#[cfg(feature = "rdif")]
mod rdif;
#[cfg(all(feature = "rdif", test))]
mod rdif_test;
mod wire;

pub use ctrl::ControlToken;
pub use cursor::{CursorCommand, CursorSubmission};
pub use device::{DisplayControl, HostMemRegion, ResetUnconfirmed, VirtIoGpu};
#[cfg(feature = "rdif")]
pub use dma_api::{DeviceDma, DmaMapping};
pub use error::Error;
#[cfg(feature = "rdif")]
pub use rdif::{
    ReclaimedResource, ResourceReclaimProof, ResourceTeardownCompletion, ResourceTeardownId,
    ResourceTeardownRequest, ResourceTeardownStatus, VirtIoGpuDevice,
};
pub use wire::Resource2dFormat;

/// Current host-reported state of one display output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputInfo {
    /// Display rectangle reported by the device.
    pub rect: Rect,
    /// Whether the output is connected and enabled.
    pub enabled: bool,
}

// --- Scanout formats and map cache hints (`VIRTIO_GPU_FORMAT_*`,
// `VIRTIO_GPU_MAP_CACHE_*`) ---

/// `VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM`: the memory-order match for DRM's
/// little-endian `ARGB8888`.
pub const FORMAT_B8G8R8A8_UNORM: u32 = 0x1;
/// `VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM`: the memory-order match for DRM's
/// little-endian `XRGB8888`.
pub const FORMAT_B8G8R8X8_UNORM: u32 = 0x2;
/// `VIRTIO_GPU_MAP_CACHE_MASK`: the cache bits of a `RESOURCE_MAP_BLOB` reply.
pub const MAP_CACHE_MASK: u32 = 0x0f;
/// `VIRTIO_GPU_MAP_CACHE_CACHED`: the mapping may be mapped cacheable.
pub const MAP_CACHE_CACHED: u32 = 0x1;

// --- Blob resource protocol values (`VIRTIO_GPU_BLOB_MEM_*`) ---

/// `VIRTIO_GPU_BLOB_MEM_GUEST`: backing lives in guest memory.
pub const BLOB_MEM_GUEST: u32 = 0x1;
/// `VIRTIO_GPU_BLOB_MEM_HOST3D`: backing lives in host 3D memory.
pub const BLOB_MEM_HOST3D: u32 = 0x2;
/// `VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST`: host 3D memory with a guest mapping.
pub const BLOB_MEM_HOST3D_GUEST: u32 = 0x3;

// --- Blob resource protocol values (`VIRTGPU_BLOB_FLAG_USE_*`) ---

/// `VIRTGPU_BLOB_FLAG_USE_MAPPABLE`: the blob may be mapped from userspace.
pub const BLOB_FLAG_USE_MAPPABLE: u32 = 0x1;
/// `VIRTGPU_BLOB_FLAG_USE_SHAREABLE`: the blob may be shared.
pub const BLOB_FLAG_USE_SHAREABLE: u32 = 0x2;
/// `VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE`: the blob is shared across devices.
///
/// Cross-device blobs need `VIRTIO_GPU_F_RESOURCE_UUID` and
/// `RESOURCE_ASSIGN_UUID`, neither of which this crate negotiates or
/// implements. The flag is rejected with [`Error::Unsupported`] instead of
/// being sent to a device that cannot honour it.
pub const BLOB_FLAG_USE_CROSS_DEVICE: u32 = 0x4;
/// Mask of the defined `VIRTGPU_BLOB_FLAG_USE_*` bits (the low three bits).
pub const BLOB_FLAG_USE_MASK: u32 =
    BLOB_FLAG_USE_MAPPABLE | BLOB_FLAG_USE_SHAREABLE | BLOB_FLAG_USE_CROSS_DEVICE;

/// A rectangle in pixels, used by the 2D display commands.
///
/// The layout is the `struct virtio_gpu_rect` wire format, so the type derives
/// the `zerocopy` traits that let the encoder copy it into a command buffer.
#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, Immutable, IntoBytes, KnownLayout,
)]
pub struct Rect {
    /// X offset in pixels.
    pub x: u32,
    /// Y offset in pixels.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// A 3D sub-region inside a resource, used by the `TRANSFER_*_HOST_3D` commands.
///
/// The field names follow the virtio-gpu wire format: `w`, `h` and `d` are the
/// extents of the box rather than a second corner.
///
/// The layout is the `struct virtio_gpu_box` wire format, so the type derives
/// the `zerocopy` traits that let the encoder copy it into a command buffer.
#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, Immutable, IntoBytes, KnownLayout,
)]
pub struct GpuBox {
    /// X offset within the resource.
    pub x: u32,
    /// Y offset within the resource.
    pub y: u32,
    /// Z offset within the resource.
    pub z: u32,
    /// Width of the sub-region.
    pub w: u32,
    /// Height of the sub-region.
    pub h: u32,
    /// Depth of the sub-region.
    pub d: u32,
}

/// One guest-physical range backing a blob resource.
///
/// The device reads and writes this memory directly, so the range must stay
/// valid for as long as the blob resource exists. See
/// [`VirtIoGpu::resource_create_blob`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobMemory {
    /// Guest-physical base address of the range.
    pub paddr: u64,
    /// Length of the range in bytes.
    pub length: u32,
}

/// Parameters for creating a 3D resource (`RESOURCE_CREATE_3D`).
///
/// `target`, `format`, `bind` and `flags` are pipe-level constants from the
/// Gallium/Mesa headers; this crate passes them through unchanged and does not
/// define them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceCreate3d {
    /// Rendering context that owns the resource.
    pub ctx_id: u32,
    /// Resource ID assigned by the caller.
    pub resource_id: u32,
    /// Pipe texture target (`PIPE_TEXTURE_*`).
    pub target: u32,
    /// Pipe format (`PIPE_FORMAT_*`).
    pub format: u32,
    /// Pipe bind flags (`PIPE_BIND_*`).
    pub bind: u32,
    /// Width in pixels (or bytes for buffers).
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Depth for 3D textures.
    pub depth: u32,
    /// Number of array layers.
    pub array_size: u32,
    /// Number of mipmap levels, minus one.
    pub last_level: u32,
    /// Number of MSAA samples.
    pub nr_samples: u32,
    /// `VIRTIO_GPU_RESOURCE_FLAG_*` from the Linux UAPI.
    pub flags: u32,
}

/// Parameters for a 3D transfer (`TRANSFER_TO_HOST_3D` / `TRANSFER_FROM_HOST_3D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer3d {
    /// Rendering context that owns the resource.
    pub ctx_id: u32,
    /// Resource to transfer.
    pub resource_id: u32,
    /// Sub-region to transfer.
    pub box_: GpuBox,
    /// Byte offset within the resource.
    pub offset: u64,
    /// Mipmap level.
    pub level: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Layer stride in bytes (array and 3D textures).
    pub layer_stride: u32,
}

/// Parameters for creating a blob resource (`RESOURCE_CREATE_BLOB`).
///
/// The type carries no command stream: the Linux ioctl ordering (submit the
/// virgl commands on the same context first, then create the blob) belongs to
/// the adapter above this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceCreateBlob<'a> {
    /// Rendering context for `HOST3D` blobs; 0 for plain guest blobs.
    pub ctx_id: u32,
    /// Resource ID assigned by the caller.
    pub resource_id: u32,
    /// `VIRTIO_GPU_BLOB_MEM_GUEST` (0x1), `HOST3D` (0x2) or `HOST3D_GUEST` (0x3).
    pub blob_mem: u32,
    /// `VIRTIO_GPU_BLOB_FLAG_*` bits.
    pub blob_flags: u32,
    /// Resource size in bytes.
    pub size: u64,
    /// Host-side resource ID for `HOST3D` blobs, 0 otherwise.
    pub blob_id: u64,
    /// Guest-physical backing ranges.
    ///
    /// `GUEST` and `HOST3D_GUEST` blobs pass the ranges that cover `size`
    /// bytes; `HOST3D` blobs must pass an empty slice, because virglrenderer
    /// rejects a nonzero `num_iovs`.
    pub mem_entries: &'a [BlobMemory],
}

/// Capset metadata returned by [`VirtIoGpu::get_capset_info`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsetInfo {
    /// Capset ID (1 = VIRGL, 2 = VIRGL2).
    pub capset_id: u32,
    /// Highest capset version the device supports.
    pub max_version: u32,
    /// Maximum size in bytes of one capset data blob.
    pub max_size: u32,
}

/// Interrupts acknowledged from the device, decoupled from the transport.
///
/// This is the crate's own view of an interrupt: an adapter maps it onto its
/// platform event type instead of depending on the virtio transport type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IrqEvent {
    /// The device completed one or more virtqueue buffers.
    pub queue: bool,
    /// The device configuration, such as the display state, changed.
    pub configuration: bool,
    /// A `VIRTIO_GPU_EVENT_DISPLAY` config event was pending, so the display
    /// configuration changed. Only meaningful while `configuration` is set; the
    /// device reports it separately from the transport's status bits, and an
    /// unreadable `events_read` register conservatively sets it.
    pub display_changed: bool,
}

impl IrqEvent {
    /// An event with nothing to report.
    pub const fn none() -> Self {
        Self {
            queue: false,
            configuration: false,
            display_changed: false,
        }
    }

    /// Whether the acknowledged status carries no information at all.
    ///
    /// Only `queue` and `configuration` decide this. A configuration interrupt
    /// is handled even when it carried no display event, so an unrelated or
    /// unknown config bit must not make the driver report the interrupt as
    /// unhandled.
    pub const fn is_empty(&self) -> bool {
        !self.queue && !self.configuration
    }
}
