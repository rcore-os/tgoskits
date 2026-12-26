//! Processor capabilities supplied by the architecture backend.

pub mod barrier;
pub mod context;
pub mod interrupt;
pub mod local;
pub mod paging;
pub mod trap;

pub use context::KernelTlsBase;

/// Whether this build selects the processor model for hosted tests.
#[doc(hidden)]
pub const HOST_TEST: bool = cfg!(all(feature = "host-test", not(target_os = "none")));

#[doc(hidden)]
#[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
#[macro_export]
macro_rules! __bind_native_architecture {
    ($($item:item)*) => { $($item)* };
}

#[doc(hidden)]
#[cfg(all(feature = "host-test", not(target_os = "none")))]
#[macro_export]
macro_rules! __bind_native_architecture {
    ($($item:item)*) => {};
}

/// Emits hardware provider bindings only when the hosted provider is absent.
#[doc(hidden)]
pub use crate::__bind_native_architecture as bind_native_backend;
