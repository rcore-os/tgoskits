//! Linux v6.6 PCM ioctl adaptation for runtime-owned interleaved streams.

use alsa_pcm_uapi::{
    HwParams, SYNC_APPL, SYNC_AVAIL_MIN, SYNC_HWSYNC, Status, SwParams, SyncPtr, XferI, ioctl,
};
use bytemuck::Zeroable;
use rdif_audio::{Direction, Error};

use super::{AudioFile, Card, Session, State, Stream, Transfer, params, runtime::DriveError};
use crate::{
    Errno, StarryError, StarryResult,
    file::FileLike,
    mm::{UserPtr, VmBytes, VmBytesMut},
    task::UserTaskRef,
};

impl AudioFile {
    pub(super) fn pcm_ioctl(
        &self,
        stream: &Stream,
        current: &UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> StarryResult<usize> {
        match cmd {
            ioctl::PVERSION => UserPtr::<u32>::from(arg).write(current, 0x0002_0010)?,
            ioctl::INFO => UserPtr::from(arg).write(current, stream.info(&self.card))?,
            ioctl::USER_PVERSION => {
                let _ = UserPtr::<u32>::from(arg).read(current)?;
            }
            ioctl::HW_REFINE | ioctl::HW_PARAMS => {
                let ptr = UserPtr::<HwParams>::from(arg);
                let mut request = ptr.read(current)?;
                if cmd == ioctl::HW_REFINE {
                    params::refine(&mut request, &stream.info.configs)?;
                } else {
                    self.change(stream, |session| {
                        session.configure(&self.card, stream, &mut request)
                    })?;
                }
                ptr.write(current, request)?;
            }
            ioctl::HW_FREE => self.change(stream, |session| {
                if !matches!(session.state, State::Setup | State::Prepared) {
                    return Err(Errno::EBADFD.into());
                }
                session.stop(&self.card, stream)?;
                session.state = State::Open;
                session.config = None;
                session.reset_counters();
                Ok(())
            })?,
            ioctl::SW_PARAMS => {
                let ptr = UserPtr::<SwParams>::from(arg);
                let requested = ptr.read(current)?;
                let response = self.change(stream, |session| session.set_sw(requested))?;
                ptr.write(current, response)?;
            }
            ioctl::TSTAMP | ioctl::TTSTAMP => {
                let value = UserPtr::<i32>::from(arg).read(current)?;
                if !(0..=1).contains(&value) {
                    return Err(StarryError::InvalidInput);
                }
                let mut session = stream.session.lock();
                if cmd == ioctl::TSTAMP {
                    session.sw.tstamp_mode = value;
                } else {
                    session.sw.tstamp_type = value as u32;
                }
            }
            ioctl::PREPARE => self.change(stream, |session| session.prepare(&self.card, stream))?,
            ioctl::START => self.change(stream, |session| session.start(&self.card, stream))?,
            ioctl::DROP => self.change(stream, |session| {
                if session.state == State::Open {
                    return Err(Errno::EBADFD.into());
                }
                session.stop(&self.card, stream)
            })?,
            ioctl::DRAIN => self.drain(stream, current)?,
            ioctl::RESET => self.change(stream, |session| {
                if !matches!(session.state, State::Prepared | State::Running) {
                    return Err(Errno::EBADFD.into());
                }
                let running = session.state == State::Running;
                session.stop(&self.card, stream)?;
                session.prepare(&self.card, stream)?;
                if running {
                    session.start(&self.card, stream)?;
                }
                Ok(())
            })?,
            ioctl::STATUS | ioctl::STATUS_EXT => {
                let ptr = UserPtr::<Status>::from(arg);
                if cmd == ioctl::STATUS_EXT {
                    let _ = ptr.read(current)?;
                }
                let mut session = stream.session.lock();
                session.update(&self.card, stream);
                let boundary = session.sw.boundary.max(1);
                let status = Status {
                    state: session.state as i32,
                    trigger_tstamp: session.trigger,
                    tstamp: session.timestamp(),
                    appl_ptr: session.application % boundary,
                    hw_ptr: session.hardware % boundary,
                    delay: session.delay(stream.info.direction),
                    avail: session.available,
                    avail_max: session.avail_max,
                    ..Status::zeroed()
                };
                session.avail_max = status.avail;
                drop(session);
                ptr.write(current, status)?;
            }
            ioctl::DELAY | ioctl::HWSYNC => {
                let mut session = stream.session.lock();
                session.hwsync(&self.card, stream)?;
                let delay = session.delay(stream.info.direction);
                drop(session);
                if cmd == ioctl::DELAY {
                    UserPtr::from(arg).write(current, delay)?;
                }
            }
            ioctl::SYNC_PTR => {
                let ptr = UserPtr::<SyncPtr>::from(arg);
                let request = ptr.read(current)?;
                let response = self.change(stream, |session| {
                    if request.flags & !(SYNC_HWSYNC | SYNC_APPL | SYNC_AVAIL_MIN) != 0 {
                        return Err(StarryError::InvalidInput);
                    }
                    if request.flags & SYNC_HWSYNC != 0 {
                        session.hwsync(&self.card, stream)?;
                    } else {
                        session.update(&self.card, stream);
                    }
                    let boundary = session.sw.boundary.max(1);
                    let application = session.application % boundary;
                    // No mapped PCM buffer exists. Users can acknowledge the
                    // current pointer, but transferring frames requires I/O.
                    if request.flags & SYNC_APPL == 0 && request.control.appl_ptr != application {
                        return Err(StarryError::InvalidInput);
                    }
                    if request.flags & SYNC_AVAIL_MIN == 0 && session.config.is_some() {
                        session.sw.avail_min = request.control.avail_min.max(1);
                    }
                    let mut response = SyncPtr::zeroed();
                    response.flags = request.flags;
                    response.status.state = session.state as i32;
                    response.status.hw_ptr = session.hardware % boundary;
                    response.status.tstamp = session.timestamp();
                    response.control.appl_ptr = application;
                    response.control.avail_min = session.sw.avail_min;
                    Ok(response)
                })?;
                ptr.write(current, response)?;
            }
            ioctl::READI_FRAMES | ioctl::WRITEI_FRAMES => {
                let direction = if cmd == ioctl::READI_FRAMES {
                    Direction::Capture
                } else {
                    Direction::Playback
                };
                if stream.info.direction != direction {
                    return Err(StarryError::InvalidInput);
                }
                let frame = stream.session.lock().frame_bytes()?;
                let ptr = UserPtr::<XferI>::from(arg);
                ptr.write_field(current, 0, 0i64)?;
                let xfer = ptr.read(current)?;
                let result = self.transfer_frames(current, direction, xfer, frame);
                let frames = match &result {
                    Ok(bytes) => (*bytes / frame) as i64,
                    Err(error) => -i64::from(error.linux_errno().into_raw()),
                };
                ptr.write_field(current, 0, frames)?;
                result?;
            }
            _ => return Err(StarryError::NotATty),
        }
        Ok(0)
    }

    fn transfer_frames(
        &self,
        current: &UserTaskRef,
        direction: Direction,
        xfer: XferI,
        frame: usize,
    ) -> StarryResult<usize> {
        let bytes = usize::try_from(xfer.frames)
            .ok()
            .and_then(|frames| frames.checked_mul(frame))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or(StarryError::InvalidInput)?;
        let address = usize::try_from(xfer.buffer).map_err(|_| StarryError::BadAddress)?;
        address.checked_add(bytes).ok_or(StarryError::BadAddress)?;
        if bytes != 0 && address == 0 {
            return Err(StarryError::InvalidInput);
        }
        match direction {
            Direction::Capture => self.transfer(
                current,
                direction,
                bytes,
                Transfer::Capture(&mut VmBytesMut::new(current, address as *mut u8, bytes)),
            ),
            Direction::Playback => self.transfer(
                current,
                direction,
                bytes,
                Transfer::Playback(&mut VmBytes::new(current, address as *const u8, bytes)),
            ),
        }
    }

    fn drain(&self, stream: &Stream, current: &UserTaskRef) -> StarryResult {
        let pending = self.change(stream, |session| {
            if matches!(session.state, State::Open | State::Disconnected) {
                return Err(session.error());
            }
            session.update(&self.card, stream);
            if stream.info.direction == Direction::Capture {
                if session.state == State::Running {
                    let available = session.available;
                    let run = session.run;
                    session.stop(&self.card, stream)?;
                    if available != 0 {
                        session.state = State::Draining;
                        session.available = available;
                        session.capture_drain = run;
                    }
                }
                return if self.nonblocking() {
                    Err(StarryError::WouldBlock)
                } else {
                    Ok(None)
                };
            }
            match session.state {
                State::Prepared if session.application != 0 => session.start(&self.card, stream)?,
                State::Prepared => {
                    session.stop(&self.card, stream)?;
                    return Ok(None);
                }
                State::Xrun => return Err(session.error()),
                _ => {}
            }
            if session.state == State::Running {
                let run = session.run.ok_or(Errno::EBADFD)?;
                session.state = State::Draining;
                session.drain = Some(self.card.begin_drain());
                self.card.advance_drain(stream.group, session);
                return Ok(Some(run));
            }
            Ok(session.run.filter(|_| session.state == State::Draining))
        })?;
        if self.nonblocking() {
            return Err(StarryError::WouldBlock);
        }
        let Some(run) = pending else {
            return Ok(());
        };
        self.wait(stream, current, || {
            let session = stream.session.lock();
            match (session.run == Some(run), session.state) {
                (true, State::Draining) => Err(StarryError::WouldBlock),
                (true, State::Xrun | State::Disconnected) => Err(session.error()),
                _ => Ok(()),
            }
        })
    }
}

impl Session {
    fn configure(&mut self, card: &Card, stream: &Stream, request: &mut HwParams) -> StarryResult {
        if !matches!(self.state, State::Open | State::Setup | State::Prepared) {
            return Err(Errno::EBADFD.into());
        }
        self.stop(card, stream)?;
        self.state = State::Open;
        self.config = None;
        self.reset_counters();
        let config = params::configure(request, &stream.info.configs)?;
        let run = self.configure_run(card, stream, config)?;
        self.config = Some(config);
        self.run = Some(run);
        self.state = State::Setup;
        let frames = u64::from(config.period_frames) * u64::from(config.periods);
        let mut boundary = frames;
        while boundary <= (i64::MAX as u64 - frames) / 2 {
            boundary *= 2;
        }
        self.sw = SwParams {
            tstamp_type: self.sw.tstamp_type,
            period_step: 1,
            avail_min: u64::from(config.period_frames),
            start_threshold: 1,
            stop_threshold: frames,
            boundary,
            ..SwParams::zeroed()
        };
        Ok(())
    }

