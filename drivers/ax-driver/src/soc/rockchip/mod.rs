// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(feature = "rk3588-cpufreq")]
pub(crate) mod cpufreq;

#[cfg(feature = "rockchip-soc")]
mod cru;

#[cfg(feature = "intel-ax210-probe")]
pub(crate) mod trng;

#[cfg(feature = "rockchip-pm")]
mod pm;

#[cfg(feature = "rockchip-scmi")]
pub(crate) mod native_power;
#[cfg(any(feature = "rockchip-scmi", feature = "rk806-powerkey"))]
pub(crate) mod pmic_spi;

#[cfg(feature = "rockchip-soc")]
mod pinctrl;

#[cfg(feature = "rockchip-soc")]
pub use pinctrl::{RockchipFdtPinctrlParser, RockchipPinCtrl};
