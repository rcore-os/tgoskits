//! One registration pass per syscall; subsequent wakes only probe candidates.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::time::Duration;

use ax_time::monotonic_time;
use axpoll::{
    IoEvents, Query, Role, Subscription,
    mux::{ReadyQueue, WatchId},
};

use super::normal_events;
use crate::{
    PosixResult,
    imp::{fd_ops::FileLike, wait},
};

pub(super) struct InterestSet {
    deadline: Option<Duration>,
    queue: Arc<ReadyQueue>,
    subscriptions: Vec<Subscription>,
    files: BTreeMap<WatchId, Interest>,
}

struct Interest {
    file: Arc<dyn FileLike>,
    mask: IoEvents,
    index: usize,
}

impl InterestSet {
    pub(super) fn new(deadline: Option<Duration>) -> Self {
        Self {
            deadline,
            queue: ReadyQueue::new(),
            subscriptions: Vec::new(),
            files: BTreeMap::new(),
        }
    }

    pub(super) fn observe(
        &mut self,
        index: usize,
        file: Arc<dyn FileLike>,
        mask: IoEvents,
        may_wait: bool,
    ) -> PosixResult<IoEvents> {
        let channels = normal_events(mask);
        if !may_wait || self.deadline.is_some_and(|end| end <= monotonic_time()) {
            return Ok(normal_events(file.poll_ready(&mut Query::probe(channels))) & mask);
        }

        let id = self
            .queue
            .insert(channels, false, true)
            .map_err(|_| syscalls::Errno::ENOMEM)?;
        let mut q = Query::observe(
            channels,
            Role::Shared,
            false,
            self.queue.target(id),
            &mut self.subscriptions,
        );
        let ready = normal_events(file.poll_ready(&mut q)) & mask;
        q.finish().map_err(|_| syscalls::Errno::ENOMEM)?;
        self.files.insert(id, Interest { file, mask, index });
        self.queue.activate(id, ready);
        Ok(ready)
    }

    pub(super) fn wait(
        self,
        mut report: impl FnMut(usize, IoEvents) -> usize,
    ) -> PosixResult<usize> {
        wait::until(
            self.deadline,
            IoEvents::IN,
            |q| self.queue.watch(q),
            || {
                let mut count = 0;
                for _ in 0..self.queue.len() {
                    let Some(delivery) = self.queue.claim() else {
                        break;
                    };
                    let interest = &self.files[&delivery.id()];
                    let mask = interest.mask;
                    let mut probe = Query::probe(normal_events(mask));
                    let ready = normal_events(interest.file.poll_ready(&mut probe)) & mask;
                    if ready.is_empty() {
                        delivery.discard();
                    } else {
                        count += report(interest.index, ready);
                        delivery.commit();
                    }
                }
                Ok((count != 0).then_some(count))
            },
        )
    }
}
