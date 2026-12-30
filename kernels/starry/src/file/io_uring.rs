pub(crate) mod network;
mod timeout;

use alloc::{
    borrow::Cow,
    sync::{Arc, Weak},
    task::Wake,
    vec::Vec,
};
use core::{
    mem::size_of,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_alloc::{OwnedPages, PageRequest, UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr, align_up_4k};
use axpoll::{IoEvents, Pollable};
use axpoll_set::PollSet;
use linux_raw_sys::io_uring::{
    IORING_FEAT_NODROP, IORING_FEAT_RW_CUR_POS, IORING_OFF_CQ_RING, IORING_OFF_SQ_RING,
    IORING_OFF_SQES, io_uring_params,
};

use super::{FileLike, StatfsIdentity};
use crate::{StarryError, StarryResult, mm::SharedMapping, sync::Mutex};

const IOSQE_IO_LINK: u8 = 4;
const IORING_SQ_CQ_OVERFLOW: u32 = 2;
const SQ_HEAD_OFFSET: usize = 0;
const SQ_TAIL_OFFSET: usize = 4;
const SQ_RING_MASK_OFFSET: usize = 8;
const SQ_RING_ENTRIES_OFFSET: usize = 12;
const SQ_FLAGS_OFFSET: usize = 16;
const SQ_DROPPED_OFFSET: usize = 20;
const SQ_ARRAY_OFFSET: usize = 64;

const CQ_HEAD_OFFSET: usize = 0;
const CQ_TAIL_OFFSET: usize = 4;
const CQ_RING_MASK_OFFSET: usize = 8;
const CQ_RING_ENTRIES_OFFSET: usize = 12;
const CQ_OVERFLOW_OFFSET: usize = 16;
const CQ_CQES_OFFSET: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoUringSqe {
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    pub rw_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    pub splice_fd_in: i32,
    pub addr3: u64,
    pub pad2: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoUringCqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

const _: () = assert!(size_of::<IoUringSqe>() == 64);
const _: () = assert!(size_of::<IoUringCqe>() == 16);

struct RingMemory {
    vaddr: VirtAddr,
    paddr: PhysAddr,
    size: usize,
    /// Keeps the pages allocated for as long as the ring buffer is reachable,
    /// including through a shared user mapping. Releasing them is its own duty.
    _pages: OwnedPages,
}

impl RingMemory {
    fn new(size: usize) -> StarryResult<Self> {
        let size = align_up_4k(size);
        // Only a zero-length ring has no pages to request: any positive size was
        // just rounded up to at least one page, so this is the empty request the
        // allocator has always refused.
        let page_count = NonZeroUsize::new(size / PAGE_SIZE_4K).ok_or(StarryError::NoMemory)?;
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(page_count, UsageKind::VirtMem))
            .map_err(|_| StarryError::NoMemory)?;
        // Zero while this owner is still the only writer; the ring is published
        // to userspace through `mmap_region` only after `IoUringRings::init`.
        pages.zero();
        // A contiguous request is served by one block, so a single segment
        // describes the whole buffer.
        let segment = pages.contiguous_segment().ok_or(StarryError::BadState)?;
        Ok(Self {
            vaddr: segment.virtual_start,
            paddr: segment.physical_start,
            size,
            _pages: pages,
        })
    }

    fn phys_range(&self) -> PhysAddrRange {
        PhysAddrRange::from_start_size(self.paddr, self.size)
    }

    fn ptr<T>(&self, offset: usize) -> *mut T {
        debug_assert!(offset + size_of::<T>() <= self.size);
        (self.vaddr.as_usize() + offset) as *mut T
    }

    fn read_u32(&self, offset: usize) -> u32 {
        // SAFETY: offsets are word-aligned inside this live shared mapping.
        unsafe { core::sync::atomic::AtomicU32::from_ptr(self.ptr(offset)) }
            .load(core::sync::atomic::Ordering::Acquire)
    }

    fn write_u32(&self, offset: usize, value: u32) {
        // SAFETY: the same aligned word is loaded atomically by the peer.
        unsafe { core::sync::atomic::AtomicU32::from_ptr(self.ptr(offset)) }
            .store(value, core::sync::atomic::Ordering::Release)
    }

    fn read_sqe(&self, index: u32) -> IoUringSqe {
        unsafe {
            core::ptr::read_volatile(
                self.ptr::<IoUringSqe>(index as usize * size_of::<IoUringSqe>()),
            )
        }
    }

    fn write_cqe(&self, index: u32, cqe: IoUringCqe) {
        unsafe {
            core::ptr::write_volatile(
                self.ptr::<IoUringCqe>(CQ_CQES_OFFSET + index as usize * size_of::<IoUringCqe>()),
                cqe,
            )
        }
    }
}

pub struct IoUringRings {
    entries: u32,
    cq_entries: u32,
    sq_ring: RingMemory,
    cq_ring: RingMemory,
    sqes: RingMemory,
}

impl IoUringRings {
    fn new(entries: u32, cq_entries: u32) -> StarryResult<Self> {
        let sq_ring_size = SQ_ARRAY_OFFSET + entries as usize * size_of::<u32>();
        let cq_ring_size = CQ_CQES_OFFSET + cq_entries as usize * size_of::<IoUringCqe>();
        let sqes_size = entries as usize * size_of::<IoUringSqe>();
        let rings = Self {
            entries,
            cq_entries,
            sq_ring: RingMemory::new(sq_ring_size)?,
            cq_ring: RingMemory::new(cq_ring_size)?,
            sqes: RingMemory::new(sqes_size)?,
        };
        rings.init();
        Ok(rings)
    }

    fn init(&self) {
        self.sq_ring
            .write_u32(SQ_RING_MASK_OFFSET, self.entries - 1);
        self.sq_ring.write_u32(SQ_RING_ENTRIES_OFFSET, self.entries);
        self.sq_ring.write_u32(SQ_FLAGS_OFFSET, 0);
        self.sq_ring.write_u32(SQ_DROPPED_OFFSET, 0);

        self.cq_ring
            .write_u32(CQ_RING_MASK_OFFSET, self.cq_entries - 1);
        self.cq_ring
            .write_u32(CQ_RING_ENTRIES_OFFSET, self.cq_entries);
        self.cq_ring.write_u32(CQ_OVERFLOW_OFFSET, 0);
    }

    fn mmap_region(self: &Arc<Self>, offset: u64) -> StarryResult<Option<SharedMapping>> {
        let range = if offset == IORING_OFF_SQ_RING as u64 {
            self.sq_ring.phys_range()
        } else if offset == IORING_OFF_CQ_RING as u64 {
            self.cq_ring.phys_range()
        } else if offset == IORING_OFF_SQES as u64 {
            self.sqes.phys_range()
        } else {
            return Ok(None);
        };
        // Match the kernel's cached mapping of these RAM pages. An uncached
        // alias can expose stale ring indices and entries on AArch64.
        Ok(Some(SharedMapping::linear(
            range,
            Some(self.clone()),
            crate::mm::OffsetMode::Resolved,
            false,
        )))
    }
}

/// Weak links avoid extending a ring's lifetime past its last descriptor.
/// Socket callbacks only publish readiness. User copies, credential checks
/// and descriptor installation always run in process context.
pub(crate) struct RingWork {
    ready: Arc<AtomicBool>,
    rings: Mutex<Vec<Weak<IoUring>>>,
}

impl RingWork {
    pub(crate) fn new() -> Self {
        Self {
            ready: Arc::new(AtomicBool::new(false)),
            rings: Mutex::new(Vec::new()),
        }
    }

    fn track(&self, ring: &Arc<IoUring>) {
        let mut rings = self.rings.lock();
        rings.retain(|r| r.strong_count() != 0);
        if !rings
            .iter()
            .any(|r| core::ptr::eq(r.as_ptr(), Arc::as_ptr(ring)))
        {
            rings.push(Arc::downgrade(ring));
        }
    }

    pub(crate) fn cancel(&self, current: &crate::task::UserTaskRef) {
        let rings = core::mem::take(&mut *self.rings.lock());
        for weak in rings {
            if let Some(ring) = weak.upgrade() {
                let mut state = ring.submit_lock.lock();
                state.cancel_owner(current);
                ring.flush_deferred(&mut state);
            }
        }
    }

    pub(crate) fn run(&self, current: &crate::task::UserTaskRef) {
        if !self.ready.swap(false, Ordering::AcqRel) {
            return;
        }
        let rings = self.rings.lock().clone();
        for weak in rings {
            let Some(ring) = weak.upgrade() else { continue };
            if ring.check_owner(current).is_err() {
                continue;
            }
            if let Some(mut state) = ring.submit_lock.try_lock() {
                if state.idle() {
                    continue;
                }
                ring.arm_and_drain(current, &mut state);
            } else {
                self.ready.store(true, Ordering::Release);
            }
        }
    }
}

struct SocketReady {
    ready: Arc<AtomicBool>,
    cq: Arc<PollSet>,
}

impl Wake for SocketReady {
    fn wake(self: Arc<Self>) {
        self.ready.store(true, Ordering::Release);
        ax_net_runtime::defer_poll_wake(self.cq.clone(), IoEvents::IN);
    }
}

// Kernel timers run in task context without socket locks. Wake the CQ
// directly so a timeout does not depend on a network worker being active.
struct TimerReady {
    ready: Arc<AtomicBool>,
    cq: Arc<PollSet>,
}

impl Wake for TimerReady {
    fn wake(self: Arc<Self>) {
        self.ready.store(true, Ordering::Release);
        // SAFETY: shared observers own registrations and wake only requests
        // a recheck. The ring lock serializes expiry against cancellation.
        unsafe { self.cq.wake(IoEvents::IN) };
    }
}

pub struct IoUring {
    rings: Arc<IoUringRings>,
    owner: u64,
    submit_lock: Mutex<network::Network>,
    poll_cq: Arc<PollSet>,
}

impl IoUring {
    pub fn new(entries: u32, cq_entries: u32, owner: u64) -> StarryResult<Self> {
        Ok(Self {
            rings: Arc::new(IoUringRings::new(entries, cq_entries)?),
            owner,
            submit_lock: Mutex::new(network::Network::new(
                entries as usize,
                cq_entries as usize,
            )?),
            poll_cq: Arc::new(PollSet::new()),
        })
    }

    pub fn fill_params(&self, params: &mut io_uring_params) {
        params.sq_entries = self.rings.entries;
        params.cq_entries = self.rings.cq_entries;
        params.features = IORING_FEAT_RW_CUR_POS | IORING_FEAT_NODROP;
        params.wq_fd = 0;
        params.resv = [0; 3];

        params.sq_off.head = SQ_HEAD_OFFSET as u32;
        params.sq_off.tail = SQ_TAIL_OFFSET as u32;
        params.sq_off.ring_mask = SQ_RING_MASK_OFFSET as u32;
        params.sq_off.ring_entries = SQ_RING_ENTRIES_OFFSET as u32;
        params.sq_off.flags = SQ_FLAGS_OFFSET as u32;
        params.sq_off.dropped = SQ_DROPPED_OFFSET as u32;
        params.sq_off.array = SQ_ARRAY_OFFSET as u32;
        params.sq_off.resv1 = 0;
        params.sq_off.user_addr = 0;

        params.cq_off.head = CQ_HEAD_OFFSET as u32;
        params.cq_off.tail = CQ_TAIL_OFFSET as u32;
        params.cq_off.ring_mask = CQ_RING_MASK_OFFSET as u32;
        params.cq_off.ring_entries = CQ_RING_ENTRIES_OFFSET as u32;
        params.cq_off.overflow = CQ_OVERFLOW_OFFSET as u32;
        params.cq_off.cqes = CQ_CQES_OFFSET as u32;
        params.cq_off.flags = 0;
        params.cq_off.resv1 = 0;
        params.cq_off.user_addr = 0;
    }

    fn check_owner(&self, current: &crate::task::UserTaskRef) -> StarryResult<()> {
        if self.owner != current.as_thread().proc_data.pin_aspace()?.id().get() {
            return Err(crate::Errno::EXDEV.into());
        }
        Ok(())
    }

    pub(crate) fn register_buffers(
        &self,
        current: &crate::task::UserTaskRef,
        op: u32,
        arg: usize,
        count: usize,
    ) -> StarryResult<isize> {
        self.check_owner(current)?;
        self.submit_lock.lock().register(current, op, arg, count)
    }

    fn flush_deferred(&self, state: &mut network::Network) {
        state.expire(
            self.rings
                .cq_entries
                .saturating_sub(self.completion_count()) as usize,
        );
        while self.completion_count() < self.rings.cq_entries
            && let Some(&cqe) = state.deferred.front()
        {
            if !self.push_cqe(cqe) {
                break;
            }
            state.deferred.pop_front();
        }
        self.rings.sq_ring.write_u32(
            SQ_FLAGS_OFFSET,
            if state.deferred.is_empty() {
                0
            } else {
                IORING_SQ_CQ_OVERFLOW
            },
        );
    }

    fn post(&self, state: &mut network::Network, cqe: IoUringCqe) {
        state.post(cqe);
        self.flush_deferred(state);
    }

    fn drain(&self, current: &crate::task::UserTaskRef, state: &mut network::Network) {
        self.flush_deferred(state);
        let mut budget = self.rings.cq_entries;
        while budget > 0 && !state.pending.is_empty() {
            let mut progress = false;
            for _ in 0..state.pending.len() {
                if budget == 0 {
                    return;
                }
                let Some(req) = state.pending.pop_front() else {
                    return;
                };
                match state.attempt(current, req, self) {
                    network::Attempt::Blocked => {}
                    // Each pass strictly reduces the remaining byte count.
                    // Give other queued requests a turn before retrying.
                    network::Attempt::Progress => progress = true,
                    network::Attempt::Posted => {
                        self.flush_deferred(state);
                        budget -= 1;
                        progress = true;
                    }
                    network::Attempt::Complete(cqe) => {
                        self.post(state, cqe);
                        budget -= 1;
                        progress = true;
                    }
                }
            }
            if !progress {
                break;
            }
        }
    }

    fn arm_and_drain(
        self: &Arc<Self>,
        current: &crate::task::UserTaskRef,
        state: &mut network::Network,
    ) {
        if state.idle() {
            return;
        }
        let work = &current.as_thread().ring_work;
        work.track(self);
        let waker = core::task::Waker::from(Arc::new(SocketReady {
            ready: work.ready.clone(),
            cq: self.poll_cq.clone(),
        }));
        for request in &mut state.pending {
            if request.owner != current.downgrade() {
                continue;
            }
            let mut registrar = axpoll::PollRegistrar::<axpoll::SharedObserver>::new(&waker);
            // SAFETY: each owned registration is cancelled on drop. The
            // callback retains only a readiness bit and the wake source.
            unsafe {
                request
                    .socket
                    .register_shared(&mut registrar, request.events())
            };
            request.registrar = Some(registrar);
        }
        // Check after registration to close the observe/subscribe race.
        self.drain(current, state);
        if self.completion_count() == self.rings.cq_entries
            && (!state.pending.is_empty() || !state.deferred.is_empty())
        {
            work.ready.store(true, Ordering::Release);
        }
    }

    pub(crate) fn wait(
        self: &Arc<Self>,
        current: &crate::task::UserTaskRef,
        min: usize,
    ) -> StarryResult<()> {
        use core::task::Poll;

        use crate::task::future::{UserWaitOutcome, block_on_user_until, poll_shared};
        let min = min.min(self.rings.cq_entries as usize) as u32;
        let timeout_count = self.submit_lock.lock().timeout_count;
        let wait = poll_shared(
            || {
                let mut state = self.submit_lock.lock();
                self.arm_and_drain(current, &mut state);
                if self.completion_count() >= min || state.timeout_count != timeout_count {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            },
            |registrar| {
                let state = self.submit_lock.lock();
                // SAFETY: the registrar owns registrations until the wait ends.
                unsafe {
                    registrar.register(&self.poll_cq, IoEvents::IN);
                    for request in &state.pending {
                        request.socket.register_shared(registrar, request.events());
                    }
                }
            },
        );
        match block_on_user_until(current, None, wait) {
            UserWaitOutcome::Ready(()) => Ok(()),
            _ => Err(StarryError::Interrupted),
        }
    }

    pub fn submit<F>(
        self: &Arc<Self>,
        current: &crate::task::UserTaskRef,
        to_submit: u32,
        mut execute: F,
    ) -> StarryResult<u32>
    where
        F: FnMut(&IoUringSqe) -> i32,
    {
        self.check_owner(current)?;
        let mut state = self.submit_lock.lock();
        self.flush_deferred(&mut state);
        let sq_head = self.rings.sq_ring.read_u32(SQ_HEAD_OFFSET);
        let sq_tail = self.rings.sq_ring.read_u32(SQ_TAIL_OFFSET);
        let pending = sq_tail.wrapping_sub(sq_head).min(self.rings.entries);
        let count = pending.min(to_submit);
        let mut submitted = 0;

        let read_entry = |offset: u32| {
            let pos = sq_head.wrapping_add(offset) & (self.rings.entries - 1);
            let idx = self
                .rings
                .sq_ring
                .read_u32(SQ_ARRAY_OFFSET + pos as usize * size_of::<u32>());
            (idx < self.rings.entries).then(|| self.rings.sqes.read_sqe(idx))
        };
        while submitted < count && state.deferred.len() < self.rings.cq_entries as usize {
            let Some(mut sqe) = read_entry(submitted) else {
                let dropped = self.rings.sq_ring.read_u32(SQ_DROPPED_OFFSET);
                self.rings
                    .sq_ring
                    .write_u32(SQ_DROPPED_OFFSET, dropped.wrapping_add(1));
                submitted += 1;
                break;
            };

            let waker = || {
                core::task::Waker::from(Arc::new(TimerReady {
                    ready: current.as_thread().ring_work.ready.clone(),
                    cq: self.poll_cq.clone(),
                }))
            };
            let mut timer = None;
            let mut linked = None;
            if sqe.flags & IOSQE_IO_LINK != 0
                && submitted + 1 < count
                && let Some(next) = read_entry(submitted + 1)
                && next.opcode == timeout::LINK_TIMEOUT
                && network::can_link_timeout(sqe.opcode)
            {
                submitted += 1;
                sqe.flags &= !IOSQE_IO_LINK;
                match timeout::Timer::new(current, next, waker()) {
                    Ok(t) => {
                        timer = Some(t);
                        linked = Some(next.user_data);
                    }
                    Err(err) => {
                        self.post(
                            &mut state,
                            IoUringCqe {
                                user_data: sqe.user_data,
                                res: -crate::Errno::ECANCELED.into_raw(),
                                flags: 0,
                            },
                        );
                        self.post(
                            &mut state,
                            IoUringCqe {
                                user_data: next.user_data,
                                res: -err.linux_errno().into_raw(),
                                flags: 0,
                            },
                        );
                        submitted += 1;
                        continue;
                    }
                }
            }
            let completion = if network::OPS.contains(&sqe.opcode) {
                state
                    .submit(current, sqe, self, timer, waker)
                    .unwrap_or_else(|err| {
                        if let Some(tag) = linked {
                            state.deferred.push_back(IoUringCqe {
                                user_data: tag,
                                res: -crate::Errno::ECANCELED.into_raw(),
                                flags: 0,
                            });
                        }
                        Some(IoUringCqe {
                            user_data: sqe.user_data,
                            res: -err.linux_errno().into_raw(),
                            flags: 0,
                        })
                    })
            } else {
                Some(IoUringCqe {
                    user_data: sqe.user_data,
                    res: execute(&sqe),
                    flags: 0,
                })
            };
            if let Some(cqe) = completion {
                self.post(&mut state, cqe);
            }
            self.flush_deferred(&mut state);
            submitted += 1;
        }

        self.arm_and_drain(current, &mut state);
        if submitted > 0 {
            self.rings
                .sq_ring
                .write_u32(SQ_HEAD_OFFSET, sq_head.wrapping_add(submitted));
            drop(state);
            // A different waiter may have registered before a new socket was queued.
            unsafe { self.poll_cq.wake(IoEvents::IN) };
            Ok(submitted)
        } else if count == 0 {
            Ok(0)
        } else {
            Err(crate::Errno::EBUSY.into())
        }
    }

    pub fn completion_count(&self) -> u32 {
        let head = self.rings.cq_ring.read_u32(CQ_HEAD_OFFSET);
        let tail = self.rings.cq_ring.read_u32(CQ_TAIL_OFFSET);
        tail.wrapping_sub(head).min(self.rings.cq_entries)
    }

    fn push_cqe(&self, cqe: IoUringCqe) -> bool {
        let head = self.rings.cq_ring.read_u32(CQ_HEAD_OFFSET);
        let tail = self.rings.cq_ring.read_u32(CQ_TAIL_OFFSET);
        if tail.wrapping_sub(head) >= self.rings.cq_entries {
            return false;
        }
        let cq_pos = tail & (self.rings.cq_entries - 1);
        self.rings.cq_ring.write_cqe(cq_pos, cqe);
        self.rings
            .cq_ring
            .write_u32(CQ_TAIL_OFFSET, tail.wrapping_add(1));
        // CQ tail is published before waking completion waiters.
        unsafe { self.poll_cq.wake(IoEvents::IN) };
        true
    }
}

impl FileLike for IoUring {
    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[io_uring]".into()
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        const MMAP_MASK: u64 = 0xf800_0000;
        const PBUF_RING: u64 = 0x8000_0000;
        if offset & MMAP_MASK == PBUF_RING {
            let group = u16::try_from((offset & !MMAP_MASK) >> 16)
                .map_err(|_| StarryError::InvalidInput)?;
            return self.submit_lock.lock().map_buffers(group, length).map(Some);
        }
        self.rings.mmap_region(offset)
    }
}

impl Pollable for IoUring {
    fn poll(&self) -> IoEvents {
        let mut events = IoEvents::OUT;
        events.set(IoEvents::IN, self.completion_count() > 0);
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            unsafe { sink.register_shared(&self.poll_cq, IoEvents::IN) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if events.contains(IoEvents::IN) {
            unsafe { sink.register_exclusive(&self.poll_cq, IoEvents::IN) };
        }
    }
}
