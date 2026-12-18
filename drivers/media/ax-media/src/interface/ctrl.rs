//! 控制（Control）结构与常量。
//!
//! Control、ExtControl、ExtControls、
//! QueryCtrl、QueryExtCtrl、Querymenu 以及 Control 标志。

use bitflags::bitflags;

/// 简单控制（id + value）。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Control {
    /// Control identifier, usually a `V4L2_CID_*` value.
    pub id: u32, // [in] 控制 ID
    /// Signed control value returned by `G_CTRL` or supplied to `S_CTRL`.
    pub value: i32, // [inout] 控制值（G_CTRL：输出，S_CTRL：输入）
}

/// 扩展控制。
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct ExtControl {
    /// Control identifier, usually a `V4L2_CID_*` value.
    pub id: u32, // [in] 控制 ID
    /// Payload size in bytes for string or compound control values.
    pub size: u32, // [inout] 值的大小（字符串 / 复合类型）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved2: [u32; 1],
    /// value/value64/string/ptr 等的联合体。
    pub value: ExtControlValue, // [inout] 控制值
}

/// 扩展控制值联合体。
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub union ExtControlValue {
    /// Signed 32-bit value for scalar controls.
    pub value: i32,
    /// Signed 64-bit value for integer64 controls.
    pub value64: i64,
    /// Userspace pointer to a NUL-terminated string value.
    pub string: usize,
    /// Userspace pointer to a compound control payload.
    pub ptr: usize,
}

impl core::fmt::Debug for ExtControlValue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let v = unsafe { core::ptr::addr_of!(self.value).read_unaligned() };
        f.debug_struct("ExtControlValue")
            .field("value", &v)
            .finish()
    }
}

/// 扩展控制容器。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ExtControls {
    /// ctrl_class（用户态）与 which 的联合
    pub which: u32, // [in] 哪一组控制
    /// Number of controls in `controls` on input; processed count on output.
    pub count: u32, // [inout] 控制数量（输出：实际数量 / 错误索引基准）
    /// Index of the first control that failed, or `count` if validation failed
    /// before processing started.
    pub error_idx: u32, // [out] 第一个失败控制的索引
    /// Media-request file descriptor, or `-1` when not part of a request.
    pub request_fd: i32, // [in] 请求文件描述符
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 1],
    /// Userspace pointer to an array of [`ExtControl`] values.
    pub controls: usize, // [in] 指向控制数组的用户态指针
}

// 控制 ID 辅助常量
/// Mask selecting the control identifier bits from a `v4l2_queryctrl.id`.
pub const CTRL_ID_MASK: u32 = 0x0FFF_FFFF;
/// Maximum number of dimensions represented by a compound control.
pub const CTRL_MAX_DIMS: u32 = 4;
/// Selector value requesting a control's current value.
pub const CTRL_WHICH_CUR_VAL: u32 = 0;
/// Selector value requesting a control's default value.
pub const CTRL_WHICH_DEF_VAL: u32 = 0x0F00_0000;
/// Selector value requesting a control's value within a media request.
pub const CTRL_WHICH_REQUEST_VAL: u32 = 0x0F01_0000;
/// Selector value requesting a control's minimum value or element minima.
pub const CTRL_WHICH_MIN_VAL: u32 = 0x0F02_0000;
/// Selector value requesting a control's maximum value or element maxima.
pub const CTRL_WHICH_MAX_VAL: u32 = 0x0F03_0000;

