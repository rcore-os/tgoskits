//! OS-independent ext4 domain errors.

mod context;

pub use context::{ErrorContext, FeatureSet};
#[cfg(feature = "verus")]
use vstd::prelude::*;

/// Broad category of an ext4 filesystem operation failure.
///
/// The kind is independent of host operating-system error codes and can be
/// translated by the embedding filesystem server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "verus"), derive(thiserror::Error))]
#[cfg_attr(feature = "verus", verus_verify)]
pub enum Ext4ErrorKind {
    /// The backing block device or storage provider failed an I/O operation.
    #[cfg_attr(not(feature = "verus"), error("I/O failure"))]
    Io,
    /// On-disk filesystem metadata failed structural or consistency checks.
    #[cfg_attr(not(feature = "verus"), error("filesystem metadata is corrupted"))]
    Corrupted,
    /// A metadata checksum did not match its stored value.
    #[cfg_attr(not(feature = "verus"), error("metadata checksum mismatch"))]
    ChecksumMismatch,
    /// The filesystem uses an incompatible feature unsupported by this crate.
    #[cfg_attr(not(feature = "verus"), error("unsupported filesystem feature"))]
    UnsupportedFeature,
    /// The embedding runtime did not provide a capability required by the call.
    #[cfg_attr(
        not(feature = "verus"),
        error("required runtime capability is unavailable")
    )]
    UnsupportedCapability,
    /// The operation is not supported for the target object or configuration.
    #[cfg_attr(not(feature = "verus"), error("operation is unsupported"))]
    Unsupported,
    /// The operation requires write access to a read-only filesystem.
    #[cfg_attr(not(feature = "verus"), error("filesystem is read-only"))]
    ReadOnly,
    /// The filesystem has insufficient free blocks or inodes.
    #[cfg_attr(not(feature = "verus"), error("no space is available"))]
    NoSpace,
    /// A required memory allocation failed.
    #[cfg_attr(not(feature = "verus"), error("memory allocation failed"))]
    NoMemory,
    /// The operation would exceed a configured quota limit.
    #[cfg_attr(not(feature = "verus"), error("quota limit exceeded"))]
    QuotaExceeded,
    /// The inode cannot accept another hard link.
    #[cfg_attr(not(feature = "verus"), error("link count limit exceeded"))]
    TooManyLinks,
    /// Journal processing failed and the journal was marked aborted.
    #[cfg_attr(not(feature = "verus"), error("journal is aborted"))]
    JournalAborted,
    /// A permission or ownership precondition was not met.
    #[cfg_attr(
        not(feature = "verus"),
        error("permission precondition was not satisfied")
    )]
    PermissionDenied,
    /// The requested directory entry or inode does not exist.
    #[cfg_attr(not(feature = "verus"), error("entry was not found"))]
    NotFound,
    /// An entry with the requested name already exists.
    #[cfg_attr(not(feature = "verus"), error("entry already exists"))]
    AlreadyExists,
    /// A path component or target was expected to be a directory but was not.
    #[cfg_attr(not(feature = "verus"), error("not a directory"))]
    NotDirectory,
    /// The operation cannot be applied to a directory inode.
    #[cfg_attr(not(feature = "verus"), error("is a directory"))]
    IsDirectory,
    /// The directory still contains entries that prevent removal.
    #[cfg_attr(not(feature = "verus"), error("directory is not empty"))]
    NotEmpty,
    /// The target filesystem or resource is currently busy.
    #[cfg_attr(not(feature = "verus"), error("resource is busy"))]
    Busy,
    /// The referenced file descriptor or inode handle is invalid.
    #[cfg_attr(not(feature = "verus"), error("bad file descriptor"))]
    BadFileDescriptor,
    /// The caller supplied an invalid argument or inconsistent geometry.
    #[cfg_attr(not(feature = "verus"), error("invalid input"))]
    InvalidInput,
    /// A directory name or symbolic-link target exceeds the format limit.
    #[cfg_attr(
        not(feature = "verus"),
        error("name or symbolic link target is too long")
    )]
    NameTooLong,
    /// An arithmetic conversion or range calculation overflowed.
    #[cfg_attr(not(feature = "verus"), error("integer overflow"))]
    Overflow,
    /// The resulting file size exceeds the format or implementation limit.
    #[cfg_attr(not(feature = "verus"), error("file is too large"))]
    FileTooLarge,
    /// The operation did not complete within the required time bound.
    #[cfg_attr(not(feature = "verus"), error("operation timed out"))]
    Timeout,
    /// The superblock geometry or required fields are inconsistent.
    #[cfg_attr(not(feature = "verus"), error("superblock geometry is invalid"))]
    BadSuperblock,
    /// The superblock does not contain the ext4 magic value.
    #[cfg_attr(not(feature = "verus"), error("superblock magic is invalid"))]
    InvalidMagic,
}

