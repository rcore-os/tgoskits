//! Socket requests run in the submitting address space. A retry keeps the
//! open socket, never the integer descriptor or a borrowed user pointer.
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{Ordering, fence};

use axpoll::IoEvents;
use linux_raw_sys::net::{MSG_DONTWAIT, MSG_WAITALL};

use super::{
    IoUringCqe, IoUringSqe,
    timeout::{LINK_TIMEOUT, TIMEOUT, TIMEOUT_REMOVE, Timer},
};
use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, Socket},
    mm::{IoVec, IoVectorSnapshot, VmMutPtr, VmPtr},
    syscall,
    task::UserTaskRef,
};

const SENDMSG: u8 = 9;
const RECVMSG: u8 = 10;
const ACCEPT: u8 = 13;
const CANCEL: u8 = 14;
const CONNECT: u8 = 16;
const SEND: u8 = 26;
const RECV: u8 = 27;
const PROVIDE: u8 = 31;
const REMOVE: u8 = 32;
pub(super) fn can_link_timeout(op: u8) -> bool {
    matches!(op, SENDMSG | RECVMSG | CONNECT | ACCEPT | SEND | RECV)
}
pub(crate) const OPS: &[u8] = &[
    TIMEOUT,
    TIMEOUT_REMOVE,
    LINK_TIMEOUT,
    SENDMSG,
    RECVMSG,
    ACCEPT,
    CANCEL,
    CONNECT,
    SEND,
    RECV,
    PROVIDE,
    REMOVE,
];

const SELECT: u8 = 1 << 5;
const BUFFER: u32 = 1;
const MORE: u32 = 2;
const FIXED: u16 = 4;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
struct Buffer {
    addr: u64,
    len: u32,
    id: u16,
    reserved: u16,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
struct Registration {
    addr: u64,
    entries: u32,
    group: u16,
    flags: u16,
    reserved: [u64; 3],
}

enum Storage {
    User(u64),
    Mapped(Arc<super::RingMemory>),
}

impl Storage {
    fn tail(&self, current: &UserTaskRef) -> StarryResult<u16> {
        match self {
            Self::User(addr) => Ok(((*addr + 14) as *const u16).vm_read(current)?),
            Self::Mapped(pages) => {
                // SAFETY: tail occupies the aligned last halfword of the first
                // 16-byte descriptor. The mapping owner keeps it allocated.
                Ok(
                    unsafe { core::sync::atomic::AtomicU16::from_ptr(pages.ptr(14)) }
                        .load(Ordering::Acquire),
                )
            }
        }
    }

    fn read(&self, current: &UserTaskRef, index: u16) -> StarryResult<Buffer> {
        match self {
            Self::User(addr) => Ok((*addr as *const Buffer)
                .wrapping_add(usize::from(index))
                .vm_read(current)?),
            Self::Mapped(pages) => {
                // The masked index names a whole entry in this allocation.
                // Use integer fields only. The tail is concurrently published
                // by the producer and never read as part of the descriptor.
                let offset = usize::from(index) * 16;
                // SAFETY: the allocation is page-aligned, each field aligned
                // and live while this Arc is held. All bit patterns are valid.
                unsafe {
                    Ok(Buffer {
                        addr: core::sync::atomic::AtomicU64::from_ptr(pages.ptr(offset))
                            .load(Ordering::Relaxed),
                        len: pages.read_u32(offset + 8),
                        id: core::sync::atomic::AtomicU16::from_ptr(pages.ptr(offset + 12))
                            .load(Ordering::Relaxed),
                        reserved: 0,
                    })
                }
            }
        }
    }
}

enum Group {
    Queue(VecDeque<Buffer>),
    Ring {
        storage: Storage,
        entries: u16,
        head: u16,
    },
}

impl Group {
    fn front(&self, current: &UserTaskRef) -> StarryResult<Buffer> {
        match self {
            Self::Queue(queue) => queue.front().copied().ok_or(Errno::ENOBUFS.into()),
            Self::Ring {
                storage,
                entries,
                head,
            } => {
                let tail = storage.tail(current)?;
                if tail == *head {
                    return Err(Errno::ENOBUFS.into());
                }
                if tail.wrapping_sub(*head) > *entries {
                    return Err(StarryError::InvalidInput);
                }
                // Pair with the producer's release publication of tail.
                fence(Ordering::Acquire);
                let index = *head & (*entries - 1);
                storage.read(current, index)
            }
        }
    }

