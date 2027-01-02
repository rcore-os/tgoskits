//! Platform DMA for requesters with validated direct windows.
//!
//! Probe code supplies the translation and cache policy. A CPU pointer
//! alone proves neither reachability nor contiguity.

mod direct;
mod placement;

pub use direct::{NonCacheableDmaOwner, bind_direct};
pub use placement::DirectPagePlan;
