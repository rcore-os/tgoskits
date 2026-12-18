use starry_vm::VmError;

/// Errors produced by signal-management operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignalError {
    /// Preparing thread signal state exhausted memory.
    #[error("signal allocation failed")]
    NoMemory,
    /// The frame was readable, but its register image was invalid.
    #[cfg(target_arch = "aarch64")]
    #[error("invalid signal frame")]
    InvalidFrame {
        /// The user-supplied SP for fault reporting, not a validated return SP.
        saved_sp: usize,
    },
    /// A signal operation could not access the caller's userspace memory.
    #[error("signal user-memory access failed: {0}")]
    UserMemory(
        #[from]
        #[source]
        VmError,
    ),
    /// A signal frame failed architecture UABI validation (e.g. a missing or
    /// malformed aarch64 FPSIMD record, or an illegal user return state).
    #[error("invalid signal frame")]
    BadFrame,
}

/// A signal-management result.
pub type SignalResult<T> = Result<T, SignalError>;

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use core::error::Error as _;

    use super::*;

    #[test]
    fn user_memory_error_preserves_source() {
        let err = SignalError::from(VmError::BadAddress);
        assert_eq!(
            err.to_string(),
            "signal user-memory access failed: virtual address is invalid"
        );
        assert_eq!(
            err.source().unwrap().to_string(),
            "virtual address is invalid"
        );
    }
}
