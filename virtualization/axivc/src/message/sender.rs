use core::cmp;

use super::{
    IvcMessageError, IvcMessageId, IvcMessageMeta, IvcSendProgress,
    frame::{FrameSpec, encode_header},
};
use crate::{
    IVC_MESSAGE_HEADER_SIZE, IVC_SLOT_FRAGMENT_CAPACITY,
    endpoint::{IvcSlotProducer, slot_error},
    ring::IvcSlotError,
};

/// Stateful nonblocking sender for one direction of an IVC channel.
///
/// A sender preserves frame ordering by allowing only one active logical
/// message. Repeated [`Self::try_write`] calls can therefore send messages much
/// larger than the slot ring without allocation. Sending requires exclusive
/// access, and this endpoint is not cloneable.
///
/// ```compile_fail
/// use axivc::IvcMessageSender;
///
/// fn start_through_shared_reference(sender: &IvcMessageSender<'_>) {
///     let _ = sender.start_message(1);
/// }
/// ```
///
/// ```compile_fail
/// use axivc::IvcMessageSender;
///
/// fn duplicate_sender(sender: IvcMessageSender<'_>) {
///     let _second = sender.clone();
/// }
/// ```
pub struct IvcMessageSender<'a> {
    producer: IvcSlotProducer<'a>,
    state: SendState,
    next_message_id: Option<IvcMessageId>,
}

impl<'a> IvcMessageSender<'a> {
    pub(crate) const fn new(producer: IvcSlotProducer<'a>) -> Self {
        Self {
            producer,
            state: SendState::Idle,
            next_message_id: IvcMessageId::new(1),
        }
    }

    /// Returns the number of slots currently available for publication.
    ///
    /// The sole producer owns these slots until it publishes them; a peer can
    /// only release more capacity. This does not start a message or guarantee
    /// that an identifier remains available. A new message of `len` bytes
    /// needs `max(1, len.div_ceil(IVC_SLOT_FRAGMENT_CAPACITY))` slots when each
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
    /// A ring transport is always healthy. An ivshmem lane reports
    /// [`IvcMessageError::SessionLost`] after its peer restarted or invalidated
    /// the shared session, and [`IvcMessageError::CursorOutOfRange`] when a
    /// shared cursor left the one-ring window. Both are hard errors: the sender
    /// must stop publishing instead of waiting for capacity that never appears.
    pub fn check_health(&self) -> Result<(), IvcMessageError> {
        self.producer.check_health().map_err(slot_error)
    }

    /// Returns the slot capacity of the underlying transport ring.
    pub fn capacity(&self) -> usize {
        self.producer.capacity()
    }

