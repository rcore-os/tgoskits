//! Negotiated direct-payload descriptors for one ivshmem Message V1 lane.
//!
//! The extension uses four native-header words at bytes 64..76. It is never
//! inspected unless both peers negotiated
//! [`IvshmemFeatures::PAYLOAD_DESCRIPTOR`]. Payload bytes start after the fixed
//! [`IVSHMEM_LANE_PAYLOAD_OFFSET`] reservation and stay within the lengths
//! retained by [`IvshmemMessagePort::attach`].

use core::{marker::PhantomData, mem::offset_of, num::NonZeroU32, sync::atomic::Ordering};

use thiserror::Error;

use super::{
    IVSHMEM_LANE_PAYLOAD_OFFSET, IvshmemFeatures, IvshmemMessageError, IvshmemMessageHeaderLayout,
    IvshmemMessagePort, IvshmemSessionState,
};
use crate::{IvshmemPayloadDescriptor, IvshmemPayloadDescriptorError};

/// Errors from the negotiated direct-payload transport.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum IvshmemPayloadError {
    /// The base ivshmem transport rejected the operation.
    #[error(transparent)]
    Message(#[from] IvshmemMessageError),
    /// The payload range descriptor was invalid.
    #[error(transparent)]
    Descriptor(#[from] IvshmemPayloadDescriptorError),
    /// The base ivshmem session is not ready.
    #[error("the ivshmem payload session is not ready: {state:?}")]
    NotReady {
        /// Current base-session state.
        state: IvshmemSessionState,
    },
    /// The base-session incarnation changed.
    #[error("the ivshmem payload session changed")]
    SessionChanged,
    /// Direct payloads were not negotiated by both peers.
    #[error("direct payloads were not negotiated")]
    FeatureNotNegotiated,
    /// An attached output does not reach the fixed payload-window offset.
    #[error("payload output is too small: local={local}, peer={peer}, required={required}")]
    WindowTooSmall {
        /// Local attached output length.
        local: usize,
        /// Peer attached output length.
        peer: usize,
        /// Prefix reserved before payload bytes.
        required: usize,
    },
    /// The previous outgoing sequence has not been acknowledged.
    #[error("payload sequence {sequence} is still awaiting acknowledgement")]
    Busy {
        /// Current unacknowledged sequence.
        sequence: u32,
    },
    /// The non-wrapping sequence space is exhausted.
    #[error("payload sequence space is exhausted at {sequence}")]
    SequenceExhausted {
        /// Last sequence stored by this side.
        sequence: u32,
    },
    /// The peer published a sequence other than the next expected value.
    #[error("expected payload sequence {expected}, observed {actual}")]
    InvalidSequence {
        /// Required next sequence.
        expected: u32,
        /// Sequence observed in the peer header.
        actual: u32,
    },
    /// A release token belongs to another session or payload.
    #[error("payload release token is stale or foreign")]
    StaleToken,
    /// A payload address calculation overflowed.
    #[error("payload address calculation overflowed")]
    AddressOverflow,
    /// A bounded access exceeded this writer's or view's descriptor range.
    #[error("payload access offset={offset}, len={len} exceeds the {capacity}-byte payload")]
    OutOfBounds {
        /// Payload-window-relative byte offset of the access.
        offset: usize,
        /// Access length in bytes.
        len: usize,
        /// Payload length reserved by the descriptor.
        capacity: usize,
    },
}

/// Metadata for one checked direct-payload descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemPayloadMetadata {
    descriptor: IvshmemPayloadDescriptor,
    sequence: u32,
    local_incarnation: NonZeroU32,
    peer_incarnation: NonZeroU32,
}

impl IvshmemPayloadMetadata {
    /// Returns the checked payload-window-relative descriptor.
    pub const fn descriptor(self) -> IvshmemPayloadDescriptor {
        self.descriptor
    }

