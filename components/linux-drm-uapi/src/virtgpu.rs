// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors.
//! Linux v7.2.3 `include/uapi/drm/virtgpu_drm.h` ABI definitions.
//!
//! Fields deliberately use fixed-width integers (including user pointers as
//! `u64`) so the layouts are stable and testable on x86_64.

// This module preserves the complete Linux VirtGPU UAPI constant set even
// where a capability is not currently exposed by the RDIF adapter.

use core::mem::{align_of, offset_of, size_of};

/// Command number of `DRM_IOCTL_VIRTGPU_MAP`, the resource mmap-offset query.
pub const DRM_VIRTGPU_MAP: u32 = 0x01;
/// Command number of `DRM_IOCTL_VIRTGPU_EXECBUFFER`, the command-buffer submission ioctl.
pub const DRM_VIRTGPU_EXECBUFFER: u32 = 0x02;
/// Command number of `DRM_IOCTL_VIRTGPU_GETPARAM`, the device parameter query.
pub const DRM_VIRTGPU_GETPARAM: u32 = 0x03;
/// Command number of `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE`, the 3D resource creation ioctl.
pub const DRM_VIRTGPU_RESOURCE_CREATE: u32 = 0x04;
/// Command number of `DRM_IOCTL_VIRTGPU_RESOURCE_INFO`, the buffer-object resource query.
pub const DRM_VIRTGPU_RESOURCE_INFO: u32 = 0x05;
/// Command number of `DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST`, the host-to-guest transfer ioctl.
pub const DRM_VIRTGPU_TRANSFER_FROM_HOST: u32 = 0x06;
/// Command number of `DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST`, the guest-to-host transfer ioctl.
pub const DRM_VIRTGPU_TRANSFER_TO_HOST: u32 = 0x07;
/// Command number of `DRM_IOCTL_VIRTGPU_WAIT`, the buffer-object completion wait.
pub const DRM_VIRTGPU_WAIT: u32 = 0x08;
/// Command number of `DRM_IOCTL_VIRTGPU_GET_CAPS`, the capability-set blob copy.
pub const DRM_VIRTGPU_GET_CAPS: u32 = 0x09;
/// Command number of `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB`, the blob resource creation ioctl.
pub const DRM_VIRTGPU_RESOURCE_CREATE_BLOB: u32 = 0x0a;
/// Command number of `DRM_IOCTL_VIRTGPU_CONTEXT_INIT`, the explicit-parameter context creation.
pub const DRM_VIRTGPU_CONTEXT_INIT: u32 = 0x0b;

/// `DrmVirtgpuExecbuffer::flags` bit marking `fence_fd` as an input fence waited on before
/// submission.
pub const VIRTGPU_EXECBUF_FENCE_FD_IN: u32 = 0x01;
/// `DrmVirtgpuExecbuffer::flags` bit asking the kernel to replace `fence_fd` with an output
/// fence signalling completion.
pub const VIRTGPU_EXECBUF_FENCE_FD_OUT: u32 = 0x02;
/// `DrmVirtgpuExecbuffer::flags` bit making `ring_idx` select the command ring.
pub const VIRTGPU_EXECBUF_RING_IDX: u32 = 0x04;
/// Mask of every `DrmVirtgpuExecbuffer::flags` bit defined by this ABI; other bits are rejected.
pub const VIRTGPU_EXECBUF_FLAGS: u32 =
    VIRTGPU_EXECBUF_FENCE_FD_IN | VIRTGPU_EXECBUF_FENCE_FD_OUT | VIRTGPU_EXECBUF_RING_IDX;
/// `DrmVirtgpuExecbufferSyncobj::flags` bit that resets the sync object after it is waited on.
pub const VIRTGPU_EXECBUF_SYNCOBJ_RESET: u32 = 0x01;
/// Mask of every `DrmVirtgpuExecbufferSyncobj::flags` bit defined by this ABI.
pub const VIRTGPU_EXECBUF_SYNCOBJ_FLAGS: u32 = VIRTGPU_EXECBUF_SYNCOBJ_RESET;

