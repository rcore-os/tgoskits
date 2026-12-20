//! RK3576-specific clock, reset, and pin-control implementations.

pub(crate) mod cru;
pub(crate) mod pinctrl;

pub use pinctrl::PinCtrl;