    /// Returns the descriptor sequence.
    pub const fn sequence(self) -> u32 {
        self.sequence
    }

    /// Returns the local incarnation captured by this transfer.
    pub const fn local_incarnation(self) -> NonZeroU32 {
        self.local_incarnation
    }

    /// Returns the peer incarnation captured by this transfer.
    pub const fn peer_incarnation(self) -> NonZeroU32 {
        self.peer_incarnation
    }
}

/// A re-openable direct-payload view of the port's own attached window.
///
/// This value stores only immutable window metadata. Payload operations borrow
/// the owning [`IvshmemMessagePort`] mutably for each call, so a caller such as
/// a unified ivshmem session can keep this value beside the port without creating
/// a permanently self-referential borrow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemPayloadSession<'a> {
    local_base: usize,
    peer_base: usize,
    available: usize,
    local_incarnation: NonZeroU32,
    peer_incarnation: NonZeroU32,
    _mapping: PhantomData<&'a ()>,
}

impl<'a> IvshmemMessagePort<'a> {
    /// Opens a direct-payload session over this port's retained attach range.
    ///
    /// No caller-selected pointer or window length is accepted. The payload
    /// window is recomputed from the local and peer attach lengths, and the
    /// negotiated feature bit is checked before any extension header word is
    /// read.
    pub fn open_payload_session(&self) -> Result<IvshmemPayloadSession<'a>, IvshmemPayloadError> {
        let (local_incarnation, peer_incarnation) = ready_incarnations(self)?;
        validate_live_session(self, local_incarnation, peer_incarnation)?;

        let local = self
            .local_output_len
            .checked_sub(IVSHMEM_LANE_PAYLOAD_OFFSET)
            .ok_or(IvshmemPayloadError::WindowTooSmall {
                local: self.local_output_len,
                peer: self.peer_output_len,
                required: IVSHMEM_LANE_PAYLOAD_OFFSET,
            })?;
        let peer = self
            .peer_output_len
            .checked_sub(IVSHMEM_LANE_PAYLOAD_OFFSET)
            .ok_or(IvshmemPayloadError::WindowTooSmall {
                local: self.local_output_len,
                peer: self.peer_output_len,
                required: IVSHMEM_LANE_PAYLOAD_OFFSET,
            })?;

        Ok(IvshmemPayloadSession {
            local_base: self.local.base().addr(),
            peer_base: self.peer.base().addr(),
            available: local.min(peer),
            local_incarnation,
            peer_incarnation,
            _mapping: PhantomData,
        })
    }
}

impl<'a> IvshmemPayloadSession<'a> {
    /// Returns the common bounded payload length after the fixed prefix.
    pub const fn available_len(self) -> usize {
        self.available
    }

