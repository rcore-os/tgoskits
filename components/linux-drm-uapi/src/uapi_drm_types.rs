// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/uapi/drm/drm.h`

use core::{
    ffi::{c_char, c_void},
    mem::{ManuallyDrop, size_of},
};

#[repr(C)]
/// Rectangle used by legacy DRM drawable and clipping interfaces.
pub struct DrmClipRect {
    /// Left horizontal clip edge in pixels.
    pub x1: u16,
    /// Top vertical clip edge in pixels.
    pub y1: u16,
    /// Right horizontal clip edge in pixels.
    pub x2: u16,
    /// Bottom vertical clip edge in pixels.
    pub y2: u16,
}

#[repr(C)]
/// Clip-rectangle list associated with a legacy DRM drawable.
pub struct DrmDrawableInfo {
    /// Number of clip rectangles in `rects`.
    pub num_rects: u32,
    /// User pointer to the array of `DrmClipRect` entries.
    pub rects: *mut DrmClipRect,
}

#[repr(C)]
/// Node metadata for a legacy DRM texture-region cache.
pub struct DrmTexRegion {
    /// Index of the next region in the linked region list.
    pub next: u8,
    /// Index of the previous region in the linked region list.
    pub prev: u8,
    /// Non-zero when this texture region is currently allocated.
    pub in_use: u8,
    /// Padding used to align the following `age` field.
    pub padding: u8,
    /// Age counter used to select regions for eviction.
    pub age: u32,
}