/// `DrmVirtgpuGetparam::param` selector reporting whether the device exposes 3D features.
pub const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
/// `DrmVirtgpuGetparam::param` selector reporting whether the capability-set query fixup is
/// present; Linux and this adapter always report 1.
pub const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
/// `DrmVirtgpuGetparam::param` selector reporting whether blob resources are supported.
pub const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
/// `DrmVirtgpuGetparam::param` selector reporting whether host-visible blobs can be mapped into
/// the guest.
pub const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
/// `DrmVirtgpuGetparam::param` selector reporting whether blobs can be shared across virtio-gpu
/// devices.
pub const VIRTGPU_PARAM_CROSS_DEVICE: u64 = 5;
/// `DrmVirtgpuGetparam::param` selector reporting whether explicit context initialisation is
/// supported.
pub const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
/// `DrmVirtgpuGetparam::param` selector reporting a bitmask of supported capability-set IDs.
pub const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;

/// `DrmVirtgpu3dWait::flags` bit requesting a non-blocking wait that fails with `EBUSY` while
/// the resource still has pending work.
pub const VIRTGPU_WAIT_NOWAIT: u32 = 1;

/// `DrmVirtgpuResourceCreateBlob::blob_mem` value allocating the blob in guest memory, backed
/// by guest pages.
pub const VIRTGPU_BLOB_MEM_GUEST: u32 = 0x0001;
/// `DrmVirtgpuResourceCreateBlob::blob_mem` value allocating the blob in host 3D memory without
/// guest backing.
pub const VIRTGPU_BLOB_MEM_HOST3D: u32 = 0x0002;
/// `DrmVirtgpuResourceCreateBlob::blob_mem` value allocating the blob in host 3D memory and
/// mirroring it into guest memory.
pub const VIRTGPU_BLOB_MEM_HOST3D_GUEST: u32 = 0x0003;
/// `DrmVirtgpuResourceCreateBlob::blob_flags` bit requesting a blob that userspace may `mmap`.
pub const VIRTGPU_BLOB_FLAG_USE_MAPPABLE: u32 = 0x0001;
/// `DrmVirtgpuResourceCreateBlob::blob_flags` bit marking the blob shareable with other contexts
/// and processes.
pub const VIRTGPU_BLOB_FLAG_USE_SHAREABLE: u32 = 0x0002;
/// `DrmVirtgpuResourceCreateBlob::blob_flags` bit marking the blob shareable across virtio-gpu
/// devices.
pub const VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE: u32 = 0x0004;
/// `DrmVirtgpuResourceCreateBlob::blob_hints` bit requesting deferred mapping of the blob
/// instead of mapping it at creation time.
pub const DRM_VIRTGPU_BLOB_FLAG_HINT_DEFER_MAPPING: u32 = 0x0001;

/// `DrmVirtgpuContextSetParam::param` selector giving the capability-set ID of the context.
pub const VIRTGPU_CONTEXT_PARAM_CAPSET_ID: u64 = 0x0001;
/// `DrmVirtgpuContextSetParam::param` selector giving the number of command rings, 1 to 64.
pub const VIRTGPU_CONTEXT_PARAM_NUM_RINGS: u64 = 0x0002;
/// `DrmVirtgpuContextSetParam::param` selector giving a bitmask of rings whose fence-signal
/// events are delivered to userspace.
pub const VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK: u64 = 0x0003;

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_MAP`, returning the mmap offset of a buffer object.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuMap {
    /// Page-aligned offset to pass to `mmap` to map the resource; written by the kernel.
    pub offset: u64,
    /// Buffer object handle of the resource to map.
    pub handle: u32,
    /// Padding that keeps the structure 8-byte aligned.
    pub pad: u32,
}

#[repr(C)]
/// Sync-object descriptor in the `in_syncobjs` and `out_syncobjs` arrays of
/// `DrmVirtgpuExecbuffer`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuExecbufferSyncobj {
    /// DRM sync-object handle.
    pub handle: u32,
    /// Sync-object flags; only `VIRTGPU_EXECBUF_SYNCOBJ_RESET` is defined, for input entries.
    pub flags: u32,
    /// Timeline point waited on by an input entry or signaled by an output entry.
    pub point: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_EXECBUFFER`, submitting a command buffer against