    /// Reserves the single outgoing payload and returns its exclusive writer.
    ///
    /// The writer borrows the port mutably until commit or drop. The sequence
    /// is derived from the local descriptor and peer acknowledgement, so an
    /// unacknowledged transfer remains busy across repeated session opens.
    pub fn publish_payload<'port>(
        &self,
        port: &'port mut IvshmemMessagePort<'a>,
        offset: u32,
        len: u32,
    ) -> Result<IvshmemPayloadWriter<'port, 'a>, IvshmemPayloadError> {
        self.validate(port)?;
        let descriptor = IvshmemPayloadDescriptor::new(offset, len)?;
        descriptor.validate_in_window(self.available)?;
        let pointer = local_pointer(port, descriptor, self.available)?;

        let sequence = local_word(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        );
        let acknowledged = stable_peer_ack(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
        )?;
        if sequence != acknowledged {
            return Err(IvshmemPayloadError::Busy { sequence });
        }
        let sequence = sequence
            .checked_add(1)
            .ok_or(IvshmemPayloadError::SequenceExhausted { sequence })?;

        Ok(IvshmemPayloadWriter {
            port,
            session: *self,
            metadata: IvshmemPayloadMetadata {
                descriptor,
                sequence,
                local_incarnation: self.local_incarnation,
                peer_incarnation: self.peer_incarnation,
            },
            pointer,
            _not_send: PhantomData,
        })
    }

    /// Polls the single incoming descriptor and returns a checked view token.
    pub fn poll_payload(
        &self,
        port: &mut IvshmemMessagePort<'a>,
    ) -> Result<Option<IvshmemPayloadView<'a>>, IvshmemPayloadError> {
        self.validate(port)?;

        let acknowledgement = local_word(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
        );
        let sequence = peer_acquire(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        );
        if sequence == 0 || sequence == acknowledgement {
            return Ok(None);
        }
        let expected =
            acknowledgement
                .checked_add(1)
                .ok_or(IvshmemPayloadError::SequenceExhausted {
                    sequence: acknowledgement,
                })?;
        if sequence != expected {
            return Err(IvshmemPayloadError::InvalidSequence {
                expected,
                actual: sequence,
            });
        }

        let offset = peer_relaxed(port, offset_of!(IvshmemMessageHeaderLayout, payload_offset));
        let len = peer_relaxed(port, offset_of!(IvshmemMessageHeaderLayout, payload_len));
        if peer_acquire(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        ) != sequence
        {
            return Err(IvshmemPayloadError::SessionChanged);
        }
        let descriptor = IvshmemPayloadDescriptor::new(offset, len)?;
        descriptor.validate_in_window(self.available)?;
        let pointer = peer_pointer(port, descriptor, self.available)?;

        self.validate(port)?;
        Ok(Some(IvshmemPayloadView {
            metadata: IvshmemPayloadMetadata {
                descriptor,
                sequence,
                local_incarnation: self.local_incarnation,
                peer_incarnation: self.peer_incarnation,
            },
            pointer,
            _not_send: PhantomData,
            _mapping: PhantomData,
        }))
    }

    /// Acknowledges exactly the descriptor represented by `token`.
    pub fn release_payload(
        &self,
        port: &mut IvshmemMessagePort<'a>,
        token: IvshmemPayloadView<'a>,
    ) -> Result<(), IvshmemPayloadError> {
        self.validate(port)?;
        if token.metadata.local_incarnation != self.local_incarnation
            || token.metadata.peer_incarnation != self.peer_incarnation
        {
            return Err(IvshmemPayloadError::StaleToken);
        }

        let acknowledgement = local_word(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
        );
        let expected =
            acknowledgement
                .checked_add(1)
                .ok_or(IvshmemPayloadError::SequenceExhausted {
                    sequence: acknowledgement,
                })?;
        if token.metadata.sequence != expected {
            return Err(IvshmemPayloadError::StaleToken);
        }

        let current_sequence = peer_acquire(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        );
        let current_offset =
            peer_relaxed(port, offset_of!(IvshmemMessageHeaderLayout, payload_offset));
        let current_len = peer_relaxed(port, offset_of!(IvshmemMessageHeaderLayout, payload_len));
        if current_sequence != token.metadata.sequence
            || current_offset != token.metadata.descriptor.offset()
            || current_len != token.metadata.descriptor.len()
            || peer_acquire(
                port,
                offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
            ) != current_sequence
        {
            return Err(IvshmemPayloadError::StaleToken);
        }
        if peer_pointer(port, token.metadata.descriptor, self.available)? != token.pointer {
            return Err(IvshmemPayloadError::StaleToken);
        }
        self.validate(port)?;

        port.local.store(
            offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
            token.metadata.sequence,
            Ordering::Release,
        );
        self.validate(port)
    }

    /// Returns whether the next outgoing payload has sender credit.
    pub fn has_send_credit(
        &self,
        port: &mut IvshmemMessagePort<'a>,
    ) -> Result<bool, IvshmemPayloadError> {
        self.validate(port)?;
        let sequence = local_word(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        );
        let acknowledged = stable_peer_ack(
            port,
            offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
        )?;
        Ok(sequence == acknowledged)
    }

    fn validate(&self, port: &IvshmemMessagePort<'a>) -> Result<(), IvshmemPayloadError> {
        if port.local.base().addr() != self.local_base || port.peer.base().addr() != self.peer_base
        {
            return Err(IvshmemPayloadError::SessionChanged);
        }
        validate_live_session(port, self.local_incarnation, self.peer_incarnation)
    }
}

