//! DV timings 结构。

use bitflags::bitflags;

use crate::interface::Fract;

/// 逐行/隔行 — `V4L2_DV_*`。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DvInterlaced(
    /// Raw `V4L2_DV_*` scan-mode value.
    pub u32,
);

impl DvInterlaced {
    /// Progressive-scan video timing.
    pub const PROGRESSIVE: Self = Self(0);
    /// Interlaced video timing with two fields per frame.
    pub const INTERLACED: Self = Self(1);
}

bitflags! {
    /// 同步极性标志 — `V4L2_DV_*_POS_POL`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DvPolarity: u32 {
        /// Vertical synchronization signal uses positive polarity.
        const VSYNC_POS_POL = 0x0000_0001;
        /// Horizontal synchronization signal uses positive polarity.
        const HSYNC_POS_POL = 0x0000_0002;
    }
}

bitflags! {
    /// 时序标准标志 — `V4L2_DV_BT_STD_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DvStandards: u32 {
        /// CEA-861 digital television timings.
        const CEA861 = 1 << 0;
        /// VESA Discrete Monitor Timings (DMT).
        const DMT    = 1 << 1;
        /// VESA Coordinated Video Timings (CVT).
        const CVT    = 1 << 2;
        /// VESA Generalized Timing Formula (GTF).
        const GTF    = 1 << 3;
        /// Serial digital interface (SDI) timings.
        const SDI    = 1 << 4;
    }
}

/// BT 时序数据。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct BtTimings {
    /// Active image width, in pixels.
    pub width: u32, // 有效视频宽度（像素）
    /// Active image height, in lines.
    pub height: u32, // 有效视频高度（行）
    /// Progressive or interlaced scan mode.
    pub interlaced: DvInterlaced, // 逐行或隔行
    /// Horizontal and vertical synchronization polarities.
    pub polarities: DvPolarity, // 同步极性
    /// Pixel clock frequency, in hertz.
    pub pixelclock: u64, // 像素时钟（Hz）
    /// Horizontal front porch, in pixels.
    pub hfrontporch: u32, // 水平前肩
    /// Horizontal synchronization pulse width, in pixels.
    pub hsync: u32, // 水平同步
    /// Horizontal back porch, in pixels.
    pub hbackporch: u32, // 水平后肩
    /// Vertical front porch, in lines.
    pub vfrontporch: u32, // 垂直前肩
    /// Vertical synchronization pulse width, in lines.
    pub vsync: u32, // 垂直同步
    /// Vertical back porch, in lines.
    pub vbackporch: u32, // 垂直后肩
    /// Vertical front porch for the second field, in lines.
    pub il_vfrontporch: u32, // 隔行场垂直前肩
    /// Vertical synchronization width for the second field, in lines.
    pub il_vsync: u32, // 隔行场垂直同步
    /// Vertical back porch for the second field, in lines.
    pub il_vbackporch: u32, // 隔行场垂直后肩
    /// Timing standards that this timing conforms to.
    pub standards: DvStandards, // 支持的时序标准
    /// Timing flags; this binding stores them in the `DvPolarity` bit type.
    pub flags: DvPolarity, // 时序标志
    /// Picture aspect ratio as a rational number.
    pub picture_aspect: Fract, // 画面宽高比
    /// CEA-861 Video Identification Code, when defined by the standard.
    pub cea861_vic: u8, // CEA-861 VIC
    /// HDMI Video Identification Code, when defined by the standard.
    pub hdmi_vic: u8, // HDMI VIC
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u8; 46],
}

/// DV 时序载荷联合。
#[repr(C)]
#[derive(Clone, Copy)]
pub union DvTimingsPayload {
    /// BT.656/BT.1120 timing parameters.
    pub bt: BtTimings,
    /// Raw payload storage preserving the ABI-sized union.
    pub reserved: [u32; 32],
}

impl core::fmt::Debug for DvTimingsPayload {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("DvTimingsPayload")
            .field(&unsafe { self.reserved })
            .finish()
    }
}

/// DV 时序。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct DvTimings {
    /// Timing type, currently `DV_BT_656_1120`.
    pub ty: u32, // [in] 时序类型（V4L2_DV_BT_656_1120 = 0）
    /// Type-specific timing data.
    pub payload: DvTimingsPayload,
}

/// DV 时序类型常量。
pub const DV_BT_656_1120: u32 = 0;

/// DV 时序枚举。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EnumDvTimings {
    /// Zero-based index of the timing to enumerate.
    pub index: u32, // [in] 枚举索引
    /// Subdevice pad number for subdevice nodes; zero for video nodes.
    pub pad: u32, // [in] pad 编号（subdev 节点专用）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
    /// Timing returned for `index`.
    pub timings: DvTimings, // [out] 对应索引的时序
}

/// BT 时序能力。
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct BtTimingsCap {
    /// Minimum supported active width, in pixels.
    pub min_width: u32, // 最小宽度
    /// Maximum supported active width, in pixels.
    pub max_width: u32, // 最大宽度
    /// Minimum supported active height, in lines.
    pub min_height: u32, // 最小高度
    /// Maximum supported active height, in lines.
    pub max_height: u32, // 最大高度
    /// Minimum supported pixel clock, in hertz.
    pub min_pixelclock: u64, // 最小像素时钟
    /// Maximum supported pixel clock, in hertz.
    pub max_pixelclock: u64, // 最大像素时钟
    /// Timing standards supported by the device.
    pub standards: DvStandards, // 支持的时序标准
    /// Additional timing capabilities supported by the device.
    pub capabilities: DvBtCap, // 支持的能力
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 16],
}

bitflags! {
    /// DV 时序能力标志 — `V4L2_DV_BT_CAP_*`。
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DvBtCap: u32 {
        /// Device supports interlaced timings.
        const INTERLACED       = 1 << 0;
        /// Device supports progressive timings.
        const PROGRESSIVE      = 1 << 1;
        /// Device supports reduced-blanking CVT or GTF timings.
        const REDUCED_BLANKING = 1 << 2;
        /// Device supports custom timing parameters.
        const CUSTOM           = 1 << 3;
    }
}

/// DV 时序能力载荷联合。
#[repr(C)]
#[derive(Clone, Copy)]
pub union DvTimingsCapPayload {
    /// BT.656/BT.1120 timing capability data.
    pub bt: BtTimingsCap,
    /// Raw payload storage preserving the ABI-sized union.
    pub raw_data: [u32; 32],
}

impl core::fmt::Debug for DvTimingsCapPayload {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("DvTimingsCapPayload")
            .field(&unsafe { self.raw_data })
            .finish()
    }
}

/// DV 时序能力。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DvTimingsCap {
    /// Timing type whose capabilities are described.
    pub ty: u32, // [in] 时序类型
    /// Subdevice pad number for subdevice nodes; zero for video nodes.
    pub pad: u32, // [in] pad 编号（subdev 节点专用）
    /// Reserved for future ABI extensions; callers should zero this field.
    pub reserved: [u32; 2],
    /// Type-specific timing capability data.
    pub payload: DvTimingsCapPayload, // [out] 时序能力载荷
}
