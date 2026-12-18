//! Task-context owners for the control port and physical PCM queue groups.

// RV32 没有 64 位原子指令；`fallback` 后端保持同一 API 与语义。
use portable_atomic::{AtomicU64};
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{ sync::atomic::{AtomicBool, AtomicUsize, Ordering}, time::Duration};

use ax_driver::BindingInfo;
use ax_runtime::hal::irq::{self, AutoEnable, IrqHandle, IrqRequest, IrqReturn, ShareMode};
use ax_std::os::arceos::task::{
    self as scheduler,
    sync::{
        WaitQueue,
        irq::{IrqWaitCell, IrqWaitRegistration},
    },
};
use rdif_audio::{
    AudioDevice, Control, ControlStep, DataGroup, Direction, Error, Finish, GroupId, Parts,
};

use super::{Session, State, Stream, map_error, params};
use crate::{StarryError, StarryResult, sync::Mutex};

const POLL_INTERVAL: Duration = Duration::from_millis(1);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) enum DriveError {
    Driver(Error),
    Deadline,
}

impl From<DriveError> for StarryError {
    fn from(error: DriveError) -> Self {
        match error {
            DriveError::Driver(error) => map_error(error),
            DriveError::Deadline => Self::TimedOut,
        }
    }
}

pub(super) struct Card {
    pub(super) index: u8,
    pub(super) name: String,
    pub(super) streams: Vec<Arc<Stream>>,
    pub(super) groups: Vec<Group>,
    control: Mutex<Box<dyn Control>>,
    irqs: Vec<IrqHandle>,
    work: Arc<Work>,
}

pub(super) struct Group {
    id: GroupId,
    pub(super) data: Mutex<Box<dyn DataGroup>>,
    interval: Option<Duration>,
    active: AtomicUsize,
}

#[derive(Default)]
struct Work {
    // IRQ and task-side submissions publish group work. The worker exchanges
    // the bits before servicing, preserving posts during service.
    groups: AtomicU64,
    control: AtomicBool,
    draining: AtomicUsize,
    notify: IrqWaitCell,
    park: WaitQueue,
    // Published only after control service; WaitIrq callers recheck the epoch
    // before parking so an IRQ racing the control call cannot be lost.
    control_epoch: AtomicU64,
    control_wait: WaitQueue,
}

#[derive(Default)]
struct GroupSchedule {
    next: Option<Duration>,
    last_error: Option<Error>,
}

pub(super) struct DrainWait {
    deadline: Duration,
    next: DrainStep,
}

enum DrainStep {
    At(Duration),
    Irq(u64),
}

impl Card {
    pub(super) fn new(
        index: u8,
        device: Box<dyn AudioDevice>,
        binding: BindingInfo,
    ) -> StarryResult<Arc<Self>> {
        let name = String::from(device.name());
        let Parts {
            streams,
            control,
            groups,
            irqs,
        } = device.into_parts().map_err(map_error)?;
        let mut card = Self {
            index,
            name,
            control: Mutex::new(control),
            streams: Vec::new(),
            groups: groups
                .into_vec()
                .into_iter()
                .map(|data| Group {
                    id: data.id(),
                    interval: data
                        .service_interval()
                        .filter(|duration| !duration.is_zero()),
                    active: AtomicUsize::new(0),
                    data: Mutex::new(data),
                })
                .collect(),
            irqs: Vec::new(),
            work: Arc::new(Work::default()),
        };
        for (position, group) in card.groups.iter().enumerate() {
            if group.id.0 >= 64
                || card.groups[..position]
                    .iter()
                    .any(|other| other.id == group.id)
            {
                return Err(StarryError::InvalidInput);
            }
        }
        let mut counts = [0u8; 2];
        for info in streams.into_vec() {
            if card.streams.iter().any(|stream| stream.info.id == info.id) {
                return Err(StarryError::InvalidInput);
            }
            let group = card
                .groups
                .iter()
                .position(|group| group.id == info.group)
                .ok_or(StarryError::InvalidInput)?;
            if !info
                .configs
                .iter()
                .copied()
                .any(|config| params::geometry(config).is_some())
            {
                continue;
            }
            let count = &mut counts[usize::from(info.direction == Direction::Capture)];
            // Linux reserves eight minor numbers per direction on each card.
            if *count == 8 {
                return Err(StarryError::InvalidInput);
            }
            card.streams
                .push(Arc::new(Stream::new(info, *count, group)));
            *count += 1;
        }
        if card.streams.is_empty() {
            return Err(StarryError::NoSuchDevice);
        }
        let mut sources = Vec::new();
        for mut endpoint in irqs.into_vec() {
            if sources.contains(&endpoint.source_id) {
                return Err(StarryError::InvalidInput);
            }
            sources.push(endpoint.source_id);
            let source = binding
                .irq_for_source_cloned(usize::from(endpoint.source_id.0))
                .ok_or(StarryError::NoSuchDevice)?;
            let irq_id = ax_runtime::irq::resolve_binding_irq(source)
                .map_err(|_| StarryError::NoSuchDevice)?;
            let work = card.work.clone();
            let request = IrqRequest::new(move |_| {
                let ack = endpoint.handler.ack();
                if !ack.handled {
                    return IrqReturn::Unhandled;
                }
                if !ack.groups.is_empty() {
                    let mut groups = 0;
                    for index in 0u16..64 {
                        if ack.groups.contains(GroupId(index)) {
                            groups |= 1 << index;
                        }
                    }
                    work.groups.fetch_or(groups, Ordering::Release);
                }
                if ack.control_work {
                    work.control.store(true, Ordering::Release);
                }
                if ack.control_work || !ack.groups.is_empty() {
                    let _ = work.notify.notify();
                    IrqReturn::Wake
                } else {
                    IrqReturn::Handled
                }
            })
            .share_mode(ShareMode::Shared)
            .auto_enable(AutoEnable::No);
            let handle =
                irq::request_irq(irq_id, request).map_err(|_| StarryError::ResourceBusy)?;
            card.irqs.push(handle);
        }
        for &handle in &card.irqs {
            irq::enable_irq(handle).map_err(|_| StarryError::Io)?;
        }
        let card = Arc::new(card);
        let worker = card.clone();
        // The kernel publishes these static devices once, with no hot-unplug path.
        crate::task::kernel_thread_builder("audio-service".into())
            .spawn(move || worker.service())
            .map_err(|_| StarryError::NoMemory)?;
        Ok(card)
    }