/// Exclusive writable lease for one outgoing direct payload.
pub struct IvshmemPayloadWriter<'port, 'mapping> {
    port: &'port mut IvshmemMessagePort<'mapping>,
    session: IvshmemPayloadSession<'mapping>,
    metadata: IvshmemPayloadMetadata,
    pointer: *mut u8,
    _not_send: PhantomData<*mut ()>,
}

impl<'port, 'mapping> IvshmemPayloadWriter<'port, 'mapping> {
    /// Returns the checked descriptor metadata that will be published.
    pub const fn metadata(&self) -> IvshmemPayloadMetadata {
        self.metadata
    }

    /// Returns the reserved payload length in bytes.
    pub const fn len(&self) -> usize {
        self.metadata.descriptor.len() as usize
    }

    /// Returns whether the descriptor reserves no payload bytes.
    ///
    /// Descriptors are always nonempty, so this is `false`; the accessor keeps
    /// the `len`/`is_empty` pair complete for callers that size buffers.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies `src` into the reserved payload at `offset`.
    ///
    /// The copy uses volatile word- or byte-sized stores on the shared window,
    /// so it never creates a mutable reference into memory that the peer reads
    /// concurrently. Every byte is written before [`Self::commit`] publishes
    /// the descriptor with a Release store.
    pub fn write_bytes(&mut self, offset: usize, src: &[u8]) -> Result<(), IvshmemPayloadError> {
        check_bounds(offset, src.len(), self.len())?;
        // SAFETY: `check_bounds` proved the range lies inside the descriptor this
        // writer reserved, and `publish_payload` proved that descriptor lies
        // inside the mapped payload window. The port is borrowed mutably, so no
        // other writer can touch these bytes.
        unsafe {
            write_volatile_bytes(self.pointer.add(offset), src);
        }
        Ok(())
    }

    /// Fills `len` payload bytes at `offset` with `value`.
    pub fn fill_bytes(
        &mut self,
        offset: usize,
        value: u8,
        len: usize,
    ) -> Result<(), IvshmemPayloadError> {
        check_bounds(offset, len, self.len())?;
        // SAFETY: same bounded, exclusively borrowed range as `write_bytes`.
        unsafe {
            fill_volatile_bytes(self.pointer.add(offset), value, len);
        }
        Ok(())
    }

    /// Returns the bounded mutable payload pointer for a C zero-copy writer.
    ///
    /// # Safety
    ///
    /// The caller must access at most the descriptor length, initialize every
    /// byte that the receiver will read, and retain the pointer no longer than
    /// this writer. The port borrow prevents a second safe writer. The
    /// underlying bytes are shared with another virtual machine, so the caller
    /// may only use volatile or atomic accesses, must never build
    /// `&`/`&mut [u8]` or a `Vec`/slice over the range, and must not hand the
    /// pointer to code that performs ordinary non-atomic typed accesses.
    pub unsafe fn as_mut_ptr(&mut self) -> *mut u8 {
        self.pointer
    }