/// Error value carrying an [`Ext4ErrorKind`] and optional structured context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "verus"), derive(thiserror::Error))]
#[cfg_attr(not(feature = "verus"), error("{kind}: {context:?}"))]
#[cfg_attr(feature = "verus", verus_verify)]
pub struct Ext4Error {
    kind: Ext4ErrorKind,
    context: Option<ErrorContext>,
}

#[cfg(feature = "verus")]
verus! {
    impl Ext4Error {
        /// Verus view of the broad error category.
        pub closed spec fn kind_spec(&self) -> Ext4ErrorKind {
            self.kind
        }
    }
}

/// Convenience result type used by ext4 operations.
pub type Ext4Result<T> = Result<T, Ext4Error>;

#[cfg_attr(feature = "verus", verus_verify)]
impl Ext4Error {
    /// Creates an error with the given kind and no contextual details.
    #[cfg_attr(
        feature = "verus",
        verus_spec(ret => ensures ret.kind_spec() == kind)
    )]
    pub const fn new(kind: Ext4ErrorKind) -> Self {
        Self {
            kind,
            context: None,
        }
    }
}

impl Ext4Error {
    /// Returns the broad error category.
    pub const fn kind(self) -> Ext4ErrorKind {
        self.kind
    }

    /// Returns the structured context attached to this error, if any.
    pub const fn context(self) -> Option<ErrorContext> {
        self.context
    }

    /// Returns whether this error indicates corrupted or checksum-invalid data.
    pub const fn is_corruption(self) -> bool {
        matches!(
            self.kind,
            Ext4ErrorKind::Corrupted | Ext4ErrorKind::ChecksumMismatch
        )
    }