    fn consume(&mut self) {
        match self {
            Self::Queue(queue) => {
                queue.pop_front();
            }
            Self::Ring { head, .. } => *head = head.wrapping_add(1),
        }
    }
}

pub(super) struct Request {
    pub socket: Arc<Socket>,
    pub owner: crate::task::WeakUserTaskRef,
    pub registrar: Option<axpoll::PollRegistrar<axpoll::SharedObserver>>,
    sqe: IoUringSqe,
    started: bool,
    transferred: i32,
    vectors: Option<IoVectorSnapshot>,
    timer: Option<Timer>,
}

impl Request {
    fn cancelled(&self) -> IoUringCqe {
        IoUringCqe {
            user_data: self.sqe.user_data,
            res: if self.transferred > 0 {
                self.transferred
            } else {
                -Errno::ECANCELED.into_raw()
            },
            flags: 0,
        }
    }

    pub fn events(&self) -> IoEvents {
        let direction = match self.sqe.opcode {
            RECV | RECVMSG if self.sqe.rw_flags & linux_raw_sys::net::MSG_ERRQUEUE != 0 => {
                IoEvents::empty()
            }
            ACCEPT | RECV | RECVMSG => IoEvents::IN,
            _ => IoEvents::OUT,
        };
        direction | IoEvents::ERR | IoEvents::HUP
    }

    fn multi(&self) -> bool {
        match self.sqe.opcode {
            ACCEPT => self.sqe.ioprio & 1 != 0,
            RECV | RECVMSG => self.sqe.ioprio & 2 != 0,
            _ => false,
        }
    }

    fn run(&mut self, current: &UserTaskRef, selected: Option<Buffer>) -> StarryResult<isize> {
        let s = &self.sqe;
        let vectors = self
            .vectors
            .as_ref()
            .map(|v| v.resume(current, self.transferred as usize))
            .transpose()?;
        match s.opcode {
            CONNECT => syscall::uring_connect(current, &self.socket, s, &mut self.started),
            ACCEPT => syscall::uring_accept(current, &self.socket, s),
            SEND | SENDMSG => {
                syscall::uring_send(current, &self.socket, s, s.opcode == SENDMSG, vectors)
            }
            RECV | RECVMSG => syscall::uring_recv(
                current,
                &self.socket,
                s,
                s.opcode == RECVMSG,
                selected.map(|b| (b.addr, b.len as usize)),
                self.multi(),
                vectors,
            ),
            _ => Err(StarryError::InvalidInput),
        }
    }
}

/// A short WAITALL transfer consumes bytes without producing a CQE. It must
/// run again before sleeping, since the same wake can carry both data and EOF.
pub(super) enum Attempt {
    Blocked,
    Progress,
    Complete(IoUringCqe),
}

#[derive(Default)]
pub(super) struct Network {
    timers: VecDeque<Timer>,
    pub timeout_count: u64,
    pub pending: VecDeque<Request>,
    pub deferred: VecDeque<IoUringCqe>,
    mapped: Vec<Weak<super::RingMemory>>,
    groups: BTreeMap<u16, Group>,
    fixed: Vec<(u64, u64)>,
}

impl Network {
    pub fn new(entries: usize, cq_entries: usize) -> StarryResult<Self> {
        let mut state = Self::default();
        // Stop new submissions at cq_entries deferred CQEs. All existing
        // requests may still terminate (including their linked timers),
        // and the current submission can publish a pair or a cancel ACK.
        state
            .deferred
            .try_reserve_exact(cq_entries + 2 * entries + 2)
            .map_err(|_| StarryError::NoMemory)?;
        Ok(state)
    }

    pub fn idle(&self) -> bool {
        self.timers.is_empty() && self.pending.is_empty() && self.deferred.is_empty()
    }

    pub fn post(&mut self, cqe: IoUringCqe) {
        for timer in &mut self.timers {
            if let Some(count) = &mut timer.remaining {
                *count = count.saturating_sub(1);
            }
        }
        self.deferred.push_back(cqe);
    }

