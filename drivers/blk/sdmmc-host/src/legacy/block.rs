//! Block request state shared by SD/MMC host controller backends.
//!
//! The protocol crate intentionally does not know about a block runtime or any
//! executor. These types describe the portable queue contract that host
//! drivers expose upward: submit one block transfer, advance it after an
//! acknowledged IRQ, and keep the concrete DMA engine visible.

use core::num::NonZeroUsize;

/// Stable identifier returned by a host block queue after submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockRequestId(usize);

impl BlockRequestId {
    /// Creates a request identifier from its numeric token.
    pub const fn new(id: usize) -> Self {
        Self(id)
    }
}

impl From<BlockRequestId> for usize {
    fn from(value: BlockRequestId) -> Self {
        value.0
    }
}

/// Data engine used by an in-flight block request.
///
/// Marked `#[non_exhaustive]`: new engines (e.g. SDMA, ADMA3) may be added
/// before 1.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockTransferMode {
    /// Controller FIFO/data-port engine.
    Fifo,
    /// Host-controller DMA engine (SDHCI ADMA2, DW_mshc IDMAC, etc.).
    Dma,
}

/// Buffer and address constraints exposed by a host block queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockBufferConfig {
    /// Logical block size accepted by the queue.
    pub block_size: NonZeroUsize,
    /// Required CPU-buffer alignment in bytes.
    pub align: usize,
    /// Device-visible DMA address mask, when the queue uses DMA.
    pub dma_mask: Option<u64>,
}

impl BlockBufferConfig {
    /// Creates buffer constraints from block size, alignment, and optional DMA mask.
    pub const fn new(block_size: NonZeroUsize, align: usize, dma_mask: Option<u64>) -> Self {
        Self {
            block_size,
            align,
            dma_mask,
        }
    }
}

/// Direction of a block request.
///
/// Marked `#[non_exhaustive]` for forward compatibility (future variants like
/// `Erase` may join the queue contract).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockTransferDirection {
    /// Reads blocks from the card into host memory.
    Read,
    /// Writes blocks from host memory to the card.
    Write,
}

/// Observable state of one host block-transfer state machine.
///
/// Marked `#[non_exhaustive]`: queue-level intermediate states (e.g. tuning,
/// drain) may be added before 1.0; downstream match sites must keep a
/// `_ => ...` arm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockTransferState {
    /// No block transfer is active.
    #[default]
    Idle,
    /// A block transfer was accepted and is awaiting completion.
    Submitted {
        /// Identifier of the submitted request.
        id: BlockRequestId,
        /// Data engine carrying the request.
        mode: BlockTransferMode,
        /// Direction of the block transfer.
        direction: BlockTransferDirection,
    },
    /// The block transfer completed successfully.
    Complete {
        /// Identifier of the completed request.
        id: BlockRequestId,
        /// Data engine used by the request.
        mode: BlockTransferMode,
        /// Direction of the block transfer.
        direction: BlockTransferDirection,
    },
    /// The block transfer reached a terminal failure.
    Failed {
        /// Identifier of the failed request.
        id: BlockRequestId,
        /// Data engine used by the request.
        mode: BlockTransferMode,
        /// Direction of the block transfer.
        direction: BlockTransferDirection,
    },
}

impl BlockTransferState {
    /// Returns the request identifier, or `None` while idle.
    pub const fn id(self) -> Option<BlockRequestId> {
        match self {
            Self::Idle => None,
            Self::Submitted { id, .. } | Self::Complete { id, .. } | Self::Failed { id, .. } => {
                Some(id)
            }
        }
    }

    /// Returns the data engine for an active or terminal request.
    pub const fn mode(self) -> Option<BlockTransferMode> {
        match self {
            Self::Idle => None,
            Self::Submitted { mode, .. }
            | Self::Complete { mode, .. }
            | Self::Failed { mode, .. } => Some(mode),
        }
    }

    /// Returns the transfer direction for an active or terminal request.
    pub const fn direction(self) -> Option<BlockTransferDirection> {
        match self {
            Self::Idle => None,
            Self::Submitted { direction, .. }
            | Self::Complete { direction, .. }
            | Self::Failed { direction, .. } => Some(direction),
        }
    }
}

/// Result of advancing a submitted transfer without blocking.
///
/// The state set is deliberately exhaustive so every driver must handle a
/// newly added transition when the shared protocol contract changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockProgress {
    /// The transfer is still in progress.
    Pending,
    /// The transfer reached a terminal completion.
    Complete,
}

/// Direction of a generic SD/MMC data command.
///
/// Marked `#[non_exhaustive]` for forward compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataCommandDirection {
    /// Data moves from the card to the host.
    Read,
    /// Data moves from the host to the card.
    Write,
}

/// Observable state of one protocol data command.
///
/// Marked `#[non_exhaustive]` for forward compatibility.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataCommandState {
    /// No data command is active.
    #[default]
    Idle,
    /// A data command was accepted and is in progress.
    Submitted {
        /// Direction of the data phase.
        direction: DataCommandDirection,
        /// Command index submitted on the CMD line.
        cmd_index: u8,
        /// Data block size in bytes.
        block_size: u32,
        /// Number of data blocks in the command.
        block_count: u32,
    },
}

/// Result of advancing a generic data command without blocking.
///
/// The state set is deliberately exhaustive so callers cannot turn an
/// unrecognized terminal transition into an indefinite wait.
#[derive(Clone, Copy, Debug)]
pub enum DataCommandProgress {
    /// The data command has not reached a terminal state.
    Pending,
    /// The data command completed with the decoded card response.
    Complete(#[doc = "Decoded response returned by the card."] crate::legacy::response::Response),
}

/// Result of advancing a submitted command without blocking.
///
/// The state set is deliberately exhaustive so callers cannot turn an
/// unrecognized terminal transition into an indefinite wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandProgress {
    /// The command has not reached a terminal state.
    Pending,
    /// The command completed.
    Complete,
}

/// Result of advancing a submitted command and harvesting its response when
/// available.
///
/// The state set is deliberately exhaustive; extending the protocol must
/// update every consumer in the same change.
#[derive(Clone, Copy, Debug)]
pub enum CommandResponseProgress {
    /// The command has not reached a terminal state.
    Pending,
    /// The command completed with the decoded card response.
    Complete(#[doc = "Decoded response returned by the card."] crate::legacy::response::Response),
}

/// Generic result of advancing an operation without blocking.
///
/// The state set is deliberately exhaustive; extending the protocol must
/// update every consumer in the same change.
#[derive(Clone, Copy, Debug)]
pub enum OperationProgress<T> {
    /// The operation has not reached a terminal state.
    Pending,
    /// The operation completed with its result.
    Complete(#[doc = "Value produced by the completed operation."] T),
}

impl From<CommandResponseProgress> for OperationProgress<crate::legacy::response::Response> {
    fn from(value: CommandResponseProgress) -> Self {
        match value {
            CommandResponseProgress::Pending => Self::Pending,
            CommandResponseProgress::Complete(response) => Self::Complete(response),
        }
    }
}

impl From<DataCommandProgress> for OperationProgress<crate::legacy::response::Response> {
    fn from(value: DataCommandProgress) -> Self {
        match value {
            DataCommandProgress::Pending => Self::Pending,
            DataCommandProgress::Complete(response) => Self::Complete(response),
        }
    }
}

impl From<BlockProgress> for OperationProgress<()> {
    fn from(value: BlockProgress) -> Self {
        match value {
            BlockProgress::Pending => Self::Pending,
            BlockProgress::Complete => Self::Complete(()),
        }
    }
}