/// buffer objects.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuExecbuffer {
    /// Submission flags from the `VIRTGPU_EXECBUF_*` bit set.
    pub flags: u32,
    /// Length in bytes of the command buffer at `command`.
    pub size: u32,
    /// User pointer to the command buffer bytes.
    pub command: u64,
    /// User pointer to the array of `num_bo_handles` buffer object handles.
    pub bo_handles: u64,
    /// Number of entries in the handle array at `bo_handles`.
    pub num_bo_handles: u32,
    /// Input or output fence file descriptor, selected by `VIRTGPU_EXECBUF_FENCE_FD_IN` and
    /// `VIRTGPU_EXECBUF_FENCE_FD_OUT`; replaced with the output fence on success.
    pub fence_fd: i32,
    /// Command ring index used when `VIRTGPU_EXECBUF_RING_IDX` is set.
    pub ring_idx: u32,
    /// Byte stride between consecutive `DrmVirtgpuExecbufferSyncobj` entries in both
    /// sync-object arrays.
    pub syncobj_stride: u32,
    /// Number of sync-object descriptors in the array at `in_syncobjs`.
    pub num_in_syncobjs: u32,
    /// Number of sync-object descriptors in the array at `out_syncobjs`.
    pub num_out_syncobjs: u32,
    /// User pointer to the array of sync objects awaited before submission.
    pub in_syncobjs: u64,
    /// User pointer to the array of sync objects signaled when the submission completes.
    pub out_syncobjs: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_GETPARAM`, querying a device parameter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuGetparam {
    /// Parameter selector such as `VIRTGPU_PARAM_3D_FEATURES`.
    pub param: u64,
    /// User pointer to the buffer receiving the queried value as the UAPI `int`.
    pub value: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE`, creating a 3D resource and its
/// buffer object.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuResourceCreate {
    /// Gallium pipe texture target the resource is created with.
    pub target: u32,
    /// Gallium pipe format code of the resource.
    pub format: u32,
    /// Bitmask of Gallium pipe bind flags describing how the resource is used.
    pub bind: u32,
    /// Resource width in pixels.
    pub width: u32,
    /// Resource height in pixels.
    pub height: u32,
    /// Resource depth in pixels for 3D textures.
    pub depth: u32,
    /// Number of array layers in the texture.
    pub array_size: u32,
    /// Index of the last mipmap level.
    pub last_level: u32,
    /// Number of multisample samples per pixel.
    pub nr_samples: u32,
    /// Gallium resource flags.
    pub flags: u32,
    /// Output: buffer object handle created for the resource.
    pub bo_handle: u32,
    /// Output: host resource ID assigned by the virtual GPU device.
    pub res_handle: u32,
    /// Resource size in bytes, returned to userspace and validated against the host transfer.
    pub size: u32,
    /// Row stride in bytes of the resource, validated against the host transfer.
    pub stride: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_RESOURCE_INFO`, querying the resource of a buffer object.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuResourceInfo {
    /// Buffer object handle to query.
    pub bo_handle: u32,
    /// Output: host resource ID of the buffer object.
    pub res_handle: u32,
    /// Output: size in bytes of the buffer object's allocation.
    pub size: u32,
    /// Output: `VIRTGPU_BLOB_MEM_*` allocation type, or zero for a non-blob resource.
    pub blob_mem: u32,
}

#[repr(C)]
/// Axis-aligned region of a 3D resource addressed by a transfer ioctl.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpu3dBox {
    /// Horizontal offset of the box origin in pixels.
    pub x: u32,
    /// Vertical offset of the box origin in pixels.
    pub y: u32,
    /// Depth offset of the box origin in pixels.
    pub z: u32,
    /// Width of the box in pixels.
    pub w: u32,
    /// Height of the box in pixels.
    pub h: u32,
    /// Depth of the box in pixels.
    pub d: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST`, copying guest memory into the host
/// resource.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpu3dTransferToHost {
    /// Buffer object handle of the resource being transferred.
    pub bo_handle: u32,
    /// Region of the resource to transfer; named `box_` because `box` is a Rust keyword.
    pub box_: DrmVirtgpu3dBox,
    /// Mipmap level of the transferred sub-resource.
    pub level: u32,
    /// Byte offset of the transferred region within the level.
    pub offset: u32,
    /// Row stride in bytes of the transferred region.
    pub stride: u32,
    /// Layer stride in bytes of the transferred region.
    pub layer_stride: u32,
}

