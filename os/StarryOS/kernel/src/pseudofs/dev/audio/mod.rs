//! Linux interleaved PCM sessions backed by portable audio endpoints.

use alloc::{borrow::Cow, format, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use alsa_pcm_uapi::{Info, SwParams, Timespec};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{DeviceId, NodeFlags, SpecialNodeKind, VfsError, VfsResult};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use bytemuck::Zeroable;
use linux_raw_sys::general::{O_ACCMODE, O_NONBLOCK, O_RDONLY, O_WRONLY};
use rdif_audio::{Config, Direction, Error, Finish, Run, StreamInfo};

use crate::{
    Errno, StarryError, StarryResult,
    device::{DeviceDriver, DeviceNode, DeviceOpenAction},
    file::{File as KernelFile, FileLike, IoDst, IoSrc, Kstat, StatfsIdentity},
    pseudofs::{DirSchema, SimpleFs},
    sync::Mutex,
    task::{
        UserTaskRef, current_user_task,
        future::{UserWaitOutcome, block_on_user, poll_exclusive},
    },
};

mod control;
mod params;
mod pcm;
mod runtime;

use runtime::Card;

static CARDS: OnceLock<Vec<Arc<Card>>> = OnceLock::new();
const PCM_EVENTS: IoEvents = IoEvents::IN
    .union(IoEvents::RDNORM)
    .union(IoEvents::OUT)
    .union(IoEvents::WRNORM)
    .union(IoEvents::ERR)
    .union(IoEvents::HUP);
const TRANSFER_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum State {
    Open         = 0,
    Setup        = 1,
    Prepared     = 2,
    Running      = 3,
    Xrun         = 4,
    Draining     = 5,
    Disconnected = 8,
}

struct Session {
    state: State,
    config: Option<Config>,
    run: Option<Run>,
    active: bool,
    sw: SwParams,
    hardware: u64,
    application: u64,
    available: u64,
    avail_max: u64,
    trigger: Timespec,
    // Retains capture frames already taken from hardware across a user-copy fault.
    pending: Vec<u8>,
    drain: Option<runtime::DrainWait>,
    capture_drain: Option<Run>,
}

impl Session {
    fn new() -> Self {
        Self {
            state: State::Open,
            config: None,
            run: None,
            active: false,
            sw: SwParams::zeroed(),
            hardware: 0,
            application: 0,
            available: 0,
            avail_max: 0,
            trigger: Timespec::zeroed(),
            pending: Vec::new(),
            drain: None,
            capture_drain: None,
        }
    }

    fn frame_bytes(&self) -> StarryResult<usize> {
        self.config
            .and_then(Config::frame_bytes)
            .ok_or_else(|| Errno::EBADFD.into())
    }

    fn error(&self) -> StarryError {
        match self.state {
            State::Xrun => StarryError::BrokenPipe,
            State::Disconnected => StarryError::NoSuchDevice,
            _ => Errno::EBADFD.into(),
        }
    }

    fn timestamp(&self) -> Timespec {
        let time = if self.sw.tstamp_type == 0 {
            ax_runtime::hal::time::wall_time()
        } else {
            ax_runtime::hal::time::monotonic_time()
        };
        Timespec {
            seconds: time.as_secs() as i64,
            nanoseconds: i64::from(time.subsec_nanos()),
        }
    }

    fn update(&mut self, card: &Card, stream: &Stream) {
        let Some(run) = self.run else {
            return;
        };
        if !matches!(
            self.state,
            State::Prepared | State::Running | State::Draining
        ) {
            return;
        }
        match card.groups[stream.group].data.lock().progress(run) {
            Ok(progress) => {
                self.hardware = progress.hw_frames;
                let pending = self
                    .config
                    .and_then(Config::frame_bytes)
                    .map_or(0, |frame| (self.pending.len() / frame) as u64);
                self.available = u64::from(progress.available_frames) + pending;
                self.avail_max = self.avail_max.max(self.available);
                if self.state == State::Running && self.available >= self.sw.stop_threshold {
                    self.fault(Error::Xrun);
                }
            }
            Err(Error::Again) => self.available = 0,
            Err(Error::BadState) if self.drain.is_some() => {}
            Err(error) => self.fault(error),
        }
    }

    fn fault(&mut self, error: Error) {
        self.state = match error {
            Error::Gone | Error::ShutdownUnconfirmed => State::Disconnected,
            _ => State::Xrun,
        };
        self.available = 0;
    }

    fn start(&mut self, card: &Card, stream: &Stream) -> StarryResult {
        if self.state != State::Prepared {
            return Err(self.error());
        }
        let run = self.run.ok_or(Errno::EBADFD)?;
        card.drive(stream.group, |control| control.start(run))?;
        self.active = true;
        card.activate_group(stream.group);
        self.trigger = self.timestamp();
        self.state = State::Running;
        Ok(())
    }

    fn deactivate(&mut self, card: &Card, group: usize) {
        if core::mem::take(&mut self.active) {
            card.deactivate_group(group);
        }
    }

    fn stop(&mut self, card: &Card, stream: &Stream) -> StarryResult {
        if self.drain.take().is_some() {
            card.end_drain();
        }
        if self.run.is_none() && self.state == State::Disconnected {
            return Err(self.error());
        }
        if let Some(run) = self.run {
            let stopped = card.drive(stream.group, |control| control.finish(run, Finish::Abort));
            self.deactivate(card, stream.group);
            if let Err(error) = stopped {
                // Retain the run so a subsequent abort can retry ownership release.
                self.state = State::Disconnected;
                return Err(error);
            }
            self.run = None;
        }
        self.state = State::Setup;
        self.capture_drain = None;
        self.pending.clear();
        self.available = 0;
        Ok(())
    }

    fn reset_counters(&mut self) {
        self.hardware = 0;
        self.application = 0;
        self.available = 0;
        self.avail_max = 0;
        self.trigger = Timespec::zeroed();
        self.pending.clear();
    }
}

struct Stream {
    info: StreamInfo,
    number: u8,
    group: usize,
    busy: AtomicBool,
    session: Mutex<Session>,
    openers: PollSet,
    pollers: PollSet,
    transfers: PollSet,
}

impl Stream {
    fn new(info: StreamInfo, number: u8, group: usize) -> Self {
        Self {
            info,
            number,
            group,
            busy: AtomicBool::new(false),
            session: Mutex::new(Session::new()),
            openers: PollSet::new(),
            pollers: PollSet::new(),
            transfers: PollSet::new(),
        }
    }

    fn info(&self, card: &Card) -> Info {
        let mut info = Info::zeroed();
        info.card = i32::from(card.index);
        info.device = u32::from(self.number);
        info.stream = i32::from(self.info.direction == Direction::Capture);
        info.subdevices_count = 1;
        info.subdevices_avail = u32::from(!self.busy.load(Ordering::Acquire));
        copy_name(&mut info.id, card.name.as_bytes());
        copy_name(&mut info.name, card.name.as_bytes());
        info
    }

    fn wake(&self) {
        // SAFETY: task context, with no session or queue lock held. Waiters
        // recheck their own availability threshold and current PCM generation.
        unsafe {
            self.pollers.wake_all(PCM_EVENTS);
            self.transfers.wake_all(PCM_EVENTS);
        }
    }

    fn reserve(&self, current: &UserTaskRef, nonblocking: bool) -> StarryResult {
        let attempt = poll_exclusive(
            || {
                if self
                    .busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    Poll::Ready(Ok(()))
                } else if nonblocking {
                    Poll::Ready(Err(StarryError::ResourceBusy))
                } else if self.session.lock().state == State::Disconnected {
                    Poll::Ready(Err(StarryError::NoSuchDevice))
                } else {
                    Poll::Pending
                }
            },
            |registrar| {
                // SAFETY: task context; registration is followed by another reservation attempt.
                unsafe {
                    registrar.register_exclusive(&self.openers, IoEvents::OUT | IoEvents::ERR)
                };
            },
        );
        wait_result(block_on_user(current, attempt))
    }
}

