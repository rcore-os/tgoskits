//! Block request ownership and the single-request split queue policy.

use alloc::sync::Arc;
use core::mem::ManuallyDrop;

use ax_virtio_queue::{Buffer, SplitRing};
use ax_virtio_transport::{Device, Error};
use dma_api::{ContiguousBox, DeviceDma, DmaDirection, InFlightDma};
use rdif_block::{
    BatchSubmitDisposition, BatchSubmitResult, BlkError, CompletedRequest, CompletionSink,
    DeviceInfo, HardwareQueue, OwnedRequest, OwnedRequestBatch, QueueInfo, QueueLimits, RequestId,
    RequestOp, SubmissionSink, validate_owned_request,
};

use super::{Lifecycle, SECTOR_SIZE};

const QUEUE_SIZE: usize = 16;
const HEADER_LEN: usize = 16;
const RESPONSE_LEN: usize = 1;
const RESPONSE_UNWRITTEN: u8 = 3;

/// The queue owner keeps these resources together until reset is confirmed.
struct QueueBacking {
    header: ContiguousBox<[u8; HEADER_LEN]>,
    response: ContiguousBox<u8>,
    ring: SplitRing<QUEUE_SIZE>,
}

pub(super) struct BlockQueue {
    backing: Option<ManuallyDrop<QueueBacking>>,
    pending: Option<PendingRequest>,
    next_id: usize,
    info: QueueInfo,
    dma: DeviceDma,
    lifecycle: Arc<Lifecycle>,
}

impl BlockQueue {
    pub(super) fn new(
        device: &mut Device,
        info: DeviceInfo,
        flush_supported: bool,
        dma: DeviceDma,
        lifecycle: &Arc<Lifecycle>,
    ) -> Result<Self, Error> {
        let header = dma
            .contiguous_box_zero::<[u8; HEADER_LEN]>(DmaDirection::ToDevice)
            .map_err(|_| Error::DmaError)?;
        let response = dma
            .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
            .map_err(|_| Error::DmaError)?;
        let regions = SplitRing::<QUEUE_SIZE>::allocate(device, 0, &dma)?;
        // SAFETY: All resources are allocated before publication. The returned
        // queue only releases ring memory after the control owner confirms
        // reset, including if initialization fails after this point.
        let ring = unsafe { SplitRing::program(device, regions) };
        let mut limits = QueueLimits::simple(SECTOR_SIZE, dma.info());
        limits.supports_flush = flush_supported;
        Ok(Self {
            backing: Some(ManuallyDrop::new(QueueBacking {
                header,
                response,
                ring,
            })),
            pending: None,
            next_id: 0,
            info: QueueInfo {
                id: 0,
                device: info,
                limits,
            },
            dma,
            lifecycle: Arc::clone(lifecycle),
        })
    }
}

impl HardwareQueue for BlockQueue {
    fn id(&self) -> usize {
        self.info.id
    }

    fn info(&self) -> QueueInfo {
        self.info
    }

    fn dma(&self) -> &DeviceDma {
        &self.dma
    }

