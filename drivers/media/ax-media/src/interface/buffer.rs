use bitflags::bitflags;

use crate::interface::{BufType, Field, Timecode, Timeval, format::Format};

bitflags! {
    /// Memory-transfer and buffer-management capabilities reported by a queue.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BufCapabilities: u32 {
        /// The queue supports memory-mapped (`MMAP`) buffers.
        const SUPPORTS_MMAP = 1 << 0;
        /// The queue supports userspace-pointer (`USERPTR`) buffers.
        const SUPPORTS_USERPTR = 1 << 1;
        /// The queue supports DMA-BUF (`DMABUF`) buffers.
        const SUPPORTS_DMABUF = 1 << 2;
        /// The queue supports buffers attached to media requests.
        const SUPPORTS_REQUESTS = 1 << 3;
        /// The queue can orphan buffers that remain queued after a request ends.
        const SUPPORTS_ORPHANED_BUFS = 1 << 4;
        /// Memory-to-memory devices may hold a capture buffer across requests.
        const SUPPORTS_M2M_HOLD_CAPTURE_BUF = 1 << 5;
        /// The queue honors cache-synchronization hint flags on `MMAP` buffers.
        const SUPPORTS_MMAP_CACHE_HINTS = 1 << 6;
        /// The queue honors `max_num_buffers` when creating buffers.
        const SUPPORTS_MAX_NUM_BUFFERS = 1 << 7;
        /// The queue supports removing individual buffers via `VIDIOC_REMOVE_BUFS`.
        const SUPPORTS_REMOVE_BUFS = 1 << 8;
    }
}

/// 缓冲区的内存映射类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Memory(
    /// Raw `V4L2_MEMORY_*` memory-model value.
    pub u32,
);

impl Memory {
    /// Buffers are allocated by the driver and mapped with `mmap`.
    pub const MMAP: Self = Self(1);
    /// Buffers are supplied as userspace virtual addresses.
    pub const USERPTR: Self = Self(2);
    /// Buffers are physically contiguous memory used for overlay rendering.
    pub const OVERLAY: Self = Self(3);
    /// Buffers are referenced by DMA-BUF file descriptors.
    pub const DMABUF: Self = Self(4);
}

// ========================================================================
// v4l2_requestbuffers（请求缓冲区）
// ========================================================================

/// Request to allocate or release a queue's buffer set (`v4l2_requestbuffers`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Requestbuffers {
    /// Requested buffer count on input; allocated count on output; zero releases.
    pub count: u32, // [inout] 输入：请求的数量，输出：实际数量
    /// Stream or buffer type whose queue is being configured.
    pub ty: BufType, // [in] 缓冲区类型
    /// Memory model used for the requested buffers.
    pub memory: Memory, // [in] 内存映射类型
    /// Queue capabilities returned by the driver.
    pub capabilities: BufCapabilities, // [out] 缓冲区能力
    /// Memory-allocation flags, such as cache-coherency hints.
    pub flags: u8, // [in] 请求标志
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u8; 3],
}

// ========================================================================
// v4l2_exportbuffer（导出缓冲区）
// ========================================================================

/// Request to export a queued buffer as a DMA-BUF file descriptor.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Exportbuffer {
    /// Stream or buffer type containing the buffer to export.
    pub ty: BufType, // [in] 缓冲区类型
    /// Zero-based index of the buffer within its queue.
    pub index: u32, // [in] 缓冲区索引
    /// Plane to export for multi-planar buffers.
    pub plane: u32, // [in] plane 索引
    /// Open or export flags applied to the returned DMA-BUF descriptor.
    pub flags: u32, // [in] 导出标志
    /// Newly created DMA-BUF file descriptor on success.
    pub fd: i32, // [out] 文件描述符
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 11],
}

// ========================================================================
// v4l2_create_buffers（创建缓冲区）
// ========================================================================

/// Request to create additional buffers using an explicit format.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CreateBuffers {
    /// Index assigned to the first newly created buffer.
    pub index: u32, // [out] 第一个创建的缓冲区索引
    /// Number of buffers to create on input; created count on output.
    pub count: u32, // [inout] 输入：请求的数量，输出：实际数量
    /// Memory model used for the new buffers.
    pub memory: Memory, // [in] 内存映射类型
    /// Format used to size the newly allocated buffers.
    pub format: Format, // [in] 缓冲区格式
    /// Queue capabilities returned by the driver.
    pub capabilities: BufCapabilities, // [out] 缓冲区能力
    /// Memory-allocation flags, such as cache-coherency hints.
    pub flags: u32, // [in] 请求标志
    /// Upper bound on the total number of buffers the driver may allocate.
    pub max_num_buffers: u32, // [in] 最大缓冲区数量
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 5],
}

// ========================================================================
// v4l2_remove_buffers（移除缓冲区）
// ========================================================================

/// Request to remove a contiguous range of buffers from a queue.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RemoveBuffers {
    /// Index of the first buffer to remove.
    pub index: u32, // [in] 要移除的第一个缓冲区索引
    /// Number of buffers to remove starting at `index`.
    pub count: u32, // [in] 要移除的缓冲区数量
    /// Stream or buffer type from which buffers are removed.
    pub ty: BufType, // [in] 缓冲区类型
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 13],
}

