//! Owned I/O. Tokens are unique for the lifetime of a stack. The caller
//! recovers the original buffers on cancellation, timeout or rejection.
use ax_operation::{Submission, SubmitError};

use super::*;

#[derive(Debug)]
pub enum Request {
    Connect {
        id: SocketId,
        src: IpAddr,
        dst: SocketAddr,
    },
    Send {
        id: SocketId,
        data: Vec<u8>,
        src: IpAddr,
        dst: Option<SocketAddr>,
    },
    Receive {
        id: SocketId,
        buffer: Vec<u8>,
        peek: bool,
    },
    Accept {
        id: SocketId,
    },
}

#[derive(Debug)]
pub enum Outcome {
    Connected,
    Sent(usize),
    Received(Received, Vec<u8>),
    Accepted(SocketId),
}

/// Opaque stack-local generation. The allocator stops before wrapping, so
/// even a late cancellation cannot refer to a reused request slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct RequestId(u64);

pub type Completion = Result<Outcome, (Request, Error)>;
pub type SubmitResult = Result<Submission<Outcome, RequestId>, SubmitError<Request, Error>>;

struct Pending {
    request: Request,
    deadline: Option<u64>,
}

#[derive(Default)]
pub(super) struct Queue {
    sequence: u64,
    waiting: BTreeMap<RequestId, Pending>,
    completed: BTreeMap<RequestId, Completion>,
    deadlines: BTreeSet<(u64, RequestId)>,
    by_socket: BTreeMap<SocketId, BTreeSet<RequestId>>,
    runnable: BTreeSet<RequestId>,
}

impl Queue {
    pub(super) fn notify(&mut self, id: SocketId) {
        if let Some(ids) = self.by_socket.get(&id) {
            self.runnable.extend(ids);
        }
    }

    fn remove(&mut self, token: RequestId) -> Option<Pending> {
        let pending = self.waiting.remove(&token)?;
        let id = pending.request.socket();
        if let Some(deadline) = pending.deadline {
            self.deadlines.remove(&(deadline, token));
        }
        self.runnable.remove(&token);
        if let Some(ids) = self.by_socket.get_mut(&id) {
            ids.remove(&token);
            if ids.is_empty() {
                self.by_socket.remove(&id);
            }
        }
        Some(pending)
    }
}

impl Request {
    fn socket(&self) -> SocketId {
        match self {
            Self::Send { id, .. }
            | Self::Receive { id, .. }
            | Self::Accept { id }
            | Self::Connect { id, .. } => *id,
        }
    }

    fn execute(&mut self, stack: &mut Stack, first: bool, hop_limit: Option<u8>) -> R<Outcome> {
        #[cfg(feature = "tcp")]
        if stack.get(self.socket())?.detached {
            return Err(Error::Closed);
        }
        match self {
            Self::Connect { id, src, dst } => {
                if first {
                    stack.connect(*id, *src, *dst)?;
                }
                let ready = stack.readiness(*id)?;
                if let Some(error) = ready.error {
                    Err(error)
                } else if ready.connected {
                    Ok(Outcome::Connected)
                } else if ready.closed {
                    Err(Error::Closed)
                } else {
                    Err(Error::WouldBlock)
                }
            }
            Self::Send { id, data, src, dst } => stack
                .send_with_hop_limit(*id, data, *src, *dst, hop_limit)
                .map(Outcome::Sent),
            Self::Receive { id, buffer, peek } => {
                let meta = stack.peek(*id, buffer)?;
                if !*peek && (meta.len != 0 || !stack.get(*id)?.packets.is_empty()) {
                    stack.consume(*id, meta.len)?
                }
                Ok(Outcome::Received(meta, core::mem::take(buffer)))
            }
            #[cfg(not(feature = "tcp"))]
            Self::Accept { .. } => Err(Error::Unsupported),
            #[cfg(feature = "tcp")]
            Self::Accept { id } => stack.accept(*id).map(Outcome::Accepted),
        }
    }
}

impl Stack {
    /// Execute the same operation without transferring it to the pending
    /// queue. A nonblocking caller can retain its own waiter and buffer. TCP
    /// open always uses submit because it must outlive the initial call.
    pub fn try_submit(&mut self, request: Request) -> Completion {
        self.try_submit_with_hop_limit(request, None)
    }

