//! Linux evdev client lifetime belongs to the open file description.

use alloc::{borrow::Cow, collections::VecDeque, sync::Arc};
use core::time::Duration;

use ax_input::Event;
use ax_runtime::hal::time::{monotonic_time, wall_time};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use linux_raw_sys::{
    general::{
        __kernel_old_time_t, __kernel_suseconds_t, CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME,
        O_ACCMODE, O_NONBLOCK, O_WRONLY,
    },
    ioctl::{EVIOCGRAB, EVIOCREVOKE, EVIOCSCLOCKID},
};
use zerocopy::{Immutable, IntoBytes};

use super::{EventDev, EventDevice, READ_AHEAD_CAP};
use crate::{
    StarryError, StarryResult,
    file::{File as KernelFile, FileLike, IoDst, IoSrc, Kstat},
    mm::UserPtr,
    sync::RawSpinLock,
    task::{
        UserTaskRef, current_user_task,
        future::{block_on_user, poll_io},
    },
};

#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct InputEvent {
    seconds: __kernel_old_time_t,
    microseconds: __kernel_suseconds_t,
    event_type: u16,
    code: u16,
    value: i32,
}

type TimedEvent = (Duration, Event);

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventClock {
    Realtime,
    Monotonic,
    Boottime,
}

impl EventClock {
    fn from_id(id: u32) -> StarryResult<Self> {
        match id {
            CLOCK_REALTIME => Ok(Self::Realtime),
            CLOCK_MONOTONIC => Ok(Self::Monotonic),
            CLOCK_BOOTTIME => Ok(Self::Boottime),
            _ => Err(StarryError::InvalidInput),
        }
    }

    fn timestamp(self, times: EventTimes) -> Duration {
        match self {
            Self::Realtime => times.realtime,
            // Starry's CLOCK_BOOTTIME currently shares its monotonic source,
            // as in sys_clock_gettime; there is no suspended-time offset.
            Self::Monotonic | Self::Boottime => times.monotonic,
        }
    }
}

/// One hardware event is sampled once, then each client selects its domain.
#[derive(Clone, Copy)]
pub(super) struct EventTimes {
    realtime: Duration,
    monotonic: Duration,
}

impl EventTimes {
    pub(super) fn capture() -> Self {
        Self {
            realtime: wall_time(),
            monotonic: monotonic_time(),
        }
    }
}

struct ClientState {
    events: VecDeque<TimedEvent>,
    /// Only events through the latest SYN_REPORT are readable.
    readable: usize,
    revoked: bool,
    clock: EventClock,
}

impl ClientState {
    fn discard_pending(&mut self, time: Duration) {
        self.events.clear();
        self.readable = 0;
        self.events.push_back((
            time,
            Event {
                event_type: 0,
                code: 3,
                value: 0, // EV_SYN / SYN_DROPPED
            },
        ));
    }
}

pub(super) struct EventClient {
    state: RawSpinLock<ClientState>,
    waiters: PollSet,
}

impl EventClient {
    fn new() -> Self {
        Self {
            state: RawSpinLock::new(ClientState {
                events: VecDeque::with_capacity(READ_AHEAD_CAP),
                readable: 0,
                revoked: false,
                clock: EventClock::Realtime,
            }),
            waiters: PollSet::new(),
        }
    }

    pub(super) fn enqueue(&self, times: EventTimes, event: Event) {
        let mut state = self.state.lock_irqsave();
        if state.revoked {
            return;
        }
        let time = state.clock.timestamp(times);
        if state.events.len() == READ_AHEAD_CAP {
            // Preserve an explicit lost-packet indication before accepting
            // the next complete packet, as Linux's evdev ring does.
            state.discard_pending(time);
        }
        state.events.push_back((time, event));
        if event.event_type == 0 && event.code == 0 {
            state.readable = state.events.len();
        }
    }

    fn set_clock(&self, id: u32, times: EventTimes) -> StarryResult<()> {
        let mut state = self.state.lock_irqsave();
        if state.revoked {
            return Err(StarryError::NoSuchDevice);
        }
        let clock = EventClock::from_id(id)?;
        if state.clock != clock {
            state.clock = clock;
            if !state.events.is_empty() {
                // A clock change invalidates queued timestamps. The loss
                // marker becomes readable with the next SYN_REPORT, just as
                // an incomplete input packet does; no wake is needed here.
                state.discard_pending(clock.timestamp(times));
            }
        }
        Ok(())
    }

