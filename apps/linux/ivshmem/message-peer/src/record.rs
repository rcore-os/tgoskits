use std::{
    fmt,
    num::NonZeroU32,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use axivshmem::{
    IvshmemFeatures, IvshmemPayloadSession, IvshmemPayloadView, IvshmemSessionState,
    MessageRecordEndpoint, RecordProgress,
};

use crate::ivshmem::{MessageSession, UnsupportedProfile, WaitResult};

const EVENT_WAIT_MS: i32 = 25;

/// A terminal reset of the Message V1 session owned by this Linux process.
#[derive(Debug)]
pub(crate) struct SessionLost {
    detail: String,
}

pub(crate) fn session_lost(detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(SessionLost {
        detail: detail.into(),
    })
}

impl fmt::Display for SessionLost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for SessionLost {}

/// Linux compatibility adapter for one configured Message V1 endpoint.
///
/// Applications interact with records only; this type owns handshake polling,
/// bounded lane progress waits, peer doorbells, and session validation. The
/// legacy pair profile waits on its UIO/MSI-X backend; message lanes poll only
/// their own ring and epoch state.
pub struct PendingEndpoint<'a> {
    session: MessageSession<'a>,
    local_incarnation: NonZeroU32,
    observed_events: usize,
    previous_state: Option<IvshmemSessionState>,
}

impl<'a> PendingEndpoint<'a> {
    pub(crate) const fn new(session: MessageSession<'a>, local_incarnation: NonZeroU32) -> Self {
        Self {
            session,
            local_incarnation,
            observed_events: 0,
            previous_state: None,
        }
    }

    pub const fn local_incarnation(&self) -> NonZeroU32 {
        self.local_incarnation
    }

    /// Advances the asymmetric handshake once without blocking.
    pub fn poll_ready(self) -> Result<PendingReady<'a>> {
        let Self {
            mut session,
            local_incarnation,
            observed_events,
            previous_state,
        } = self;
        session.observe_epochs()?;
        let state = session.poll_handshake()?;
        session.observe_epochs()?;
        match state {
            IvshmemSessionState::Ready { local, peer } => {
                if local != local_incarnation {
                    return Err(session_lost(format!(
                        "session ready with unexpected local incarnation {local}, expected \
                         {local_incarnation}"
                    )));
                }
                Ok(PendingReady::Connected(LinuxMessageEndpoint::connect(
                    session,
                    local,
                    peer,
                    observed_events,
                )?))
            }
            IvshmemSessionState::WaitingForPeer { .. }
            | IvshmemSessionState::WaitingForPeerAcknowledgement { .. } => {
                if previous_state != Some(state) {
                    session.ring_peer()?;
                }
                Ok(PendingReady::Waiting(Self {
                    session,
                    local_incarnation,
                    observed_events,
                    previous_state: Some(state),
                }))
            }
            // A rebuilt or corrupted backing ends this generation: the caller
            // must close and reopen instead of polling again.
            IvshmemSessionState::SessionLost { .. } => Err(session_lost(format!(
                "ivshmem Message V1 session was lost: {state:?}"
            ))),
            state => Err(session_lost(format!(
                "ivshmem Message V1 handshake left the waiting path: {state:?}"
            ))),
        }
    }

    /// Advances one bounded progress wait while the handshake remains pending.
    pub fn wait_for_progress(&mut self, timeout: Duration) -> Result<bool> {
        let timeout_ms = duration_to_millis(timeout)?;
        let observed = self.session.wait_event(timeout_ms)? == WaitResult::Interrupt;
        if observed {
            self.observed_events += 1;
        }
        Ok(observed)
    }

    /// Completes the asymmetric Linux subscriber handshake and returns the
    /// connected logical-record endpoint.
    pub fn wait_ready(mut self, timeout: Duration) -> Result<LinuxMessageEndpoint<'a>> {
        let started = Instant::now();
        loop {
            match self.poll_ready()? {
                PendingReady::Connected(endpoint) => return Ok(endpoint),
                PendingReady::Waiting(pending) => self = pending,
            }
            if started.elapsed() >= timeout {
                let state = self.session.poll_handshake()?;
                bail!("session state/backpressure timeout after {timeout:?}: {state:?}");
            }
            self.wait_for_progress(EVENT_WAIT_MS_DURATION)?;
        }
    }
}

pub enum PendingReady<'a> {
    Waiting(PendingEndpoint<'a>),
    Connected(LinuxMessageEndpoint<'a>),
}

/// Connected Linux logical-record endpoint.
pub struct LinuxMessageEndpoint<'a> {
    sender: Option<axivshmem::IvshmemMessageSender<'a>>,
    receiver: Option<axivshmem::IvshmemMessageReceiver<'a>>,
    payload: Option<IvshmemPayloadSession<'a>>,
    session: MessageSession<'a>,
    local_incarnation: NonZeroU32,
    peer_incarnation: NonZeroU32,
    observed_events: usize,
}