struct AudioNode {
    card: Arc<Card>,
    stream: Option<Arc<Stream>>,
}

impl DeviceDriver for AudioNode {
    fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }
    fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }

    fn open_file(
        &self,
        current: &UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<DeviceOpenAction> {
        let base = KernelFile::new(file, flags)?;
        if let Some(stream) = &self.stream {
            if matches!(
                (stream.info.direction, flags & O_ACCMODE),
                (Direction::Capture, O_WRONLY) | (Direction::Playback, O_RDONLY)
            ) {
                return Err(StarryError::InvalidInput);
            }
            stream.reserve(current, flags & O_NONBLOCK != 0)?;
        }
        Ok(DeviceOpenAction::Session(Arc::new(AudioFile {
            base,
            card: self.card.clone(),
            stream: self.stream.clone(),
        })))
    }
}

struct AudioFile {
    base: KernelFile,
    card: Arc<Card>,
    stream: Option<Arc<Stream>>,
}

impl Drop for AudioFile {
    fn drop(&mut self) {
        if let Some(stream) = &self.stream {
            let released = {
                let mut session = stream.session.lock();
                match session.stop(&self.card, stream) {
                    Ok(()) => {
                        *session = Session::new();
                        true
                    }
                    Err(error) => {
                        error!(
                            "failed to stop {} PCM {:?}: {error}",
                            self.card.name, stream.info.id
                        );
                        false
                    }
                }
            };
            // Leave a failed abort reserved. A new open must never replace its run.
            if released {
                stream.busy.store(false, Ordering::Release);
            }
            // SAFETY: final close published the released or disconnected state
            // and dropped the session lock before waking task-context openers.
            unsafe {
                if released {
                    stream.openers.wake(IoEvents::OUT);
                } else {
                    stream.openers.wake_all(IoEvents::ERR);
                }
            }
            stream.wake();
        }
    }
}