    fn submit_batch_owned(
        &mut self,
        requests: &mut OwnedRequestBatch,
        sink: &mut dyn SubmissionSink,
    ) -> BatchSubmitResult {
        // Admission validates only the front request. Its DMA does not become
        // reachable until commit, even if the device is already servicing the
        // ring without a doorbell.
        if let Err(error) = self.lifecycle.ensure_running() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        if self.pending.is_some() {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull);
        }
        let Some(request) = requests.front() else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Continue);
        };
        if let Err(error) = validate_owned_request(self.info, &self.dma, request) {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(error));
        }
        let Ok(operation) = self.lifecycle.enter() else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(BlkError::Io));
        };
        let Some(backing) = self.backing.as_mut() else {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::Fatal(BlkError::Io));
        };
        if backing.ring.available_desc() < if request.is_data_op() { 3 } else { 2 } {
            return BatchSubmitResult::new(0, BatchSubmitDisposition::QueueFull);
        }
        let id = RequestId::new(self.next_id);
        let request = requests
            .pop_front()
            .expect("validated front request remains present");
        self.pending = Some(PendingRequest {
            id,
            request: RequestBacking::Staged(request),
        });
        self.next_id = self.next_id.wrapping_add(1);
        let disposition = if requests.front().is_none() {
            BatchSubmitDisposition::Continue
        } else {
            BatchSubmitDisposition::QueueFull
        };
        drop(operation);
        sink.accepted(id);
        BatchSubmitResult::new(1, disposition)
    }

    fn commit_submissions(&mut self) -> Result<(), BlkError> {
        let _operation = self.lifecycle.enter()?;
        let backing = self.backing.as_mut().ok_or(BlkError::Io)?;
        let Some(pending) = self.pending.as_mut() else {
            return Ok(());
        };
        let RequestBacking::Staged(request) = &mut pending.request else {
            return Ok(());
        };
        match backing.publish(request) {
            Ok(published) => {
                pending.request = RequestBacking::Published(published);
                if backing.ring.should_notify() {
                    backing.ring.notify();
                }
                Ok(())
            }
            Err(_) => {
                self.lifecycle.begin_stop();
                Err(BlkError::Io)
            }
        }
    }

    fn drain_completions(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        let operation = self.lifecycle.enter()?;
        let backing = self.backing.as_mut().ok_or(BlkError::Io)?;
        let count = backing.ring.used_count();
        if count == 0 {
            return Ok(());
        }
        let result = match self.pending.as_ref() {
            Some(PendingRequest {
                request: RequestBacking::Published(request),
                ..
            }) if count == 1 => backing.reclaim(request),
            _ => Err(Error::BadQueue),
        };
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                // A malformed used entry does not prove that any live chain
                // completed. Seal the queue and leave its DMA for reset.
                self.lifecycle.begin_stop();
                return Err(BlkError::Io);
            }
        };
        let pending = self.pending.take().expect("reclaimed an owned request");
        // SAFETY: the used entry returned this exact published chain. The
        // queue checked the identifier, topology and maximum writable length.
        let completion = unsafe { pending.complete(result) };
        drop(operation);
        sink.complete(completion);
        Ok(())
    }

    fn shutdown(&mut self, sink: &mut dyn CompletionSink) -> Result<(), BlkError> {
        if !self.lifecycle.stopped() {
            return Err(BlkError::TimedOut);
        }
        self.release_backing();
        if let Some(pending) = self.pending.take() {
            // SAFETY: the confirmed reset revoked the device's access.
            sink.complete(unsafe { pending.complete(Err(BlkError::Io)) });
        }
        Ok(())
    }
}

impl BlockQueue {
    fn release_backing(&mut self) {
        if let Some(backing) = self.backing.take() {
            debug_assert!(self.lifecycle.stopped());
            drop(ManuallyDrop::into_inner(backing));
        }
    }
}

impl Drop for BlockQueue {
    fn drop(&mut self) {
        if self.lifecycle.stopped() {
            self.release_backing();
            if let Some(request) = self.pending.take() {
                // SAFETY: The controller observed the reset proof.
                drop(unsafe { request.complete(Err(BlkError::Io)) });
            }
        } else {
            // ManuallyDrop keeps ring, header, response and DMA capability
            // alive. Dropping a published InFlightDma quarantines its payload;
            // a merely staged request was never given to the device.
            self.lifecycle.begin_stop();
        }
    }
}