impl<'a> LinuxMessageEndpoint<'a> {
    fn connect(
        mut session: MessageSession<'a>,
        local_incarnation: NonZeroU32,
        peer_incarnation: NonZeroU32,
        observed_events: usize,
    ) -> Result<Self> {
        let (endpoints, negotiation) = session.try_connect_with_features()?;
        let payload = if negotiation
            .enabled()
            .contains(IvshmemFeatures::PAYLOAD_DESCRIPTOR)
        {
            Some(session.open_payload_session()?)
        } else {
            None
        };
        let (sender, receiver) = endpoints.into_parts();
        Ok(Self {
            sender: Some(sender),
            receiver: Some(receiver),
            payload,
            session,
            local_incarnation,
            peer_incarnation,
            observed_events,
        })
    }

    pub const fn local_incarnation(&self) -> NonZeroU32 {
        self.local_incarnation
    }

    pub const fn peer_incarnation(&self) -> NonZeroU32 {
        self.peer_incarnation
    }

    pub const fn observed_events(&self) -> usize {
        self.observed_events
    }

    pub(crate) fn shared_payload_available_len(&self) -> Option<usize> {
        self.payload.map(IvshmemPayloadSession::available_len)
    }

    pub(crate) fn shared_send_credit(&mut self) -> Result<bool> {
        let payload = self.shared_payload()?;
        self.ensure_session_current()?;
        let credit = payload
            .has_send_credit(self.session.port_mut())
            .context("failed to inspect ivshmem direct-payload credit")?;
        self.ensure_session_current()?;
        Ok(credit)
    }

    /// Fills and publishes one direct payload while holding the sole outgoing
    /// payload credit.
    ///
    /// # Safety
    ///
    /// `fill` must initialize every byte and must not retain the pointer or
    /// reenter the same C handle before it returns.
    pub(crate) unsafe fn publish_shared_payload(
        &mut self,
        offset: u32,
        len: u32,
        fill: impl FnOnce(*mut u8, usize),
    ) -> Result<()> {
        let payload = self.shared_payload()?;
        self.ensure_session_current()?;
        let mut writer = payload
            .publish_payload(self.session.port_mut(), offset, len)
            .context("failed to reserve the ivshmem direct payload")?;
        let bytes = usize::try_from(writer.metadata().descriptor().len())
            .context("ivshmem direct payload length does not fit usize")?;
        // SAFETY: publish_payload validated this range against the attached
        // local mapping. Pass the raw pointer directly so this adapter never
        // constructs a Rust reference into shared memory.
        fill(unsafe { writer.as_mut_ptr() }, bytes);
        writer
            .commit()
            .context("failed to commit the ivshmem direct payload")?;
        self.ensure_session_current()?;
        self.session.ring_peer()?;
        self.ensure_session_current()
    }

    pub(crate) fn poll_shared_payload(&mut self) -> Result<Option<IvshmemPayloadView<'a>>> {
        let payload = self.shared_payload()?;
        self.ensure_session_current()?;
        let view = payload
            .poll_payload(self.session.port_mut())
            .context("failed to poll the ivshmem direct payload")?;
        self.ensure_session_current()?;
        Ok(view)
    }

    /// Consumes and acknowledges one direct payload.
    ///
    /// # Safety
    ///
    /// `consume` must not retain the pointer or reenter the same C handle before
    /// it returns.
    pub(crate) unsafe fn consume_shared_payload(
        &mut self,
        view: IvshmemPayloadView<'a>,
        consume: impl FnOnce(*const u8, usize),
    ) -> Result<()> {
        let payload = self.shared_payload()?;
        let bytes = usize::try_from(view.metadata().descriptor().len())
            .context("ivshmem direct payload length does not fit usize")?;
        // SAFETY: poll_payload validated this range against the attached peer
        // mapping. Pass the raw pointer directly so this adapter never constructs
        // a Rust reference into memory that the remote VM may mutate.
        consume(unsafe { view.as_ptr() }, bytes);
        self.ensure_session_current()?;
        payload
            .release_payload(self.session.port_mut(), view)
            .context("failed to acknowledge the ivshmem direct payload")?;
        self.ensure_session_current()?;
        self.session.ring_peer()?;
        self.ensure_session_current()
    }

    fn shared_payload(&self) -> Result<IvshmemPayloadSession<'a>> {
        self.payload
            .ok_or_else(|| anyhow::Error::new(UnsupportedProfile))
    }

    fn ensure_session_current(&mut self) -> Result<()> {
        self.session.observe_epochs()?;
        let state = self.session.session_state()?;
        if matches!(state, IvshmemSessionState::Ready { .. }) {
            Ok(())
        } else {
            Err(session_lost(format!(
                "ivshmem Message V1 session was lost: {state:?}"
            )))
        }
    }

    pub fn session_is_current(&mut self) -> Result<bool> {
        self.session.observe_epochs()?;
        self.session
            .session_state()
            .map(|state| matches!(state, IvshmemSessionState::Ready { .. }))
    }

    pub fn complete_record_available(&self) -> Result<bool> {
        self.receiver
            .as_ref()
            .ok_or_else(|| anyhow!("Linux IVSHMEM receiver is closed"))?
            .complete_message_available()
            .context("failed to inspect a Linux IVSHMEM record")
    }

    pub fn abort_record(&mut self) -> Result<()> {
        self.sender
            .as_mut()
            .ok_or_else(|| anyhow!("Linux IVSHMEM sender is closed"))?
            .try_abort()
            .context("failed to abort a Linux IVSHMEM record")
    }

    pub fn wait_for_progress_timeout(&mut self, timeout: Duration) -> Result<bool> {
        self.session.observe_epochs()?;
        let state = self.session.session_state()?;
        if !matches!(state, IvshmemSessionState::Ready { .. }) {
            return Err(session_lost(format!(
                "ivshmem Message V1 session was lost: {state:?}"
            )));
        }
        let observed =
            self.session.wait_event(duration_to_millis(timeout)?)? == WaitResult::Interrupt;
        if observed {
            self.observed_events += 1;
        }
        self.session.observe_epochs()?;
        Ok(observed)
    }
}

