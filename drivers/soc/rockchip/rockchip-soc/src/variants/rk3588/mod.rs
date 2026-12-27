//! RK3588-specific CPU-frequency, clock, and pin-control implementations.

pub mod cpufreq;
pub mod cpufreq_opp;
pub(crate) mod cru;
pub(crate) mod pinctrl;
mod syscon;

pub use cru::clock::*;
// =============================================================================
// 公开导出
// =============================================================================
pub use pinctrl::PinCtrl;
