//! Explicit real blocking mutex provider for runtime host tests.

use ax_sync::host::bind_host_mutex;

// SAFETY: host-test links this binding instead of the native PI provider, and
// the wait path has no callbacks or kernel IRQ context.
bind_host_mutex!(unsafe || {});