impl QueueBacking {
    fn publish(&mut self, request: &mut OwnedRequest) -> Result<Published, Error> {
        let header = request_header(request.op, request.lba)?;
        let writable = if self.ring.legacy() {
            None
        } else {
            Some(writable_bytes(request.op, request.data_len())?)
        };
        self.header.write_cpu(header);
        self.response.write_cpu(RESPONSE_UNWRITTEN);

        let data = request.data.take().map(|data| {
            // SAFETY: The queue holds exclusive ownership and retains the
            // in-flight backing if the descriptor becomes visible.
            unsafe { data.into_in_flight() }
        });
        match self.add_chain(request.op, data.as_ref()) {
            Ok(token) => Ok(Published {
                token,
                writable,
                data,
            }),
            Err(error) => {
                // SAFETY: Failed add never publishes any part of the chain.
                request.data = data.map(|data| unsafe { data.rollback_unpublished() });
                Err(error)
            }
        }
    }

    fn add_chain(&mut self, op: RequestOp, data: Option<&InFlightDma>) -> Result<u16, Error> {
        let header = Buffer::new(self.header.dma_addr(), HEADER_LEN, false)?;
        let response = Buffer::new(self.response.dma_addr(), RESPONSE_LEN, true)?;
        let mut chain = [header, response, response];
        let len = if let Some(data) = data {
            let segment = data.single_segment().ok_or(Error::InvalidParam)?;
            chain[1] = Buffer::new(segment.addr, segment.len.get(), op == RequestOp::Read)?;
            3
        } else {
            2
        };
        // SAFETY: Queue backing holds the header and response; the caller
        // transfers the in-flight data to the pending chain. All DMA comes
        // from the scope that validated the request and allocated this queue.
        unsafe { self.ring.add(&chain[..len]) }
    }

    fn reclaim(&mut self, request: &Published) -> Result<Result<(), BlkError>, Error> {
        let used = self.ring.reclaim(request.token, request.writable)?;
        // Modern devices must cover the last byte (status) and all preceding
        // writable payload. Legacy block ignores the reported used length.
        if request.writable.is_some_and(|writable| used != writable) {
            return Ok(Err(BlkError::Io));
        }
        Ok(request_outcome(self.response.read_cpu()))
    }
}

fn request_header(op: RequestOp, lba: u64) -> Result<[u8; HEADER_LEN], Error> {
    let request_type: u32 = match op {
        RequestOp::Read => 0,
        RequestOp::Write => 1,
        RequestOp::Flush => 4,
        RequestOp::WriteZeroes => return Err(Error::Unsupported),
    };
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&request_type.to_le_bytes());
    // Flush applies to the entire device, regardless of the caller's LBA.
    if op != RequestOp::Flush {
        header[8..].copy_from_slice(&lba.to_le_bytes());
    }
    Ok(header)
}

fn writable_bytes(op: RequestOp, data_len: usize) -> Result<u32, Error> {
    let payload = if op == RequestOp::Read { data_len } else { 0 };
    RESPONSE_LEN
        .checked_add(payload)
        .and_then(|total| u32::try_from(total).ok())
        .ok_or(Error::InvalidParam)
}

fn request_outcome(status: u8) -> Result<(), BlkError> {
    match status {
        0 => Ok(()),
        // I/O error, unsupported reply, unwritten sentinel or unknown status.
        _ => Err(BlkError::Io),
    }
}

struct PendingRequest {
    id: RequestId,
    request: RequestBacking,
}

enum RequestBacking {
    Staged(OwnedRequest),
    Published(Published),
}

struct Published {
    token: u16,
    writable: Option<u32>,
    data: Option<InFlightDma>,
}

impl PendingRequest {
    /// # Safety
    /// Published backing may only be returned after reclaim or a confirmed reset.
    unsafe fn complete(self, result: Result<(), BlkError>) -> CompletedRequest {
        let data = match self.request {
            RequestBacking::Staged(request) => {
                request.data.map(|data| data.complete_without_device())
            }
            RequestBacking::Published(request) => request.data.map(|data| {
                // SAFETY: The caller proved hardware relinquished this backing.
                unsafe { data.complete_after_quiesce() }
            }),
        };
        CompletedRequest::new(self.id, result, data)
    }
}

#[cfg(test)]
mod tests;
