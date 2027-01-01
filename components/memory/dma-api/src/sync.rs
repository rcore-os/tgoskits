//! Synchronization contracts required when the `pool` feature is enabled.
//!
//! `dma-api` does not define its own lock traits. The final image supplies
//! exactly one [`spin::SpinOps`] and one [`context::ContextOps`] provider
//! matching the original `ax-sync` contracts, reusing any existing kernel
//! binding. Do not register a second provider for DMA.

pub use ax_sync::impl_extern_trait;

/// Re-exported `ax-sync` spin-lock provider contract types.
pub mod spin {
    pub use ax_sync::spin::{
        LockMetadata, SpinOps, SpinPolicy, SpinRequest, SpinState, SpinStorage,
    };
}

/// Re-exported `ax-sync` execution-context provider contract types and constants.
pub mod context {
    #[doc(hidden)]
    pub use ax_sync::context::CONTEXT_RAW;
    pub use ax_sync::context::{
        CONTEXT_IRQSAVE, CONTEXT_PREEMPT, CONTEXT_PREEMPT_IRQSAVE, ContextOps, ContextState,
    };
}
