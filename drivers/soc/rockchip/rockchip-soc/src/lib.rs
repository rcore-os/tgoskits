//! Rockchip SoC clock, reset, pin-control, and CPU-frequency drivers.

#![cfg_attr(not(any(windows, unix)), no_std)]

#[macro_use]
extern crate alloc;

#[macro_use]
extern crate log;

#[macro_use]
mod _macros;

#[macro_use]
mod grf;

mod clock;

pub(crate) mod pinctrl;
mod rst;
mod syscon;
pub(crate) mod variants;

use core::ptr::NonNull;

pub use clock::{
    ClkId, ClockAssignmentProtection, ClockError, ClockMmioWriteProtection, ClockOp, ClockResult,
    Cru, ResetOp,
    pll::{PllClock, PllRateParams, PllRateTable, RockchipPllType},
};
pub use pinctrl::{
    GpioDirection, Iomux, PinConfig, PinCtrl, PinCtrlOp, PinctrlResult, Pull, id::*,
};
pub use rst::{ResetRockchip, RstId};
pub use variants::*;

/// Non-null pointer to the start of a mapped MMIO region.
pub type Mmio = NonNull<u8>;

/// Rockchip SoC family selected when constructing a multi-variant driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocType {
    /// RK3568 family with clock and reset support; pin control is not implemented.
    Rk3568,
    /// RK3576 family with clock, reset, and pin-control support.
    Rk3576,
    /// RK3588 family with clock, reset, pin control, and CPU-frequency support.
    Rk3588,
}
