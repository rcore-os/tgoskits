//! Move operations to an exclusive owner and return their results to callers.

use alloc::boxed::Box;

use concurrent_queue::ConcurrentQueue;

use crate::{NetError, NetResult};

type Command<T> = Box<dyn FnOnce(&mut T) + Send>;

pub(crate) struct Commands<T>(ConcurrentQueue<Command<T>>);

impl<T> Commands<T> {
    pub(crate) fn new() -> Self {
        Self(ConcurrentQueue::unbounded())
    }

    pub(crate) fn submit<R: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut T) -> NetResult<R> + Send + 'static,
        schedule: impl FnOnce(),
    ) -> NetResult<R> {
        let (reply, result) = async_channel::bounded(1);
        self.0
            .push(Box::new(move |owner| {
                let _ = reply.try_send(operation(owner));
            }))
            .map_err(|_| NetError::BadState)?;
        schedule();
        ax_task::executor::block_on(result.recv()).map_err(|_| NetError::BadState)?
    }

    pub(crate) fn dispatch(&self, owner: &mut T, budget: usize) -> bool {
        for _ in 0..budget {
            let Ok(command) = self.0.pop() else { break };
            command(owner);
        }
        !self.0.is_empty()
    }

    pub(crate) fn close(&self) {
        // Closing first excludes new submissions. Dropping each queued sender
        // releases its waiting caller, including submissions racing shutdown.
        self.0.close();
        while self.0.pop().is_ok() {}
    }
}