    pub fn expire(&mut self) {
        self.timers.retain(|timer| {
            if timer.remaining == Some(0) {
                self.deferred.push_back(IoUringCqe {
                    user_data: timer.tag,
                    res: 0,
                    flags: 0,
                });
            } else if timer.expired() {
                self.timeout_count = self.timeout_count.wrapping_add(1);
                self.deferred.push_back(timer.completion(Errno::ETIME));
            } else {
                return true;
            }
            false
        });
        self.pending.retain(|req| {
            if let Some(timer) = &req.timer
                && timer.expired()
            {
                self.deferred.push_back(req.cancelled());
                self.deferred.push_back(timer.completion(Errno::ETIME));
                return false;
            }
            true
        });
    }

    pub fn cancel_owner(&mut self, current: &UserTaskRef) {
        self.cancel_matching(
            |req| req.owner == current.downgrade(),
            |t| t.owner == current.downgrade(),
            true,
        );
    }

    fn cancel_matching(
        &mut self,
        matches: impl Fn(&Request) -> bool,
        timer_matches: impl Fn(&Timer) -> bool,
        all: bool,
    ) -> i32 {
        let mut count = 0;
        self.pending.retain_mut(|req| {
            if !all && count != 0 {
                return true;
            }
            if matches(req) {
                self.deferred.push_back(req.cancelled());
                if let Some(t) = &req.timer {
                    self.deferred.push_back(t.completion(Errno::ECANCELED));
                }
                count += 1;
                return false;
            }
            if req.timer.as_ref().is_some_and(&timer_matches)
                && let Some(t) = req.timer.take()
            {
                self.deferred.push_back(t.completion(Errno::ECANCELED));
                count += 1;
            }
            true
        });
        self.timers.retain(|t| {
            if (all || count == 0) && timer_matches(t) {
                self.deferred.push_back(t.completion(Errno::ECANCELED));
                count += 1;
                return false;
            }
            true
        });
        count
    }

    fn cancel(&mut self, s: &IoUringSqe) -> StarryResult<i32> {
        let flags = s.rw_flags;
        let all = flags & 1 != 0;
        let any = flags & 4 != 0;
        let by_fd = flags & 2 != 0;
        let by_op = flags & 32 != 0;
        let by_tag = flags & 16 != 0 || !(by_fd || by_op);
        if s.flags != 0
            || flags & !55 != 0
            || s.splice_fd_in != 0
            || (s.opcode == CANCEL && s.off != 0)
            || (by_op && s.len >= 65)
            || (any && (by_fd || by_op))
            || (s.opcode == TIMEOUT_REMOVE
                && (flags != 0 || s.addr3 != 0 || s.pad2 != 0 || s.buf_index != 0 || s.len != 0))
        {
            return Err(StarryError::InvalidInput);
        }
        let fd = if by_fd {
            Some(Socket::from_fd(s.fd)?)
        } else {
            None
        };
        let count = self.cancel_matching(
            |req| {
                s.opcode == CANCEL
                    && (any
                        || ((!by_tag || s.addr == req.sqe.user_data)
                            && (!by_op || s.len == u32::from(req.sqe.opcode))
                            && fd
                                .as_ref()
                                .is_none_or(|socket| Arc::ptr_eq(socket, &req.socket))))
            },
            |t| {
                !by_fd
                    && (any
                        || ((!by_tag || t.tag == s.addr)
                            && (!by_op || s.len == u32::from(t.opcode))))
            },
            all || any,
        );
        if all || any {
            Ok(count)
        } else if count == 0 {
            Err(Errno::ENOENT.into())
        } else {
            Ok(0)
        }
    }

    pub fn map_buffers(&self, group: u16, len: u64) -> StarryResult<crate::mm::SharedMapping> {
        let Some(Group::Ring {
            storage: Storage::Mapped(pages),
            ..
        }) = self.groups.get(&group)
        else {
            return Err(StarryError::InvalidInput);
        };
        if len > pages.size as u64 {
            return Err(StarryError::InvalidInput);
        }
        Ok(crate::mm::SharedMapping::linear(
            pages.phys_range(),
            Some(pages.clone()),
            crate::mm::OffsetMode::Resolved,
            false,
        ))
    }

