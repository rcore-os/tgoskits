/// 色彩空间（Colorspace）。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Colorspace(
    /// Raw `V4L2_COLORSPACE_*` color-space value.
    pub u32,
);

impl Colorspace {
    /// Driver selects an appropriate color space for the current format.
    pub const DEFAULT: Self = Self(0); // 默认色彩空间（由驱动自行决定）。
    /// SMPTE 170M color space used for NTSC/PAL standard-definition video.
    pub const SMPTE170M: Self = Self(1); // SMPTE 170M：广播电视 NTSC/PAL 标清（SDTV）。
    /// SMPTE 240M color space for obsolete high-definition video.
    pub const SMPTE240M: Self = Self(2); // SMPTE 240M：已废弃的高清（HDTV）。
    /// ITU-R BT.709 color space used for high-definition video.
    pub const REC709: Self = Self(3); // Rec.709：高清（HDTV）。
    /// System 470M (NTSC 1953) color space.
    pub const SYSTEM470_M: Self = Self(5); // NTSC 1953 色彩空间。
    /// System 470BG (EBU Tech 3213 PAL/SECAM) color space.
    pub const SYSTEM470_BG: Self = Self(6); // EBU Tech 3213 PAL/SECAM。
    /// Color space used for Motion-JPEG streams.
    pub const JPEG: Self = Self(7); // 动态 JPEG（Motion-JPEG）。
    /// Standard RGB (sRGB) color space.
    pub const SRGB: Self = Self(8); // sRGB。
    /// opRGB (Adobe RGB compatible) color space.
    pub const OPRGB: Self = Self(9); // opRGB。
    /// ITU-R BT.2020 wide-gamut color space for UHDTV.
    pub const BT2020: Self = Self(10); // BT.2020，超高清（UHDTV）。
    /// Unprocessed raw image data with no color-space conversion.
    pub const RAW: Self = Self(11); // 未经处理的原始图像。
    /// DCI-P3 color space used by cinema projectors.
    pub const DCI_P3: Self = Self(12); // DCI-P3，影院投影机。
}

/// 传输函数。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct XferFunc(
    /// Raw `V4L2_XFER_FUNC_*` transfer-function value.
    pub u32,
);

impl XferFunc {
    /// Driver selects the transfer function that matches the color space.
    pub const DEFAULT: Self = Self(0);
    /// ITU-R BT.709 electro-optical transfer function.
    pub const REC709: Self = Self(1);
    /// sRGB electro-optical transfer function.
    pub const SRGB: Self = Self(2);
    /// opRGB electro-optical transfer function.
    pub const OPRGB: Self = Self(3);
    /// SMPTE 240M transfer function.
    pub const SMPTE240M: Self = Self(4);
    /// 不使用任何传输函数（xfer func）。
    pub const NONE: Self = Self(5);
    /// DCI-P3 transfer function used for digital cinema.
    pub const DCI_P3: Self = Self(6);
    /// SMPTE ST 2084 (PQ) transfer function used by HDR content.
    pub const SMPTE2084: Self = Self(7);
}

/// Y'CbCr 编码。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum YcbcrEncoding {
    /// Driver selects the Y'CbCr encoding appropriate for the color space.
    Default        = 0,
    /// ITU-R BT.601 encoding for standard-definition video.
    Rec601         = 1, // ITU-R 601 —— 标清（SDTV）。
    /// ITU-R BT.709 encoding for high-definition video.
    Rec709         = 2, // Rec. 709 —— 高清（HDTV）。
    /// BT.601-wide encoding for extended-gamut standard-definition video.
    Xv601          = 3, // ITU-R 601/EN 61966-2-4 扩展色域 —— 标清（SDTV）。
    /// BT.709-wide encoding for extended-gamut high-definition video.
    Xv709          = 4, // Rec. 709/EN 61966-2-4 扩展色域 —— 高清（HDTV）。
    /// BT.2020 non-constant-luminance Y'CbCr encoding.
    Bt2020         = 6, // BT.2020 非常亮度（Non-constant Luminance）Y'CbCr。
    /// BT.2020 constant-luminance Y'CbCr encoding.
    Bt2020ConstLum = 7, // BT.2020 恒定亮度（Constant Luminance）Y'CbcCrc。
}

/// HSV 编码。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HsvEncoding {
    /// Hue is represented in the range `0..180`.
    Hue180 = 128, // 色相映射到 0 - 179
    /// Hue is represented in the range `0..256`.
    Hue256 = 129, // 色相映射到 0-255。
}

/// 量化范围。
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Quantization(
    /// Raw `V4L2_QUANTIZATION_*` quantization-range value.
    pub u32,
);

impl Quantization {
    /// Driver selects the quantization range appropriate for the format.
    pub const DEFAULT: Self = Self(0);
    /// Full-range quantization, with values using the complete sample range.
    pub const FULL_RANGE: Self = Self(1);
    /// Limited-range quantization used by broadcast video standards.
    pub const LIM_RANGE: Self = Self(2);
}
