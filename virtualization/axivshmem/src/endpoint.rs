//! Channel endpoints encoding the single-producer, single-consumer contract.
//!
//! Every direction is SPSC. Message operations require `&mut self`, and
//! endpoint types are not `Clone`, so safe code cannot drive one direction
//! concurrently. The caller of `IvshmemMessagePort::attach` guarantees that
//! each local output region has one writer.

use crate::{
    ivshmem::{IvshmemSessionGuard, IvshmemSlotConsumer, IvshmemSlotProducer},
    message::{IvshmemMessageReceiver, IvshmemMessageSender},
};

/// The message sender and receiver owned by one side of an ivshmem channel.
///
/// Consume this value with [`Self::into_parts`] before moving the two endpoints
/// into independent sender and receiver tasks.
pub struct IvshmemEndpoints<'a> {
    sender: IvshmemMessageSender<'a>,
    receiver: IvshmemMessageReceiver<'a>,
}

impl<'a> IvshmemEndpoints<'a> {
    pub(crate) const fn new(session: IvshmemSessionGuard<'a>) -> Self {
        Self {
            sender: IvshmemMessageSender::new(IvshmemSlotProducer::new(session)),
            receiver: IvshmemMessageReceiver::new(IvshmemSlotConsumer::new(session)),
        }
    }

    /// Separates the full-duplex endpoints for independent tasks.
    pub fn into_parts(self) -> (IvshmemMessageSender<'a>, IvshmemMessageReceiver<'a>) {
        (self.sender, self.receiver)
    }
}