    fn allocate_ring(&mut self, bytes: usize) -> StarryResult<Storage> {
        // Charge live VMAs even after unregister. Only this ring lock can
        // create a new backing, and unmap can only reduce the live charge.
        const MAX_MAPPED_BYTES: usize = 8 * 1024 * 1024;
        let mut total = ax_memory_addr::align_up_4k(bytes);
        self.mapped.retain(|weak| {
            if let Some(pages) = weak.upgrade() {
                total += pages.size;
                true
            } else {
                false
            }
        });
        if total > MAX_MAPPED_BYTES {
            return Err(StarryError::NoMemory);
        }
        self.mapped
            .try_reserve(1)
            .map_err(|_| StarryError::NoMemory)?;
        let pages = Arc::new(super::RingMemory::new(bytes)?);
        self.mapped.push(Arc::downgrade(&pages));
        Ok(Storage::Mapped(pages))
    }

    pub fn register(
        &mut self,
        current: &UserTaskRef,
        op: u32,
        arg: usize,
        count: usize,
    ) -> StarryResult<isize> {
        match op {
            0 => {
                if !self.fixed.is_empty() {
                    return Err(Errno::EBUSY.into());
                }
                if !(1..=16384).contains(&count) {
                    return Err(StarryError::InvalidInput);
                }
                let mut ranges = Vec::new();
                ranges
                    .try_reserve(count)
                    .map_err(|_| StarryError::NoMemory)?;
                for i in 0..count {
                    let v = (arg as *const IoVec).wrapping_add(i).vm_read(current)?;
                    if v.iov_len <= 0 || v.iov_base.is_null() {
                        return Err(StarryError::InvalidInput);
                    }
                    let start = v.iov_base as u64;
                    let end = start
                        .checked_add(v.iov_len as u64)
                        .ok_or(StarryError::InvalidInput)?;
                    crate::mm::prepare_user_read(current, start as usize, v.iov_len as usize)?;
                    ranges.push((start, end));
                }
                self.fixed = ranges;
            }
            1 if arg == 0 && count == 0 => {
                if self.fixed.is_empty() {
                    return Err(Errno::ENXIO.into());
                }
                self.fixed.clear();
            }
            26 if count == 1 && arg != 0 => {
                let mut status = (arg as *const [u32; 10]).vm_read(current)?;
                if status[2..].iter().any(|&word| word != 0) {
                    return Err(StarryError::InvalidInput);
                }
                let group = u16::try_from(status[0]).map_err(|_| Errno::ENOENT)?;
                let Group::Ring { head, .. } = self.groups.get(&group).ok_or(Errno::ENOENT)? else {
                    return Err(StarryError::InvalidInput);
                };
                status[1] = u32::from(*head);
                (arg as *mut [u32; 10]).vm_write(current, status)?;
            }
            22 | 23 if count == 1 && arg != 0 => {
                let reg = (arg as *const Registration).vm_read(current)?;
                if reg.reserved != [0; 3] || reg.flags > 1 || (op == 23 && reg.flags != 0) {
                    return Err(StarryError::InvalidInput);
                }
                if op == 22 {
                    if !reg.entries.is_power_of_two()
                        || reg.entries > 32768
                        || (reg.addr == 0) != (reg.flags == 1)
                        || !reg.addr.is_multiple_of(4096)
                        || reg.addr.checked_add(16 * reg.entries as u64).is_none()
                    {
                        return Err(StarryError::InvalidInput);
                    }
                    if self
                        .groups
                        .get(&reg.group)
                        .is_some_and(|group| !matches!(group,Group::Queue(q) if q.is_empty()))
                    {
                        return Err(Errno::EEXIST.into());
                    }
                    let bytes = reg.entries as usize * 16;
                    let storage = if reg.flags == 1 {
                        self.allocate_ring(bytes)?
                    } else {
                        crate::mm::prepare_user_read(current, reg.addr as usize, bytes)?;
                        Storage::User(reg.addr)
                    };
                    self.groups.insert(
                        reg.group,
                        Group::Ring {
                            storage,
                            entries: reg.entries as u16,
                            head: 0,
                        },
                    );
                } else {
                    if !matches!(
                        self.groups.get(&reg.group).ok_or(Errno::ENOENT)?,
                        Group::Ring { .. }
                    ) {
                        return Err(StarryError::InvalidInput);
                    }
                    self.groups.remove(&reg.group);
                }
            }
            _ => return Err(StarryError::InvalidInput),
        }
        Ok(0)
    }