    /// A per-datagram hop limit overrides the socket default for this send
    /// only. A rejected operation leaves the configured socket unchanged.
    pub fn try_submit_with_hop_limit(
        &mut self,
        mut request: Request,
        hop_limit: Option<u8>,
    ) -> Completion {
        if hop_limit.is_some() && !matches!(request, Request::Send { .. }) {
            return Err((request, Error::Invalid));
        }
        if let Request::Connect { id, .. } = request
            && self.get(id).is_ok_and(|s| s.kind == Kind::Tcp)
        {
            return Err((request, Error::WouldBlock));
        }
        request
            .execute(self, true, hop_limit)
            .map_err(|error| (request, error))
    }

    pub fn submit(&mut self, request: Request) -> SubmitResult {
        self.submit_until(request, None)
    }

    /// A deadline is absolute, in the same monotonic milliseconds as advance.
    /// Once accepted, the operation has exactly one terminal owner: cancel
    /// wins while pending, otherwise the completion must be collected.
    pub fn submit_until(&mut self, mut request: Request, deadline: Option<u64>) -> SubmitResult {
        if deadline.is_some_and(|t| t <= self.now) {
            return Err(SubmitError::Rejected {
                request,
                error: Error::TimedOut,
            });
        }
        if self.requests.waiting.len() + self.requests.completed.len() >= self.config.queue
            || self.requests.sequence == u64::MAX
        {
            return Err(SubmitError::Busy(request));
        }
        match request.execute(self, true, None) {
            Ok(outcome) => Ok(Submission::Complete(outcome)),
            Err(Error::WouldBlock) => {
                self.requests.sequence += 1;
                let token = RequestId(self.requests.sequence);
                self.requests
                    .by_socket
                    .entry(request.socket())
                    .or_default()
                    .insert(token);
                if let Some(at) = deadline {
                    self.requests.deadlines.insert((at, token));
                }
                self.requests
                    .waiting
                    .insert(token, Pending { request, deadline });
                Ok(Submission::Pending(token))
            }
            Err(error) => Err(SubmitError::Rejected { request, error }),
        }
    }

    fn abort_connect(&mut self, request: &Request) {
        #[cfg(feature = "tcp")]
        if let Request::Connect { id, .. } = request {
            self.abort_open(*id);
        }
        #[cfg(not(feature = "tcp"))]
        let _ = request;
    }

    pub fn cancel(&mut self, token: RequestId) -> Option<Request> {
        let request = self.requests.remove(token)?.request;
        self.abort_connect(&request);
        Some(request)
    }

    pub fn take_completion(&mut self, token: RequestId) -> Option<Completion> {
        self.requests.completed.remove(&token)
    }

    pub fn pop_completion(&mut self) -> Option<(RequestId, Completion)> {
        self.requests.completed.pop_first()
    }

    pub(super) fn service_requests(&mut self, budget: usize) -> usize {
        for used in 0..budget {
            let expired = self
                .requests
                .deadlines
                .first()
                .filter(|(at, _)| *at <= self.now)
                .map(|&(_, token)| token);
            let Some(token) = expired.or_else(|| self.requests.runnable.pop_first()) else {
                return used;
            };
            let mut pending = self.requests.waiting.remove(&token).unwrap();
            let id = pending.request.socket();
            let result = if expired.is_some() {
                self.abort_connect(&pending.request);
                Err(Error::TimedOut)
            } else {
                pending.request.execute(self, false, None)
            };
            self.requests.waiting.insert(token, pending);
            if matches!(result, Err(Error::WouldBlock)) {
                continue;
            }
            let pending = self.requests.remove(token).unwrap();
            let completion = result.map_err(|error| (pending.request, error));
            self.events.insert(id);
            self.requests.completed.insert(token, completion);
        }
        budget
    }

    pub(super) fn request_deadline(&self) -> Option<u64> {
        if self.requests.runnable.is_empty() {
            self.requests.deadlines.first().map(|&(at, _)| at)
        } else {
            Some(self.now)
        }
    }
}
