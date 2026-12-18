//! 相机类控件（`V4L2_CTRL_CLASS_CAMERA = 0x009a0000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_CAMERA` —— 相机类控件。
pub const CLASS_ID: u32 = CtrlClass::Camera as u32;

/// `V4L2_CID_CAMERA_CLASS = (V4L2_CTRL_CLASS_CAMERA | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_CAMERA_CLASS_BASE = (V4L2_CTRL_CLASS_CAMERA | 0x900) = 0x009a0900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// V4L2 相机类控制 ID（`V4L2_CID_CAMERA_CLASS_BASE` + 偏移）。
///
/// 设计：`V4L2_CID_EXPOSURE_AUTO = (V4L2_CTRL_CLASS_CAMERA | 0x900) + 1`。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraClassCtrl {
    /// Read-only identifier for the camera control class.
    Class                = CID_CLASS,
    /// Menu selecting the automatic exposure mode.
    ExposureAuto         = CID_BASE + 1,
    /// Absolute exposure time in 100-microsecond units.
    ExposureAbsolute     = CID_BASE + 2,
    /// Controls whether automatic exposure may trade frame rate for exposure.
    ExposureAutoPriority = CID_BASE + 3,
    /// Signed relative horizontal pan step.
    PanRelative          = CID_BASE + 4,
    /// Signed relative vertical tilt step.
    TiltRelative         = CID_BASE + 5,
    /// Button that resets horizontal pan to its default position.
    PanReset             = CID_BASE + 6,
    /// Button that resets vertical tilt to its default position.
    TiltReset            = CID_BASE + 7,
    /// Absolute horizontal pan position in device-defined units.
    PanAbsolute          = CID_BASE + 8,
    /// Absolute vertical tilt position in device-defined units.
    TiltAbsolute         = CID_BASE + 9,
    /// Absolute lens focus position in device-defined units.
    FocusAbsolute        = CID_BASE + 10,
    /// Signed relative lens focus adjustment.
    FocusRelative        = CID_BASE + 11,
    /// Enables continuous automatic focusing.
    FocusAuto            = CID_BASE + 12,
    /// Absolute zoom position in device-defined units.
    ZoomAbsolute         = CID_BASE + 13,
    /// Signed relative zoom adjustment.
    ZoomRelative         = CID_BASE + 14,
    /// Continuous zoom control in device-defined units.
    ZoomContinuous       = CID_BASE + 15,
    /// Enables or disables camera privacy mode.
    Privacy              = CID_BASE + 16,
    /// Absolute lens iris aperture position.
    IrisAbsolute         = CID_BASE + 17,
    /// Signed relative lens iris aperture adjustment.
    IrisRelative         = CID_BASE + 18,
    /// Automatic-exposure compensation bias in device-defined units.
    AutoExposureBias     = CID_BASE + 19,
    /// Menu selecting manual, automatic, or preset white balance.
    AutoNPresetWhiteBalance = CID_BASE + 20,
    /// Enables wide dynamic range processing.
    WideDynamicRange     = CID_BASE + 21,
    /// Enables image stabilization.
    ImageStabilization   = CID_BASE + 22,
    /// Manual ISO sensitivity value.
    IsoSensitivity       = CID_BASE + 23,
    /// Selects automatic or manual ISO sensitivity control.
    IsoSensitivityAuto   = CID_BASE + 24,
    /// Menu selecting the exposure metering pattern.
    ExposureMetering     = CID_BASE + 25,
    /// Menu selecting a camera scene preset.
    SceneMode            = CID_BASE + 26,
    /// Bitmask that locks auto-exposure, white balance, and focus.
    ThreeALock           = CID_BASE + 27,
    /// Button that starts an automatic focus operation.
    AutoFocusStart       = CID_BASE + 28,
    /// Button that stops an automatic focus operation.
    AutoFocusStop        = CID_BASE + 29,
    /// Bitmask reporting the current automatic focus state.
    AutoFocusStatus      = CID_BASE + 30,
    /// Menu selecting the automatic focus distance range.
    AutoFocusRange       = CID_BASE + 31,
    /// Signed pan velocity, with zero stopping motion.
    PanSpeed             = CID_BASE + 32,
    /// Signed tilt velocity, with zero stopping motion.
    TiltSpeed            = CID_BASE + 33,
    /// Reports the camera mounting orientation (front, back, or external).
    CameraOrientation    = CID_BASE + 34,
    /// Reports or selects the camera sensor rotation in degrees.
    CameraSensorRotation = CID_BASE + 35,
    /// Selects the sensor's HDR operating mode.
    HdrSensorMode        = CID_BASE + 36,
}