    fn buffers(&mut self, s: &IoUringSqe) -> StarryResult<i32> {
        if s.flags != 0
            || s.rw_flags != 0
            || s.splice_fd_in != 0
            || (s.opcode == REMOVE && (s.addr != 0 || s.len != 0 || s.off != 0))
        {
            return Err(StarryError::InvalidInput);
        }
        if !(1..=65536).contains(&s.fd) {
            if s.opcode == PROVIDE {
                return Err(Errno::E2BIG.into());
            }
            return Err(StarryError::InvalidInput);
        }
        let n = s.fd as usize;
        if s.opcode == REMOVE {
            let Group::Queue(q) = self.groups.get_mut(&s.buf_index).ok_or(Errno::ENOENT)? else {
                return Err(StarryError::InvalidInput);
            };
            let count = n.min(q.len());
            q.drain(..count);
            return Ok(count as i32);
        }
        if s.len == 0 {
            return Err(StarryError::InvalidInput);
        }
        s.addr
            .checked_add(n as u64 * u64::from(s.len))
            .ok_or(Errno::EOVERFLOW)?;
        if s.off > u64::from(u16::MAX) {
            return Err(Errno::E2BIG.into());
        }
        if s.off > (65536 - n) as u64 {
            return Err(StarryError::InvalidInput);
        }
        let Group::Queue(q) = self
            .groups
            .entry(s.buf_index)
            .or_insert_with(|| Group::Queue(VecDeque::new()))
        else {
            return Err(StarryError::InvalidInput);
        };
        if q.len() + n > 65536 {
            return Err(Errno::EOVERFLOW.into());
        }
        q.try_reserve(n).map_err(|_| StarryError::NoMemory)?;
        for i in 0..n {
            q.push_back(Buffer {
                addr: s.addr + i as u64 * s.len as u64,
                len: s.len.min(0x7fff_f000),
                id: (s.off + i as u64) as u16,
                reserved: 0,
            });
        }
        Ok(0)
    }