    /// Publishes the descriptor with Release after payload bytes are prepared.
    pub fn commit(self) -> Result<IvshmemPayloadMetadata, IvshmemPayloadError> {
        self.session.validate(&*self.port)?;
        let previous = self.metadata.sequence.checked_sub(1).ok_or(
            IvshmemPayloadError::SequenceExhausted {
                sequence: self.metadata.sequence,
            },
        )?;
        if local_word(
            self.port,
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
        ) != previous
            || stable_peer_ack(
                self.port,
                offset_of!(IvshmemMessageHeaderLayout, payload_ack_sequence),
            )? != previous
        {
            return Err(IvshmemPayloadError::Busy { sequence: previous });
        }

        self.port.local.store(
            offset_of!(IvshmemMessageHeaderLayout, payload_offset),
            self.metadata.descriptor.offset(),
            Ordering::Relaxed,
        );
        self.port.local.store(
            offset_of!(IvshmemMessageHeaderLayout, payload_len),
            self.metadata.descriptor.len(),
            Ordering::Relaxed,
        );
        self.session.validate(&*self.port)?;

        self.port.local.store(
            offset_of!(IvshmemMessageHeaderLayout, payload_sequence),
            self.metadata.sequence,
            Ordering::Release,
        );
        self.session.validate(&*self.port)?;
        Ok(self.metadata)
    }
}

/// A checked read-only direct-payload view token.
pub struct IvshmemPayloadView<'a> {
    metadata: IvshmemPayloadMetadata,
    pointer: *const u8,
    _not_send: PhantomData<*mut ()>,
    _mapping: PhantomData<&'a [u8]>,
}

impl<'a> IvshmemPayloadView<'a> {
    /// Returns the checked descriptor metadata.
    pub const fn metadata(&self) -> IvshmemPayloadMetadata {
        self.metadata
    }

    /// Returns the descriptor length in bytes.
    pub const fn len(&self) -> usize {
        self.metadata.descriptor.len() as usize
    }

    /// Returns whether the descriptor reserves no payload bytes.
    ///
    /// Descriptors are always nonempty, so this is `false`.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies `dst.len()` payload bytes starting at `offset` into `dst`.
    ///
    /// The copy uses volatile word- or byte-sized loads from the sender's shared
    /// window, so it never creates a slice reference into memory another virtual
    /// machine may rewrite. A successful call does not by itself acknowledge the
    /// payload; use [`IvshmemPayloadSession::release_payload`] for that.
    pub fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), IvshmemPayloadError> {
        check_bounds(offset, dst.len(), self.len())?;
        // SAFETY: `check_bounds` proved the range lies inside the descriptor that
        // `poll_payload` validated against both mapped payload windows. The
        // volatile copy keeps the shared bytes out of a Rust reference.
        unsafe {
            read_volatile_bytes(self.pointer.add(offset), dst);
        }
        Ok(())
    }

    /// Returns the bounded read-only payload pointer for a C zero-copy view.
    ///
    /// # Safety
    ///
    /// The session and mappings must remain unchanged, the sender must not
    /// rewrite the range before acknowledgement, and the caller must access at
    /// most the descriptor length. The bytes belong to the peer's shared output
    /// window, so the caller must only perform volatile or atomic reads, must
    /// never build a `&[u8]`/`&mut [u8]` or an owned copy through the pointer,
    /// and may use ordinary non-atomic accesses only under a foreign-function
    /// contract that keeps the peer silent for the whole borrow.
    pub unsafe fn as_ptr(&self) -> *const u8 {
        self.pointer
    }
}

fn ready_incarnations(
    port: &IvshmemMessagePort<'_>,
) -> Result<(NonZeroU32, NonZeroU32), IvshmemPayloadError> {
    match port.session_state()? {
        IvshmemSessionState::Ready { local, peer } => Ok((local, peer)),
        state => Err(IvshmemPayloadError::NotReady { state }),
    }
}

/// Rejects an access that leaves the descriptor range of one payload transfer.
fn check_bounds(offset: usize, len: usize, capacity: usize) -> Result<(), IvshmemPayloadError> {
    let end = offset
        .checked_add(len)
        .ok_or(IvshmemPayloadError::AddressOverflow)?;
    if end > capacity {
        return Err(IvshmemPayloadError::OutOfBounds {
            offset,
            len,
            capacity,
        });
    }
    Ok(())
}