impl Drop for LinuxMessageEndpoint<'_> {
    fn drop(&mut self) {
        // The Message V1 invalidation contract requires every endpoint derived
        // from the local output to be dropped before publishing the invalid
        // session header.
        self.sender = None;
        self.receiver = None;
        self.session.invalidate_session();
    }
}

impl MessageRecordEndpoint for LinuxMessageEndpoint<'_> {
    type Error = anyhow::Error;

    fn start_record(&mut self, record_len: u64) -> Result<(), Self::Error> {
        self.sender
            .as_mut()
            .ok_or_else(|| anyhow!("Linux IVSHMEM sender is closed"))?
            .start_message(record_len)
            .map(|_| ())
            .context("failed to start a Linux IVSHMEM record")
    }

    fn write_record(&mut self, input: &[u8]) -> Result<RecordProgress, Self::Error> {
        self.session.observe_epochs()?;
        let progress = self
            .sender
            .as_mut()
            .ok_or_else(|| anyhow!("Linux IVSHMEM sender is closed"))?
            .try_write(input)
            .context("failed to write a Linux IVSHMEM record")?;
        self.session.observe_epochs()?;
        let progressed = progress.published_slots() > 0;
        if progressed {
            self.session.ring_peer()?;
        }
        Ok(RecordProgress::new(
            progress.consumed(),
            progressed,
            progress.is_complete(),
        ))
    }

    fn peek_record_len(&mut self) -> Result<Option<u64>, Self::Error> {
        self.session.observe_epochs()?;
        let record_len = self
            .receiver
            .as_mut()
            .ok_or_else(|| anyhow!("Linux IVSHMEM receiver is closed"))?
            .peek_message_meta()
            .map(|meta| meta.map(|meta| meta.len()))
            .context("failed to inspect a Linux IVSHMEM record")?;
        self.session.observe_epochs()?;
        Ok(record_len)
    }

    fn read_record(&mut self, output: &mut [u8]) -> Result<RecordProgress, Self::Error> {
        self.session.observe_epochs()?;
        let progress = self
            .receiver
            .as_mut()
            .ok_or_else(|| anyhow!("Linux IVSHMEM receiver is closed"))?
            .try_read(output)
            .context("failed to read a Linux IVSHMEM record")?;
        let progressed = progress.consumed_slots() > 0;
        // A completed read already owns the copied data and released its slots.
        // If the publisher stops after publishing that credit, the epoch change
        // only makes the now-useless wakeup optional.
        if progressed
            && matches!(self.session.epochs_current(), Ok(true))
            && let Err(error) = self.session.ring_peer()
            && matches!(self.session.epochs_current(), Ok(true))
        {
            return Err(error);
        }
        Ok(RecordProgress::new(
            progress.written(),
            progressed,
            progress.is_complete(),
        ))
    }

    fn outbound_drained(&mut self) -> Result<bool, Self::Error> {
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| anyhow!("Linux IVSHMEM sender is closed"))?;
        // Compare against this transport's own ring capacity: an ivshmem lane
        // holds one slot fewer than the hypercall ring.
        if sender.available_slots() == sender.capacity() {
            return Ok(true);
        }
        self.session.observe_epochs()?;
        let state = self.session.session_state()?;
        if !matches!(state, IvshmemSessionState::Ready { .. }) {
            return Err(session_lost(format!(
                "ivshmem Message V1 session was lost: {state:?}"
            )));
        }
        Ok(false)
    }

    fn wait_for_progress(&mut self) -> Result<bool, Self::Error> {
        self.wait_for_progress_timeout(EVENT_WAIT_MS_DURATION)
    }
}

const EVENT_WAIT_MS_DURATION: Duration = Duration::from_millis(EVENT_WAIT_MS as u64);

fn duration_to_millis(timeout: Duration) -> Result<i32> {
    let millis = timeout.as_millis();
    i32::try_from(millis).context("ivshmem event timeout exceeds c_int")
}