    fn configure_run(
        &mut self,
        card: &Card,
        stream: &Stream,
        config: rdif_audio::Config,
    ) -> StarryResult<rdif_audio::Run> {
        let result = card.drive_control(stream.group, |control| {
            control.configure(stream.info.id, config)
        });
        if matches!(
            result,
            Err(DriveError::Deadline
                | DriveError::Driver(Error::Gone | Error::ShutdownUnconfirmed | Error::Device))
        ) {
            // A lost configuration completion can leave hardware reserved
            // without a Run to abort. Do not publish a reusable stream.
            self.state = State::Disconnected;
        }
        result.map_err(Into::into)
    }

    fn prepare(&mut self, card: &Card, stream: &Stream) -> StarryResult {
        let config = self.config.ok_or(Errno::EBADFD)?;
        match self.state {
            State::Running | State::Draining => return Err(StarryError::ResourceBusy),
            State::Disconnected => return Err(self.error()),
            State::Prepared | State::Xrun => self.stop(card, stream)?,
            _ => (),
        }
        if self.run.is_none() {
            self.run = Some(self.configure_run(card, stream, config)?);
        }
        self.reset_counters();
        self.state = State::Prepared;
        self.update(card, stream);
        Ok(())
    }

    fn set_sw(&mut self, mut requested: SwParams) -> StarryResult<SwParams> {
        let config = self.config.ok_or(Errno::EBADFD)?;
        let frames = u64::from(config.period_frames) * u64::from(config.periods);
        if !(0..=1).contains(&requested.tstamp_mode)
            || (requested.proto >= 0x0002_000c && requested.tstamp_type > 1)
            || requested.period_step != 1
            || requested.avail_min == 0
            || (requested.silence_size < self.sw.boundary
                && (requested.silence_size > requested.silence_threshold
                    || requested.silence_threshold > frames))
            || (requested.silence_size >= self.sw.boundary && requested.silence_threshold != 0)
        {
            return Err(StarryError::InvalidInput);
        }
        requested.boundary = self.sw.boundary;
        if requested.proto < 0x0002_000c {
            requested.tstamp_type = self.sw.tstamp_type;
        }
        requested.reserved.fill(0);
        requested.padding = 0;
        self.sw = requested;
        Ok(requested)
    }

    fn hwsync(&mut self, card: &Card, stream: &Stream) -> StarryResult {
        if self.config.is_none() {
            return Err(Errno::EBADFD.into());
        }
        self.update(card, stream);
        if matches!(self.state, State::Xrun | State::Disconnected) {
            return Err(self.error());
        }
        Ok(())
    }

    fn delay(&self, direction: Direction) -> i64 {
        match direction {
            Direction::Capture => self.available as i64,
            Direction::Playback => self.application.saturating_sub(self.hardware) as i64,
        }
    }
}
