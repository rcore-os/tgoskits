//! Socket requests run in the submitting address space. A retry keeps the
//! open socket, never the integer descriptor or a borrowed user pointer.
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{Ordering, fence};

use axpoll::IoEvents;
use linux_raw_sys::net::{MSG_DONTWAIT, MSG_WAITALL};

use super::{IoUringCqe, IoUringSqe};
use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, Socket},
    mm::{IoVec, VmPtr},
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
pub(crate) const OPS: &[u8] = &[
    SENDMSG, RECVMSG, ACCEPT, CANCEL, CONNECT, SEND, RECV, PROVIDE, REMOVE,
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

enum Group {
    Queue(VecDeque<Buffer>),
    Ring { addr: u64, entries: u16, head: u16 },
}

impl Group {
    fn front(&self, current: &UserTaskRef) -> StarryResult<Buffer> {
        match self {
            Self::Queue(queue) => queue.front().copied().ok_or(Errno::ENOBUFS.into()),
            Self::Ring {
                addr,
                entries,
                head,
            } => {
                let tail = ((*addr + 14) as *const u16).vm_read(current)?;
                if tail == *head {
                    return Err(Errno::ENOBUFS.into());
                }
                if tail.wrapping_sub(*head) > *entries {
                    return Err(StarryError::InvalidInput);
                }
                // Pair with the producer's release publication of tail.
                fence(Ordering::Acquire);
                let index = *head & (*entries - 1);
                Ok((*addr as *const Buffer)
                    .wrapping_add(index as usize)
                    .vm_read(current)?)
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
}

impl Request {
    pub fn events(&self) -> IoEvents {
        let direction = match self.sqe.opcode {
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
        match s.opcode {
            CONNECT => syscall::uring_connect(current, &self.socket, s, &mut self.started),
            ACCEPT => syscall::uring_accept(current, &self.socket, s),
            SEND | SENDMSG => syscall::uring_send(current, &self.socket, s, s.opcode == SENDMSG),
            RECV | RECVMSG => syscall::uring_recv(
                current,
                &self.socket,
                s,
                s.opcode == RECVMSG,
                selected.map(|b| (b.addr, b.len as usize)),
                self.multi(),
            ),
            _ => Err(StarryError::InvalidInput),
        }
    }
}

#[derive(Default)]
pub(super) struct Network {
    pub pending: VecDeque<Request>,
    pub deferred: VecDeque<IoUringCqe>,
    groups: BTreeMap<u16, Group>,
    fixed: Vec<(u64, u64)>,
}

impl Network {
    pub fn cancel_owner(&mut self, current: &UserTaskRef) {
        self.pending.retain(|req| {
            if req.owner != current.downgrade() {
                return true;
            }
            self.deferred.push_back(IoUringCqe {
                user_data: req.sqe.user_data,
                res: -Errno::ECANCELED.into_raw(),
                flags: 0,
            });
            false
        });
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
            22 | 23 if count == 1 => {
                let reg = (arg as *const Registration).vm_read(current)?;
                if reg.reserved != [0; 3] || reg.flags != 0 {
                    return Err(StarryError::InvalidInput);
                }
                if op == 22 {
                    if !reg.entries.is_power_of_two()
                        || reg.entries > 32768
                        || reg.addr == 0
                        || !reg.addr.is_multiple_of(4096)
                        || reg.addr.checked_add(16 * reg.entries as u64).is_none()
                    {
                        return Err(StarryError::InvalidInput);
                    }
                    crate::mm::prepare_user_read(
                        current,
                        reg.addr as usize,
                        reg.entries as usize * 16,
                    )?;
                    if self.groups.contains_key(&reg.group) {
                        return Err(Errno::EEXIST.into());
                    }
                    self.groups.insert(
                        reg.group,
                        Group::Ring {
                            addr: reg.addr,
                            entries: reg.entries as u16,
                            head: 0,
                        },
                    );
                } else {
                    if reg.addr != 0 || reg.entries != 0 {
                        return Err(StarryError::InvalidInput);
                    }
                    if !matches!(self.groups.get(&reg.group), Some(Group::Ring { .. })) {
                        return Err(Errno::ENOENT.into());
                    }
                    self.groups.remove(&reg.group);
                }
            }
            _ => return Err(StarryError::InvalidInput),
        }
        Ok(0)
    }

    fn buffers(&mut self, s: &IoUringSqe) -> StarryResult<i32> {
        if !(1..=65536).contains(&s.fd) || s.flags != 0 || s.rw_flags != 0 {
            return Err(StarryError::InvalidInput);
        }
        let n = s.fd as usize;
        if s.opcode == REMOVE {
            let Some(Group::Queue(q)) = self.groups.get_mut(&s.buf_index) else {
                return Err(Errno::ENOENT.into());
            };
            let count = n.min(q.len());
            q.drain(..count);
            if q.is_empty() {
                self.groups.remove(&s.buf_index);
            }
            return Ok(count as i32);
        }
        if s.len == 0
            || s.off > (65536 - n) as u64
            || s.addr.checked_add(n as u64 * s.len as u64).is_none()
        {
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
            return Err(StarryError::NoMemory);
        }
        q.try_reserve(n).map_err(|_| StarryError::NoMemory)?;
        for i in 0..n {
            q.push_back(Buffer {
                addr: s.addr + i as u64 * s.len as u64,
                len: s.len,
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
        if s.opcode == CANCEL {
            if s.flags != 0 || s.rw_flags != 0 {
                return Err(StarryError::InvalidInput);
            }
            let pos = self
                .pending
                .iter()
                .position(|req| req.sqe.user_data == s.addr)
                .ok_or(Errno::ENOENT)?;
            self.pending.remove(pos);
            self.deferred.push_back(IoUringCqe {
                user_data: s.user_data,
                res: 0,
                flags: 0,
            });
            return Ok(Some(IoUringCqe {
                user_data: s.addr,
                res: -Errno::ECANCELED.into_raw(),
                flags: 0,
            }));
        }
        let recv = matches!(s.opcode, RECV | RECVMSG);
        let allowed = match s.opcode {
            ACCEPT => 1,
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
        if s.ioprio & FIXED != 0 {
            let &(start, end) = self.fixed.get(s.buf_index as usize).ok_or(Errno::EFAULT)?;
            if s.flags == SELECT
                || s.addr < start
                || s.addr.checked_add(s.len as u64).is_none_or(|a| a > end)
            {
                return Err(Errno::EFAULT.into());
            }
        }
        if self.pending.len() >= limit {
            return Err(Errno::EBUSY.into());
        }
        let socket = Socket::from_fd(s.fd)?;
        let request = Request {
            socket,
            owner: current.downgrade(),
            registrar: None,
            sqe: s,
            started: false,
        };
        Ok(self.attempt(current, request))
    }

    pub fn attempt(&mut self, current: &UserTaskRef, mut req: Request) -> Option<IoUringCqe> {
        let s = req.sqe;
        // Only the submitting thread may install descriptors or copy data.
        // Cancellation by another thread remains possible through the ring.
        if req.owner != current.downgrade() {
            if matches!(req.owner.upgrade(), Ok(None)) {
                return Some(IoUringCqe {
                    user_data: s.user_data,
                    res: -Errno::ECANCELED.into_raw(),
                    flags: 0,
                });
            }
            self.pending.push_back(req);
            return None;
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
            if bytes == 0 && req.multi() && s.opcode != ACCEPT && req.socket.is_stream_socket() {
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
                    && (s.opcode == ACCEPT || s.rw_flags & MSG_DONTWAIT == 0) =>
            {
                self.pending.push_back(req);
                return None;
            }
            Err(err) => -err.linux_errno().into_raw(),
            Ok(n) => {
                if req.multi() && (s.opcode == ACCEPT || n > 0 || !req.socket.is_stream_socket()) {
                    flags |= MORE;
                    self.pending.push_back(req);
                }
                n as i32
            }
        };
        Some(IoUringCqe {
            user_data: s.user_data,
            res,
            flags,
        })
    }
}
