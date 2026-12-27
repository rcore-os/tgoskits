pub use ax_memory_addr::{PhysAddr, VirtAddr};

/// One KiB in bytes.
pub const KB: usize = 1024;
/// One MiB in bytes.
pub const MB: usize = 1024 * KB;
/// One GiB in bytes.
pub const GB: usize = 1024 * MB;

/// Errors returned by page-table allocation, validation, mapping, and
/// teardown operations.
#[derive(thiserror::Error, Clone, PartialEq, Eq)]
pub enum PagingError {
    /// A required page-table frame could not be allocated.
    #[error("Memory allocation failed")]
    NoMemory,
    /// An address or size did not satisfy the required alignment.
    #[error("Address alignment error: {details}")]
    AlignmentError {
        /// Human-readable context for the failed alignment check.
        details: &'static str,
    },
    /// The virtual range already contains an occupied mapping.
    #[error(
        "Mapping conflict: virtual address {vaddr:#x} already mapped to physical address \
         {existing_paddr:#x}"
    )]
    MappingConflict {
        /// Conflicting virtual address.
        vaddr: VirtAddr,
        /// Physical address already mapped at `vaddr`.
        existing_paddr: PhysAddr,
    },
    /// Virtual or physical address arithmetic overflowed.
    #[error("Address overflow detected: {details}")]
    AddressOverflow {
        /// Human-readable context for the overflowing operation.
        details: &'static str,
    },
    /// A mapping size was zero or otherwise invalid.
    #[error("Invalid mapping size: {details}")]
    InvalidSize {
        /// Human-readable reason the size was rejected.
        details: &'static str,
    },
    /// The page-table hierarchy contained an unexpected descriptor state.
    #[error("Page table hierarchy error: {details}")]
    HierarchyError {
        /// Human-readable description of the hierarchy violation.
        details: &'static str,
    },
    /// The requested virtual range was empty, reversed, overlapping, or not
    /// aligned to mapping boundaries.
    #[error("Invalid address range: {details}")]
    InvalidRange {
        /// Human-readable reason the range was rejected.
        details: &'static str,
    },
    /// No occupied leaf covers the requested virtual address.
    #[error("Address not mapped")]
    NotMapped,
    /// A prepared huge-split deposit no longer matches the observed block.
    #[error("Huge split deposit is stale for virtual address {vaddr:#x}")]
    StaleHugeSplit {
        /// Virtual address whose huge-block mapping changed.
        vaddr: VirtAddr,
    },
    /// A prepared map deposit no longer matches the observed table prefix.
    #[error("Page-table map deposit is stale for virtual address {vaddr:#x}")]
    StaleMapDeposit {
        /// Virtual address whose page-table path changed.
        vaddr: VirtAddr,
    },
    /// The platform cannot provide the invalidation domain required for a
    /// safe break-before-make replacement.
    #[error("Break-before-make requires a confirmed translation domain")]
    BreakBeforeMakeDomainUnavailable,
    /// Pre-make translation shootdown failed, so the old descriptor was kept.
    #[error("Break-before-make translation shootdown failed")]
    BreakBeforeMakeShootdownFailed,
    /// A withdrawn huge-split child table still requires remote TLB
    /// confirmation before its frames can be reused.
    #[error("Restored huge-split table requires remote TLB confirmation")]
    UnconfirmedHugeSplitRetirement,
}

impl PagingError {
    /// Constructs an [`PagingError::AlignmentError`] with `msg` as context.
    pub fn alignment_error(msg: &'static str) -> Self {
        Self::AlignmentError { details: msg }
    }

    /// Constructs a [`PagingError::MappingConflict`] for `vaddr` and its
    /// existing physical mapping.
    pub fn mapping_conflict(vaddr: VirtAddr, existing_paddr: PhysAddr) -> Self {
        Self::MappingConflict {
            vaddr,
            existing_paddr,
        }
    }

    /// Constructs an [`PagingError::AddressOverflow`] with `msg` as context.
    pub fn address_overflow(msg: &'static str) -> Self {
        Self::AddressOverflow { details: msg }
    }

    /// Constructs an [`PagingError::InvalidSize`] with `msg` as context.
    pub fn invalid_size(msg: &'static str) -> Self {
        Self::InvalidSize { details: msg }
    }

    /// Constructs a [`PagingError::HierarchyError`] with `msg` as context.
    pub fn hierarchy_error(msg: &'static str) -> Self {
        Self::HierarchyError { details: msg }
    }

    /// Constructs an [`PagingError::InvalidRange`] with `msg` as context.
    pub fn invalid_range(msg: &'static str) -> Self {
        Self::InvalidRange { details: msg }
    }

    /// Constructs a [`PagingError::NotMapped`].
    pub fn not_mapped() -> Self {
        Self::NotMapped
    }

    /// Constructs a [`PagingError::StaleHugeSplit`] for `vaddr`.
    pub fn stale_huge_split(vaddr: VirtAddr) -> Self {
        Self::StaleHugeSplit { vaddr }
    }

    /// Constructs a [`PagingError::StaleMapDeposit`] for `vaddr`.
    pub fn stale_map_deposit(vaddr: VirtAddr) -> Self {
        Self::StaleMapDeposit { vaddr }
    }
}

impl core::fmt::Debug for PagingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoMemory => write!(f, "NoMemory"),
            Self::AlignmentError { details } => write!(f, "AlignmentError: {details}"),
            Self::MappingConflict {
                vaddr,
                existing_paddr,
            } => {
                write!(
                    f,
                    "MappingConflict: vaddr={:#x}, existing_paddr={:#x}",
                    vaddr.as_usize(),
                    existing_paddr.as_usize()
                )
            }
            Self::AddressOverflow { details } => write!(f, "AddressOverflow: {details}"),
            Self::InvalidSize { details } => write!(f, "InvalidSize: {details}"),
            Self::HierarchyError { details } => write!(f, "HierarchyError: {details}"),
            Self::InvalidRange { details } => write!(f, "InvalidRange: {details}"),
            Self::NotMapped => write!(f, "NotMapped"),
            Self::StaleHugeSplit { vaddr } => {
                write!(f, "StaleHugeSplit: vaddr={:#x}", vaddr.as_usize())
            }
            Self::StaleMapDeposit { vaddr } => {
                write!(f, "StaleMapDeposit: vaddr={:#x}", vaddr.as_usize())
            }
            Self::BreakBeforeMakeDomainUnavailable => {
                write!(f, "BreakBeforeMakeDomainUnavailable")
            }
            Self::BreakBeforeMakeShootdownFailed => {
                write!(f, "BreakBeforeMakeShootdownFailed")
            }
            Self::UnconfirmedHugeSplitRetirement => {
                write!(f, "UnconfirmedHugeSplitRetirement")
            }
        }
    }
}