/// Copies `src` into `dst` with volatile stores only.
///
/// Eight-byte words are used while the destination is naturally aligned and a
/// whole word fits, and single bytes cover the unaligned head and tail. Each
/// store is volatile so the compiler cannot fold the shared-memory copy into a
/// typed access, and no reference is ever created over the destination.
///
/// # Safety
///
/// `dst..dst + src.len()` must be live and writable for the whole call, must
/// support eight-byte volatile stores at eight-byte-aligned addresses, and must
/// not be accessed through a Rust reference while this call runs.
unsafe fn write_volatile_bytes(mut dst: *mut u8, src: &[u8]) {
    let mut index = 0;
    while index < src.len() && !(dst as usize).is_multiple_of(8) {
        // SAFETY: the caller proved the whole range is writable, and `index`
        // stays below `src.len()`.
        unsafe { dst.write_volatile(src[index]) };
        // SAFETY: the remaining bytes stay inside the caller's range.
        dst = unsafe { dst.add(1) };
        index += 1;
    }
    while src.len() - index >= 8 {
        let mut word = [0u8; 8];
        word.copy_from_slice(&src[index..index + 8]);
        // SAFETY: the loop condition keeps eight destination bytes available
        // and the head loop left `dst` eight-byte aligned.
        unsafe { dst.cast::<u64>().write_volatile(u64::from_ne_bytes(word)) };
        // SAFETY: eight bytes were just consumed from the caller's range.
        dst = unsafe { dst.add(8) };
        index += 8;
    }
    while index < src.len() {
        // SAFETY: remaining bytes of the caller's writable range.
        unsafe { dst.write_volatile(src[index]) };
        // SAFETY: remaining bytes of the caller's range.
        dst = unsafe { dst.add(1) };
        index += 1;
    }
}

/// Fills `len` bytes at `dst` with `value` using volatile stores only.
///
/// # Safety
///
/// `dst..dst + len` must meet the same requirements as
/// [`write_volatile_bytes`].
unsafe fn fill_volatile_bytes(mut dst: *mut u8, value: u8, len: usize) {
    let word = u64::from_ne_bytes([value; 8]);
    let mut index = 0;
    while index < len && !(dst as usize).is_multiple_of(8) {
        // SAFETY: the caller proved the whole range is writable.
        unsafe { dst.write_volatile(value) };
        // SAFETY: the remaining bytes stay inside the caller's range.
        dst = unsafe { dst.add(1) };
        index += 1;
    }
    while len - index >= 8 {
        // SAFETY: eight aligned destination bytes remain.
        unsafe { dst.cast::<u64>().write_volatile(word) };
        // SAFETY: eight bytes were just consumed from the caller's range.
        dst = unsafe { dst.add(8) };
        index += 8;
    }
    while index < len {
        // SAFETY: remaining bytes of the caller's writable range.
        unsafe { dst.write_volatile(value) };
        // SAFETY: remaining bytes of the caller's range.
        dst = unsafe { dst.add(1) };
        index += 1;
    }
}

/// Copies the shared bytes at `src` into `dst` with volatile loads only.
///
/// # Safety
///
/// `src..src + dst.len()` must be live for the whole call and must support
/// eight-byte volatile loads at eight-byte-aligned addresses. The peer must not
/// use a Rust reference for those bytes, and this call creates none.
unsafe fn read_volatile_bytes(mut src: *const u8, dst: &mut [u8]) {
    let mut index = 0;
    while index < dst.len() && !(src as usize).is_multiple_of(8) {
        // SAFETY: the caller proved the whole range is readable.
        dst[index] = unsafe { src.read_volatile() };
        // SAFETY: the remaining bytes stay inside the caller's range.
        src = unsafe { src.add(1) };
        index += 1;
    }
    while dst.len() - index >= 8 {
        // SAFETY: eight aligned readable bytes remain.
        let word = unsafe { src.cast::<u64>().read_volatile() };
        dst[index..index + 8].copy_from_slice(&word.to_ne_bytes());
        // SAFETY: eight bytes were just consumed from the caller's range.
        src = unsafe { src.add(8) };
        index += 8;
    }
    while index < dst.len() {
        // SAFETY: remaining bytes of the caller's readable range.
        dst[index] = unsafe { src.read_volatile() };
        // SAFETY: remaining bytes of the caller's range.
        src = unsafe { src.add(1) };
        index += 1;
    }
}