impl AudioFile {
    fn pcm(&self, direction: Direction) -> StarryResult<&Stream> {
        self.stream
            .as_deref()
            .filter(|stream| stream.info.direction == direction)
            .ok_or(StarryError::BadFileDescriptor)
    }

    fn change<T>(
        &self,
        stream: &Stream,
        action: impl FnOnce(&mut Session) -> StarryResult<T>,
    ) -> StarryResult<T> {
        let result = action(&mut stream.session.lock());
        stream.wake();
        result
    }

    fn wait<T>(
        &self,
        stream: &Stream,
        current: &UserTaskRef,
        mut operation: impl FnMut() -> StarryResult<T>,
    ) -> StarryResult<T> {
        let attempt = poll_exclusive(
            || match operation() {
                Err(error) if error.is_would_block() && !self.nonblocking() => Poll::Pending,
                result => Poll::Ready(result),
            },
            |registrar| {
                // SAFETY: the future registers in task context and rechecks before parking.
                unsafe { registrar.register_exclusive(&stream.transfers, PCM_EVENTS) };
            },
        );
        wait_result(block_on_user(current, attempt))
    }

    fn transfer(
        &self,
        current: &UserTaskRef,
        direction: Direction,
        bytes: usize,
        mut io: Transfer<'_, '_>,
    ) -> StarryResult<usize> {
        let stream = self.pcm(direction)?;
        if bytes == 0 {
            return Ok(0);
        }
        let (run, frame) = self.change(stream, |session| {
            let frame = session.frame_bytes()?;
            if !bytes.is_multiple_of(frame) {
                return Err(StarryError::InvalidInput);
            }
            session.update(&self.card, stream);
            if !matches!(session.state, State::Prepared | State::Running) {
                return Err(session.error());
            }
            if direction == Direction::Capture
                && session.state == State::Prepared
                && (bytes / frame) as u64 >= session.sw.start_threshold
            {
                session.start(&self.card, stream)?;
            }
            Ok((session.run.ok_or(Errno::EBADFD)?, frame))
        })?;
        let chunk = (TRANSFER_BYTES / frame).max(1) * frame;
        let mut scratch = Vec::new();
        if direction == Direction::Playback {
            scratch
                .try_reserve_exact(chunk)
                .map_err(|_| StarryError::NoMemory)?;
        }
        let mut written = 0;
        let mut staged = 0;
        while written < bytes {
            let result = self.wait(stream, current, || {
                let mut session = stream.session.lock();
                if direction == Direction::Capture
                    && session.capture_drain == Some(run)
                    && session.state == State::Draining
                {
                    session.state = State::Setup;
                    session.capture_drain = None;
                    session.available = 0;
                    return Ok(0);
                }
                if session.run != Some(run)
                    || !matches!(session.state, State::Prepared | State::Running)
                {
                    return Err(session.error());
                }
                session.update(&self.card, stream);
                if !matches!(session.state, State::Prepared | State::Running) {
                    return Err(session.error());
                }
                let limit = chunk.min(bytes - written);
                let count = ((session.available.min(limit as u64 / frame as u64)) as usize) * frame;
                if count == 0
                    || (direction == Direction::Capture && session.state != State::Running)
                {
                    return Err(StarryError::WouldBlock);
                }
                let group = &self.card.groups[stream.group].data;
                let actual = match &mut io {
                    Transfer::Capture(destination) => {
                        if session.pending.is_empty() {
                            session
                                .pending
                                .try_reserve_exact(count)
                                .map_err(|_| StarryError::NoMemory)?;
                            session.pending.resize(count, 0);
                            let result = group.lock().read(run, &mut session.pending);
                            let transferred = transfer_count(&mut session, result, count, frame);
                            session
                                .pending
                                .truncate(transferred.as_ref().copied().unwrap_or(0));
                            if transferred? == 0 {
                                return Err(StarryError::WouldBlock);
                            }
                        }
                        let actual = session.pending.len().min(count);
                        // Keep the capture prefix until a faultable copy succeeds.
                        destination.write_all(&session.pending[..actual])?;
                        session.pending.drain(..actual);
                        actual
                    }
                    Transfer::Playback(source) => {
                        if staged == 0 {
                            scratch.resize(count, 0);
                            source.read_exact(&mut scratch)?;
                            staged = count;
                        }
                        let request = staged.min(count);
                        let result = group.lock().write(run, &scratch[..request]);
                        let actual = transfer_count(&mut session, result, request, frame)?;
                        if actual == 0 {
                            return Err(StarryError::WouldBlock);
                        }
                        scratch.copy_within(actual..staged, 0);
                        staged -= actual;
                        actual
                    }
                };
                session.application += (actual / frame) as u64;
                if direction == Direction::Playback
                    && session.state == State::Prepared
                    && session.application >= session.sw.start_threshold
                {
                    // Data has already been committed, so the next transfer reports any fault.
                    if let Err(error) = session.start(&self.card, stream) {
                        warn!("audio playback start: {error}");
                        session.state = State::Xrun;
                    }
                }
                Ok(actual)
            });
            stream.wake();
            match result {
                Ok(0) => break,
                Ok(count) => written += count,
                Err(_) if written != 0 => break,
                Err(error) => return Err(error),
            }
        }
        Ok(written)
    }
}

