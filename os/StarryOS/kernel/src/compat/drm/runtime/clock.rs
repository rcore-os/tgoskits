// SPDX-License-Identifier: MIT
#[cfg(any(not(test), axtest))]
pub(crate) use ax_hal::time::monotonic_time_nanos as now_ns;

#[cfg(any(not(test), axtest))]
pub(crate) use super::relax;
#[cfg(all(test, not(axtest)))]
pub(crate) use crate::compat::drm::test_support::{host_now_ns as now_ns, host_relax as relax};