    /// Attaches structured context, replacing any previously stored context.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn with_context(mut self, context: ErrorContext) -> Self {
        self.context = Some(context);
        self
    }

    /// Attaches an operation name to identify where the failure originated.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn with_operation(self, op: &'static str) -> Self {
        self.with_context(ErrorContext::Operation { op })
    }

    /// Creates an invalid-input error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn invalid_input() -> Self {
        Self::new(Ext4ErrorKind::InvalidInput)
    }

    /// Creates a name-too-long error.
    pub const fn name_too_long() -> Self {
        Self::new(Ext4ErrorKind::NameTooLong)
    }

    /// Creates a not-found error.
    pub const fn not_found() -> Self {
        Self::new(Ext4ErrorKind::NotFound)
    }

    /// Creates an already-exists error.
    pub const fn already_exists() -> Self {
        Self::new(Ext4ErrorKind::AlreadyExists)
    }

    /// Creates a not-a-directory error.
    pub const fn not_dir() -> Self {
        Self::new(Ext4ErrorKind::NotDirectory)
    }

    /// Creates an is-a-directory error.
    pub const fn is_dir() -> Self {
        Self::new(Ext4ErrorKind::IsDirectory)
    }

    /// Creates an I/O error without a lower-level provider code.
    pub const fn io() -> Self {
        Self::new(Ext4ErrorKind::Io)
    }

    /// Creates a bad-file-descriptor error.
    pub const fn badf() -> Self {
        Self::new(Ext4ErrorKind::BadFileDescriptor)
    }

    /// Creates a resource-busy error.
    pub const fn busy() -> Self {
        Self::new(Ext4ErrorKind::Busy)
    }

    pub(crate) const fn journal_progress() -> Self {
        Self::busy().with_context(ErrorContext::JournalProgress)
    }

    /// Distinguishes journal backpressure from ordinary busy/error conditions.
    /// Callers must release filesystem exclusion before driving progress and
    /// resume only operations whose continuation contract they own.
    pub const fn requires_journal_progress(self) -> bool {
        matches!(self.context, Some(ErrorContext::JournalProgress))
    }

    /// Creates a directory-not-empty error.
    pub const fn not_empty() -> Self {
        Self::new(Ext4ErrorKind::NotEmpty)
    }

    /// Creates a no-space error.
    pub const fn no_space() -> Self {
        Self::new(Ext4ErrorKind::NoSpace)
    }

    /// Creates a memory-allocation-failure error.
    pub const fn no_memory() -> Self {
        Self::new(Ext4ErrorKind::NoMemory)
    }

    /// Creates a link-count-limit error.
    pub const fn too_many_links() -> Self {
        Self::new(Ext4ErrorKind::TooManyLinks)
    }

    /// Creates a read-only-filesystem error.
    pub const fn read_only() -> Self {
        Self::new(Ext4ErrorKind::ReadOnly)
    }

    /// Creates a permission-denied error.
    pub const fn permission_denied() -> Self {
        Self::new(Ext4ErrorKind::PermissionDenied)
    }

    /// Creates an unsupported-operation error.
    pub const fn unsupported() -> Self {
        Self::new(Ext4ErrorKind::Unsupported)
    }

    /// Creates an unsupported-feature error carrying the feature set and bits.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn unsupported_feature(set: FeatureSet, bits: u32) -> Self {
        Self::new(Ext4ErrorKind::UnsupportedFeature)
            .with_context(ErrorContext::Feature { set, bits })
    }

    /// Creates a missing-capability error naming the required runtime service.
    pub const fn unsupported_capability(name: &'static str) -> Self {
        Self::new(Ext4ErrorKind::UnsupportedCapability)
            .with_context(ErrorContext::Capability { name })
    }

    /// Creates a timeout error.
    pub const fn timeout() -> Self {
        Self::new(Ext4ErrorKind::Timeout)
    }

    /// Creates a corrupted-metadata error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn corrupted() -> Self {
        Self::new(Ext4ErrorKind::Corrupted)
    }

    /// Creates a metadata-checksum-mismatch error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn checksum() -> Self {
        Self::new(Ext4ErrorKind::ChecksumMismatch)
    }

    /// Creates an invalid-superblock-geometry error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn bad_superblock() -> Self {
        Self::new(Ext4ErrorKind::BadSuperblock)
    }

    /// Creates an invalid-superblock-magic error.
    pub const fn invalid_magic() -> Self {
        Self::new(Ext4ErrorKind::InvalidMagic)
    }

    /// Creates the busy error used when a filesystem is already mounted.
    pub const fn already_mounted() -> Self {
        Self::new(Ext4ErrorKind::Busy)
    }

    /// Creates an arithmetic-overflow error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn overflow() -> Self {
        Self::new(Ext4ErrorKind::Overflow)
    }

    /// Caps a diagnostic byte count at `u32::MAX`. Disk-format records and
    /// parsed objects never approach 4 GiB, so saturation is unreachable in
    /// practice; the narrow fields keep `ErrorContext` (and `Ext4Error`) under
    /// Clippy's `result_large_err` bound.
    const fn saturate_u32(value: usize) -> u32 {
        if value > u32::MAX as usize {
            u32::MAX
        } else {
            value as u32
        }
    }

    /// A fixed-offset disk-format write hit a buffer shorter than the field.
    /// The counts saturate at `u32::MAX`: disk-format records never approach
    /// 4 GiB, and the narrow fields keep `ErrorContext` small.
    pub const fn bad_slice(site: &'static str, need: usize, got: usize) -> Self {
        Self::corrupted().with_context(ErrorContext::BadSlice {
            site,
            need: Self::saturate_u32(need),
            got: Self::saturate_u32(got),
        })
    }

    /// Corrupted out-of-bounds range: `site` named the field, `start..end`
    /// exceeded the `len`-byte object being parsed. The bounds saturate at
    /// `u32::MAX`: parsed disk objects never approach 4 GiB, and the narrow
    /// fields keep `ErrorContext` small.
    pub const fn bad_range(site: &'static str, start: usize, end: usize, len: usize) -> Self {
        Self::corrupted().with_context(ErrorContext::BadRange {
            site,
            start: Self::saturate_u32(start),
            end: Self::saturate_u32(end),
            len: Self::saturate_u32(len),
        })
    }

    /// Creates a file-too-large error.
    #[cfg_attr(feature = "verus", verus_spec())]
    pub const fn file_too_large() -> Self {
        Self::new(Ext4ErrorKind::FileTooLarge)
    }

    /// Creates a journal-aborted error.
    pub const fn journal_aborted() -> Self {
        Self::new(Ext4ErrorKind::JournalAborted)
    }

    /// Creates an invalid-input error describing an out-of-range block index.
    pub const fn block_out_of_range(block_id: u32, max_blocks: u64) -> Self {
        Self::invalid_input().with_context(ErrorContext::BlockRange {
            block_id,
            max_blocks,
        })
    }

    /// Creates an invalid-input error for a block size other than `expected`.
    pub const fn invalid_block_size(size: usize, expected: usize) -> Self {
        Self::invalid_input().with_context(ErrorContext::BlockSize { size, expected })
    }

    /// Creates an invalid-input error when a buffer is smaller than required.
    pub const fn buffer_too_small(provided: usize, required: usize) -> Self {
        Self::invalid_input().with_context(ErrorContext::BufferSize { provided, required })
    }

    /// Creates an invalid-input error for an unaligned offset.
    pub const fn alignment(offset: u64, alignment: u32) -> Self {
        Self::invalid_input().with_context(ErrorContext::Alignment { offset, alignment })
    }
}

