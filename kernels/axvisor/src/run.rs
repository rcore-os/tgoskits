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

//! # Axvisor Kernel
//!
//! Kernel entry point for the Axvisor hypervisor.
//!
//! This module wires together early boot presentation, hardware virtualization
//! enablement, VM initialization/startup, and the interactive management shell.
//! The implementation is intentionally small so that the boot order is visible
//! from a single file.

#[cfg(feature = "web")]
use crate::control;
use crate::{
    backend::{GuestBackend, prepare_builtin_guests},
    banner, builtin, guest_console, manager, shell, vm_pool,
};

/// Initializes the host runtime and dispatches the platform binary's Rust entry.
pub fn start_std(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::Deferred, || {
        ax_std::os::libc_compat::__axstd_std_check_entry();
    })
}

/// Axvisor kernel entry point.
///
/// The startup sequence is:
///
/// 1. Configure the sole runtime host-console owner.
/// 2. Print the startup banner through its output worker.
/// 3. Check and enable hardware virtualization on every CPU.
/// 4. Index the builtin guest configs, select any requested guests from the
///    host command line, and report the dynamic pool for on-demand starts.
/// 5. Create and start the selected builtin guests, then expose management
///    services and the physical-console shell for subsequent on-demand starts.
///
pub fn run() {
    // The boot instant is recorded before anything else so the control plane's
    // uptime counts from the kernel entry point rather than from the first
    // request that happens to ask for it.
    #[cfg(feature = "web")]
    control::domain::host::mark_boot();

    guest_console::configure_host_console()
        .unwrap_or_else(|error| panic!("failed to configure host console: {error:#}"));

    guest_console::submit_host_bytes(banner::STARTUP);

    builtin::prepare_root()
        .unwrap_or_else(|error| panic!("failed to prepare Axvisor boot resources: {error:#}"));

    info!("Starting virtualization...");
    let manager = manager::AxvmManager::new()
        .unwrap_or_else(|error| panic!("failed to initialize AxVM manager: {error:#}"));

    // Bridge guest virtio-net ports onto the selected host interface before any
    // guest device is created, so the host DHCP/console stack keeps owning the
    // wire and guest MACs are validated against the reserved host MACs.
    #[cfg(feature = "net")]
    crate::net_uplink::start();
    let catalog = crate::config::load_builtin_catalog()
        .unwrap_or_else(|error| panic!("failed to index builtin guest configs: {error:#}"));
    let selection = prepare_builtin_guests(&*manager, catalog, ax_plat::boot::bootargs())
        .unwrap_or_else(|error| panic!("failed to prepare builtin VM startup: {error:#}"));

    // Pool indexing is observational. It never creates a VM; each selected
    // builtin is created and started only after all selector validation passes.
    vm_pool::log_startup_state(manager.builtin_catalog());

    // The registry watcher behind `/ws/events` is started before HTTP so the
    // first subscriber cannot miss a change.
    #[cfg(feature = "web")]
    control::domain::events::start();

    manager
        .start_builtin_guests(&selection)
        .unwrap_or_else(|error| panic!("failed to start selected builtin VMs: {error:#}"));
    info!(
        "Builtin VM startup selector started {} guest(s) and prepared {} guest(s)",
        selection.start().len(),
        selection.prepare().len()
    );

    // The optional HTTP server accepts connections in a loop and needs its
    // own task so neither the shell nor the VMM blocks it. The server's bind
    // still races guest task scheduling because spawning only enqueues work.
    #[cfg(feature = "web")]
    std::thread::Builder::new()
        .name("axvisor-http".into())
        .spawn(|| {
            if let Err(error) = control::serve() {
                let message = format!(
                    "\r\nAxvisor web console unavailable:\r\n  bind = {}\r\n  error = {error:#}\r\n",
                    control::bind_addr()
                );
                guest_console::submit_host_bytes(message.as_bytes());
            }
        })
        .unwrap_or_else(|error| panic!("failed to start Axvisor HTTP server: {error}"));

    #[cfg(feature = "web")]
    control::network_status::start();

    info!("shell task on CPU{}", axvm::host::cpu::current_id());

    shell::console_init();
}
