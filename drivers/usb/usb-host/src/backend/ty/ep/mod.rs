use alloc::{boxed::Box, sync::Arc};
use core::{
    any::Any,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use ax_sync::RawSpinLock;
#[cfg(any(kmod, umod))]
use usb_if::endpoint::TransferStatus;
use usb_if::{
    descriptor::EndpointType,
    endpoint::{EndpointInfo, RequestId, TransferCompletion, TransferRequest},
    err::TransferError,
};

#[cfg(any(kmod, umod))]
use super::transfer::Transfer;

mod ctrl;

pub(crate) trait EndpointOp: Send + Any + 'static {
    fn submit_request(&mut self, request: TransferRequest) -> Result<RequestId, TransferError>;

    fn reclaim_request(
        &mut self,
        id: RequestId,
    ) -> Option<Result<TransferCompletion, TransferError>>;

    fn register_waker(&self, id: RequestId, cx: &mut Context<'_>);

    fn cancel_request(&mut self, _id: RequestId) -> Result<(), TransferError> {
        Err(TransferError::NotSupported)
    }

    fn reset(&mut self) -> EndpointResetFuture {
        Box::pin(async { Err(TransferError::NotSupported) })
    }
}

pub type EndpointResetFuture =
    Pin<Box<dyn Future<Output = Result<(), TransferError>> + Send + 'static>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EndpointLifecycle {
    Active,
    Revoked,
    Disconnected,
}

struct EndpointInner {
    raw: Box<dyn EndpointOp>,
    lifecycle: EndpointLifecycle,
}

/// Cloneable capability for one USB endpoint in an active interface configuration.
///
/// Clones share the underlying endpoint state. Revoking the endpoint or
/// disconnecting its device invalidates every clone for new submissions.
#[derive(Clone)]
pub struct EndpointHandle {
    info: EndpointInfo,
    inner: Arc<RawSpinLock<EndpointInner>>,
}

impl EndpointHandle {
    #[cfg(any(kmod, umod))]
    pub(crate) fn new(info: EndpointInfo, raw: impl EndpointOp) -> Self {
        Self {
            info,
            inner: Arc::new(RawSpinLock::new_initialized(EndpointInner {
                raw: Box::new(raw),
                lifecycle: EndpointLifecycle::Active,
            })),
        }
    }

    /// Returns the endpoint's descriptor-derived transfer configuration.
    pub fn info(&self) -> EndpointInfo {
        self.info
    }

    /// Submits a transfer request to the endpoint.
    ///
    /// Returns a [`RequestId`] for completion polling, or an error if the
    /// request type does not match the endpoint, the endpoint was revoked, or
    /// the device disconnected.
    pub fn submit(&self, request: TransferRequest) -> Result<RequestId, TransferError> {
        self.validate_request(&request)?;
        let mut inner = self.inner.lock();
        match inner.lifecycle {
            EndpointLifecycle::Active => inner.raw.submit_request(request),
            EndpointLifecycle::Revoked => Err(TransferError::EndpointRevoked),
            EndpointLifecycle::Disconnected => Err(TransferError::Disconnected),
        }
    }

    /// Claims a completed request without blocking.
    ///
    /// Returns `Ok(None)` while the request is still pending, `Ok(Some(_))` once
    /// complete, or the transfer error reported by the backend.
    pub fn reclaim(&self, id: RequestId) -> Result<Option<TransferCompletion>, TransferError> {
        match self.inner.lock().raw.reclaim_request(id) {
            Some(result) => result.map(Some),
            None => Ok(None),
        }
    }

    /// Polls a request for completion and registers `cx`'s waker when it is pending.
    ///
    /// Returns `Poll::Ready` with the completion or error, or `Poll::Pending`
    /// after rechecking the backend following waker registration.
    pub fn poll_request(
        &self,
        id: RequestId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<TransferCompletion, TransferError>> {
        let mut inner = self.inner.lock();
        match inner.raw.reclaim_request(id) {
            Some(res) => Poll::Ready(res),
            None => {
                inner.raw.register_waker(id, cx);
                match inner.raw.reclaim_request(id) {
                    Some(res) => Poll::Ready(res),
                    None => Poll::Pending,
                }
            }
        }
    }

    /// Requests cancellation of a submitted transfer.
    ///
    /// Backends that do not implement cancellation return
    /// [`TransferError::NotSupported`].
    pub fn cancel(&self, id: RequestId) -> Result<(), TransferError> {
        self.inner.lock().raw.cancel_request(id)
    }

    /// Resets host-controller state for this endpoint after a successful
    /// `CLEAR_FEATURE(ENDPOINT_HALT)` request.
    pub fn reset(&self) -> EndpointResetFuture {
        self.inner.lock().raw.reset()
    }

    /// Submits a transfer and awaits its completion.
    ///
    /// Returns the completion record or a submission, completion, or transfer
    /// error. Dropping the future does not cancel an already submitted request.
    pub async fn wait(
        &self,
        request: TransferRequest,
    ) -> Result<TransferCompletion, TransferError> {
        let id = self.submit(request)?;
        EndpointRequestFuture { id, endpoint: self }.await
    }

    #[allow(unused)]
    pub(crate) fn with_raw_mut<T: EndpointOp, R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut inner = self.inner.lock();
        let d = inner.raw.as_mut() as &mut dyn Any;
        f(d.downcast_mut::<T>()
            .expect("EndpointHandle downcast_mut failed"))
    }

    pub(crate) fn revoke(&self) {
        self.inner.lock().lifecycle = EndpointLifecycle::Revoked;
    }

    pub(crate) fn disconnect(&self) {
        self.inner.lock().lifecycle = EndpointLifecycle::Disconnected;
    }

    pub(crate) fn reactivate(&self) {
        self.inner.lock().lifecycle = EndpointLifecycle::Active;
    }

    fn validate_request(&self, request: &TransferRequest) -> Result<(), TransferError> {
        let request_type = match request {
            TransferRequest::Control { .. } => EndpointType::Control,
            TransferRequest::Bulk { .. } => EndpointType::Bulk,
            TransferRequest::Interrupt { .. } => EndpointType::Interrupt,
            TransferRequest::Isochronous { .. } => EndpointType::Isochronous,
        };
        if request_type == self.info.transfer_type {
            Ok(())
        } else {
            Err(TransferError::InvalidEndpoint)
        }
    }
}

struct EndpointRequestFuture<'a> {
    id: RequestId,
    endpoint: &'a EndpointHandle,
}

impl Future for EndpointRequestFuture<'_> {
    type Output = Result<TransferCompletion, TransferError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.endpoint.poll_request(this.id, cx)
    }
}

#[cfg(any(kmod, umod))]
pub(crate) fn transfer_to_completion(id: RequestId, transfer: Transfer) -> TransferCompletion {
    TransferCompletion {
        request_id: id,
        status: TransferStatus::Completed,
        actual_length: transfer.transfer_len,
        iso_packets: transfer.iso_packets,
    }
}