impl From<Ext4ErrorKind> for Ext4Error {
    fn from(kind: Ext4ErrorKind) -> Self {
        Self::new(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::string::ToString;

    #[test]
    fn domain_error_keeps_kind_and_context() {
        let err = Ext4Error::buffer_too_small(4, 8);
        assert_eq!(err.kind(), Ext4ErrorKind::InvalidInput);
        assert!(err.to_string().contains("provided: 4"));
    }

    #[test]
    fn unsupported_feature_identifies_feature_set_and_bits() {
        let error = Ext4Error::unsupported_feature(FeatureSet::Incompatible, 0x8000_0000);
        assert_eq!(error.kind(), Ext4ErrorKind::UnsupportedFeature);
        assert_eq!(
            error.context(),
            Some(ErrorContext::Feature {
                set: FeatureSet::Incompatible,
                bits: 0x8000_0000,
            })
        );
    }

    #[test]
    fn allocation_failure_has_a_distinct_domain_error() {
        let error = Ext4Error::no_memory();
        assert_eq!(error.kind(), Ext4ErrorKind::NoMemory);
    }

    #[test]
    fn bad_slice_carries_site_need_got() {
        let error = Ext4Error::bad_slice("inode.i_mode", 2, 1);
        assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
        assert_eq!(
            error.context(),
            Some(ErrorContext::BadSlice {
                site: "inode.i_mode",
                need: 2,
                got: 1,
            })
        );
        let text = error.to_string();
        assert!(text.contains("BadSlice"), "{text}");
        let ctx = error.context().expect("context present");
        assert_eq!(ctx.to_string(), "bad_slice site=inode.i_mode need=2 got=1");
    }

    #[test]
    fn bad_range_carries_site_and_bounds() {
        let error = Ext4Error::bad_range("inode.to_disk_bytes", 130, 132, 128);
        assert_eq!(error.kind(), Ext4ErrorKind::Corrupted);
        assert_eq!(
            error.context(),
            Some(ErrorContext::BadRange {
                site: "inode.to_disk_bytes",
                start: 130,
                end: 132,
                len: 128,
            })
        );
        let text = error.to_string();
        assert!(text.contains("BadRange"), "{text}");
        let ctx = error.context().expect("context present");
        assert_eq!(
            ctx.to_string(),
            "bad_range site=inode.to_disk_bytes range=130..132 len=128"
        );
    }
}

#[cfg(feature = "verus")]
impl core::fmt::Display for Ext4Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}: {:?}", self.kind, self.context)
    }
}

#[cfg(feature = "verus")]
impl core::error::Error for Ext4Error {}
