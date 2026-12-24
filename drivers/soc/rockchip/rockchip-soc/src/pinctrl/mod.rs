//! Pinctrl 通用类型定义
//!
//! 提供跨芯片的引脚控制抽象，包括引脚标识、配置类型和错误处理。

use core::fmt;

/// Pin identifiers and predefined GPIO pin constants.
pub mod id;
mod pinconf;

pub use id::PinId;
pub use pinconf::{Iomux, PinConfig, Pull};

use crate::{Mmio, SocType};
pub(crate) mod gpio;

/// GPIO 方向配置（用于设置方向）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioDirection {
    /// Configures the pin as a digital input.
    Input,
    /// Configures the pin as a digital output and drives the initial logic level.
    Output(bool),
}

/// Pinctrl 错误类型
#[derive(Debug)]
pub enum PinctrlError {
    /// 无效的引脚 ID
    InvalidPinId(PinId),

    /// 引脚不支持该功能
    InvalidFunction,

    /// 无效的引脚配置
    InvalidConfig,

    /// The operation or configuration is not supported by this controller or pin.
    Unsupported,
}

impl fmt::Display for PinctrlError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::InvalidPinId(id) => write!(f, "无效的引脚 ID: {:?}", id),
            Self::InvalidFunction => write!(f, "引脚不支持该功能"),
            Self::InvalidConfig => write!(f, "无效的引脚配置"),
            Self::Unsupported => write!(f, "不支持的操作"),
        }
    }
}

/// Pinctrl 操作 Result 类型
pub type PinctrlResult<T> = core::result::Result<T, PinctrlError>;

/// Common pin-multiplexing, pad-configuration, and GPIO operations.
#[enum_dispatch::enum_dispatch]
pub trait PinCtrlOp {
    /// Applies `config` as multiplexing, pull, and optional drive-strength updates.
    ///
    /// A later failure does not roll back earlier register writes.
    fn set_config(&mut self, config: PinConfig) -> PinctrlResult<()>;

    /// Programs the internal pull-up, pull-down, or hold mode for `pin`.
    fn set_pull(&mut self, pin: PinId, pull: Pull) -> PinctrlResult<()>;

    /// Programs the variant-specific drive-strength code for `pin`.
    fn set_drive(&mut self, pin: PinId, drive: u32) -> PinctrlResult<()>;

    /// Reads the current multiplexing, pull, and drive-strength settings for `pin`.
    fn get_config(&self, pin: PinId) -> PinctrlResult<PinConfig>;

    /// Reads whether `pin` is an input or output, including its output value when applicable.
    fn gpio_direction(&self, pin: PinId) -> PinctrlResult<GpioDirection>;

    /// Selects the GPIO direction for `pin`; output mode drives `value` before enabling output.
    fn set_gpio_direction(&self, pin: PinId, direction: GpioDirection) -> PinctrlResult<()>;

    /// Reads the GPIO data-register bit for `pin` (`true` for high).
    fn read_gpio(&self, pin: PinId) -> PinctrlResult<bool>;

    /// 写入 GPIO 引脚值
    ///
    /// 引脚必须已配置为 GPIO 输出功能。
    ///
    /// # 参数
    ///
    /// * `pin` - 引脚 ID
    /// * `value` - 输出值（true = 高电平，false = 低电平）
    fn write_gpio(&self, pin: PinId, value: bool) -> PinctrlResult<()>;
}

/// Runtime-dispatched pin controller for the supported Rockchip variants.
#[enum_dispatch::enum_dispatch(PinCtrlOp)]
pub enum PinCtrl {
    /// RK3576 pin controller with five GPIO banks.
    Rk3576(crate::variants::rk3576::PinCtrl),
    /// RK3588 pin controller with five GPIO banks.
    Rk3588(crate::variants::rk3588::PinCtrl),
}

impl PinCtrl {
    /// Creates a pin controller for `ty` from mapped IOC and GPIO bank regions.
    ///
    /// `gpio` must contain five bank mappings. For RK3576, no SYS GRF mapping is
    /// supplied; use `new_rk3576` when I3C weak-pull setup requires it.
    /// Panics if `gpio` has the wrong length or if `ty` is `SocType::Rk3568`.
    pub fn new(ty: SocType, ioc: Mmio, gpio: &[Mmio]) -> Self {
        match ty {
            SocType::Rk3588 => PinCtrl::Rk3588(crate::variants::rk3588::PinCtrl::new(ioc, gpio)),
            SocType::Rk3576 => {
                PinCtrl::Rk3576(crate::variants::rk3576::PinCtrl::new(ioc, None, gpio))
            }
            SocType::Rk3568 => panic!("RK3568 pinctrl is not implemented"),
        }
    }

    /// Creates an RK3576 pin controller with an optional SYS GRF mapping.
    ///
    /// The optional mapping is used for I3C weak-pull setup. `gpio` must contain
    /// five bank mappings or this function panics.
    pub fn new_rk3576(ioc: Mmio, sys_grf: Option<Mmio>, gpio: &[Mmio]) -> Self {
        Self::Rk3576(crate::variants::rk3576::PinCtrl::new(ioc, sys_grf, gpio))
    }
}
