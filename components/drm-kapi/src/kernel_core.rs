// SPDX-License-Identifier: MIT
//! Linux core services shared by the DRM implementation.
//!
//! Device, PCI, power-management, and bus operations are deliberately absent;
//! those belong to a concrete driver or operating-system adapter.

/// Linux `synchronize_rcu()`, implemented by the shared RCU mechanism.
#[unsafe(export_name = "synchronize_rcu")]
pub extern "C" fn synchronize_rcu() {
    crate::rcu::cond_synchronize_rcu(crate::rcu::get_state_synchronize_rcu());
}