/// Arguments for `DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST`, which shares the layout of
/// `DrmVirtgpu3dTransferToHost` and copies the host resource back into guest memory.
pub type DrmVirtgpu3dTransferFromHost = DrmVirtgpu3dTransferToHost;

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_WAIT`, waiting for the pending work of a buffer object.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpu3dWait {
    /// Buffer object handle whose last submission is waited on; zero is an invalid handle.
    pub handle: u32,
    /// Wait flags; `VIRTGPU_WAIT_NOWAIT` selects a non-blocking probe.
    pub flags: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_GET_CAPS`, copying a capability-set blob to userspace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuGetCaps {
    /// Identifier of the capability set to query, such as the VirGL2 or Venus set.
    pub cap_set_id: u32,
    /// Version of the capability set that userspace expects.
    pub cap_set_ver: u32,
    /// User pointer to the buffer receiving the capability-set bytes.
    pub addr: u64,
    /// Capacity in bytes of the buffer at `addr`; the copy is clamped to this length.
    pub size: u32,
    /// Padding that keeps the structure 8-byte aligned.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB`, creating a blob-backed resource.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuResourceCreateBlob {
    /// Allocation type of the blob, one of the `VIRTGPU_BLOB_MEM_*` values; zero is invalid.
    pub blob_mem: u32,
    /// Bitmask of `VIRTGPU_BLOB_FLAG_*` flags describing how the blob may be shared or mapped.
    pub blob_flags: u32,
    /// Output: buffer object handle created for the blob.
    pub bo_handle: u32,
    /// Output: host resource ID assigned by the virtual GPU device.
    pub res_handle: u32,
    /// Size in bytes of the blob.
    pub size: u64,
    /// Padding that keeps `cmd_size` aligned; must be zero for 3D contexts.
    pub pad: u32,
    /// Length in bytes of the optional command buffer at `cmd`.
    pub cmd_size: u32,
    /// User pointer to an optional host-side command buffer consumed by the host context.
    pub cmd: u64,
    /// Caller-chosen identifier that lets the host reuse an existing blob resource.
    pub blob_id: u64,
    /// Bitmask of hints for the allocation, such as `DRM_VIRTGPU_BLOB_FLAG_HINT_DEFER_MAPPING`.
    pub blob_hints: u32,
    /// Padding that keeps the structure 8-byte aligned.
    pub pad2: u32,
}

