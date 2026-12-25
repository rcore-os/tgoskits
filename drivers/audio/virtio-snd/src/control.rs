//! Owns the control and event queues and drives one control command at a time.

use alloc::{boxed::Box, sync::Arc};
use core::{hint::spin_loop, time::Duration};

use rdif_audio::{
    Config, Control, ControlStep, Direction, Error, Finish, Run, StreamId, StreamInfo,
    locking::{AudioLocks, TaskMutex},
};

use crate::{
    Hal, Phase, Session, Stream,
    protocol::{
        self, CONFIG, Command, EVENT_BYTES, INFO_BYTES, MAX_STREAMS, PERIODS, RESPONSE_HEADER,
        RESPONSE_OFFSET,
    },
    queue::{Buffer, MAX_SLOTS, Queue},
    transport::{QueueIndex, Shared},
};

const RETRY: Duration = Duration::from_millis(1);
const QUERY_POLLS: usize = 1_000_000;
const COMMAND_TIMEOUT_NS: u64 = 1_000_000_000;

struct Pending {
    stream: StreamId,
    command: Command,
    deadline_ns: u64,
    result: Option<Result<(), Error>>,
}

pub(crate) struct SoundControl<H: Hal, L: AudioLocks> {
    shared: Arc<Shared<L>>,
    commands: Queue<H, L>,
    events: Queue<H, L>,
    streams: [Option<(Arc<Stream<L>>, Direction)>; MAX_STREAMS],
    pending: Option<Pending>,
    now_ns: fn() -> u64,
    terminal_error: Option<Error>,
}

impl<H: Hal, L: AudioLocks> SoundControl<H, L> {
    pub(crate) fn new(shared: &Arc<Shared<L>>, now_ns: fn() -> u64) -> Result<Self, Error> {
        let commands = Queue::new(shared, QueueIndex::Control, 1)?;
        let events = Queue::new(shared, QueueIndex::Event, MAX_SLOTS)?;
        Ok(Self {
            shared: Arc::clone(shared),
            commands,
            events,
            streams: Default::default(),
            pending: None,
            now_ns,
            terminal_error: None,
        })
    }

    pub(crate) fn discover(&mut self, count: usize) -> Result<Box<[StreamInfo]>, Error> {
        for slot in 0..MAX_SLOTS {
            self.events.submit(slot, &[Buffer::output(0, EVENT_BYTES)]);
        }
        self.events.notify()?;
        let length = RESPONSE_HEADER + count * INFO_BYTES;
        self.submit(&protocol::query(count), length)?;
        for _ in 0..QUERY_POLLS {
            if let Some(used) = self.commands.pop()? {
                self.response(used.len, length)?;
                let mut info = [0; MAX_STREAMS * INFO_BYTES];
                let bytes = &mut info[..count * INFO_BYTES];
                self.commands
                    .read(0, RESPONSE_OFFSET + RESPONSE_HEADER, bytes);
                return protocol::streams(bytes);
            }
            spin_loop();
        }
        Err(Error::TimedOut)
    }

    pub(crate) fn register(&mut self, stream: Arc<Stream<L>>, direction: Direction) {
        let index = usize::from(stream.id.0);
        self.streams[index] = Some((stream, direction));
    }