    /// Starts one logical message and returns its transport identifier.
    ///
    /// This changes only local state. The first slot is published by
    /// [`Self::try_write`]. Application request identifiers must be encoded in
    /// the payload rather than derived from this transport identifier.
    ///
    /// # Errors
    ///
    /// Returns [`IvcMessageError::SendInProgress`] if a previous message has
    /// not published `LAST` or `ABORT`. Returns
    /// [`IvcMessageError::MessageIdExhausted`] after all V1 identifiers have
    /// been assigned.
    pub fn start_message(&mut self, message_len: u64) -> Result<IvcMessageId, IvcMessageError> {
        self.check_health()?;
        if !matches!(self.state, SendState::Idle) {
            return Err(IvcMessageError::SendInProgress);
        }

        let message_id = self
            .next_message_id
            .ok_or(IvcMessageError::MessageIdExhausted)?;
        self.next_message_id = message_id.get().checked_add(1).and_then(IvcMessageId::new);
        self.state = SendState::Sending(SendingMessage {
            meta: IvcMessageMeta::new(message_id, message_len),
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
    /// Returns [`IvcMessageError::NoMessageInProgress`] unless
    /// [`Self::start_message`] has started a message. Returns
    /// [`IvcMessageError::InputExceedsRemaining`] without publishing input if
    /// the supplied slice is longer than the declared unsent payload. An
    /// ivshmem session reset returns [`IvcMessageError::SessionLost`], and an
    /// invalid peer cursor window returns
    /// [`IvcMessageError::CursorOutOfRange`].
    pub fn try_write(&mut self, input: &[u8]) -> Result<IvcSendProgress, IvcMessageError> {
        let SendState::Sending(mut sending) = self.state else {
            return Err(IvcMessageError::NoMessageInProgress);
        };
        let remaining = sending.meta.len() - sending.sent;
        if input.len() as u128 > remaining as u128 {
            return Err(IvcMessageError::InputExceedsRemaining {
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
            let fragment_len = cmp::min(IVC_SLOT_FRAGMENT_CAPACITY, input.len() - consumed);
            // The `input.len() <= remaining` check above keeps `sent` below
            // the declared message length, so this addition cannot overflow.
            let next_sent = sending.sent + fragment_len as u64;
            let complete = next_sent == sending.meta.len();
            let fragment = &input[consumed..consumed + fragment_len];
            let header = encode_message_header(sending, complete, fragment.len())?;
            match self.producer.try_push_frame(&header, fragment) {
                Ok(()) => {}
                Err(IvcSlotError::Full) => break,
                Err(error) => return Err(slot_error(error)),
            }

            sending.sent = next_sent;
            sending.published_any = true;
            consumed += fragment_len;
            published_slots += 1;
            if complete {
                self.state = SendState::Idle;
                return Ok(IvcSendProgress::new(consumed, published_slots, true));
            }
        }

        self.state = SendState::Sending(sending);
        Ok(IvcSendProgress::new(consumed, published_slots, false))
    }

    /// Aborts the active logical message.
    ///
    /// If no frame has been published, cancellation is local and consumes no
    /// ring space. Otherwise an `ABORT` slot is published so the receiver can
    /// discard its partial message.
    ///
    /// # Errors
    ///
    /// Returns [`IvcMessageError::NoMessageInProgress`] if the sender is idle,
    /// or [`IvcMessageError::SlotFull`] if an `ABORT` slot is required but the
    /// ring is full. A full ring leaves the send active so the caller can retry.
    /// An ivshmem session reset or invalid cursor window returns its explicit
    /// error and also leaves the send active.
    pub fn try_abort(&mut self) -> Result<(), IvcMessageError> {
        let SendState::Sending(sending) = self.state else {
            return Err(IvcMessageError::NoMessageInProgress);
        };
        if !sending.published_any {
            self.state = SendState::Idle;
            return Ok(());
        }

        let mut header = [0u8; IVC_MESSAGE_HEADER_SIZE];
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
        self.producer
            .try_push_frame(&header, &[])
            .map_err(slot_error)?;
        self.state = SendState::Idle;
        Ok(())
    }

    fn publish_empty_message(
        &mut self,
        sending: SendingMessage,
    ) -> Result<IvcSendProgress, IvcMessageError> {
        let header = encode_message_header(sending, true, 0)?;
        match self.producer.try_push_frame(&header, &[]) {
            Ok(()) => {}
            Err(IvcSlotError::Full) => return Ok(IvcSendProgress::new(0, 0, false)),
            Err(error) => return Err(slot_error(error)),
        }
        self.state = SendState::Idle;
        Ok(IvcSendProgress::new(0, 1, true))
    }
}

fn encode_message_header(
    sending: SendingMessage,
    complete: bool,
    fragment_len: usize,
) -> Result<[u8; IVC_MESSAGE_HEADER_SIZE], IvcMessageError> {
    let mut header = [0u8; IVC_MESSAGE_HEADER_SIZE];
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
    meta: IvcMessageMeta,
    sent: u64,
    published_any: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        IVC_RING_CAPACITY,
        ring::{IvcRingDirection, new_ring_for_test},
    };

    #[test]
    fn sender_rejects_interleaving_and_exhausts_ids_without_wrapping() {
        let ring = new_ring_for_test();
        ring.initialize(IvcRingDirection::PublisherToSubscriber);
        let mut sender = IvcMessageSender::new(IvcSlotProducer::new(&ring));

        sender.next_message_id = IvcMessageId::new(u64::MAX);
        let last_id = sender.start_message(1).unwrap();
        assert_eq!(last_id.get(), u64::MAX);
        assert_eq!(
            sender.start_message(1),
            Err(IvcMessageError::SendInProgress)
        );
        sender.try_abort().unwrap();
        assert_eq!(
            sender.start_message(1),
            Err(IvcMessageError::MessageIdExhausted)
        );
    }

    #[test]
    fn abort_preserves_send_state_when_the_ring_is_full() {
        let ring = new_ring_for_test();
        ring.initialize(IvcRingDirection::PublisherToSubscriber);
        let mut sender = IvcMessageSender::new(IvcSlotProducer::new(&ring));
        let payload = [0x5a; IVC_RING_CAPACITY * IVC_SLOT_FRAGMENT_CAPACITY];

        sender.start_message((payload.len() + 1) as u64).unwrap();
        let progress = sender.try_write(&payload).unwrap();
        assert_eq!(progress.published_slots(), IVC_RING_CAPACITY);
        assert!(!progress.is_complete());
        assert_eq!(sender.try_abort(), Err(IvcMessageError::SlotFull));
        assert_eq!(
            sender.start_message(1),
            Err(IvcMessageError::SendInProgress)
        );
    }
}