    pub(super) fn activate_group(&self, group: usize) {
        let group = &self.groups[group];
        if group.interval.is_some() && group.active.fetch_add(1, Ordering::AcqRel) == 0 {
            let _ = self.work.notify.notify();
        }
    }

    pub(super) fn deactivate_group(&self, group: usize) {
        let group = &self.groups[group];
        if group.interval.is_some() {
            group.active.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(super) fn schedule_group(&self, group: usize) {
        self.work
            .groups
            .fetch_or(1 << self.groups[group].id.0, Ordering::Release);
        let _ = self.work.notify.notify();
    }

    pub(super) fn begin_drain(&self) -> DrainWait {
        let now = ax_runtime::hal::time::monotonic_time();
        self.work.draining.fetch_add(1, Ordering::AcqRel);
        let _ = self.work.notify.notify();
        DrainWait {
            deadline: now + CONTROL_TIMEOUT,
            next: DrainStep::At(now),
        }
    }

    pub(super) fn end_drain(&self) {
        self.work.draining.fetch_sub(1, Ordering::AcqRel);
    }

    pub(super) fn advance_drain(&self, group: usize, session: &mut Session) -> bool {
        let (Some(drain), Some(run)) = (session.drain.as_mut(), session.run) else {
            return false;
        };
        let now = ax_runtime::hal::time::monotonic_time();
        let epoch = self.work.control_epoch.load(Ordering::Acquire);
        let due = match drain.next {
            DrainStep::At(when) => now >= when,
            DrainStep::Irq(previous) => epoch != previous,
        };
        let result = if now >= drain.deadline {
            Err(Error::TimedOut)
        } else if due {
            self.control.lock().finish(run, Finish::Drain)
        } else {
            return false;
        };
        match result {
            Ok(ControlStep::WaitIrq) => {
                drain.next = DrainStep::Irq(epoch);
                return false;
            }
            Ok(ControlStep::RetryAfter(delay)) => {
                self.schedule_group(group);
                drain.next = DrainStep::At(now + delay.max(POLL_INTERVAL));
                return false;
            }
            Err(Error::Busy) => {
                drain.next = DrainStep::At(now + POLL_INTERVAL);
                return false;
            }
            Ok(ControlStep::Ready(())) => {
                session.hardware = session.application;
                session.available = 0;
                session.run = None;
                session.deactivate(self, group);
                session.state = State::Setup;
            }
            Err(error) => session.fault(error),
        }
        session.drain = None;
        self.end_drain();
        true
    }

    pub(super) fn drive<T>(
        &self,
        group: usize,
        operation: impl FnMut(&mut dyn Control) -> Result<ControlStep<T>, Error>,
    ) -> StarryResult<T> {
        self.drive_control(group, operation).map_err(Into::into)
    }

    pub(super) fn drive_control<T>(
        &self,
        group: usize,
        mut operation: impl FnMut(&mut dyn Control) -> Result<ControlStep<T>, Error>,
    ) -> Result<T, DriveError> {
        let deadline = ax_runtime::hal::time::monotonic_time() + CONTROL_TIMEOUT;
        loop {
            let epoch = self.work.control_epoch.load(Ordering::Acquire);
            let step = operation(self.control.lock().as_mut());
            let now = ax_runtime::hal::time::monotonic_time();
            let remaining = deadline.saturating_sub(now);
            match step {
                Ok(ControlStep::Ready(value)) => return Ok(value),
                Err(Error::Busy) if !remaining.is_zero() => {
                    ax_std::thread::sleep(POLL_INTERVAL.min(remaining));
                }
                Err(error) => return Err(DriveError::Driver(error)),
                Ok(_) if remaining.is_zero() => return Err(DriveError::Deadline),
                Ok(ControlStep::WaitIrq) => {
                    self.work.control_wait.wait_timeout_until(remaining, || {
                        self.work.control_epoch.load(Ordering::Acquire) != epoch
                    });
                }
                Ok(ControlStep::RetryAfter(delay)) => {
                    self.schedule_group(group);
                    ax_std::thread::sleep(delay.max(POLL_INTERVAL).min(remaining));
                }
            }
        }
    }

    fn service(&self) {
        let current = scheduler::thread::current::current_thread_handle()
            .expect("audio worker is a kernel thread");
        let registration = IrqWaitRegistration::new(current.wake_handle());
        let mut schedules: Vec<_> = self
            .groups
            .iter()
            .map(|_| GroupSchedule::default())
            .collect();
        loop {
            let now = ax_runtime::hal::time::monotonic_time();
            let drain_timer =
                (self.work.draining.load(Ordering::Acquire) != 0).then_some(now + POLL_INTERVAL);
            let deadline = schedules
                .iter()
                .filter_map(|schedule| schedule.next)
                .chain(drain_timer)
                .min();
            super::super::irq_service::complete_irq_service_cycle(
                self.work.notify.register(&registration),
                |token| match deadline {
                    Some(deadline) => {
                        let remaining =
                            deadline.saturating_sub(ax_runtime::hal::time::monotonic_time());
                        if !remaining.is_zero() {
                            self.work
                                .park
                                .wait_timeout_until(remaining, || !token.is_attached());
                        }
                    }
                    None => self.work.park.wait_until(|| !token.is_attached()),
                },
                || self.service_pending(&mut schedules),
            )
            .expect("the audio worker exclusively owns its wait registration");
        }
    }

    fn service_pending(&self, schedules: &mut [GroupSchedule]) {
        if self.work.control.swap(false, Ordering::AcqRel) {
            let result = self.control.lock().service();
            if let Err(error) = result {
                debug!("audio control service {}: {error}", self.name);
            }
            self.work.control_epoch.fetch_add(1, Ordering::Release);
            self.work.control_wait.notify_all();
            if result == Ok(true) {
                self.work.control.store(true, Ordering::Release);
                let _ = self.work.notify.notify();
            }
        }
        let groups = self.work.groups.swap(0, Ordering::AcqRel);
        for (index, (group, schedule)) in self.groups.iter().zip(schedules).enumerate() {
            let now = ax_runtime::hal::time::monotonic_time();
            let interval = group
                .interval
                .filter(|_| group.active.load(Ordering::Acquire) != 0);
            let timer_due = interval.is_some() && schedule.next.is_none_or(|next| next <= now);
            if timer_due || interval.is_none() {
                schedule.next = interval.map(|interval| now + interval);
            }
            if !timer_due && groups & (1 << group.id.0) == 0 {
                continue;
            }
            let result = group.data.lock().service();
            let error = result.err();
            let changed = error != schedule.last_error;
            schedule.last_error = error;
            if changed && let Some(error) = error {
                debug!(
                    "audio data service {} group {:?}: {error}",
                    self.name, group.id
                );
            }
            if result == Ok(true) || changed || !timer_due {
                for stream in self.streams.iter().filter(|stream| stream.group == index) {
                    stream.wake();
                }
            }
            if group.interval.is_none() && result == Ok(true) {
                self.schedule_group(index);
            }
        }
        if self.work.draining.load(Ordering::Acquire) != 0 {
            for stream in &self.streams {
                // A user request can hold this lock while waiting for the worker
                // to service control IRQs. Never wait for the lock in the worker.
                let changed = stream
                    .session
                    .try_lock()
                    .is_some_and(|mut session| self.advance_drain(stream.group, &mut session));
                if changed {
                    stream.wake();
                }
            }
        }
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        // Only failed initialization reaches this path. No stream was published.
        let mut control = self.control.lock();
        if let Err(error) = control.quiesce_irqs() {
            error!("failed to mask audio device {}: {error}", self.name);
        }
        for handle in self.irqs.drain(..) {
            let _ = irq::disable_irq(handle);
            let _ = irq::synchronize_irq(handle);
            if let Err(error) = irq::free_irq(handle) {
                error!("failed to release audio IRQ for {}: {error:?}", self.name);
            }
        }
        let deadline = ax_runtime::hal::time::monotonic_time() + CONTROL_TIMEOUT;
        loop {
            match control.shutdown() {
                Ok(ControlStep::Ready(())) => break,
                Ok(ControlStep::RetryAfter(delay)) => {
                    let remaining =
                        deadline.saturating_sub(ax_runtime::hal::time::monotonic_time());
                    if remaining.is_zero() {
                        error!("audio device {} shutdown timed out", self.name);
                        break;
                    }
                    ax_std::thread::sleep(delay.max(POLL_INTERVAL).min(remaining));
                    let _ = control.service();
                }
                result => {
                    error!(
                        "audio device {} shutdown was unconfirmed: {result:?}",
                        self.name
                    );
                    break;
                }
            }
        }
    }
}