#[repr(C)]
/// Legacy hardware lock occupying one full cache line to avoid false sharing.
pub struct DrmHwLock {
    /// Lock word where bit 31 reports held state and bit 30 reports contention.
    pub lock: u32,
    /// Padding that extends the structure to a 64-byte cache line.
    pub padding: [c_char; 60],
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_VERSION`, returning driver version and descriptive strings.
pub struct DrmVersion {
    /// Major version number of the DRM driver.
    pub version_major: i32,
    /// Minor version number of the DRM driver.
    pub version_minor: i32,
    /// Patch level of the DRM driver.
    pub version_patchlevel: i32,
    /// Input size or returned byte length of the buffer at `name`.
    pub name_len: usize,
    /// User pointer to a buffer receiving the driver name bytes.
    pub name: *mut c_char,
    /// Input size or returned byte length of the buffer at `date`.
    pub date_len: usize,
    /// User pointer to a buffer receiving the driver date bytes.
    pub date: *mut c_char,
    /// Input size or returned byte length of the buffer at `desc`.
    pub desc_len: usize,
    /// User pointer to a buffer receiving the driver description bytes.
    pub desc: *mut c_char,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GET_UNIQUE` and `DRM_IOCTL_SET_UNIQUE`.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmUnique {
    /// Input capacity or returned byte length of the bus-ID string buffer.
    pub unique_len: usize,
    /// User pointer to the unique bus-ID string buffer.
    pub unique: usize,
}

#[repr(C)]
/// Legacy wrapper pairing a count with an array of `DrmVersion` records.
pub struct DrmList {
    /// Number of version records in `version`.
    pub count: i32,
    /// User pointer to an array of `DrmVersion` records.
    pub version: *mut DrmVersion,
}

#[repr(C)]
/// Legacy argument for `DRM_IOCTL_BLOCK` and `DRM_IOCTL_UNBLOCK`.
pub struct DrmBlock {
    /// Reserved field retained for ABI compatibility; must be zero.
    pub unused: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_CONTROL`, managing legacy DRM command handlers.
pub struct DrmControl {
    /// Control command selector, such as adding, removing, or installing a handler.
    pub func: u32,
    /// IRQ number associated with a handler install or uninstall command.
    pub irq: i32,
}

#[repr(C)]
/// Arguments for context-private SAREA mapping ioctls.
pub struct DrmCtxPrivMap {
    /// Context ID that owns or requests the private mapping.
    pub ctx_id: u32,
    /// Opaque driver mapping handle exchanged with user space.
    pub handle: *mut c_void,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_ADD_MAP`, `GET_MAP`, and `RM_MAP`.
pub struct DrmMap {
    /// Requested physical address in bytes, or zero for the SAREA mapping.
    pub offset: u64,
    /// Requested mapping size in bytes.
    pub size: u64,
    /// Memory type selector from the `DrmMapType` constants.
    pub r#type: DrmMapType,
    /// Mapping behavior bitmask from the `DrmMapFlags` constants.
    pub flags: DrmMapFlags,
    /// User handle for `mmap`, or kernel virtual address when used in kernel space.
    pub handle: *mut c_void,
    /// MTRR slot used by the mapping.
    pub mtrr: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GET_CLIENT`, returning per-client accounting metadata.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmClient {
    /// Zero-based client index to query.
    pub idx: i32,
    /// Non-zero when the client is authenticated.
    pub auth: i32,
    /// Process ID owning the client.
    pub pid: u64,
    /// User ID owning the client.
    pub uid: u64,
    /// Authentication magic associated with the client.
    pub magic: u64,
    /// Number of ioctls issued by the client.
    pub iocs: u64,
}

#[repr(C)]
/// One `(value, type)` entry in a `DrmStats` response.
pub struct DrmStatsData {
    /// Counter value for the statistic.
    pub value: u64,
    /// Statistic category from the `DrmStatType` constants.
    pub r#type: DrmStatType,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GET_STATS`, returning driver-specific counters.
pub struct DrmStats {
    /// Number of valid entries in `data`.
    pub count: u64,
    /// Fixed-capacity array of statistic entries.
    pub data: [DrmStatsData; 15],
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_LOCK`, `DRM_IOCTL_UNLOCK`, and `DRM_IOCTL_FINISH`.
pub struct DrmLock {
    /// Context requesting or releasing the hardware lock.
    pub context: i32,
    /// Locking behavior bitmask from the `DrmLockFlags` constants.
    pub flags: DrmLockFlags,
}

#[repr(C)]
/// Describes one legacy buffer type for `DRM_IOCTL_ADD_BUFS` and `MARK_BUFS`.
pub struct DrmBufDesc {
    /// Number of buffers to allocate or mark with this descriptor.
    pub count: i32,
    /// Size of each buffer in bytes.
    pub size: i32,
    /// Low-water mark used by the buffer manager.
    pub low_mark: i32,
    /// High-water mark used by the buffer manager.
    pub high_mark: i32,
    /// Buffer placement and access flags, such as page alignment or AGP placement.
    pub flags: u32,
    /// Starting address of the buffers within the AGP aperture.
    pub agp_start: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_INFO_BUFS`, copying buffer descriptors to user space.
pub struct DrmBufInfo {
    /// Capacity of `list` on input and number of returned descriptors on output.
    pub count: i32,
    /// User pointer to the array of `DrmBufDesc` descriptors.
    pub list: *mut DrmBufDesc,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_FREE_BUFS`, releasing legacy buffer-list entries.
pub struct DrmBufFree {
    /// Number of buffer indices in `list`.
    pub count: i32,
    /// User pointer to an array of buffer-list indices to free.
    pub list: *mut i32,
}

#[repr(C)]
/// Public state for one buffer returned by legacy buffer-mapping ioctls.
pub struct DrmBufPub {
    /// Index into the DRM master's buffer list.
    pub idx: i32,
    /// Total buffer size in bytes.
    pub total: i32,
    /// Number of bytes currently in use for DMA.
    pub used: i32,
    /// User virtual address of the mapped buffer.
    pub address: *mut c_void,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MAP_BUFS`, mapping legacy buffers into user space.
pub struct DrmBufMap {
    /// Number of entries in `list`.
    pub count: i32,
    /// Output user virtual address of the mapped buffer area.
    pub r#virtual: *mut c_void,
    /// User pointer to the array of `DrmBufPub` mapping results.
    pub list: *mut DrmBufPub,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_DMA`, dispatching and requesting legacy DMA buffers.
pub struct DrmDma {
    /// DMA context handle.
    pub context: i32,
    /// Number of buffers in the send arrays.
    pub send_count: i32,
    /// User pointer to buffer-list indices to dispatch.
    pub send_indices: *mut i32,
    /// User pointer to byte lengths of the buffers to dispatch.
    pub send_sizes: *mut i32,
    /// DMA dispatch and request behavior flags from the `DrmDmaFlags` constants.
    pub flags: DrmDmaFlags,
    /// Number of free buffers requested.
    pub request_count: i32,
    /// Desired size of each requested buffer in bytes.
    pub request_size: i32,
    /// User pointer receiving indices of granted buffers.
    pub request_indices: *mut i32,
    /// User pointer receiving sizes in bytes of granted buffers.
    pub request_sizes: *mut i32,
    /// Output number of requested buffers that were granted.
    pub granted_count: i32,
}

#[repr(C)]
/// Context handle and flags used by legacy context-management ioctls.
pub struct DrmCtx {
    /// Context handle assigned by or passed to the driver.
    pub handle: u32,
    /// Context flags from the `DrmCtxFlags` constants.
    pub flags: DrmCtxFlags,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_RES_CTX`, enumerating existing contexts.
pub struct DrmCtxRes {
    /// Capacity of `contexts` on input; number of contexts returned on output.
    pub count: i32,
    /// User pointer to an array of `DrmCtx` entries.
    pub contexts: *mut DrmCtx,
}

#[repr(C)]
/// Handle of a legacy DRM drawable used by drawable-management ioctls.
pub struct DrmDraw {
    /// Drawable handle to add, remove, or query.
    pub handle: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_UPDATE_DRAW`, updating drawable metadata such as cliprects.
pub struct DrmUpdateDraw {
    /// Drawable handle to update.
    pub handle: u32,
    /// Update payload type, such as `DRM_DRAWABLE_CLIPRECTS`.
    pub r#type: u32,
    /// Number of elements in the update payload.
    pub num: u32,
    /// User-space address of the update payload encoded as a 64-bit value.
    pub data: u64,
}

#[repr(C)]
/// Argument for `DRM_IOCTL_GET_MAGIC` and `DRM_IOCTL_AUTH_MAGIC`.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmAuth {
    /// Authentication magic token issued by or presented to the DRM master.
    pub magic: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_IRQ_BUSID`, deriving or resolving an IRQ from a PCI address.
pub struct DrmIrqBusid {
    /// Output IRQ number resolved for the PCI device.
    pub irq: i32,
    /// PCI bus number.
    pub busnum: i32,
    /// PCI device number on the bus.
    pub devnum: i32,
    /// PCI function number within the device.
    pub funcnum: i32,
}

#[repr(C)]
/// Input payload for `DRM_IOCTL_WAIT_VBLANK`, selecting a CRTC and target sequence.
pub struct DrmWaitVblankRequest {
    /// Wait mode and flags from the `DrmVblankSeqType` constants.
    pub r#type: DrmVblankSeqType,
    /// Absolute vblank sequence or relative vblank count, depending on `type`.
    pub sequence: u32,
    /// Opaque user data echoed in `DrmEventVblank::user_data` when `_DRM_VBLANK_EVENT` is set.
    pub signal: u64,
}

#[repr(C)]
/// Output payload for `DRM_IOCTL_WAIT_VBLANK`, returning sequence and timestamp state.
pub struct DrmWaitVblankReply {
    /// Wait mode and flags retained in the union header.
    pub r#type: DrmVblankSeqType,
    /// Current vblank sequence number at the time of the reply.
    pub sequence: u32,
    /// Whole seconds component of the vblank timestamp.
    pub tval_sec: i64,
    /// Microsecond component of the vblank timestamp.
    pub tval_usec: i64,
}

#[repr(C)]
/// Shared input/output payload for `DRM_IOCTL_WAIT_VBLANK`.
///
/// # Safety
///
/// Only `request` is initialized by the caller before the ioctl, and only
/// `reply` is written by the kernel on success. Callers must not read the
/// inactive union member.
pub union DrmWaitVblank {
    /// Input request written before issuing the ioctl.
    pub request: ManuallyDrop<DrmWaitVblankRequest>,
    /// Output reply read after a successful ioctl.
    pub reply: ManuallyDrop<DrmWaitVblankReply>,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_MODESET_CTL`, bracketing legacy modeset transitions.
pub struct DrmModesetCtl {
    /// CRTC index whose modeset state is being controlled.
    pub crtc: u32,
    /// Modeset phase selector for pre-modeset or post-modeset notification.
    pub cmd: u32,
}

#[repr(C)]
/// Argument for `DRM_IOCTL_AGP_ENABLE`, selecting the AGP transfer mode.
pub struct DrmAgpMode {
    /// AGP mode bitmask to enable.
    pub mode: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_AGP_ALLOC` and `DRM_IOCTL_AGP_FREE`.
pub struct DrmAgpBuffer {
    /// Requested allocation size in bytes, rounded up to a page boundary.
    pub size: u64,
    /// Handle assigned to the allocation for later bind and unbind operations.
    pub handle: u64,
    /// Memory type requested for the allocation.
    pub r#type: u64,
    /// Physical address used by the legacy i810 driver.
    pub physical: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_AGP_BIND` and `DRM_IOCTL_AGP_UNBIND`.
pub struct DrmAgpBinding {
    /// Handle of the AGP allocation from `DrmAgpBuffer`.
    pub handle: u64,
    /// Offset within the AGP aperture in bytes, rounded up to a page boundary.
    pub offset: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_AGP_INFO`, reporting AGP bridge and aperture properties.
pub struct DrmAgpInfo {
    /// AGP interface major version.
    pub agp_version_major: i32,
    /// AGP interface minor version.
    pub agp_version_minor: i32,
    /// Active AGP mode bitmask.
    pub mode: u64,
    /// Physical base address of the AGP aperture.
    pub aperture_base: u64,
    /// Size of the AGP aperture in bytes.
    pub aperture_size: u64,
    /// Total amount of AGP memory allowed for use, in bytes.
    pub memory_allowed: u64,
    /// Amount of AGP memory currently in use, in bytes.
    pub memory_used: u64,
    /// PCI vendor ID of the graphics device.
    pub id_vendor: u16,
    /// PCI device ID of the graphics device.
    pub id_device: u16,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SG_ALLOC` and `DRM_IOCTL_SG_FREE`.
pub struct DrmScatterGather {
    /// Allocation size in bytes, rounded up to a page boundary.
    pub size: u64,
    /// Handle used to map or unmap the scatter-gather allocation.
    pub handle: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SET_VERSION`, negotiating interface and driver versions.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSetVersion {
    /// Major version of the DRM interface requested by the client.
    pub drm_di_major: i32,
    /// Minor version of the DRM interface requested by the client.
    pub drm_di_minor: i32,
    /// Major version of the DRM driver.
    pub drm_dd_major: i32,
    /// Minor version of the DRM driver.
    pub drm_dd_minor: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GEM_CLOSE`, closing a GEM handle in the calling file.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmGemClose {
    /// GEM object handle to close.
    pub handle: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GEM_FLINK`, assigning a global name to a GEM handle.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmGemFlink {
    /// Input GEM object handle to name.
    pub handle: u32,
    /// Output globally unique name for the GEM object.
    pub name: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GEM_OPEN`, importing a global GEM name as a handle.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmGemOpen {
    /// Input global GEM object name to open.
    pub name: u32,
    /// Output GEM handle in the calling file.
    pub handle: u32,
    /// Output size of the GEM object in bytes.
    pub size: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GEM_CHANGE_HANDLE`, renaming a GEM handle.
pub struct DrmGemChangeHandle {
    /// Input GEM handle to replace.
    pub handle: u32,
    /// Output replacement GEM handle.
    pub new_handle: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_GET_CAP`, querying a DRM device capability.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmGetCap {
    /// Capability identifier from the `DRM_CAP_*` set.
    pub capability: u64,
    /// Output value reported for the requested capability.
    pub value: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SET_CLIENT_CAP`, enabling a per-file DRM capability.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSetClientCap {
    /// Client capability identifier from the `DRM_CLIENT_CAP_*` set.
    pub capability: u64,
    /// Requested capability value, typically zero to disable or one to enable.
    pub value: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_PRIME_HANDLE_TO_FD` and `DRM_IOCTL_PRIME_FD_TO_HANDLE`.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmPrimeHandle {
    /// GEM handle exported from, or returned when importing, a dma-buf.
    pub handle: u32,
    /// PRIME flags such as `DRM_CLOEXEC` or `DRM_RDWR`; used for handle-to-FD export.
    pub flags: u32,
    /// Output dma-buf file descriptor on export, or input descriptor on import.
    pub fd: i32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_CREATE`, creating a userspace sync object.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjCreate {
    /// Output handle for the newly created sync object.
    pub handle: u32,
    /// Creation flags such as `DRM_SYNCOBJ_CREATE_SIGNALED`.
    pub flags: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_DESTROY`, destroying a sync object handle.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjDestroy {
    /// Sync object handle to destroy.
    pub handle: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD` and `FD_TO_HANDLE`.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjHandle {
    /// Input handle on export or sync-file import; output handle when importing a syncobj FD.
    pub handle: u32,
    /// Direction-specific flags for sync-file export/import and timeline point handling.
    pub flags: u32,
    /// Output descriptor on export or input descriptor on import.
    pub fd: i32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// Timeline point used when the corresponding timeline flag is set; zero otherwise.
    pub point: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_TRANSFER`, copying fence state between sync objects.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjTransfer {
    /// Handle of the source sync object.
    pub src_handle: u32,
    /// Handle of the destination sync object.
    pub dst_handle: u32,
    /// Source timeline point, or zero to transfer a binary sync object's current fence.
    pub src_point: u64,
    /// Destination timeline point, or zero to replace a binary sync object's fence.
    pub dst_point: u64,
    /// Transfer flags such as `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT`.
    pub flags: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_WAIT`, waiting on one or more binary sync objects.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjWait {
    /// User pointer to a `u32` array of sync object handles.
    pub handles: u64,
    /// Absolute monotonic timeout in nanoseconds; non-future values poll without blocking.
    pub timeout_nsec: i64,
    /// Number of sync object handles in `handles`.
    pub count_handles: u32,
    /// Wait flags from the `DRM_SYNCOBJ_WAIT_FLAGS_*` set.
    pub flags: u32,
    /// Output index of the first signaled handle when `WAIT_ALL` is not set.
    pub first_signaled: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// Scheduler deadline hint in nanoseconds when `WAIT_DEADLINE` is set; zero disables it.
    pub deadline_nsec: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT`, waiting on sync-object timeline points.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjTimelineWait {
    /// User pointer to a `u32` array of sync object handles.
    pub handles: u64,
    /// User pointer to a `u64` array of timeline points corresponding to `handles`.
    pub points: u64,
    /// Absolute monotonic timeout in nanoseconds; non-future values poll without blocking.
    pub timeout_nsec: i64,
    /// Number of handle and point entries to wait on.
    pub count_handles: u32,
    /// Wait flags from the `DRM_SYNCOBJ_WAIT_FLAGS_*` set.
    pub flags: u32,
    /// Output index of the first signaled handle when `WAIT_ALL` is not set.
    pub first_signaled: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
    /// Scheduler deadline hint in nanoseconds when `WAIT_DEADLINE` is set; zero disables it.
    pub deadline_nsec: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SYNCOBJ_EVENTFD`, signaling an eventfd on fence progress.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjEventfd {
    /// Handle of the sync object being observed.
    pub handle: u32,
    /// Eventfd mode flags; only `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE` is valid.
    pub flags: u32,
    /// Timeline point to observe, or zero for a binary sync object.
    pub point: u64,
    /// File descriptor of the eventfd to signal.
    pub fd: i32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for sync-object array operations such as reset and signal.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjArray {
    /// User pointer to a `u32` array of sync object handles.
    pub handles: u64,
    /// Number of sync object handles in `handles`.
    pub count_handles: u32,
    /// Padding that callers must set to zero.
    pub pad: u32,
}

#[repr(C)]
/// Arguments for timeline sync-object array operations such as query and signal.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSyncobjTimelineArray {
    /// User pointer to a `u32` array of sync object handles.
    pub handles: u64,
    /// User pointer to a `u64` array of timeline points read or written by the operation.
    pub points: u64,
    /// Number of handle and point entries in the operation.
    pub count_handles: u32,
    /// Operation flags such as `DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED`.
    pub flags: u32,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_CRTC_GET_SEQUENCE`, reading a CRTC's scanout position.
pub struct DrmCrtcGetSequence {
    /// Mode object ID of the CRTC to query.
    pub crtc_id: u32,
    /// Output non-zero value when the CRTC output is active.
    pub active: u32,
    /// Output most recent vblank sequence number.
    pub sequence: u64,
    /// Output timestamp in nanoseconds when the first pixel left the display engine.
    pub sequence_ns: i64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_CRTC_QUEUE_SEQUENCE`, scheduling a sequence completion event.
pub struct DrmCrtcQueueSequence {
    /// Mode object ID of the target CRTC.
    pub crtc_id: u32,
    /// Sequence-selection flags such as `DRM_CRTC_SEQUENCE_RELATIVE`.
    pub flags: u32,
    /// Input target sequence on entry; actual queued sequence on output.
    pub sequence: u64,
    /// Opaque value returned in the completion event's `user_data` field.
    pub user_data: u64,
}

#[repr(C)]
/// Arguments for `DRM_IOCTL_SET_CLIENT_NAME`, labeling the calling DRM file.
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrmSetClientName {
    /// Length of the client name in bytes.
    pub name_len: u64,
    /// User pointer to the UTF-8 client name bytes.
    pub name: u64,
}

#[repr(C)]
/// Common header for events read from a DRM file descriptor.
pub struct DrmEvent {
    /// Event type; values below `0x8000_0000` are generic DRM events.
    /// Higher values are driver-specific.
    pub r#type: u32,
    /// Total event length in bytes, including this header.
    pub length: u32,
}

#[repr(C)]
/// Vblank or page-flip completion event read from a DRM file descriptor.
pub struct DrmEventVblank {
    /// Common event header identifying the event type and total byte length.
    pub base: DrmEvent,
    /// Opaque user data supplied with the originating vblank or page-flip request.
    pub user_data: u64,
    /// Whole seconds component of the vblank timestamp.
    pub tv_sec: u32,
    /// Microseconds component of the vblank timestamp.
    pub tv_usec: u32,
    /// Vblank sequence number for the reported refresh.
    pub sequence: u32,
    /// Mode object ID of the CRTC, or zero on kernels that do not report it.
    pub crtc_id: u32,
}

#[repr(C)]
/// CRTC sequence completion event delivered to a DRM file descriptor.
pub struct DrmEventCrtcSequence {
    /// Common event header identifying the event type and total byte length.
    pub base: DrmEvent,
    /// Opaque user data supplied with `DrmCrtcQueueSequence`.
    pub user_data: u64,
    /// Timestamp in nanoseconds when the first pixel left the display engine.
    pub time_ns: i64,
    /// Actual display sequence number at which the event fired.
    pub sequence: u64,
}

/// Memory type selector stored in `DrmMap::type`.
pub type DrmMapType = u32;
/// Write-combining framebuffer memory with no caching and no core dump.
pub const _DRM_FRAME_BUFFER: DrmMapType = 0;
/// Uncached memory-mapped registers with no core dump.
pub const _DRM_REGISTERS: DrmMapType = 1;
/// Shared cached system memory.
pub const _DRM_SHM: DrmMapType = 2;
/// Memory allocated in the AGP/GART aperture.
pub const _DRM_AGP: DrmMapType = 3;
/// Scatter-gather memory for PCI DMA.
pub const _DRM_SCATTER_GATHER: DrmMapType = 4;
/// Coherent memory for PCI DMA.
pub const _DRM_CONSISTENT: DrmMapType = 5;

/// Mapping behavior bitmask stored in `DrmMap::flags`.
pub type DrmMapFlags = u32;
/// Mapping is restricted from being mapped into user virtual address space.
pub const _DRM_RESTRICTED: DrmMapFlags = 1;
/// Mapping is accessible read-only.
pub const _DRM_READ_ONLY: DrmMapFlags = 2;
/// Shared cached mapping is locked in memory.
pub const _DRM_LOCKED: DrmMapFlags = 4;
/// Kernel code requires access to the mapping.
pub const _DRM_KERNEL: DrmMapFlags = 8;
/// Use write-combining for the mapping when the architecture supports it.
pub const _DRM_WRITE_COMBINING: DrmMapFlags = 16;
/// Shared mapping contains the legacy hardware lock page.
pub const _DRM_CONTAINS_LOCK: DrmMapFlags = 32;
/// Mapping is removable while it may still be referenced.
pub const _DRM_REMOVABLE: DrmMapFlags = 64;
/// Mapping is managed directly by the DRM driver.
pub const _DRM_DRIVER: DrmMapFlags = 128;

/// Statistic category stored in `DrmStatsData::type`.
pub type DrmStatType = u32;
/// Legacy hardware-lock statistic.
pub const _DRM_STAT_LOCK: DrmStatType = 0;
/// Number of client opens.
pub const _DRM_STAT_OPENS: DrmStatType = 1;
/// Number of client closes.
pub const _DRM_STAT_CLOSES: DrmStatType = 2;
/// Number of ioctls issued.
pub const _DRM_STAT_IOCTLS: DrmStatType = 3;
/// Number of successful legacy hardware-lock acquisitions.
pub const _DRM_STAT_LOCKS: DrmStatType = 4;
/// Number of legacy hardware-lock releases.
pub const _DRM_STAT_UNLOCKS: DrmStatType = 5;
/// Generic numeric statistic value.
pub const _DRM_STAT_VALUE: DrmStatType = 6;
/// Generic byte counter, historically reported in 1024-byte units.
pub const _DRM_STAT_BYTE: DrmStatType = 7;
/// Generic non-byte counter, historically reported in units of 1000.
pub const _DRM_STAT_COUNT: DrmStatType = 8;
/// Interrupt count.
pub const _DRM_STAT_IRQ: DrmStatType = 9;
/// Primary DMA transfer bytes.
pub const _DRM_STAT_PRIMARY: DrmStatType = 10;
/// Secondary DMA transfer bytes.
pub const _DRM_STAT_SECONDARY: DrmStatType = 11;
/// Generic DMA transfer count or activity statistic.
pub const _DRM_STAT_DMA: DrmStatType = 12;
/// Special DMA transfer bytes, such as priority or polled transfers.
pub const _DRM_STAT_SPECIAL: DrmStatType = 13;
/// Number of missed DMA opportunities.
pub const _DRM_STAT_MISSED: DrmStatType = 14;

/// Hardware-locking behavior bitmask stored in `DrmLock::flags`.
pub type DrmLockFlags = u32;
/// Wait until the hardware is ready to accept DMA.
pub const _DRM_LOCK_READY: DrmLockFlags = 1;
/// Wait until the hardware is quiescent.
pub const _DRM_LOCK_QUIESCENT: DrmLockFlags = 2;
/// Flush the caller's DMA queue before acquiring the lock.
pub const _DRM_LOCK_FLUSH: DrmLockFlags = 4;
/// Flush all DMA queues before acquiring the lock.
pub const _DRM_LOCK_FLUSH_ALL: DrmLockFlags = 8;
/// Request halting all current and future DMA queues.
pub const _DRM_HALT_ALL_QUEUES: DrmLockFlags = 16;
/// Request halting all currently active DMA queues.
pub const _DRM_HALT_CUR_QUEUES: DrmLockFlags = 32;

/// DMA dispatch and buffer-request bitmask stored in `DrmDma::flags`.
pub type DrmDmaFlags = u32;
/// Block until the requested buffers have been dispatched to the hardware queue.
pub const _DRM_DMA_BLOCK: DrmDmaFlags = 1;
/// Dispatch buffers while the caller already holds the hardware lock.
pub const _DRM_DMA_WHILE_LOCKED: DrmDmaFlags = 2;
/// Request high-priority DMA dispatch.
pub const _DRM_DMA_PRIORITY: DrmDmaFlags = 4;
/// Wait for free buffers instead of failing immediately.
pub const _DRM_DMA_WAIT: DrmDmaFlags = 16;
/// Accept buffers smaller than the requested size.
pub const _DRM_DMA_SMALLER_OK: DrmDmaFlags = 32;
/// Accept buffers larger than the requested size.
pub const _DRM_DMA_LARGER_OK: DrmDmaFlags = 64;

/// Context behavior bitmask stored in `DrmCtx::flags`.
pub type DrmCtxFlags = u32;
/// Request that the context state be preserved across scheduling.
pub const _DRM_CONTEXT_PRESERVED: DrmCtxFlags = 1;
/// Restrict the context to 2D operations.
pub const _DRM_CONTEXT_2DONLY: DrmCtxFlags = 2;

/// Vblank wait mode and flag bitmask stored in `DrmWaitVblankRequest::type`.
pub type DrmVblankSeqType = u32;
/// Wait for an absolute vblank sequence number.
pub const _DRM_VBLANK_ABSOLUTE: DrmVblankSeqType = 0;
/// Wait for a specified number of vblanks relative to the current sequence.
pub const _DRM_VBLANK_RELATIVE: DrmVblankSeqType = 1;
/// Mask selecting the high CRTC index bits in bits 1 through 6 of a vblank request.
pub const _DRM_VBLANK_HIGH_CRTC_MASK: DrmVblankSeqType = 62;
/// Deliver a vblank event instead of blocking the calling process.
pub const _DRM_VBLANK_EVENT: DrmVblankSeqType = 67108864;
/// Indicate that the vblank request is tied to a scheduled buffer flip.
pub const _DRM_VBLANK_FLIP: DrmVblankSeqType = 134217728;
/// If the target vblank was missed, wait for the next vblank instead.
pub const _DRM_VBLANK_NEXTONMISS: DrmVblankSeqType = 268435456;
/// Target the secondary display controller for legacy hardware.
pub const _DRM_VBLANK_SECONDARY: DrmVblankSeqType = 536870912;
/// Deliver a signal instead of blocking; unsupported by the DRM core.
pub const _DRM_VBLANK_SIGNAL: DrmVblankSeqType = 1073741824;

const _: () = assert!(size_of::<DrmClipRect>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmClipRect, x1) == 0);
const _: () = assert!(core::mem::offset_of!(DrmClipRect, y1) == 2);
const _: () = assert!(core::mem::offset_of!(DrmClipRect, x2) == 4);
const _: () = assert!(core::mem::offset_of!(DrmClipRect, y2) == 6);
const _: () = assert!(size_of::<DrmDrawableInfo>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmDrawableInfo, num_rects) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDrawableInfo, rects) == 8);
const _: () = assert!(size_of::<DrmTexRegion>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmTexRegion, next) == 0);
const _: () = assert!(core::mem::offset_of!(DrmTexRegion, prev) == 1);
const _: () = assert!(core::mem::offset_of!(DrmTexRegion, in_use) == 2);
const _: () = assert!(core::mem::offset_of!(DrmTexRegion, padding) == 3);
const _: () = assert!(core::mem::offset_of!(DrmTexRegion, age) == 4);
const _: () = assert!(size_of::<DrmHwLock>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmHwLock, lock) == 0);
const _: () = assert!(core::mem::offset_of!(DrmHwLock, padding) == 4);
const _: () = assert!(size_of::<[c_char; 60]>() == 60);
const _: () = assert!(size_of::<DrmVersion>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmVersion, version_major) == 0);
const _: () = assert!(core::mem::offset_of!(DrmVersion, version_minor) == 4);
const _: () = assert!(core::mem::offset_of!(DrmVersion, version_patchlevel) == 8);
const _: () = assert!(core::mem::offset_of!(DrmVersion, name_len) == 16);
const _: () = assert!(core::mem::offset_of!(DrmVersion, name) == 24);
const _: () = assert!(core::mem::offset_of!(DrmVersion, date_len) == 32);
const _: () = assert!(core::mem::offset_of!(DrmVersion, date) == 40);
const _: () = assert!(core::mem::offset_of!(DrmVersion, desc_len) == 48);
const _: () = assert!(core::mem::offset_of!(DrmVersion, desc) == 56);
const _: () = assert!(size_of::<DrmUnique>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmUnique, unique_len) == 0);
const _: () = assert!(core::mem::offset_of!(DrmUnique, unique) == 8);
const _: () = assert!(size_of::<DrmList>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmList, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmList, version) == 8);
const _: () = assert!(size_of::<DrmBlock>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmBlock, unused) == 0);
const _: () = assert!(size_of::<DrmControl>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmControl, func) == 0);
const _: () = assert!(core::mem::offset_of!(DrmControl, irq) == 4);
const _: () = assert!(size_of::<DrmCtxPrivMap>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCtxPrivMap, ctx_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCtxPrivMap, handle) == 8);
const _: () = assert!(size_of::<DrmMap>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmMap, offset) == 0);
const _: () = assert!(core::mem::offset_of!(DrmMap, size) == 8);
const _: () = assert!(core::mem::offset_of!(DrmMap, r#type) == 16);
const _: () = assert!(size_of::<DrmMapType>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmMap, flags) == 20);
const _: () = assert!(size_of::<DrmMapFlags>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmMap, handle) == 24);
const _: () = assert!(core::mem::offset_of!(DrmMap, mtrr) == 32);
const _: () = assert!(size_of::<DrmClient>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmClient, idx) == 0);
const _: () = assert!(core::mem::offset_of!(DrmClient, auth) == 4);
const _: () = assert!(core::mem::offset_of!(DrmClient, pid) == 8);
const _: () = assert!(core::mem::offset_of!(DrmClient, uid) == 16);
const _: () = assert!(core::mem::offset_of!(DrmClient, magic) == 24);
const _: () = assert!(core::mem::offset_of!(DrmClient, iocs) == 32);
const _: () = assert!(size_of::<DrmStatsData>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmStatsData, value) == 0);
const _: () = assert!(core::mem::offset_of!(DrmStatsData, r#type) == 8);
const _: () = assert!(size_of::<DrmStatType>() == 4);
const _: () = assert!(size_of::<DrmStats>() == 248);
const _: () = assert!(core::mem::offset_of!(DrmStats, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmStats, data) == 8);
const _: () = assert!(size_of::<DrmLock>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmLock, context) == 0);
const _: () = assert!(core::mem::offset_of!(DrmLock, flags) == 4);
const _: () = assert!(size_of::<DrmLockFlags>() == 4);
const _: () = assert!(size_of::<DrmBufDesc>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, size) == 4);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, low_mark) == 8);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, high_mark) == 12);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, flags) == 16);
const _: () = assert!(core::mem::offset_of!(DrmBufDesc, agp_start) == 24);
const _: () = assert!(size_of::<DrmBufInfo>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmBufInfo, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBufInfo, list) == 8);
const _: () = assert!(size_of::<DrmBufFree>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmBufFree, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBufFree, list) == 8);
const _: () = assert!(size_of::<DrmBufPub>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmBufPub, idx) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBufPub, total) == 4);
const _: () = assert!(core::mem::offset_of!(DrmBufPub, used) == 8);
const _: () = assert!(core::mem::offset_of!(DrmBufPub, address) == 16);
const _: () = assert!(size_of::<DrmBufMap>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmBufMap, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmBufMap, r#virtual) == 8);
const _: () = assert!(core::mem::offset_of!(DrmBufMap, list) == 16);
const _: () = assert!(size_of::<DrmDma>() == 64);
const _: () = assert!(core::mem::offset_of!(DrmDma, context) == 0);
const _: () = assert!(core::mem::offset_of!(DrmDma, send_count) == 4);
const _: () = assert!(core::mem::offset_of!(DrmDma, send_indices) == 8);
const _: () = assert!(core::mem::offset_of!(DrmDma, send_sizes) == 16);
const _: () = assert!(core::mem::offset_of!(DrmDma, flags) == 24);
const _: () = assert!(size_of::<DrmDmaFlags>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDma, request_count) == 28);
const _: () = assert!(core::mem::offset_of!(DrmDma, request_size) == 32);
const _: () = assert!(core::mem::offset_of!(DrmDma, request_indices) == 40);
const _: () = assert!(core::mem::offset_of!(DrmDma, request_sizes) == 48);
const _: () = assert!(core::mem::offset_of!(DrmDma, granted_count) == 56);
const _: () = assert!(size_of::<DrmCtx>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmCtx, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCtx, flags) == 4);
const _: () = assert!(size_of::<DrmCtxFlags>() == 4);
const _: () = assert!(size_of::<DrmCtxRes>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmCtxRes, count) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCtxRes, contexts) == 8);
const _: () = assert!(size_of::<DrmDraw>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmDraw, handle) == 0);
const _: () = assert!(size_of::<DrmUpdateDraw>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmUpdateDraw, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmUpdateDraw, r#type) == 4);
const _: () = assert!(core::mem::offset_of!(DrmUpdateDraw, num) == 8);
const _: () = assert!(core::mem::offset_of!(DrmUpdateDraw, data) == 16);
const _: () = assert!(size_of::<DrmAuth>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmAuth, magic) == 0);
const _: () = assert!(size_of::<DrmIrqBusid>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmIrqBusid, irq) == 0);
const _: () = assert!(core::mem::offset_of!(DrmIrqBusid, busnum) == 4);
const _: () = assert!(core::mem::offset_of!(DrmIrqBusid, devnum) == 8);
const _: () = assert!(core::mem::offset_of!(DrmIrqBusid, funcnum) == 12);
const _: () = assert!(size_of::<DrmWaitVblankRequest>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankRequest, r#type) == 0);
const _: () = assert!(size_of::<DrmVblankSeqType>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankRequest, sequence) == 4);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankRequest, signal) == 8);
const _: () = assert!(size_of::<DrmWaitVblankReply>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankReply, r#type) == 0);
const _: () = assert!(size_of::<DrmVblankSeqType>() == 4);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankReply, sequence) == 4);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankReply, tval_sec) == 8);
const _: () = assert!(core::mem::offset_of!(DrmWaitVblankReply, tval_usec) == 16);
const _: () = assert!(size_of::<DrmWaitVblank>() == 24);
const _: () = assert!(size_of::<DrmModesetCtl>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmModesetCtl, crtc) == 0);
const _: () = assert!(core::mem::offset_of!(DrmModesetCtl, cmd) == 4);
const _: () = assert!(size_of::<DrmAgpMode>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmAgpMode, mode) == 0);
const _: () = assert!(size_of::<DrmAgpBuffer>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmAgpBuffer, size) == 0);
const _: () = assert!(core::mem::offset_of!(DrmAgpBuffer, handle) == 8);
const _: () = assert!(core::mem::offset_of!(DrmAgpBuffer, r#type) == 16);
const _: () = assert!(core::mem::offset_of!(DrmAgpBuffer, physical) == 24);
const _: () = assert!(size_of::<DrmAgpBinding>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmAgpBinding, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmAgpBinding, offset) == 8);
const _: () = assert!(size_of::<DrmAgpInfo>() == 56);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, agp_version_major) == 0);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, agp_version_minor) == 4);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, mode) == 8);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, aperture_base) == 16);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, aperture_size) == 24);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, memory_allowed) == 32);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, memory_used) == 40);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, id_vendor) == 48);
const _: () = assert!(core::mem::offset_of!(DrmAgpInfo, id_device) == 50);
const _: () = assert!(size_of::<DrmScatterGather>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmScatterGather, size) == 0);
const _: () = assert!(core::mem::offset_of!(DrmScatterGather, handle) == 8);
const _: () = assert!(size_of::<DrmSetVersion>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmSetVersion, drm_di_major) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSetVersion, drm_di_minor) == 4);
const _: () = assert!(core::mem::offset_of!(DrmSetVersion, drm_dd_major) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSetVersion, drm_dd_minor) == 12);
const _: () = assert!(size_of::<DrmGemClose>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemClose, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemClose, pad) == 4);
const _: () = assert!(size_of::<DrmGemFlink>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemFlink, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemFlink, name) == 4);
const _: () = assert!(size_of::<DrmGemOpen>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmGemOpen, name) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemOpen, handle) == 4);
const _: () = assert!(core::mem::offset_of!(DrmGemOpen, size) == 8);
const _: () = assert!(size_of::<DrmGemChangeHandle>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmGemChangeHandle, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGemChangeHandle, new_handle) == 4);
const _: () = assert!(size_of::<DrmGetCap>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmGetCap, capability) == 0);
const _: () = assert!(core::mem::offset_of!(DrmGetCap, value) == 8);
const _: () = assert!(size_of::<DrmSetClientCap>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmSetClientCap, capability) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSetClientCap, value) == 8);
const _: () = assert!(size_of::<DrmPrimeHandle>() == 12);
const _: () = assert!(core::mem::offset_of!(DrmPrimeHandle, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmPrimeHandle, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmPrimeHandle, fd) == 8);
const _: () = assert!(size_of::<DrmSyncobjCreate>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjCreate, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjCreate, flags) == 4);
const _: () = assert!(size_of::<DrmSyncobjDestroy>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjDestroy, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjDestroy, pad) == 4);
const _: () = assert!(size_of::<DrmSyncobjHandle>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjHandle, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjHandle, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjHandle, fd) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjHandle, pad) == 12);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjHandle, point) == 16);
const _: () = assert!(size_of::<DrmSyncobjTransfer>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, src_handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, dst_handle) == 4);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, src_point) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, dst_point) == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, flags) == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTransfer, pad) == 28);
const _: () = assert!(size_of::<DrmSyncobjWait>() == 40);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, handles) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, timeout_nsec) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, count_handles) == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, flags) == 20);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, first_signaled) == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, pad) == 28);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjWait, deadline_nsec) == 32);
const _: () = assert!(size_of::<DrmSyncobjTimelineWait>() == 48);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, handles) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, points) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, timeout_nsec) == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, count_handles) == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, flags) == 28);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, first_signaled) == 32);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, pad) == 36);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineWait, deadline_nsec) == 40);
const _: () = assert!(size_of::<DrmSyncobjEventfd>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjEventfd, handle) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjEventfd, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjEventfd, point) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjEventfd, fd) == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjEventfd, pad) == 20);
const _: () = assert!(size_of::<DrmSyncobjArray>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjArray, handles) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjArray, count_handles) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjArray, pad) == 12);
const _: () = assert!(size_of::<DrmSyncobjTimelineArray>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineArray, handles) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineArray, points) == 8);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineArray, count_handles) == 16);
const _: () = assert!(core::mem::offset_of!(DrmSyncobjTimelineArray, flags) == 20);
const _: () = assert!(size_of::<DrmCrtcGetSequence>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcGetSequence, crtc_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcGetSequence, active) == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcGetSequence, sequence) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcGetSequence, sequence_ns) == 16);
const _: () = assert!(size_of::<DrmCrtcQueueSequence>() == 24);
const _: () = assert!(core::mem::offset_of!(DrmCrtcQueueSequence, crtc_id) == 0);
const _: () = assert!(core::mem::offset_of!(DrmCrtcQueueSequence, flags) == 4);
const _: () = assert!(core::mem::offset_of!(DrmCrtcQueueSequence, sequence) == 8);
const _: () = assert!(core::mem::offset_of!(DrmCrtcQueueSequence, user_data) == 16);
const _: () = assert!(size_of::<DrmSetClientName>() == 16);
const _: () = assert!(core::mem::offset_of!(DrmSetClientName, name_len) == 0);
const _: () = assert!(core::mem::offset_of!(DrmSetClientName, name) == 8);
const _: () = assert!(size_of::<DrmEvent>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmEvent, r#type) == 0);
const _: () = assert!(core::mem::offset_of!(DrmEvent, length) == 4);
const _: () = assert!(size_of::<DrmEventVblank>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, base) == 0);
const _: () = assert!(size_of::<DrmEvent>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, user_data) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, tv_sec) == 16);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, tv_usec) == 20);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, sequence) == 24);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, crtc_id) == 28);
const _: () = assert!(size_of::<DrmEventCrtcSequence>() == 32);
const _: () = assert!(core::mem::offset_of!(DrmEventCrtcSequence, base) == 0);
const _: () = assert!(size_of::<DrmEvent>() == 8);
const _: () = assert!(core::mem::offset_of!(DrmEventCrtcSequence, user_data) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEventCrtcSequence, time_ns) == 16);
const _: () = assert!(core::mem::offset_of!(DrmEventCrtcSequence, sequence) == 24);
