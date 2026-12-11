use core::cmp;

use super::{
    IvshmemMessageId, IvshmemMessageMeta, IvshmemMessageTransferError, IvshmemSendProgress,
    frame::{FrameSpec, encode_header},
};
use crate::{
    IVSHMEM_MESSAGE_HEADER_SIZE, IVSHMEM_SLOT_FRAGMENT_CAPACITY, ivshmem::IvshmemSlotProducer,
};

/// Stateful nonblocking sender for one direction of an ivshmem channel.
///
/// A sender preserves frame ordering by allowing only one active logical
/// message. Repeated [`Self::try_write`] calls can therefore send messages much
/// larger than the slot ring without allocation. Sending requires exclusive
/// access, and this endpoint is not cloneable.
///
/// ```compile_fail
/// use axivshmem::IvshmemMessageSender;
///
/// fn start_through_shared_reference(sender: &IvshmemMessageSender<'_>) {
///     let _ = sender.start_message(1);
/// }
/// ```
///
/// ```compile_fail
/// use axivshmem::IvshmemMessageSender;
///
/// fn duplicate_sender(sender: IvshmemMessageSender<'_>) {
///     let _second = sender.clone();
/// }
/// ```
pub struct IvshmemMessageSender<'a> {
    producer: IvshmemSlotProducer<'a>,
    state: SendState,
    next_message_id: Option<IvshmemMessageId>,
}