    pub(super) fn wake_readers(&self) {
        let events = self.readiness();
        if !events.is_empty() {
            // SAFETY: each registered sink retains its FileLike owner, and
            // the client's PollSet remains pinned by that open description.
            unsafe { self.waiters.wake(events) };
        }
    }

    fn readiness(&self) -> IoEvents {
        let state = self.state.lock_irqsave();
        let mut events = if state.revoked {
            IoEvents::ERR | IoEvents::HUP
        } else {
            IoEvents::OUT | IoEvents::WRNORM
        };
        if state.readable != 0 {
            events |= IoEvents::IN | IoEvents::RDNORM;
        }
        events
    }

    fn next_event(&self) -> StarryResult<Option<TimedEvent>> {
        let mut state = self.state.lock_irqsave();
        if state.revoked {
            return Err(StarryError::NoSuchDevice);
        }
        if state.readable == 0 {
            return Ok(None);
        }
        state.readable -= 1;
        Ok(state.events.pop_front())
    }
}

pub(crate) fn open_event_file(
    node: &EventDev,
    file: ax_fs_ng::File,
    flags: u32,
) -> StarryResult<Arc<dyn FileLike>> {
    let client = Arc::new(EventClient::new());
    // Drain pending hardware events before publishing the new subscriber.
    // Open descriptions do not inherit a previous reader's pending input.
    node.device.drain_irq_events();
    {
        let mut device = node.device.inner.lock_irqsave();
        device.clients.retain(|client| client.strong_count() != 0);
        device.clients.push(Arc::downgrade(&client));
    }
    let base = KernelFile::new(file, flags)?;
    base.set_nonblocking(flags & O_NONBLOCK != 0)?;
    Ok(Arc::new(EventFile {
        base,
        device: node.device.clone(),
        client,
    }))
}

struct EventFile {
    base: KernelFile,
    device: Arc<EventDevice>,
    client: Arc<EventClient>,
}

impl EventFile {
    fn read_events(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.device.drain_irq_events();
        let mut read = 0;
        while dst.remaining_mut() >= size_of::<InputEvent>() {
            let Some((time, event)) = self.client.next_event()? else {
                break;
            };
            let record = InputEvent {
                seconds: time.as_secs() as _,
                microseconds: time.subsec_micros() as _,
                event_type: event.event_type,
                code: event.code,
                value: event.value,
            };
            // User copies can fault; the client and device locks are released.
            dst.write_all(record.as_bytes())?;
            read += size_of::<InputEvent>();
        }
        if read == 0 {
            Err(StarryError::WouldBlock)
        } else {
            Ok(read)
        }
    }

    fn client_ioctl(&self, cmd: u32, arg: usize) -> StarryResult<usize> {
        let mut device = self.device.inner.lock_irqsave();
        let mut state = self.client.state.lock_irqsave();
        if state.revoked {
            return Err(StarryError::NoSuchDevice);
        }
        let grabbed = device.grabbed.upgrade();
        let owns_grab = grabbed
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.client));
        match cmd {
            EVIOCGRAB if arg != 0 => {
                if grabbed.is_some() {
                    return Err(StarryError::ResourceBusy);
                }
                device.grabbed = Arc::downgrade(&self.client);
            }
            EVIOCGRAB => {
                if !owns_grab {
                    return Err(StarryError::InvalidInput);
                }
                device.grabbed = alloc::sync::Weak::new();
            }
            EVIOCREVOKE => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                state.revoked = true;
                if owns_grab {
                    device.grabbed = alloc::sync::Weak::new();
                }
            }
            _ => unreachable!("only client lifetime ioctls enter client_ioctl"),
        }
        drop(state);
        drop(device);
        self.client.wake_readers();
        Ok(0)
    }
}

impl Drop for EventFile {
    fn drop(&mut self) {
        // Input delivery may retain a client snapshot after the last file
        // closes. Release the logical grab here, independently of those Arc
        // lifetimes, and detach before a new open can grab the same device.
        let key = Arc::downgrade(&self.client);
        let mut device = self.device.inner.lock_irqsave();
        if device.grabbed.ptr_eq(&key) {
            device.grabbed = alloc::sync::Weak::new();
        }
        device.clients.retain(|client| !client.ptr_eq(&key));
    }
}

