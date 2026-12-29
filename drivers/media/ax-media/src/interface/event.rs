//! V4L2 事件类型 — v4l2_event、v4l2_event_subscription。
//!
//! 事件允许用户态订阅来自驱动的异步通知
//! （控制变化、格式变化、信号源变化等）。

use bitflags::bitflags;

use crate::interface::Timespec;

/// V4L2 事件订阅请求。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EventSubscription {
    /// Type of event to subscribe to or unsubscribe from.
    pub ty: EventType, // [in] 事件类型
    /// Identifier further qualifying the event, such as a control ID.
    pub id: u32, // [in] 关联 ID（例如 [`EventType::CTRL`] 对应的控制 ID）
    /// Subscription behavior flags.
    pub flags: EventSubFlags, // [in] 事件订阅标志
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 5],
}

/// 由用户态出队（dequeue）的 V4L2 事件。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Event {
    /// Raw `V4L2_EVENT_*` event type value.
    pub ty: u32, // [out] 事件类型
    /// Subdevice pad number associated with the event.
    pub pad: u32,
    /// Opaque 64-byte event payload laid out according to `ty`.
    pub data: [u8; 64], // [out] 事件负载（union v4l2_event.u，偏移 8）
    /// Number of additional events of this type waiting in the queue.
    pub pending: u32, // [out] 该类型的待处理事件数量
    /// Monotonically increasing event sequence number.
    pub sequence: u32, // [out] 单调递增序列号
    /// Time at which the driver generated the event.
    pub timestamp: Timespec, // [out] 事件时间戳
    /// Event-specific identifier, such as a control ID for `CTRL` events.
    pub id: u32, // [out] 事件类型相关 ID（例如控制 ID）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 8],
}

// ── 事件类型 ───────────────────────────────────────────────────────────

/// V4L2 事件类型。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventType(
    /// Raw `V4L2_EVENT_*` event-type value.
    pub u32,
);

impl EventType {
    /// Subscribe to all event types supported by the device.
    pub const ALL: Self = Self(0);
    /// Vertical synchronization event.
    pub const VSYNC: Self = Self(1); // 垂直同步信号事件（Vertical Sync）
    /// End-of-stream event sent after the final frame.
    pub const EOS: Self = Self(2); // 流结束事件（End Of Stream）
    /// Control value, flags, or range change event.
    pub const CTRL: Self = Self(3); // 控件变化事件（Control Change）
    /// Frame sequence synchronization event.
    pub const FRAME_SYNC: Self = Self(4); // 帧同步事件（Frame Sync）
    /// Video source or resolution change event.
    pub const SOURCE_CHANGE: Self = Self(5); // 信号源变化事件（Source Change）
    /// Motion detection event.
    pub const MOTION_DET: Self = Self(6); // 运动检测事件（Motion Detection）
    /// First event-type value reserved for driver-private events.
    pub const PRIVATE_START: Self = Self(0x0800_0000);
}

impl EventType {
    /// 尝试将原始 `u32` 转换为 [`EventType`]。
    pub fn try_from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::ALL,
            1 => Self::VSYNC,
            2 => Self::EOS,
            3 => Self::CTRL,
            4 => Self::FRAME_SYNC,
            5 => Self::SOURCE_CHANGE,
            6 => Self::MOTION_DET,
            0x0800_0000 => Self::PRIVATE_START,
            _ => return None,
        })
    }
}

// ── 事件订阅标志 ─────────────────────────────────────────────

bitflags! {
    /// Modifiers applied when subscribing to V4L2 events.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct EventSubFlags: u32 {
        /// 订阅时立即发送初始事件。
        const SEND_INITIAL = 1 << 0;
    }
}

// ── V4L2_EVENT_CTRL 载荷 ─────────────────────────────────────

/// `v4l2_event_ctrl` 载荷（V4L2_EVENT_CTRL 的 `u` 联合体布局）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EventCtrlPayload {
    /// Bitmask of changed fields, using [`CtrlChange`] bits.
    pub changes: u32,
    /// Raw `v4l2_ctrl_type` value of the changed control.
    pub ty: u32,
    /// Current control value; 32-bit controls use the `s32` union view.
    pub value: u64,
    /// Control flags reported in the event.
    pub flags: u32,
    /// Minimum value for integer controls.
    pub minimum: i32,
    /// Maximum value for integer controls.
    pub maximum: i32,
    /// Step size for integer controls.
    pub step: i32,
    /// Default value for integer controls.
    pub default_value: i32,
}

impl EventCtrlPayload {
    const BYTES: usize = core::mem::size_of::<Self>();

    /// 从事件负载区读回前 `size_of::<EventCtrlPayload>()` 字节。
    pub fn read_from(ev: &Event) -> Self {
        let mut bytes = [0u8; Self::BYTES];
        bytes.copy_from_slice(&ev.data[..Self::BYTES]);
        unsafe { core::mem::transmute(bytes) }
    }

    /// 按位写入目标字节区前 `size_of::<EventCtrlPayload>()` 字节。
    pub fn write_into(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= Self::BYTES);
        let bytes: [u8; Self::BYTES] = unsafe { core::mem::transmute(*self) };
        dst[..Self::BYTES].copy_from_slice(&bytes);
    }
}

bitflags! {
    /// Fields that changed in a `V4L2_EVENT_CTRL` notification.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CtrlChange: u32 {
        /// 值发生变化。
        const VALUE = 1 << 0;
        /// 标志位发生变化。
        const FLAGS = 1 << 1;
    }
}