#[repr(C)]
/// One `param`/`value` pair of the array passed to `DRM_IOCTL_VIRTGPU_CONTEXT_INIT`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuContextSetParam {
    /// Parameter selector such as `VIRTGPU_CONTEXT_PARAM_CAPSET_ID`.
    pub param: u64,
    /// Value assigned to the selected parameter.
    pub value: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VIRTGPU_CONTEXT_INIT`, creating a context with explicit parameters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmVirtgpuContextInit {
    /// Number of `DrmVirtgpuContextSetParam` entries at `ctx_set_params`, at most three.
    pub num_params: u32,
    /// Padding that keeps the structure 8-byte aligned.
    pub pad: u32,
    /// User pointer to the array of `DrmVirtgpuContextSetParam` entries.
    pub ctx_set_params: u64,
}

/// Linux DRM `_IOC` encoding used by `DRM_IOWR` on x86_64.
pub const fn drm_iowr(command: u32, size: usize) -> u32 {
    (3 << 30) | ((size as u32) << 16) | (0x64 << 8) | (0x40 + command)
}

/// Returns the mmap offset of a resource (`DrmVirtgpuMap`).
pub const DRM_IOCTL_VIRTGPU_MAP: u32 = drm_iowr(DRM_VIRTGPU_MAP, size_of::<DrmVirtgpuMap>());
/// Submits a command buffer against a list of buffer object handles (`DrmVirtgpuExecbuffer`).
pub const DRM_IOCTL_VIRTGPU_EXECBUFFER: u32 =
    drm_iowr(DRM_VIRTGPU_EXECBUFFER, size_of::<DrmVirtgpuExecbuffer>());
/// Queries a device parameter value (`DrmVirtgpuGetparam`).
pub const DRM_IOCTL_VIRTGPU_GETPARAM: u32 =
    drm_iowr(DRM_VIRTGPU_GETPARAM, size_of::<DrmVirtgpuGetparam>());
/// Creates a 3D resource and its buffer object (`DrmVirtgpuResourceCreate`).
pub const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: u32 = drm_iowr(
    DRM_VIRTGPU_RESOURCE_CREATE,
    size_of::<DrmVirtgpuResourceCreate>(),
);
/// Reports the resource and allocation behind a buffer object handle (`DrmVirtgpuResourceInfo`).
pub const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: u32 = drm_iowr(
    DRM_VIRTGPU_RESOURCE_INFO,
    size_of::<DrmVirtgpuResourceInfo>(),
);
/// Copies a region of a resource from the host resource into guest memory
/// (`DrmVirtgpu3dTransferFromHost`).
pub const DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST: u32 = drm_iowr(
    DRM_VIRTGPU_TRANSFER_FROM_HOST,
    size_of::<DrmVirtgpu3dTransferFromHost>(),
);
/// Copies a region of a resource from guest memory into the host resource
/// (`DrmVirtgpu3dTransferToHost`).
pub const DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST: u32 = drm_iowr(
    DRM_VIRTGPU_TRANSFER_TO_HOST,
    size_of::<DrmVirtgpu3dTransferToHost>(),
);
/// Waits for pending work on a buffer object (`DrmVirtgpu3dWait`).
pub const DRM_IOCTL_VIRTGPU_WAIT: u32 = drm_iowr(DRM_VIRTGPU_WAIT, size_of::<DrmVirtgpu3dWait>());
/// Copies a capability-set blob into a userspace buffer (`DrmVirtgpuGetCaps`).
pub const DRM_IOCTL_VIRTGPU_GET_CAPS: u32 =
    drm_iowr(DRM_VIRTGPU_GET_CAPS, size_of::<DrmVirtgpuGetCaps>());
/// Creates a blob-backed resource and its buffer object (`DrmVirtgpuResourceCreateBlob`).
pub const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE_BLOB: u32 = drm_iowr(
    DRM_VIRTGPU_RESOURCE_CREATE_BLOB,
    size_of::<DrmVirtgpuResourceCreateBlob>(),
);
/// Creates the render context from an explicit parameter list (`DrmVirtgpuContextInit`).
pub const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: u32 =
    drm_iowr(DRM_VIRTGPU_CONTEXT_INIT, size_of::<DrmVirtgpuContextInit>());

const _: () = {
    assert!(size_of::<DrmVirtgpuMap>() == 16);
    assert!(size_of::<DrmVirtgpuExecbufferSyncobj>() == 16);
    assert!(size_of::<DrmVirtgpuExecbuffer>() == 64);
    assert!(offset_of!(DrmVirtgpuExecbuffer, command) == 8);
    assert!(offset_of!(DrmVirtgpuExecbuffer, bo_handles) == 16);
    assert!(offset_of!(DrmVirtgpuExecbuffer, in_syncobjs) == 48);
    assert!(size_of::<DrmVirtgpuGetparam>() == 16);
    assert!(size_of::<DrmVirtgpuResourceCreate>() == 56);
    assert!(size_of::<DrmVirtgpuResourceInfo>() == 16);
    assert!(size_of::<DrmVirtgpu3dBox>() == 24);
    assert!(size_of::<DrmVirtgpu3dTransferToHost>() == 44);
    assert!(size_of::<DrmVirtgpu3dWait>() == 8);
    assert!(size_of::<DrmVirtgpuGetCaps>() == 24);
    assert!(align_of::<DrmVirtgpuResourceCreateBlob>() == 8);
    assert!(size_of::<DrmVirtgpuResourceCreateBlob>() == 56);
    assert!(offset_of!(DrmVirtgpuResourceCreateBlob, size) == 16);
    assert!(offset_of!(DrmVirtgpuResourceCreateBlob, cmd) == 32);
    assert!(offset_of!(DrmVirtgpuResourceCreateBlob, blob_hints) == 48);
    assert!(size_of::<DrmVirtgpuContextSetParam>() == 16);
    assert!(size_of::<DrmVirtgpuContextInit>() == 16);
};