fn validate_live_session(
    port: &IvshmemMessagePort<'_>,
    local: NonZeroU32,
    peer: NonZeroU32,
) -> Result<(), IvshmemPayloadError> {
    let (observed_local, observed_peer) = match port.session_state()? {
        IvshmemSessionState::Ready { local, peer } => (local, peer),
        _ => return Err(IvshmemPayloadError::SessionChanged),
    };
    if observed_local != local || observed_peer != peer {
        return Err(IvshmemPayloadError::SessionChanged);
    }

    let negotiation = port
        .negotiated_features()?
        .ok_or(IvshmemPayloadError::FeatureNotNegotiated)?;
    if !negotiation
        .enabled()
        .contains(IvshmemFeatures::PAYLOAD_DESCRIPTOR)
    {
        return Err(IvshmemPayloadError::FeatureNotNegotiated);
    }

    let (observed_local, observed_peer) = match port.session_state()? {
        IvshmemSessionState::Ready { local, peer } => (local, peer),
        _ => return Err(IvshmemPayloadError::SessionChanged),
    };
    if observed_local != local || observed_peer != peer {
        return Err(IvshmemPayloadError::SessionChanged);
    }
    Ok(())
}

fn local_pointer(
    port: &IvshmemMessagePort<'_>,
    descriptor: IvshmemPayloadDescriptor,
    available: usize,
) -> Result<*mut u8, IvshmemPayloadError> {
    payload_pointer(port.local.base(), descriptor, available).map(|pointer| pointer.cast_mut())
}

fn peer_pointer(
    port: &IvshmemMessagePort<'_>,
    descriptor: IvshmemPayloadDescriptor,
    available: usize,
) -> Result<*const u8, IvshmemPayloadError> {
    payload_pointer(port.peer.base(), descriptor, available)
}

fn payload_pointer(
    base: *const u8,
    descriptor: IvshmemPayloadDescriptor,
    available: usize,
) -> Result<*const u8, IvshmemPayloadError> {
    descriptor.validate_in_window(available)?;
    let offset =
        usize::try_from(descriptor.offset()).map_err(|_| IvshmemPayloadError::AddressOverflow)?;
    let absolute = IVSHMEM_LANE_PAYLOAD_OFFSET
        .checked_add(offset)
        .ok_or(IvshmemPayloadError::AddressOverflow)?;
    // SAFETY: attach retained this output range for the port lifetime, and the
    // descriptor was bounded by the common attached payload-window length.
    Ok(unsafe { base.add(absolute) })
}

fn local_word(port: &IvshmemMessagePort<'_>, offset: usize) -> u32 {
    port.local.load(offset, Ordering::Acquire)
}

fn peer_acquire(port: &IvshmemMessagePort<'_>, offset: usize) -> u32 {
    port.peer.load_acquire(offset)
}

fn peer_relaxed(port: &IvshmemMessagePort<'_>, offset: usize) -> u32 {
    port.peer.load_relaxed(offset)
}

fn stable_peer_ack(
    port: &IvshmemMessagePort<'_>,
    offset: usize,
) -> Result<u32, IvshmemPayloadError> {
    let first = peer_acquire(port, offset);
    let second = peer_acquire(port, offset);
    if first != second {
        return Err(IvshmemPayloadError::SessionChanged);
    }
    Ok(second)
}