enum Transfer<'a, 'buffer> {
    Capture(&'a mut IoDst<'buffer>),
    Playback(&'a mut IoSrc<'buffer>),
}

fn wait_result<T>(outcome: UserWaitOutcome<StarryResult<T>>) -> StarryResult<T> {
    match outcome {
        UserWaitOutcome::Ready(result) => result,
        UserWaitOutcome::Interrupted => Err(StarryError::Interrupted),
        UserWaitOutcome::TimedOut => Err(StarryError::TimedOut),
    }
}

fn transfer_count(
    session: &mut Session,
    result: Result<u32, Error>,
    len: usize,
    frame: usize,
) -> StarryResult<usize> {
    match result {
        Ok(frames) if frames as usize <= len / frame => Ok(frames as usize * frame),
        Ok(_) => {
            session.fault(Error::Device);
            Err(StarryError::Io)
        }
        Err(error) => {
            if matches!(
                error,
                Error::Xrun | Error::Gone | Error::ShutdownUnconfirmed
            ) {
                session.fault(error);
            }
            Err(map_error(error))
        }
    }
}

impl FileLike for AudioFile {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.base.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.pcm(Direction::Playback).map(|_| ())
    }
    fn validate_read_access(&self) -> StarryResult {
        self.pcm(Direction::Capture).map(|_| ())
    }
    fn validate_vectored_io(&self, len: usize) -> StarryResult {
        if let Some(stream) = &self.stream
            && len != 0
        {
            let session = stream.session.lock();
            return Err(if session.state == State::Open {
                session.error()
            } else {
                StarryError::InvalidInput
            });
        }
        Ok(())
    }
    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }
    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }
    fn open_flags(&self) -> u32 {
        self.base.open_flags() & !O_NONBLOCK
    }
    fn nonblocking(&self) -> bool {
        self.base.nonblocking()
    }
    fn set_nonblocking(&self, value: bool) -> StarryResult {
        self.base.set_nonblocking(value)?;
        if let Some(stream) = &self.stream {
            stream.wake();
        }
        Ok(())
    }
    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.transfer(
            &current_user_task(),
            Direction::Capture,
            dst.remaining_mut(),
            Transfer::Capture(dst),
        )
    }
    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.transfer(
            &current_user_task(),
            Direction::Playback,
            src.remaining(),
            Transfer::Playback(src),
        )
    }
    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        if let Some(stream) = &self.stream {
            self.pcm_ioctl(stream, current, cmd, arg)
        } else {
            control::ioctl(&self.card, current, cmd, arg)
        }
    }
}

