//! Owned request state and DMA completion handoff.

use alloc::boxed::Box;
use core::ptr::NonNull;

use dma_api::{CompletedDma, InFlightDma, PreparedDma};
use sdmmc_protocol::{
    block::{BlockRequestId, BlockTransferDirection, BlockTransferMode, BlockTransferState},
    error::{Error, Phase},
    response::Response,
};

/// Monotonic identifier assigned to an IDMAC block request.
pub type RequestId = BlockRequestId;

/// Reusable slot that tracks one block request through its IDMAC lifecycle.
#[derive(Default)]
pub struct BlockRequestSlot {
    next: usize,
    state: BlockTransferState,
    completed_dma: Option<CompletedDma>,
}

impl BlockRequestSlot {
    /// Takes the completed DMA mapping associated with the last finished request.
    pub fn take_completed_dma(&mut self) -> Option<CompletedDma> {
        self.completed_dma.take()
    }

    /// Starts a new request and assigns it a wrapping identifier.
    ///
    /// Returns [`Error::UnsupportedCommand`] unless the slot is currently idle.
    pub fn start(
        &mut self,
        mode: BlockTransferMode,
        direction: BlockTransferDirection,
    ) -> Result<RequestId, Error> {
        if !matches!(self.state, BlockTransferState::Idle) {
            return Err(Error::UnsupportedCommand);
        }
        let id = RequestId::new(self.next);
        self.next = self.next.wrapping_add(1);
        self.state = BlockTransferState::Submitted {
            id,
            mode,
            direction,
        };
        Ok(id)
    }

    /// Marks the active request `id` complete and returns the slot to idle.
    ///
    /// Returns [`Error::InvalidArgument`] when `id` does not identify the
    /// request currently stored in the slot.
    pub fn complete(&mut self, id: RequestId) -> Result<(), Error> {
        self.complete_with_dma(id, None)
    }

    pub(super) fn complete_with_dma(
        &mut self,
        id: RequestId,
        completed_dma: Option<CompletedDma>,
    ) -> Result<(), Error> {
        if self.state.id() != Some(id) {
            return Err(Error::InvalidArgument);
        }
        self.state = BlockTransferState::Idle;
        self.completed_dma = completed_dma;
        Ok(())
    }

    /// Returns the current transfer state and identifier, if submitted.
    pub fn state(&self) -> BlockTransferState {
        self.state
    }
}

/// Owned, in-flight DMA-backed block transaction.
pub struct BlockRequest {
    pub(super) inner: BlockRequestKind,
}

pub struct PreparedDmaSubmitError {
    pub error: Error,
    buffer: Box<PreparedDma>,
}

impl PreparedDmaSubmitError {
    pub(super) fn new(error: Error, buffer: PreparedDma) -> Self {
        Self {
            error,
            buffer: Box::new(buffer),
        }
    }

    pub fn into_buffer(self) -> PreparedDma {
        *self.buffer
    }
}

// A request exclusively owns its in-flight DMA mapping. Moving it to a queue
// thread does not grant shared CPU access to the device-owned buffer.
unsafe impl Send for BlockRequest {}

pub(super) enum BlockRequestKind {
    Read {
        id: RequestId,
        buffer: DmaRequestBuffer,
        cmd_index: u8,
        phase: Phase,
        stage: BlockRequestStage,
        stop_after_complete: bool,
        response: Option<Response>,
    },
    Write {
        id: RequestId,
        buffer: DmaRequestBuffer,
        cmd_index: u8,
        phase: Phase,
        stage: BlockRequestStage,
        stop_after_complete: bool,
        response: Option<Response>,
    },
}

pub(super) enum DmaRequestBuffer {
    Bounce {
        buffer: InFlightDma,
        readback: Option<(NonNull<u8>, usize)>,
    },
    Owned(InFlightDma),
}

impl DmaRequestBuffer {
    pub(super) fn complete(self, read: bool) -> Option<CompletedDma> {
        self.finish(read, true)
    }

    pub(super) fn abort(self, read: bool, quiesced: bool) -> Option<CompletedDma> {
        self.finish(read, quiesced)
    }

    fn finish(self, read: bool, quiesced: bool) -> Option<CompletedDma> {
        match self {
            Self::Bounce { buffer, readback } => {
                if !quiesced {
                    let _quarantined = buffer.quarantine();
                    return None;
                }
                if read {
                    let completed = unsafe { buffer.complete_after_quiesce() };
                    if let Some((dst, len)) = readback {
                        completed.copy_to_slice_cpu(unsafe {
                            core::slice::from_raw_parts_mut(dst.as_ptr(), len)
                        });
                    }
                    None
                } else {
                    drop(unsafe { buffer.complete_after_quiesce() });
                    None
                }
            }
            Self::Owned(in_flight) => {
                if !quiesced {
                    let _quarantined = in_flight.quarantine();
                    return None;
                }
                Some(unsafe { in_flight.complete_after_quiesce() })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlockRequestStage {
    Command,
    Data,
    Stop,
}

impl BlockRequest {
    /// Returns the identifier assigned when this request was submitted.
    pub fn id(&self) -> RequestId {
        match &self.inner {
            BlockRequestKind::Read { id, .. } | BlockRequestKind::Write { id, .. } => *id,
        }
    }

    /// Returns the submitted transfer state for this request.
    pub fn state(&self) -> BlockTransferState {
        match &self.inner {
            BlockRequestKind::Read { id, .. } => BlockTransferState::Submitted {
                id: *id,
                mode: BlockTransferMode::Dma,
                direction: BlockTransferDirection::Read,
            },
            BlockRequestKind::Write { id, .. } => BlockTransferState::Submitted {
                id: *id,
                mode: BlockTransferMode::Dma,
                direction: BlockTransferDirection::Write,
            },
        }
    }

    pub(super) fn response(&self) -> Option<Response> {
        match &self.inner {
            BlockRequestKind::Read { response, .. } | BlockRequestKind::Write { response, .. } => {
                *response
            }
        }
    }
}
