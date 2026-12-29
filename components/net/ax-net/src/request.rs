//! Owned I/O. A token belongs to this stack until cancelled or collected.
use ax_operation::{Submission, SubmitError};

use super::*;

#[derive(Debug)]
pub enum Request {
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
    Sent(usize),
    Received(Received, Vec<u8>),
    Accepted(SocketId),
}

type Completion = Result<Outcome, (Request, Error)>;

#[derive(Default)]
pub(super) struct Queue {
    sequence: u64,
    waiting: VecDeque<(u64, Request)>,
    completed: BTreeMap<u64, Completion>,
}

impl Request {
    fn socket(&self) -> SocketId {
        match self {
            Self::Send { id, .. } | Self::Receive { id, .. } | Self::Accept { id } => *id,
        }
    }

    fn execute(&mut self, stack: &mut Stack) -> R<Outcome> {
        #[cfg(feature = "tcp")]
        if stack.get(self.socket())?.detached {
            return Err(Error::Closed);
        }
        match self {
            Self::Send { id, data, src, dst } => {
                stack.send(*id, data, *src, *dst).map(Outcome::Sent)
            }
            Self::Receive { id, buffer, peek } => {
                let meta = stack.peek(*id, buffer)?;
                if !*peek {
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
    pub fn submit(
        &mut self,
        mut request: Request,
    ) -> Result<Submission<Outcome, u64>, SubmitError<Request, Error>> {
        if self.requests.waiting.len() + self.requests.completed.len() >= self.config.queue
            || self.requests.sequence == u64::MAX
        {
            return Err(SubmitError::Busy(request));
        }
        match request.execute(self) {
            Ok(outcome) => Ok(Submission::Complete(outcome)),
            Err(Error::WouldBlock) => {
                self.requests.sequence += 1;
                let token = self.requests.sequence;
                self.requests.waiting.push_back((token, request));
                Ok(Submission::Pending(token))
            }
            Err(error) => Err(SubmitError::Rejected { request, error }),
        }
    }

    pub fn cancel(&mut self, token: u64) -> Option<Request> {
        let i = self
            .requests
            .waiting
            .iter()
            .position(|(t, _)| *t == token)?;
        self.requests.waiting.remove(i).map(|(_, r)| r)
    }

    pub fn take_completion(&mut self, token: u64) -> Option<Completion> {
        self.requests.completed.remove(&token)
    }

    pub(super) fn service_requests(&mut self, budget: usize) -> usize {
        let n = budget.min(self.requests.waiting.len());
        for _ in 0..n {
            let (token, mut req) = self.requests.waiting.pop_front().unwrap();
            let id = req.socket();
            let result = match req.execute(self) {
                Ok(value) => Ok(value),
                Err(Error::WouldBlock) => {
                    self.requests.waiting.push_back((token, req));
                    continue;
                }
                Err(e) => Err((req, e)),
            };
            self.events.insert(id);
            self.requests.completed.insert(token, result);
        }
        n
    }

    pub(super) fn request_deadline(&self) -> Option<u64> {
        self.requests
            .waiting
            .iter()
            .any(|(_, req)| {
                self.readiness(req.socket())
                    .map_or(true, |ready| match req {
                        Request::Send { .. } => ready.writable || ready.closed,
                        _ => ready.readable || ready.closed,
                    })
            })
            .then_some(self.now)
    }
}