// ========================================================================
// v4l2_buffer — 核心缓冲区描述符
// ========================================================================

/// Memory location stored in `v4l2_buffer.m` or a multi-planar buffer entry.
#[repr(C)]
#[derive(Clone, Copy)]
pub union BufferM {
    /// Byte offset into a memory-mapped (`MMAP`) buffer.
    pub offset: u32,
    /// Userspace address of a `USERPTR` buffer.
    pub userptr: usize,
    /// DMA-BUF file descriptor for a `DMABUF` buffer.
    pub fd: i32,
}

bitflags! {
    /// Status and timestamp flags attached to a queued video buffer.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BufFlags: u32 {
        /// The buffer is currently mapped into userspace.
        const MAPPED = 1 << 0;
        /// The buffer has been queued to the driver.
        const QUEUED = 1 << 1;
        /// The driver has finished processing the buffer for dequeue.
        const DONE = 1 << 2;
        /// The buffer contains a key frame.
        const KEYFRAME = 1 << 3;
        /// The buffer contains a predicted (P) frame.
        const PFRAME = 1 << 4;
        /// The buffer contains a bidirectional (B) frame.
        const BFRAME = 1 << 5;
        /// The driver encountered an error while processing the buffer.
        const ERROR = 1 << 6;
        /// The buffer belongs to a media request.
        const IN_REQUEST = 1 << 7;
        /// The `timecode` field contains a valid timecode.
        const TIMECODE = 1 << 8;
        /// A memory-to-memory request keeps holding its capture buffer.
        const M2M_HOLD_CAPTURE_BUF = 1 << 9;
        /// The buffer has been prepared with `VIDIOC_PREPARE_BUF`.
        const PREPARED = 1 << 10;
        /// CPU cache invalidation is not required before reading captured data.
        const NO_CACHE_INVALIDATE = 1 << 11;
        /// CPU cache cleaning is not required before presenting output data.
        const NO_CACHE_CLEAN = 1 << 12;
        /// The buffer timestamp uses `CLOCK_MONOTONIC`.
        const TIMESTAMP_MONOTONIC = 1 << 13;
        /// The buffer is the last one in its sequence.
        const LAST = 1 << 16;
        /// The `request_fd` field contains a valid request descriptor.
        const REQUEST_FD = 1 << 17;
    }
}

/// Core V4L2 buffer descriptor (`v4l2_buffer`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Buffer {
    /// Buffer index selected on queue; returned index on `VIDIOC_DQBUF`.
    pub index: u32, // [inout] 缓冲区索引，仅 VIDIOC_DQBUF 时为输出
    /// Stream or buffer type addressed by this descriptor.
    pub ty: BufType, // [in] 缓冲区类型
    /// Number of bytes of valid payload in the first plane.
    pub bytesused: u32, // [out] 缓冲区中数据占用的字节数
    /// Status and timestamp flags reported by the driver.
    pub flags: BufFlags, // [out] 缓冲区标志
    /// Field/interlace layout of the image in the buffer.
    pub field: Field, // [out] 缓冲区中图像的场顺序
    /// Capture or reference timestamp associated with the buffer.
    pub timestamp: Timeval, // [out] 缓冲区时间戳
    /// Frame timecode when `BufFlags::TIMECODE` is set.
    pub timecode: Timecode, // [out] 缓冲区时间码
    /// Monotonically increasing sequence number assigned by the driver.
    pub sequence: u32, // [out] 缓冲区序列号
    /// Memory model used to back this buffer.
    pub memory: Memory, // [in] 内存映射类型
    /// Memory location selected by `memory`.
    pub m: BufferM, // [inout] 内存位置（offset / userptr / fd）
    /// Allocated buffer size, in bytes.
    pub length: u32, // [out] 缓冲区长度（字节）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved2: u32,
    /// Media-request file descriptor when `BufFlags::REQUEST_FD` is set.
    pub request_fd: i32, // [in] 请求文件描述符
}

// ========================================================================
// 缓冲区标志（v4l2_buffer.flags）
// ========================================================================

/// 多平面（multi-planar）缓冲区的 plane 信息。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Plane {
    /// Number of bytes of valid payload in this plane.
    pub bytesused: u32, // [out] plane 中数据占用的字节数
    /// Allocated length of this plane, in bytes.
    pub length: u32, // [in] plane 长度（字节）
    /// Memory location selected by the buffer's `memory` model.
    pub m: PlaneM, // [in] 内存位置（mem_offset / userptr / fd）
    /// Byte offset from the plane base to the first valid data byte.
    pub data_offset: u32, // [in] 到实际数据的字节偏移
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 11],
}

/// Memory location of one plane in a multi-planar buffer.
#[repr(C)]
#[derive(Clone, Copy)]
pub union PlaneM {
    /// Byte offset into a memory-mapped plane.
    pub mem_offset: u32,
    /// Userspace virtual address of a `USERPTR` plane.
    pub userptr: usize,
    /// DMA-BUF file descriptor for a `DMABUF` plane.
    pub fd: i32,
}