impl<'a> IvshmemMessageSender<'a> {
    pub(crate) const fn new(producer: IvshmemSlotProducer<'a>) -> Self {
        Self {
            producer,
            state: SendState::Idle,
            next_message_id: IvshmemMessageId::new(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn into_slot_producer(self) -> IvshmemSlotProducer<'a> {
        self.producer
    }

    /// Returns the number of slots currently available for publication.
    ///
    /// The sole producer owns these slots until it publishes them; a peer can
    /// only release more capacity. This does not start a message or guarantee
    /// that an identifier remains available. A new message of `len` bytes
    /// needs `max(1, len.div_ceil(IVSHMEM_SLOT_FRAGMENT_CAPACITY))` slots when each
    /// call supplies a full fragment except for the last one. An ivshmem
    /// endpoint whose session is no longer current or whose peer cursor left
    /// the ring window reports zero capacity. Use [`Self::check_health`] to tell
    /// that state apart from a genuinely full ring: the next
    /// [`Self::start_message`] or [`Self::try_write`] reports the concrete
    /// error.
    pub fn available_slots(&self) -> usize {
        self.producer.available_slots().unwrap_or(0)
    }

    /// Reports whether this sender can still publish on its transport.
    ///
    /// An ivshmem lane reports
    /// [`IvshmemMessageTransferError::SessionLost`] after its peer restarted or invalidated
    /// the shared session, and [`IvshmemMessageTransferError::CursorOutOfRange`] when a
    /// shared cursor left the one-ring window. Both are hard errors: the sender
    /// must stop publishing instead of waiting for capacity that never appears.
    pub fn check_health(&self) -> Result<(), IvshmemMessageTransferError> {
        self.producer.check_health()
    }

    /// Returns the slot capacity of the underlying transport ring.
    pub fn capacity(&self) -> usize {
        crate::IVSHMEM_RING_CAPACITY
    }

    /// Starts one logical message and returns its transport identifier.
    ///
    /// This changes only local state. The first slot is published by
    /// [`Self::try_write`]. Application request identifiers must be encoded in
    /// the payload rather than derived from this transport identifier.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemMessageTransferError::SendInProgress`] if a previous message has
    /// not published `LAST` or `ABORT`. Returns
    /// [`IvshmemMessageTransferError::MessageIdExhausted`] after all V1 identifiers have
    /// been assigned.
    pub fn start_message(
        &mut self,
        message_len: u64,
    ) -> Result<IvshmemMessageId, IvshmemMessageTransferError> {
        self.check_health()?;
        if !matches!(self.state, SendState::Idle) {
            return Err(IvshmemMessageTransferError::SendInProgress);
        }

        let message_id = self
            .next_message_id
            .ok_or(IvshmemMessageTransferError::MessageIdExhausted)?;
        self.next_message_id = message_id
            .get()
            .checked_add(1)
            .and_then(IvshmemMessageId::new);
        self.state = SendState::Sending(SendingMessage {
            meta: IvshmemMessageMeta::new(message_id, message_len),
            sent: 0,
            published_any: false,
        });
        Ok(message_id)
    }

    /// Publishes as many complete fragment slots as current ring space allows.
    ///
    /// The returned consumed count identifies the prefix of `input` that the
    /// caller may release. Ring-full backpressure is reported as successful
    /// progress with `complete == false`; no slot is overwritten.
    ///
    /// Empty messages are published by calling this method with `input == []`
    /// after `start_message(0)`.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemMessageTransferError::NoMessageInProgress`] unless
    /// [`Self::start_message`] has started a message. Returns
    /// [`IvshmemMessageTransferError::InputExceedsRemaining`] without publishing input if
    /// the supplied slice is longer than the declared unsent payload. An
    /// ivshmem session reset returns [`IvshmemMessageTransferError::SessionLost`], and an
    /// invalid peer cursor window returns
    /// [`IvshmemMessageTransferError::CursorOutOfRange`].
    pub fn try_write(
        &mut self,
        input: &[u8],
    ) -> Result<IvshmemSendProgress, IvshmemMessageTransferError> {
        let SendState::Sending(mut sending) = self.state else {
            return Err(IvshmemMessageTransferError::NoMessageInProgress);
        };
        let remaining = sending.meta.len() - sending.sent;
        if input.len() as u128 > remaining as u128 {
            return Err(IvshmemMessageTransferError::InputExceedsRemaining {
                remaining,
                provided: input.len(),
            });
        }

        if sending.meta.is_empty() {
            return self.publish_empty_message(sending);
        }

        let mut consumed = 0;
        let mut published_slots = 0;
        while consumed < input.len() {
            let fragment_len = cmp::min(IVSHMEM_SLOT_FRAGMENT_CAPACITY, input.len() - consumed);
            // The `input.len() <= remaining` check above keeps `sent` below
            // the declared message length, so this addition cannot overflow.
            let next_sent = sending.sent + fragment_len as u64;
            let complete = next_sent == sending.meta.len();
            let fragment = &input[consumed..consumed + fragment_len];
            let header = encode_message_header(sending, complete, fragment.len())?;
            match self.producer.try_push_frame(&header, fragment) {
                Ok(()) => {}
                Err(IvshmemMessageTransferError::SlotFull) => break,
                Err(error) => return Err(error),
            }

            sending.sent = next_sent;
            sending.published_any = true;
            consumed += fragment_len;
            published_slots += 1;
            if complete {
                self.state = SendState::Idle;
                return Ok(IvshmemSendProgress::new(consumed, published_slots, true));
            }
        }

        self.state = SendState::Sending(sending);
        Ok(IvshmemSendProgress::new(consumed, published_slots, false))
    }

    /// Aborts the active logical message.
    ///
    /// If no frame has been published, cancellation is local and consumes no
    /// ring space. Otherwise an `ABORT` slot is published so the receiver can
    /// discard its partial message.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemMessageTransferError::NoMessageInProgress`] if the sender is idle,
    /// or [`IvshmemMessageTransferError::SlotFull`] if an `ABORT` slot is required but the
    /// ring is full. A full ring leaves the send active so the caller can retry.
    /// An ivshmem session reset or invalid cursor window returns its explicit
    /// error and also leaves the send active.
    pub fn try_abort(&mut self) -> Result<(), IvshmemMessageTransferError> {
        let SendState::Sending(sending) = self.state else {
            return Err(IvshmemMessageTransferError::NoMessageInProgress);
        };
        if !sending.published_any {
            self.state = SendState::Idle;
            return Ok(());
        }

        let mut header = [0u8; IVSHMEM_MESSAGE_HEADER_SIZE];
        encode_header(
            &mut header,
            FrameSpec {
                message_id: sending.meta.id(),
                message_len: sending.meta.len(),
                first: false,
                last: false,
                abort: true,
            },
            0,
        )?;
        self.producer.try_push_frame(&header, &[])?;
        self.state = SendState::Idle;
        Ok(())
    }

    fn publish_empty_message(
        &mut self,
        sending: SendingMessage,
    ) -> Result<IvshmemSendProgress, IvshmemMessageTransferError> {
        let header = encode_message_header(sending, true, 0)?;
        match self.producer.try_push_frame(&header, &[]) {
            Ok(()) => {}
            Err(IvshmemMessageTransferError::SlotFull) => {
                return Ok(IvshmemSendProgress::new(0, 0, false));
            }
            Err(error) => return Err(error),
        }
        self.state = SendState::Idle;
        Ok(IvshmemSendProgress::new(0, 1, true))
    }
}

fn encode_message_header(
    sending: SendingMessage,
    complete: bool,
    fragment_len: usize,
) -> Result<[u8; IVSHMEM_MESSAGE_HEADER_SIZE], IvshmemMessageTransferError> {
    let mut header = [0u8; IVSHMEM_MESSAGE_HEADER_SIZE];
    encode_header(
        &mut header,
        FrameSpec {
            message_id: sending.meta.id(),
            message_len: sending.meta.len(),
            first: !sending.published_any,
            last: complete,
            abort: false,
        },
        fragment_len,
    )?;
    Ok(header)
}

#[derive(Clone, Copy)]
enum SendState {
    Idle,
    Sending(SendingMessage),
}

#[derive(Clone, Copy)]
struct SendingMessage {
    meta: IvshmemMessageMeta,
    sent: u64,
    published_any: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IVSHMEM_RING_CAPACITY, ivshmem::tests::TestOutputs};

    #[test]
    fn sender_rejects_interleaving_and_exhausts_ids_without_wrapping() {
        let mut outputs = TestOutputs::new();
        let link = outputs.connect();
        let (mut sender, _) = link.left.into_parts();

        sender.next_message_id = IvshmemMessageId::new(u64::MAX);
        let last_id = sender.start_message(1).unwrap();
        assert_eq!(last_id.get(), u64::MAX);
        assert_eq!(
            sender.start_message(1),
            Err(IvshmemMessageTransferError::SendInProgress)
        );
        sender.try_abort().unwrap();
        assert_eq!(
            sender.start_message(1),
            Err(IvshmemMessageTransferError::MessageIdExhausted)
        );
    }

    #[test]
    fn abort_preserves_send_state_when_the_ring_is_full() {
        let mut outputs = TestOutputs::new();
        let link = outputs.connect();
        let (mut sender, _) = link.left.into_parts();
        let payload = [0x5a; IVSHMEM_RING_CAPACITY * IVSHMEM_SLOT_FRAGMENT_CAPACITY];

        sender.start_message((payload.len() + 1) as u64).unwrap();
        let progress = sender.try_write(&payload).unwrap();
        assert_eq!(progress.published_slots(), IVSHMEM_RING_CAPACITY);
        assert!(!progress.is_complete());
        assert_eq!(
            sender.try_abort(),
            Err(IvshmemMessageTransferError::SlotFull)
        );
        assert_eq!(
            sender.start_message(1),
            Err(IvshmemMessageTransferError::SendInProgress)
        );
    }
}
