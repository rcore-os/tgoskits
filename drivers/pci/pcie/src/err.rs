//! Error and result types for PCIe configuration operations.

use alloc::string::String;

/// Failures returned by PCIe configuration and enumeration operations.
#[derive(Debug)]
pub enum Error {
    /// An unspecified PCIe configuration failure.
    Unknown,
    /// A configuration structure or capability could not be parsed.
    ParseFail(#[doc = "Diagnostic description of the malformed data."] String),
}

/// Result type for PCIe configuration operations, defaulting to `()`.
pub type Result<T = ()> = core::result::Result<T, Error>;