impl FileLike for EventFile {
    fn validate_write_access(&self) -> StarryResult {
        self.base.validate_write_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        if self.open_flags() & O_ACCMODE == O_WRONLY {
            return Err(StarryError::BadFileDescriptor);
        }
        if dst.remaining_mut() != 0 && dst.remaining_mut() < size_of::<InputEvent>() {
            return Err(StarryError::InvalidInput);
        }
        if self.client.state.lock_irqsave().revoked {
            return Err(StarryError::NoSuchDevice);
        }
        if dst.remaining_mut() == 0 {
            return Ok(0);
        }
        let task = current_user_task();
        block_on_user(
            &task,
            poll_io(
                self,
                IoEvents::IN | IoEvents::ERR | IoEvents::HUP,
                self.nonblocking(),
                || self.read_events(dst),
            ),
        )
        .into_result()?
    }

    fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
        if self.client.state.lock_irqsave().revoked {
            Err(StarryError::NoSuchDevice)
        } else {
            Err(StarryError::InvalidInput)
        }
    }

    fn ioctl(&self, task: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        if matches!(cmd, EVIOCGRAB | EVIOCREVOKE) {
            return self.client_ioctl(cmd, arg);
        }
        if self.client.state.lock_irqsave().revoked {
            return Err(StarryError::NoSuchDevice);
        }
        if cmd == EVIOCSCLOCKID {
            // User copies can fault and must precede the client spin lock.
            let id = UserPtr::<u32>::from(arg).read(task)?;
            self.client.set_clock(id, EventTimes::capture())?;
            return Ok(0);
        }
        Ok(self.device.ioctl(task, cmd, arg)?)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.base.stat()
    }
    fn path(&self) -> Cow<'_, str> {
        self.base.path()
    }
    fn open_flags(&self) -> u32 {
        self.base.open_flags()
    }
    fn nonblocking(&self) -> bool {
        self.base.nonblocking()
    }
    fn set_nonblocking(&self, value: bool) -> StarryResult {
        self.base.set_nonblocking(value)
    }
}

impl Pollable for EventFile {
    fn poll(&self) -> IoEvents {
        self.device.drain_irq_events();
        self.client.readiness()
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        // SAFETY: the sink's registration retains this file and its client.
        unsafe { sink.register_shared(&self.client.waiters, events) };
        self.device.drain_irq_events();
        self.client.wake_readers();
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        // SAFETY: the sink's registration retains this file and its client.
        unsafe { sink.register_exclusive(&self.client.waiters, events) };
        self.device.drain_irq_events();
        self.client.wake_readers();
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn clock_selection_preserves_client_domains_and_packet_boundaries() {
        let times = EventTimes {
            realtime: Duration::from_secs(1_000),
            monotonic: Duration::from_secs(10),
        };
        let event = Event {
            event_type: 1,
            code: 68,
            value: 1,
        };
        let sync = Event {
            event_type: 0,
            code: 0,
            value: 0,
        };
        let first = EventClient::new();
        let second = EventClient::new();

        first.enqueue(times, event);
        second.enqueue(times, event);
        first.set_clock(CLOCK_MONOTONIC, times).unwrap();
        assert!(!first.readiness().contains(IoEvents::IN));
        first.enqueue(times, sync);
        second.enqueue(times, sync);
        let (time, dropped) = first.next_event().unwrap().unwrap();
        assert_eq!(time, times.monotonic);
        assert_eq!((dropped.event_type, dropped.code), (0, 3));
        assert_eq!(first.next_event().unwrap().unwrap().0, times.monotonic);
        assert_eq!(second.next_event().unwrap().unwrap().0, times.realtime);

        first.enqueue(times, event);
        first.set_clock(CLOCK_MONOTONIC, times).unwrap();
        assert!(matches!(
            first.set_clock(u32::MAX, times),
            Err(StarryError::InvalidInput)
        ));
        first.enqueue(times, sync);
        let (time, retained) = first.next_event().unwrap().unwrap();
        assert_eq!(time, times.monotonic);
        assert_eq!((retained.event_type, retained.code), (1, 68));

        // BOOTTIME is a distinct selection even while both clock sources
        // currently have the same value. A real switch drops queued data.
        first.set_clock(CLOCK_BOOTTIME, times).unwrap();
        assert!(!first.readiness().contains(IoEvents::IN));
        first.enqueue(times, sync);
        let (time, dropped) = first.next_event().unwrap().unwrap();
        assert_eq!(time, times.monotonic);
        assert_eq!((dropped.event_type, dropped.code), (0, 3));
    }
}
