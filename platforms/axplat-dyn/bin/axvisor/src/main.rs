//! Axvisor assembled with the dynamic hardware platform.

use ax_driver as _;

axplat_dyn::entry!(axvisor::start_std, axvisor::start_secondary);

fn main() {
    axvisor::run();
}