    fn get(&mut self, id: StreamId) -> Result<(Arc<Stream<L>>, Direction), Error> {
        self.check_command_deadline()?;
        let (stream, direction) = self
            .streams
            .get(usize::from(id.0))
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid)?;
        Ok((Arc::clone(stream), *direction))
    }

    fn check_command_deadline(&mut self) -> Result<(), Error> {
        if let Some(error) = self.terminal_error {
            return Err(error);
        }
        self.shared.signals.ensure_live()?;
        let expired = self
            .pending
            .as_ref()
            .is_some_and(|pending| (self.now_ns)() >= pending.deadline_ns);
        if !expired {
            return Ok(());
        }
        // Reaping a response does not finish the stream transition. Until the caller
        // consumes the result, the pending command still reserves the control slot.
        // VirtIO Sound has no command cancellation, so close and reset the device.
        // Queue DMA stays owned until reset is confirmed, or is quarantined on failure.
        let error = match self.shared.reset() {
            Ok(()) => Error::TimedOut,
            Err(error) => error,
        };
        self.pending = None;
        self.terminal_error = Some(error);
        Err(error)
    }

    fn submit(&mut self, request: &[u8], response_len: usize) -> Result<(), Error> {
        self.commands.write(0, 0, request);
        self.commands.clear(0, RESPONSE_OFFSET, response_len);
        self.commands.submit(
            0,
            &[
                Buffer::input(0, request.len()),
                Buffer::output(RESPONSE_OFFSET, response_len),
            ],
        );
        self.commands.notify()
    }

    fn response(&self, len: usize, expected: usize) -> Result<(), Error> {
        if !(RESPONSE_HEADER..=expected).contains(&len) {
            return Err(Error::Device);
        }
        let mut response = [0; RESPONSE_HEADER];
        self.commands.read(0, RESPONSE_OFFSET, &mut response);
        protocol::status(response)?;
        if len != expected {
            return Err(Error::Device);
        }
        Ok(())
    }

    fn command(&mut self, stream: StreamId, command: Command) -> Result<ControlStep<()>, Error> {
        if let Some(pending) = &self.pending {
            if pending.stream != stream || pending.command != command {
                return Err(Error::Busy);
            }
            let Some(result) = pending.result else {
                return Ok(ControlStep::WaitIrq);
            };
            self.pending = None;
            return result.map(ControlStep::Ready);
        }
        let mut buffer = [0; 24];
        let request = command.encode(stream, &mut buffer);
        let deadline_ns = (self.now_ns)().saturating_add(COMMAND_TIMEOUT_NS);
        self.submit(request, RESPONSE_HEADER)?;
        self.pending = Some(Pending {
            stream,
            command,
            deadline_ns,
            result: None,
        });
        Ok(ControlStep::WaitIrq)
    }

    fn start_command(&mut self, run: Run, state: &mut Session) -> Result<ControlStep<()>, Error> {
        match self.command(run.stream(), Command::Start) {
            Ok(ControlStep::Ready(())) => {
                state.phase = Phase::Running;
                Ok(ControlStep::Ready(()))
            }
            Err(error) if error != Error::Busy => {
                state.phase = Phase::Prepared;
                Err(error)
            }
            step => step,
        }
    }

    fn stop_command(&mut self, run: Run, command: Command) -> Result<ControlStep<()>, Error> {
        let step = self.command(run.stream(), command);
        if let Err(error) = step
            && error != Error::Busy
        {
            // A failed STOP or RELEASE gives no per-stream DMA isolation guarantee.
            // Keep all backing memory until a device-wide shutdown confirms reset.
            self.shared.signals.close();
        }
        step
    }
}

