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

//! Shared kernel startup, scheduler integration and system services.
//!
//! The platform hands off each CPU once. The kernel selects filesystem
//! policy and supplies its entry point after runtime initialization.

#![cfg_attr(not(test), no_std)]
#![feature(allocator_ext)]
#![allow(missing_abi)]

#[cfg(all(feature = "host-test", not(target_os = "none")))]
extern crate std;
#[cfg(all(feature = "std-compat", not(feature = "host-test")))]
extern crate std;

#[macro_use]
extern crate ax_log;

#[cfg(feature = "drivers")]
extern crate ax_driver as _;

#[cfg(all(target_os = "none", not(feature = "std-compat"), not(test)))]
mod lang_items;
#[cfg(all(
    feature = "paging",
    any(target_os = "none", target_env = "musl"),
    not(test)
))]
mod stack_protector;

#[cfg(feature = "smp")]
mod mp;

mod boot_memory;
mod bootstrap;
#[cfg(feature = "drivers")]
mod completion;
#[cfg(feature = "drivers")]
pub mod cpufreq;
mod guard;
#[cfg(feature = "irq-time-accounting")]
mod irq_time;
/// Kernel virtual-address mapping operations synchronized across CPUs.
#[cfg(feature = "paging")]
pub mod kernel_mapping;
mod klib;
#[cfg(any(feature = "std-compat", target_os = "none"))]
mod panic_output;
#[cfg(feature = "boot-splash")]
mod splash;
#[cfg(feature = "boot-splash-handoff")]
pub use splash::finish_boot_display;
#[cfg(feature = "local-terminal")]
pub mod local_terminal;
mod structured_log;

/// Host-only adapters for testing runtime-owned capability providers.
#[cfg(all(feature = "host-test", not(target_os = "none")))]
pub mod host_test {
    pub use crate::klib::{HostIomapOverride, try_install_iomap_override};
}
mod clock_event;

mod clock_event_runtime;
#[cfg(feature = "drivers")]
pub mod console;
#[cfg(feature = "drivers")]
mod devices;
pub mod emergency_console;
mod error;
mod fs;
#[cfg(feature = "display")]
mod gpu_irq_work;
#[cfg(not(any(test, feature = "host-test")))]
#[cfg(feature = "drivers")]
pub mod handoff;
mod interrupt_bootstrap;
#[cfg(any(feature = "ipi", feature = "wake-ipi", test))]
mod ipi_delivery;
/// IRQ resolution, IPI notification, and coalescing worker-signal utilities.
pub mod irq;
#[cfg(feature = "drivers")]
mod raw_console;
#[cfg(feature = "drivers")]
mod registers;
#[cfg(feature = "drivers")]
pub mod serial;
mod sync_provider;

/// OS-independent scheduler capabilities.
pub use ax_task as task;
#[cfg(all(target_arch = "aarch64", feature = "rt-trace"))]
pub mod rt_trace;
pub mod thread;

pub mod address_space;
#[cfg(kernel_tls)]
pub mod tls;
#[cfg(all(feature = "net", feature = "fs"))]
mod unix_ns;
pub use error::{RuntimeError, RuntimeResult};
#[cfg(all(feature = "net", feature = "fs"))]
pub use unix_ns::{UnixPathContext, configure_unix_pathnames};

/// Drains task-console output before shutting down the whole system.
///
/// Fatal paths must bypass this task-context transaction and use the
/// emergency console plus [`ax_plat::power::system_off`] directly.
pub fn terminate() -> ! {
    #[cfg(feature = "drivers")]
    if let Ok(output) = console::output() {
        let _ = output.drain();
    }
    clock_event_runtime::take_current_clock_event_offline();
    ax_plat::power::system_off()
}

pub(crate) mod build_info {
    include!(concat!(env!("OUT_DIR"), "/build_info.rs"));
}

/// Maximum logical CPU count represented by runtime-sized CPU masks.
#[cfg(feature = "smp")]
pub const CPU_CAPACITY: usize = build_info::CPU_CAPACITY;

/// A uniprocessor runtime represents only CPU zero.
#[cfg(not(feature = "smp"))]
pub const CPU_CAPACITY: usize = 1;

pub use bootstrap::start;
pub use fs::RootPolicy;

#[cfg(feature = "smp")]
pub use self::mp::start_secondary;

extern crate alloc;

#[cfg(feature = "fs")]
pub(crate) fn runtime_default_task_stack_size() -> usize {
    build_info::TASK_STACK_SIZE
}

struct LogIfImpl;

#[ax_crate_interface::impl_interface]
impl ax_log::LogIf for LogIfImpl {
    fn try_publish(
        meta: ax_log::RecordMeta,
        args: core::fmt::Arguments<'_>,
    ) -> ax_log::PublishStatus {
        #[cfg(feature = "drivers")]
        if let Some(status) = serial::try_publish_record(meta, args) {
            return status;
        }
        let context = structured_log::with_runtime_log_context(core::convert::identity)
            .unwrap_or_else(|_| structured_log::fallback_runtime_log_context(meta));
        #[cfg(feature = "drivers")]
        if let Some(status) = console::try_publish_without_runtime(meta, context, args) {
            return status;
        }
        let mut writer = PlatformConsoleWriter::default();
        if structured_log::write_record(&mut writer, meta, context, args).is_ok() {
            ax_log::PublishStatus::Published
        } else {
            ax_log::PublishStatus::Dropped
        }
    }

    fn emergency_write(args: core::fmt::Arguments<'_>) -> usize {
        emergency_console::write_fmt(args)
    }
}

#[derive(Default)]
struct PlatformConsoleWriter {
    written: usize,
}

impl core::fmt::Write for PlatformConsoleWriter {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        ax_plat::console::write_text_bytes(text.as_bytes());
        self.written = self.written.saturating_add(text.len());
        Ok(())
    }
}

use core::sync::atomic::{AtomicUsize, Ordering};

/// Number of CPUs that have completed initialization.
static INITED_CPUS: AtomicUsize = AtomicUsize::new(0);

fn is_init_ok() -> bool {
    INITED_CPUS.load(Ordering::Acquire) == ax_percpu::cpu_num()
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(not(feature = "fs"))]
    fn fs_init_accepts_bootargs_without_fs_feature() {
        crate::fs::init(
            crate::RootPolicy::Automatic,
            Some("root=/dev/nvme0n1"),
            None,
        );
    }
}

pub mod diagnostics;

/// Initialize networking once after the OS loads firmware from its root filesystem.
/// Call before starting userspace, even if the optional attachment failed.
#[cfg(feature = "deferred-net")]
pub fn init_deferred_network(extra: Option<ax_driver::net::TakenNetDevice>) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    assert!(
        !STARTED.swap(true, Ordering::AcqRel),
        "network already started"
    );
    devices::init_net(extra);
    #[cfg(feature = "vsock")]
    devices::init_vsock();
}