impl Pollable for AudioFile {
    fn poll(&self) -> IoEvents {
        let Some(stream) = &self.stream else {
            return IoEvents::empty();
        };
        let ready = if stream.info.direction == Direction::Capture {
            IoEvents::IN | IoEvents::RDNORM
        } else {
            IoEvents::OUT | IoEvents::WRNORM
        };
        let mut session = stream.session.lock();
        session.update(&self.card, stream);
        match session.state {
            State::Open | State::Setup | State::Xrun => ready | IoEvents::ERR,
            State::Disconnected => IoEvents::ERR | IoEvents::HUP,
            State::Draining if stream.info.direction == Direction::Capture => ready,
            _ if session.available >= session.sw.avail_min => ready,
            _ => IoEvents::empty(),
        }
    }
    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        if let Some(stream) = &self.stream {
            // SAFETY: delegated registration preserves the caller's task context.
            unsafe { sink.register_shared(&stream.pollers, events) };
        }
    }
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(stream) = &self.stream {
            // SAFETY: delegated registration preserves the caller's task context.
            unsafe { sink.register_exclusive(&stream.pollers, events) };
        }
    }
}

pub(super) fn devices(fs: Arc<SimpleFs>) -> Option<DirSchema> {
    let cards = CARDS.call_once(|| {
        let devices = match ax_driver::audio::take_rdif_audio_devices() {
            Ok(devices) => devices,
            Err(error) => {
                warn!("audio probe: {error:?}");
                return Vec::new();
            }
        };
        let mut cards = Vec::new();
        for (device, binding) in devices {
            if cards.len() == 8 {
                break;
            }
            match Card::new(cards.len() as u8, device, binding) {
                Ok(card) => cards.push(card),
                Err(error) => warn!("audio card initialization: {error}"),
            }
        }
        cards
    });
    if cards.is_empty() {
        return None;
    }
    let mut devices = DirSchema::new();
    for card in cards {
        let add_node = |devices: &mut DirSchema, name, minor, stream| {
            devices.add(
                name,
                DeviceNode::new(
                    fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    DeviceId::new(116, minor),
                    Arc::new(AudioNode {
                        card: card.clone(),
                        stream,
                    }),
                )
                .into_ops(),
            );
        };
        let base = u32::from(card.index) * 32;
        add_node(&mut devices, format!("controlC{}", card.index), base, None);
        for stream in &card.streams {
            let (suffix, offset) = match stream.info.direction {
                Direction::Playback => ('p', 16),
                Direction::Capture => ('c', 24),
            };
            let number = stream.number;
            let name = format!("pcmC{}D{number}{suffix}", card.index);
            add_node(
                &mut devices,
                name,
                base + offset + u32::from(number),
                Some(stream.clone()),
            );
        }
    }
    Some(devices)
}

fn map_error(error: Error) -> StarryError {
    match error {
        Error::Invalid => StarryError::InvalidInput,
        Error::Unsupported => StarryError::OperationNotSupported,
        Error::BadState => Errno::EBADFD.into(),
        Error::Busy => StarryError::ResourceBusy,
        Error::Again => StarryError::WouldBlock,
        Error::Xrun => StarryError::BrokenPipe,
        Error::Gone => StarryError::NoSuchDevice,
        Error::NoMemory => StarryError::NoMemory,
        Error::TimedOut => StarryError::TimedOut,
        _ => StarryError::Io,
    }
}

fn copy_name(output: &mut [u8], name: &[u8]) {
    let len = name.len().min(output.len().saturating_sub(1));
    output[..len].copy_from_slice(&name[..len]);
}