    pub fn submit(
        &mut self,
        current: &UserTaskRef,
        s: IoUringSqe,
        limit: usize,
        timer: Option<Timer>,
        waker: impl FnOnce() -> core::task::Waker,
    ) -> StarryResult<Option<IoUringCqe>> {
        let complete = |res| {
            Some(IoUringCqe {
                user_data: s.user_data,
                res,
                flags: 0,
            })
        };
        if matches!(s.opcode, PROVIDE | REMOVE) {
            return Ok(complete(self.buffers(&s)?));
        }
        if s.opcode == TIMEOUT_REMOVE && s.rw_flags & (2 | 16) != 0 {
            Timer::update(
                current,
                s,
                self.timers
                    .iter_mut()
                    .chain(self.pending.iter_mut().filter_map(|r| r.timer.as_mut())),
            )?;
            return Ok(complete(0));
        }
        if matches!(s.opcode, CANCEL | TIMEOUT_REMOVE) {
            return Ok(complete(self.cancel(&s)?));
        }
        if self.pending.len() + self.timers.len() >= limit {
            return Err(Errno::EBUSY.into());
        }
        if s.opcode == TIMEOUT {
            self.timers.push_back(Timer::new(current, s, waker())?);
            return Ok(None);
        }
        if s.opcode == LINK_TIMEOUT {
            return Err(StarryError::InvalidInput);
        }
        let recv = matches!(s.opcode, RECV | RECVMSG);
        let allowed = match s.opcode {
            ACCEPT => 7,
            RECV => 3 | FIXED,
            RECVMSG => 3,
            SEND => 1 | FIXED,
            SENDMSG => 1,
            _ => 0,
        };
        if s.flags & !SELECT != 0
            || (s.flags == SELECT && !recv)
            || s.ioprio & !allowed != 0
            || (recv
                && s.ioprio & 2 != 0
                && (s.flags != SELECT
                    || (s.opcode == RECV && s.len != 0)
                    || s.rw_flags & MSG_WAITALL != 0))
        {
            return Err(StarryError::InvalidInput);
        }
        if s.opcode != ACCEPT && s.ioprio & FIXED != 0 {
            let &(start, end) = self.fixed.get(s.buf_index as usize).ok_or(Errno::EFAULT)?;
            if s.flags == SELECT
                || s.addr < start
                || s.addr.checked_add(s.len as u64).is_none_or(|a| a > end)
            {
                return Err(Errno::EFAULT.into());
            }
        }

        let mut s = s;
        if matches!(s.opcode, SEND | RECV) {
            s.len = s.len.min(0x7fff_f000);
        }
        let socket = Socket::from_fd(s.fd)?;
        let vectors = if matches!(s.opcode, SENDMSG | RECVMSG)
            && s.flags == 0
            && s.rw_flags & MSG_WAITALL != 0
            && socket.is_stream_socket()
        {
            // SAFETY: Linux msghdr contains integer and pointer fields only.
            // Do not retain user pointers or references across suspension.
            let header =
                unsafe { (s.addr as *const linux_raw_sys::net::msghdr).vm_read_any(current)? };
            if header.msg_controllen == 0 {
                Some(IoVectorSnapshot::capture(
                    current,
                    header.msg_iov.cast(),
                    header.msg_iovlen,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        let request = Request {
            vectors,
            socket,
            owner: current.downgrade(),
            registrar: None,
            sqe: s,
            started: false,
            transferred: 0,
            timer,
        };
        // Submission always arms and drains the pending list before returning.
        Ok(match self.attempt(current, request) {
            Attempt::Complete(cqe) => Some(cqe),
            Attempt::Blocked | Attempt::Progress => None,
        })
    }

    pub fn attempt(&mut self, current: &UserTaskRef, mut req: Request) -> Attempt {
        let s = req.sqe;
        // Only the submitting thread may install descriptors or copy data.
        // Cancellation by another thread remains possible through the ring.
        if req.owner != current.downgrade() {
            if matches!(req.owner.upgrade(), Ok(None)) {
                if let Some(timer) = &req.timer {
                    self.deferred.push_back(timer.completion(Errno::ECANCELED));
                }
                return Attempt::Complete(req.cancelled());
            }
            self.pending.push_back(req);
            return Attempt::Blocked;
        }
        let mut flags = 0;
        let mut group = self.groups.get_mut(&s.buf_index);
        let result = (|| {
            let selected = if s.flags == SELECT {
                Some(group.as_ref().ok_or(Errno::ENOBUFS)?.front(current)?)
            } else {
                None
            };
            let bytes = req.run(current, selected)?;
            if bytes == 0 && matches!(s.opcode, RECV | RECVMSG) && req.socket.is_stream_socket() {
                return Ok(0);
            }
            if let (Some(buf), Some(group)) = (selected, group.as_mut()) {
                group.consume();
                flags = BUFFER | ((buf.id as u32) << 16);
            }
            Ok::<_, StarryError>(bytes)
        })();
        let res = match result {
            Err(err)
                if err.linux_errno() == Errno::EAGAIN
                    && (if s.opcode == ACCEPT {
                        s.ioprio & 2 == 0
                    } else {
                        s.rw_flags & MSG_DONTWAIT == 0
                    }) =>
            {
                self.pending.push_back(req);
                return Attempt::Blocked;
            }
            Err(_) if req.transferred > 0 => req.transferred,
            Err(err) => -err.linux_errno().into_raw(),
            Ok(n) => {
                let remaining = match &req.vectors {
                    Some(v) => v.len() - req.transferred as usize,
                    None if matches!(s.opcode, SEND | RECV) => s.len as usize,
                    None => 0,
                };
                if s.flags == 0
                    && s.rw_flags & (MSG_WAITALL | MSG_DONTWAIT | linux_raw_sys::net::MSG_PEEK)
                        == MSG_WAITALL
                    && n > 0
                    && n < remaining as isize
                    && req.socket.is_stream_socket()
                {
                    req.transferred += n as i32;
                    if req.vectors.is_none() {
                        req.sqe.addr = req.sqe.addr.wrapping_add(n as u64);
                        req.sqe.len -= n as u32;
                    }
                    self.pending.push_back(req);
                    return Attempt::Progress;
                }
                let total = req.transferred + n as i32;
                if req.multi() && (s.opcode == ACCEPT || n > 0 || !req.socket.is_stream_socket()) {
                    flags |= MORE;
                    self.pending.push_back(req);
                    return Attempt::Complete(IoUringCqe {
                        user_data: s.user_data,
                        res: total,
                        flags,
                    });
                }
                total
            }
        };
        if let Some(t) = req.timer {
            self.deferred.push_back(t.completion(Errno::ECANCELED));
        }
        Attempt::Complete(IoUringCqe {
            user_data: s.user_data,
            res,
            flags,
        })
    }
}
