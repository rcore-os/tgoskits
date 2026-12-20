//! 用户类控件（`V4L2_CTRL_CLASS_USER = 0x00980000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_USER` —— 旧式 ‘user’ 控件。
pub const CLASS_ID: u32 = CtrlClass::User as u32;

/// `V4L2_CID_USER_CLASS = (V4L2_CTRL_CLASS_USER | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_BASE = (V4L2_CTRL_CLASS_USER | 0x900) = 0x00980900`。
///
/// 别名：`V4L2_CID_USER_BASE`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `V4L2_CID_LASTP1 = (V4L2_CID_BASE + 44)` —— 最后一个用户类 CID + 1。
pub const LASTP1: u32 = CID_BASE + 44;

// ── 菜单枚举 ─────────────────────────────────────────────────

/// `enum v4l2_power_line_frequency` —— `V4L2_CID_POWER_LINE_FREQUENCY` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLineFrequency {
    /// Disables power-line flicker compensation.
    Disabled = 0,
    /// Configures compensation for 50 Hz AC mains.
    Hz50     = 1,
    /// Configures compensation for 60 Hz AC mains.
    Hz60     = 2,
    /// Selects the power-line frequency automatically.
    Auto     = 3,
}

/// `enum v4l2_colorfx` —— `V4L2_CID_COLORFX` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colorfx {
    /// Leaves the image colors unchanged.
    None         = 0,
    /// Converts the image to black and white.
    Bw           = 1,
    /// Applies a sepia color effect.
    Sepia        = 2,
    /// Inverts image colors.
    Negative     = 3,
    /// Applies an emboss effect.
    Emboss       = 4,
    /// Applies a sketch effect.
    Sketch       = 5,
    /// Tints the image sky blue.
    SkyBlue      = 6,
    /// Tints the image grass green.
    GrassGreen   = 7,
    /// Applies a skin-whitening effect.
    SkinWhiten   = 8,
    /// Increases color saturation and contrast.
    Vivid        = 9,
    /// Tints the image aqua.
    Aqua         = 10,
    /// Freezes color-effect processing.
    ArtFreeze    = 11,
    /// Renders high-contrast silhouettes.
    Silhouette   = 12,
    /// Applies a solarization effect.
    Solarization = 13,
    /// Applies an antique sepia-like effect.
    Antique      = 14,
    /// Uses caller-supplied Cb/Cr values for color replacement.
    SetCbCr      = 15,
    /// Uses caller-supplied RGB values for color replacement.
    SetRgb       = 16,
}

// ── 用户类控制 ID ───────────────────────────────────────────────

/// V4L2 用户类控制 ID（`V4L2_CID_BASE` + 偏移）。
///
/// 设计：`V4L2_CID_BRIGHTNESS = (V4L2_CTRL_CLASS_USER | 0x900) + 0`。
///
/// 使用 `as u32` 获取供 `CtrlHandler::find()` 使用的原始 CID。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserClassCtrl {
    /// Image brightness adjustment.
    Brightness           = CID_BASE,
    /// Image contrast adjustment.
    Contrast             = CID_BASE + 1,
    /// Color saturation adjustment.
    Saturation           = CID_BASE + 2,
    /// Hue rotation adjustment.
    Hue                  = CID_BASE + 3,
    /// Audio output volume.
    AudioVolume          = CID_BASE + 5,
    /// Left/right audio balance.
    AudioBalance         = CID_BASE + 6,
    /// Low-frequency audio boost or cut.
    AudioBass            = CID_BASE + 7,
    /// High-frequency audio boost or cut.
    AudioTreble          = CID_BASE + 8,
    /// Audio mute toggle.
    AudioMute            = CID_BASE + 9,
    /// Audio loudness-compensation toggle.
    AudioLoudness        = CID_BASE + 10,
    /// Black-level offset.
    BlackLevel           = CID_BASE + 11,
    /// Enables automatic white balance.
    AutoWhiteBalance     = CID_BASE + 12,
    /// Button that performs a one-shot white-balance measurement.
    DoWhiteBalance       = CID_BASE + 13,
    /// Red-channel white-balance gain.
    RedBalance           = CID_BASE + 14,
    /// Blue-channel white-balance gain.
    BlueBalance          = CID_BASE + 15,
    /// Gamma correction value.
    Gamma                = CID_BASE + 16,
    /// Manual exposure value.
    Exposure             = CID_BASE + 17,
    /// Enables automatic gain control.
    Autogain             = CID_BASE + 18,
    /// Manual gain value.
    Gain                 = CID_BASE + 19,
    /// Mirrors the image horizontally.
    Hflip                = CID_BASE + 20,
    /// Mirrors the image vertically.
    Vflip                = CID_BASE + 21,
    /// Selects the AC power-line flicker frequency.
    PowerLineFrequency   = CID_BASE + 24,
    /// Enables automatic hue control.
    HueAuto              = CID_BASE + 25,
    /// White-balance color temperature in kelvin.
    WhiteBalanceTemperature = CID_BASE + 26,
    /// Image sharpness adjustment.
    Sharpness            = CID_BASE + 27,
    /// Backlight-compensation adjustment.
    BacklightCompensation = CID_BASE + 28,
    /// Enables automatic chroma gain control.
    ChromaAgc            = CID_BASE + 29,
    /// Enables suppression of low-saturation color noise.
    ColorKiller          = CID_BASE + 30,
    /// Selects the image color effect.
    Colorfx              = CID_BASE + 31,
    /// Enables automatic brightness correction.
    Autobrightness       = CID_BASE + 32,
    /// Enables the audio band-stop filter.
    BandStopFilter       = CID_BASE + 33,
    /// Image rotation angle in degrees.
    Rotate               = CID_BASE + 34,
    /// Background color used for scaling or compositing.
    BgColor              = CID_BASE + 35,
    /// Chroma gain adjustment.
    ChromaGain           = CID_BASE + 36,
    /// First illuminator-control bit.
    Illuminators1        = CID_BASE + 37,
    /// Second illuminator-control bit.
    Illuminators2        = CID_BASE + 38,
    /// Minimum number of buffers required for video capture.
    MinBuffersForCapture = CID_BASE + 39,
    /// Minimum number of buffers required for video output.
    MinBuffersForOutput  = CID_BASE + 40,
    /// Alpha-component value used during compositing.
    AlphaComponent       = CID_BASE + 41,
    /// Cb/Cr values used by the `SetCbCr` color effect.
    ColorfxCbCr          = CID_BASE + 42,
    /// RGB values used by the `SetRgb` color effect.
    ColorfxRgb           = CID_BASE + 43,
}
