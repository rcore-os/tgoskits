//! Host lock bindings for axvirtio-net unit and integration tests.
//!
//! These tests exercise locking and blocking, not physical interrupts,
//! scheduler preemption, or priority inheritance. The final test executable
//! installs these bindings once, instead of the native kernel provider.

use ax_sync::host::bind_host_mutex;

// SAFETY: this host process does not require kernel scheduling or IRQ rules.
bind_host_mutex!(unsafe || {});

struct HostContextOps;

// SAFETY: this host fixture does not run kernel preemption or IRQ handling.
// No external CPU state is changed; every simulated enter has a paired exit.
#[ax_sync::impl_extern_trait]
unsafe impl ax_sync::context::ContextOps for HostContextOps {
    fn enter(_context: u8) -> ax_sync::context::ContextState {
        ax_sync::context::ContextState::new(0, 0)
    }

    unsafe fn exit(_context: u8, _state: ax_sync::context::ContextState) {}
}
