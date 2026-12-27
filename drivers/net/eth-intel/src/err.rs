/// Errors returned while mapping, resetting, and operating an E1000 device.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// DMA allocation or mapping failed.
    #[error("DMA error: {0}")]
    Dma(
        /// Underlying DMA API error.
        #[from]
        dma_api::DmaError,
    ),

    /// The controller register aperture could not be mapped.
    #[error("MMIO map error: {0}")]
    Mmio(
        /// Underlying MMIO mapping error.
        #[from]
        mmio_api::MapError,
    ),

    /// The device or one of its required capabilities is unsupported.
    #[error("unsupported device")]
    Unsupported,

    /// The operation requires an active link, but the link is down.
    #[error("link down")]
    LinkDown,

    /// The caller supplied an invalid argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(
        /// Static description of the invalid argument.
        &'static str,
    ),

    /// The controller did not complete a reset or operation in time.
    #[error("operation timeout")]
    Timeout,

    /// An uncategorized driver failure.
    #[error("other: {0}")]
    Other(
        /// Static description of the driver failure.
        &'static str,
    ),
}

/// Result type for E1000 operations, defaulting `T` to `()`.
pub type Result<T = ()> = core::result::Result<T, Error>;
