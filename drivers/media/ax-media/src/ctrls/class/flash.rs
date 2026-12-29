//! 相机闪光灯控件（`V4L2_CTRL_CLASS_FLASH = 0x009c0000`）。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_FLASH` —— 相机闪光灯控件。
pub const CLASS_ID: u32 = CtrlClass::Flash as u32;

/// `V4L2_CID_FLASH_CLASS = (V4L2_CTRL_CLASS_FLASH | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_FLASH_CLASS_BASE = (V4L2_CTRL_CLASS_FLASH | 0x900) = 0x009c0900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

// ── 菜单枚举 ─────────────────────────────────────────────────

/// `enum v4l2_flash_led_mode` —— `V4L2_CID_FLASH_LED_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashLedMode {
    /// Turns the flash LED off.
    None  = 0,
    /// Arms the flash LED for a synchronized strobe.
    Flash = 1,
    /// Holds the flash LED on as a continuous torch.
    Torch = 2,
}

/// `enum v4l2_flash_strobe_source` —— `V4L2_CID_FLASH_STROBE_SOURCE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashStrobeSource {
    /// Trigger strobes through software.
    Software = 0,
    /// Trigger strobes from an external flash synchronization signal.
    External = 1,
}

// ── 位标志 ─────────────────────────────────────────────────

/// `V4L2_CID_FLASH_FAULT` 的 `V4L2_FLASH_FAULT_*` 位标志。
pub mod flash_fault {
    /// Over-voltage condition reported by the flash controller.
    pub const OVER_VOLTAGE: u32 = 1 << 0;
    /// Flash charge or strobe timeout condition.
    pub const TIMEOUT: u32 = 1 << 1;
    /// LED or flash lamp over-temperature condition.
    pub const OVER_TEMPERATURE: u32 = 1 << 2;
    /// Flash output short-circuit condition.
    pub const SHORT_CIRCUIT: u32 = 1 << 3;
    /// Flash current limit exceeded.
    pub const OVER_CURRENT: u32 = 1 << 4;
    /// Fault in the flash indicator output.
    pub const INDICATOR: u32 = 1 << 5;
    /// Under-voltage condition reported by the flash controller.
    pub const UNDER_VOLTAGE: u32 = 1 << 6;
    /// Input supply voltage is outside the valid range.
    pub const INPUT_VOLTAGE: u32 = 1 << 7;
    /// Over-temperature condition specific to the LED.
    pub const LED_OVER_TEMPERATURE: u32 = 1 << 8;
}

/// V4L2 相机闪光灯类控制 ID（`V4L2_CID_FLASH_CLASS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashClassCtrl {
    /// Menu selecting off, flash, or torch LED mode.
    LedMode            = CID_BASE + 1,
    /// Menu selecting the strobe trigger source.
    StrobeSource       = CID_BASE + 2,
    /// Button that fires a single strobe.
    Strobe             = CID_BASE + 3,
    /// Button that stops an active flash strobe.
    StrobeStop         = CID_BASE + 4,
    /// Bitmask reporting strobe and flash readiness state.
    StrobeStatus       = CID_BASE + 5,
    /// Maximum strobe timeout in milliseconds.
    Timeout            = CID_BASE + 6,
    /// Flash intensity level.
    Intensity          = CID_BASE + 7,
    /// Torch-mode LED intensity level.
    TorchIntensity     = CID_BASE + 8,
    /// Intensity of the optional flash indicator LED.
    IndicatorIntensity = CID_BASE + 9,
    /// Bitmask reporting flash-controller fault conditions.
    Fault              = CID_BASE + 10,
    /// Flash capacitor charge level.
    Charge             = CID_BASE + 11,
    /// Reports whether the flash capacitor is ready to fire.
    Ready              = CID_BASE + 12,
    /// Maximum duration of a single flash strobe.
    Duration           = CID_BASE + 13,
    /// Output-enable state for the flash strobe signal.
    StrobeOe           = CID_BASE + 14,
}