impl<H: Hal + 'static, L: AudioLocks> Control for SoundControl<H, L> {
    fn configure(&mut self, id: StreamId, config: Config) -> Result<ControlStep<Run>, Error> {
        let (stream, _) = self.get(id)?;
        if config != CONFIG {
            return Err(Error::Unsupported);
        }
        let mut state = stream.state.lock();
        if state.phase == Phase::Idle {
            if self.pending.is_some() {
                return Err(Error::Busy);
            }
            let run = Run::new(id)?;
            self.shared.enable_irqs()?;
            *state = Session {
                run: Some(run),
                phase: Phase::Setting,
                ..Session::default()
            };
        }
        if state.phase == Phase::Setting {
            match self.command(id, Command::SetParams) {
                Ok(ControlStep::Ready(())) => state.phase = Phase::Preparing,
                Ok(_) => return Ok(ControlStep::WaitIrq),
                Err(error) => {
                    if error != Error::Busy {
                        *state = Session::default();
                    }
                    return Err(error);
                }
            }
        }
        if state.phase != Phase::Preparing {
            return Err(Error::Busy);
        }
        match self.command(id, Command::Prepare) {
            Ok(ControlStep::Ready(())) => {
                state.phase = Phase::Prepared;
                Ok(ControlStep::Ready(state.run.ok_or(Error::Device)?))
            }
            Ok(_) => Ok(ControlStep::WaitIrq),
            Err(error) => {
                if error != Error::Busy {
                    *state = Session::default();
                }
                Err(error)
            }
        }
    }

    fn start(&mut self, run: Run) -> Result<ControlStep<()>, Error> {
        let (stream, direction) = self.get(run.stream())?;
        let mut state = stream.state.lock();
        state.validate(run)?;
        if state.aborting {
            return Err(Error::BadState);
        }
        if state.xrun {
            return Err(Error::Xrun);
        }
        if state.phase == Phase::Prepared {
            if self.pending.is_some() {
                return Err(Error::Busy);
            }
            state.phase = Phase::Starting;
        }
        if state.phase != Phase::Starting {
            return Err(Error::BadState);
        }
        if direction == Direction::Capture && state.outstanding < PERIODS && self.pending.is_none()
        {
            self.shared.signals.kick(QueueIndex::Rx);
            return Ok(ControlStep::RetryAfter(RETRY));
        }
        self.start_command(run, &mut state)
    }

    fn finish(&mut self, run: Run, how: Finish) -> Result<ControlStep<()>, Error> {
        let (stream, direction) = self.get(run.stream())?;
        if direction == Direction::Capture && how == Finish::Drain {
            return Err(Error::Unsupported);
        }
        let mut state = stream.state.lock();
        state.validate(run)?;
        if how == Finish::Drain {
            if state.aborting {
                return Err(Error::BadState);
            }
            if state.xrun {
                return Err(Error::Xrun);
            }
        }
        if matches!(state.phase, Phase::Idle | Phase::Setting | Phase::Preparing) {
            return Err(Error::BadState);
        }
        if how == Finish::Abort {
            // Seal the stream even if START is still in flight and must finish first.
            state.aborting = true;
            state.staged_bytes = 0;
        }
        if state.phase == Phase::Starting && how == Finish::Abort {
            if self.pending.as_ref().is_some_and(|pending| {
                pending.stream == run.stream() && pending.command == Command::Start
            }) {
                match self.start_command(run, &mut state) {
                    Ok(ControlStep::WaitIrq) => return Ok(ControlStep::WaitIrq),
                    Err(error) if state.phase != Phase::Prepared => return Err(error),
                    _ => {}
                }
            } else {
                state.phase = Phase::Prepared;
            }
        }
        match state.phase {
            Phase::Prepared
                if state.aborting || (state.staged_bytes == 0 && state.outstanding == 0) =>
            {
                // VirtIO allows RELEASE directly from PREPARE. STOP is for started streams.
                state.phase = Phase::Releasing;
            }
            Phase::Prepared => return Err(Error::BadState),
            Phase::Running => {
                state.phase = if state.aborting {
                    Phase::Stopping
                } else {
                    Phase::Draining
                }
            }
            Phase::Draining if state.aborting => state.phase = Phase::Stopping,
            Phase::Draining | Phase::Stopping | Phase::Releasing | Phase::Released => {}
            _ => return Err(Error::BadState),
        }
        if state.phase == Phase::Draining {
            if state.staged_bytes != 0 {
                self.shared.signals.kick(QueueIndex::Tx);
                return Ok(ControlStep::RetryAfter(RETRY));
            }
            if state.outstanding != 0 {
                return Ok(ControlStep::WaitIrq);
            }
            // QEMU returns successful TX only after consuming the complete buffer. Its
            // latency field is not a reliable report of the host audio backend's backlog.
            state.phase = Phase::Stopping;
        }
        if state.phase == Phase::Stopping {
            if self.stop_command(run, Command::Stop)? != ControlStep::Ready(()) {
                return Ok(ControlStep::WaitIrq);
            }
            state.phase = Phase::Releasing;
        }
        if state.phase == Phase::Releasing {
            if self.stop_command(run, Command::Release)? != ControlStep::Ready(()) {
                return Ok(ControlStep::WaitIrq);
            }
            state.phase = Phase::Released;
        }
        // RELEASE can complete before the data owner has reclaimed the stream's used
        // descriptors. Never advance the generation while that owner still owes us slots.
        if state.outstanding != 0 {
            return Ok(ControlStep::RetryAfter(RETRY));
        }
        if state.aborting {
            *state = Session::default();
        } else {
            // Retain the final progress snapshot until the next configure starts.
            state.phase = Phase::Idle;
        }
        Ok(ControlStep::Ready(()))
    }

    fn service(&mut self) -> Result<bool, Error> {
        self.check_command_deadline()?;
        let mut work = false;
        if self.shared.signals.take_config_change() {
            self.shared.check_status()?;
            // Negotiated devices have an immutable inventory for the lifetime of Parts.
            self.shared.signals.close();
            return Err(Error::Device);
        }
        if self.shared.signals.take(QueueIndex::Control) {
            let used = self
                .commands
                .pop()
                .inspect_err(|_| self.shared.signals.close())?;
            if let Some(used) = used {
                let result = self.response(used.len, RESPONSE_HEADER);
                let pending = self.pending.as_mut().ok_or(Error::Device)?;
                pending.result = Some(result);
                if used.len != RESPONSE_HEADER {
                    self.shared.signals.close();
                    return Err(Error::Device);
                }
                work = true;
            }
        }
        if self.shared.signals.take(QueueIndex::Event) {
            let mut replenished = false;
            for _ in 0..MAX_SLOTS {
                let Some(used) = self
                    .events
                    .pop()
                    .inspect_err(|_| self.shared.signals.close())?
                else {
                    break;
                };
                if used.len != EVENT_BYTES {
                    self.shared.signals.close();
                    return Err(Error::Device);
                }
                // No PCM feature or jack notifications are requested by this driver.
                self.events
                    .submit(used.slot, &[Buffer::output(0, EVENT_BYTES)]);
                replenished = true;
            }
            if replenished {
                self.events.notify()?;
                work = true;
            }
        }
        Ok(work)
    }

    fn quiesce_irqs(&mut self) -> Result<(), Error> {
        self.shared.quiesce()?;
        self.commands.suppress_irqs();
        self.events.suppress_irqs();
        Ok(())
    }

    fn shutdown(&mut self) -> Result<ControlStep<()>, Error> {
        self.shared.reset()?;
        Ok(ControlStep::Ready(()))
    }
}