// 控制标志
bitflags! {
    /// Capability and accessibility flags reported for a V4L2 control.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CtrlFlags: u32 {
        /// Control is temporarily disabled and should not be used.
        const DISABLED = 0x0001;
        /// Control is currently owned by another file handle.
        const GRABBED = 0x0002;
        /// Control value cannot be written by userspace.
        const READ_ONLY = 0x0004;
        /// Changing this control may also update other controls or state.
        const UPDATE = 0x0008;
        /// Control is currently inactive for the active device configuration.
        const INACTIVE = 0x0010;
        /// Control is a slider and should be presented as such by clients.
        const SLIDER = 0x0020;
        /// Control value cannot be read by userspace.
        const WRITE_ONLY = 0x0040;
        /// Control value may change spontaneously without a userspace write.
        const VOLATILE = 0x0080;
        /// Control stores its value through a userspace pointer payload.
        const HAS_PAYLOAD = 0x0100;
        /// Writing the control executes its action even when the value is
        /// unchanged.
        const EXECUTE_ON_WRITE = 0x0200;
        /// Writing the control can modify the layout of another control.
        const MODIFY_LAYOUT = 0x0400;
        /// Control stores a dynamically sized array whose element count can
        /// change at runtime.
        const DYNAMIC_ARRAY = 0x0800;
        /// Control supports minimum and maximum queries through
        /// `CTRL_WHICH_MIN_VAL` and `CTRL_WHICH_MAX_VAL`.
        const HAS_WHICH_MIN_MAX = 0x1000;
    }
}

/// 简单查询控制结果。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct QueryCtrl {
    /// Control identifier on input; next matching identifier on output.
    pub id: u32, // [in] 控制 ID
    /// Raw `v4l2_ctrl_type` value describing the control payload.
    pub ty: u32, // [out] 控制类型
    /// Null-terminated UTF-8/ASCII control name.
    pub name: [u8; 32], // [out] 控制名称
    /// Minimum accepted control value.
    pub minimum: i32, // [out] 最小值
    /// Maximum accepted control value.
    pub maximum: i32, // [out] 最大值
    /// Granularity between valid integer control values.
    pub step: i32, // [out] 步长
    /// Default value restored on reset.
    pub default_value: i32, // [out] 默认值
    /// Control capability and accessibility flags.
    pub flags: CtrlFlags, // [out] 控制标志
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
}

/// 扩展查询控制结果。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct QueryExtCtrl {
    /// Control identifier on input; next matching identifier on output.
    pub id: u32, // [in] 控制 ID
    /// Raw `v4l2_ctrl_type` value describing the control payload.
    pub ty: u32, // [out] 控制类型
    /// Null-terminated UTF-8/ASCII control name.
    pub name: [u8; 32], // [out] 控制名称
    /// Minimum accepted control value.
    pub minimum: i64, // [out] 最小值
    /// Maximum accepted control value.
    pub maximum: i64, // [out] 最大值
    /// Granularity between valid integer control values.
    pub step: u64, // [out] 步长
    /// Default value restored on reset.
    pub default_value: i64, // [out] 默认值
    /// Control capability and accessibility flags.
    pub flags: CtrlFlags, // [out] 控制标志
    /// Size of one control element, in bytes.
    pub elem_size: u32, // [out] 元素大小（字节）
    /// Number of elements in the compound control.
    pub elems: u32, // [out] 元素数量
    /// Number of dimensions in the compound control's array shape.
    pub nr_of_dims: u32, // [out] 维度数量
    /// Size of each array dimension, up to `CTRL_MAX_DIMS` entries.
    pub dims: [u32; CTRL_MAX_DIMS as usize], // [out] 各维度大小
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 32],
}

/// 查询菜单项结果。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct Querymenu {
    /// Identifier of the menu control being queried.
    pub id: u32, // [in] 控制 ID
    /// Zero-based index of the menu entry to retrieve.
    pub index: u32, // [in] 菜单项索引
    /// name[32] 与 value（s64）的联合
    pub name: [u8; 32], // [out] 菜单项名称 / 值
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: u32,
}

// 用户类控制上限
/// Maximum number of controls assigned to a single V4L2 control class.
pub const CID_MAX_CTRLS: u32 = 1024;
/// First control identifier reserved for driver-private controls.
pub const CID_PRIVATE_BASE: u32 = 0x0800_0000;
