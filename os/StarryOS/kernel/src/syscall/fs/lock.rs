//! Advisory file locking: POSIX (`fcntl` `F_SETLK`/`F_GETLK`), Open File
//! Description (`fcntl` `F_OFD_*`), and BSD `flock(2)`.
//!
//! POSIX and OFD locks share a single conflict space (Linux `fs/locks.c`
//! treats both as `FL_POSIX` for conflict purposes); only the *owner*
//! identity differs (process vs open file description). `flock(2)` is an
//! independent conflict space.
//!
//! Limitations versus Linux (intentional, see fcntl bug-cases for what is
//! covered):
//!   * Mandatory (kernel-enforced) locking is not supported.
//!   * `F_SETLKW` detects POSIX record-lock deadlocks and returns
//!     `EDEADLK`; OFD waiters are not process-owned and are deliberately
//!     excluded from that POSIX wait-for graph.
//!
//! POSIX release semantics (matching Linux `fs/locks.c`):
//!   * Process exit drops every POSIX lock the exiting pid still owns,
//!     across all inodes — see [`release_pid_locks`].
//!   * Closing **any** fd that refers to an inode drops every POSIX lock
//!     the calling pid owns on that inode (the well-known POSIX
//!     "close-eats-locks" rule). Wired through `close(2)`, `close_range(2)`
//!     and `execve(2)` CLOEXEC — see [`release_inode_posix_locks`].
//!   * OFD locks are owned by the open file description, so they get
//!     released automatically when the last reference to that OFD goes
//!     away (their entries are pruned lazily via `Weak::strong_count`).

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    ffi::c_int,
    ops::Deref,
    sync::atomic::{AtomicUsize, Ordering},
};

#[cfg(feature = "qperf-metrics")]
mod metrics;
#[cfg(target_pointer_width = "32")]
use linux_raw_sys::general::{F_GETLK64, F_SETLK64, F_SETLKW64};
use linux_raw_sys::general::{
    F_GETLK, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_RDLCK, F_SETLK, F_SETLKW, F_UNLCK, F_WRLCK,
    LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN, O_ACCMODE, O_RDONLY, O_RDWR, O_WRONLY, SEEK_CUR, SEEK_END,
    SEEK_SET, flock64,
};
#[cfg(feature = "qperf-metrics")]
pub(crate) use metrics::render_file_lock_metrics;

use crate::{
    Errno, StarryError, StarryResult,
    file::{File, FileLike, InodeKey, Pipe, get_file_like},
    mm::UserPtr,
    sync::RawSpinRwLock,
    task::{PidIdentityId, PidNamespaceId, PidSnapshot, futex::WaitQueue},
};

type OfdAddr = usize;

/// Linux convention: `F_OFD_GETLK` reports `l_pid = -1` for an OFD owner.
const OFD_PID_REPORTED: i32 = -1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockKind {
    Read,
    Write,
}

/// Owner of an entry in the fcntl POSIX/OFD lock table.
#[derive(Clone, Debug)]
enum FOwner {
    Posix {
        owner: PidSnapshot,
    },
    Ofd {
        addr: OfdAddr,
        weak: Weak<dyn FileLike>,
    },
}

impl FOwner {
    /// Owner identity for the purposes of "do these two entries belong to
    /// the same lock holder, so they merge / don't conflict".
    fn same_as(&self, other: &FOwner) -> bool {
        match (self, other) {
            (FOwner::Posix { owner: a }, FOwner::Posix { owner: b }) => {
                a.identity_id() == b.identity_id()
            }
            (FOwner::Ofd { addr: a, .. }, FOwner::Ofd { addr: b, .. }) => a == b,
            _ => false,
        }
    }

    /// pid value to report back via `F_GETLK`.
    fn report_pid(&self, observer: PidNamespaceId) -> i32 {
        match self {
            FOwner::Posix { owner } => owner
                .visible_number(observer)
                .map_or(0, |number| number.get() as i32),
            FOwner::Ofd { .. } => OFD_PID_REPORTED,
        }
    }

    /// True if the entry's owner is no longer alive (OFD whose backing
    /// file has been fully closed). POSIX entries never expire here.
    fn is_dead(&self) -> bool {
        match self {
            FOwner::Posix { .. } => false,
            FOwner::Ofd { weak, .. } => weak.strong_count() == 0,
        }
    }
}

#[derive(Debug)]
struct FLockEntry {
    /// Half-open range `[start, end)`. `end == i64::MAX` represents
    /// `l_len == 0` ("lock to end of file").
    start: i64,
    end: i64,
    kind: LockKind,
    owner: FOwner,
}

struct LockState<T> {
    entries: RawSpinRwLock<Vec<T>>,
    pin_state: AtomicUsize,
}

impl<T> LockState<T> {
    fn new() -> Self {
        Self {
            entries: RawSpinRwLock::new(Vec::new()),
            pin_state: AtomicUsize::new(0),
        }
    }

    fn clear_deferred_reap(&self) {
        // Only index writers change this bit; pin updates preserve it.
        if self.pin_state.load(Ordering::Acquire) & DEFERRED_REAP_BIT != 0 {
            self.pin_state
                .fetch_and(!DEFERRED_REAP_BIT, Ordering::AcqRel);
        }
    }
}

// The low bit marks deferred reaping; the remaining bits count pins in units
// of two. Marking and releasing a pin share one atomic modification order.
const DEFERRED_REAP_BIT: usize = 1;
const PIN_UNIT: usize = 2;

// Pin acquisition is serialized with index removal. A deferred state is
// checked again when its final pin is released, even if no new inode appears.
struct StatePin<'a, K: Copy + Ord, T> {
    key: K,
    state: Arc<LockState<T>>,
    index: &'a RawSpinRwLock<LockIndex<K, T>>,
}

impl<K: Copy + Ord, T> Deref for StatePin<'_, K, T> {
    type Target = RawSpinRwLock<Vec<T>>;

    fn deref(&self) -> &Self::Target {
        &self.state.entries
    }
}

impl<K: Copy + Ord, T> Drop for StatePin<'_, K, T> {
    fn drop(&mut self) {
        let previous = self.state.pin_state.fetch_sub(PIN_UNIT, Ordering::AcqRel);
        debug_assert!(previous >= PIN_UNIT);
        if previous == (PIN_UNIT | DEFERRED_REAP_BIT) {
            self.index.write().reclaim_deferred(self.key);
        }
    }
}

struct LockIndex<K: Copy + Ord, T> {
    states: BTreeMap<K, Arc<LockState<T>>>,
    idle: Vec<K>,
    idle_limit: usize,
    cached_capacity_limit: usize,
}

impl<K: Copy + Ord, T> LockIndex<K, T> {
    const fn new(idle_limit: usize, cached_capacity_limit: usize) -> Self {
        Self {
            states: BTreeMap::new(),
            idle: Vec::new(),
            idle_limit,
            cached_capacity_limit,
        }
    }

    fn pin<'a>(&self, key: K, index: &'a RawSpinRwLock<Self>) -> Option<StatePin<'a, K, T>> {
        let state = self.states.get(&key)?;
        state.pin_state.fetch_add(PIN_UNIT, Ordering::Relaxed);
        Some(StatePin {
            key,
            state: state.clone(),
            index,
        })
    }

    fn reclaim_idle(&mut self) {
        let mut cursor = 0;
        while cursor < self.idle.len() {
            if !self.reclaim_idle_at(cursor) {
                cursor += 1;
            }
        }
    }

    fn reclaim_deferred(&mut self, key: K) {
        if let Some(cursor) = self.idle.iter().position(|candidate| *candidate == key) {
            self.reclaim_idle_at(cursor);
        }
    }

    // Returns true when the candidate is removed from the idle queue.
    fn reclaim_idle_at(&mut self, cursor: usize) -> bool {
        let key = self.idle[cursor];
        let Some(state) = self.states.get(&key) else {
            self.idle.remove(cursor);
            return true;
        };
        let entries = state.entries.read();
        let empty = entries.is_empty();
        let oversized = entries.capacity() > self.cached_capacity_limit;
        drop(entries);
        if !empty {
            state.clear_deferred_reap();
            self.idle.remove(cursor);
            true
        } else if oversized || self.idle.len() > self.idle_limit {
            let previous = state
                .pin_state
                .fetch_or(DEFERRED_REAP_BIT, Ordering::AcqRel);
            if previous & !DEFERRED_REAP_BIT == 0 {
                self.states.remove(&key);
                self.idle.remove(cursor);
                true
            } else {
                false
            }
        } else {
            state.clear_deferred_reap();
            false
        }
    }

    fn reap_empty(&mut self, key: K, pin: &StatePin<'_, K, T>) {
        let entries = pin.read();
        if !entries.is_empty() {
            return;
        }
        let cacheable = entries.capacity() <= self.cached_capacity_limit;
        drop(entries);
        if !cacheable
            && pin.state.pin_state.load(Ordering::Acquire) & !DEFERRED_REAP_BIT == PIN_UNIT
        {
            pin.state.clear_deferred_reap();
            self.states.remove(&key);
            self.idle.retain(|candidate| *candidate != key);
        } else {
            if !self.idle.contains(&key) {
                self.idle.push(key);
            }
            if self.idle.len() > self.idle_limit || !cacheable {
                self.reclaim_idle();
            }
        }
    }
}

/// fcntl POSIX + OFD locks share one space.
type FcntlLockState = StatePin<'static, InodeKey, FLockEntry>;
type FcntlIndex = LockIndex<InodeKey, FLockEntry>;

// Index locks protect lookup, publication and empty-state removal. Blocking
// waiters use a separately persistent inode wait queue and retry lookup.
// Lock order: wait queue -> graph -> index -> inode state. A graph writer may
// also hold POSIX_LOCK_WAITS while reading index and inode states.
const FCNTL_IDLE_LIMIT: usize = 32;
const FCNTL_CACHED_CAPACITY_LIMIT: usize = 8;
static FCNTL_LOCKS: RawSpinRwLock<FcntlIndex> = RawSpinRwLock::new(FcntlIndex::new(
    FCNTL_IDLE_LIMIT,
    FCNTL_CACHED_CAPACITY_LIMIT,
));

// Readers permit independent inode updates; a writer freezes all record-lock
// mutations while deadlock detection walks the wait-for graph.
static POSIX_LOCK_GRAPH: RawSpinRwLock<()> = RawSpinRwLock::new(());

fn fcntl_state(key: InodeKey) -> FcntlLockState {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let index = FCNTL_LOCKS.read();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    let found = index.pin(key, &FCNTL_LOCKS);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FCNTL_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    if let Some(state) = found {
        return state;
    }

    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut index = FCNTL_LOCKS.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    index.reclaim_idle();
    index
        .states
        .entry(key)
        .or_insert_with(|| Arc::new(LockState::new()));
    let state = index.pin(key, &FCNTL_LOCKS).unwrap();
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FCNTL_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    state
}

fn existing_fcntl_state(key: InodeKey) -> Option<FcntlLockState> {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let index = FCNTL_LOCKS.read();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    let found = index.pin(key, &FCNTL_LOCKS);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FCNTL_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    found
}

// An empty state may be removed only when no other operation or waiter has
// acquired it. Index write exclusion prevents publishing a second state.
fn reap_fcntl_state(key: InodeKey, state: &FcntlLockState) {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut index = FCNTL_LOCKS.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    index.reap_empty(key, state);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FCNTL_REAP.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
}

/// Per-inode waiters parked by `F_SETLKW`/`F_OFD_SETLKW` until a
/// conflicting lock is released. Wakers are called from every code path
/// that may shrink an inode's `FCNTL_LOCKS` entries (explicit `F_UNLCK`,
/// process exit, close-eats-locks, OFD release on last close).
static LOCK_WAITERS: LockWaitQueues = LockWaitQueues::new();

/// POSIX `F_SETLKW` requests that are actually parked on a wait queue.
/// These entries form the dynamic wait-for graph used for Linux-compatible
/// `EDEADLK` detection. OFD waits are excluded because they are not owned by
/// a process pid.
static POSIX_LOCK_WAITS: RawSpinRwLock<BTreeMap<PidIdentityId, Vec<WaitingLock>>> =
    RawSpinRwLock::new(BTreeMap::new());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WaitingLock {
    key: InodeKey,
    start: i64,
    end: i64,
    kind: LockKind,
}
type PosixLockWaitTable = BTreeMap<PidIdentityId, Vec<WaitingLock>>;

struct PosixLockWaitGuard {
    owner: PidIdentityId,
    request: WaitingLock,
}

impl PosixLockWaitGuard {
    fn try_new(
        waiter: PidIdentityId,
        request: WaitingLock,
        owner: &FOwner,
    ) -> Result<Option<Self>, Errno> {
        let _graph = POSIX_LOCK_GRAPH.write();
        let Some(state) = existing_fcntl_state(request.key) else {
            return Ok(None);
        };
        let mut entries = state.write();
        entries.retain(|e| !e.owner.is_dead());
        let still_blocked = find_conflict(
            &mut entries,
            owner,
            request.start,
            request.end,
            request.kind,
        )
        .is_some();
        if !still_blocked {
            let empty = entries.is_empty();
            drop(entries);
            if empty {
                reap_fcntl_state(request.key, &state);
            }
            return Ok(None);
        }
        drop(entries);

        let mut waits = POSIX_LOCK_WAITS.write();
        if posix_lock_deadlock_would_occur(&waits, waiter, request) {
            return Err(Errno::EDEADLK);
        }
        waits.entry(waiter).or_default().push(request);
        Ok(Some(Self {
            owner: waiter,
            request,
        }))
    }
}

impl Drop for PosixLockWaitGuard {
    fn drop(&mut self) {
        let mut waits = POSIX_LOCK_WAITS.write();
        let Some(requests) = waits.get_mut(&self.owner) else {
            return;
        };
        if let Some(index) = requests.iter().position(|request| *request == self.request) {
            requests.swap_remove(index);
        }
        if requests.is_empty() {
            waits.remove(&self.owner);
        }
    }
}
#[derive(Debug)]
struct FlockEntry {
    addr: OfdAddr,
    weak: Weak<dyn FileLike>,
    kind: LockKind,
    /// pid that created this entry. Used to detect and prune stale
    /// same-pid entries whose OFD is dead (weak.strong_count() <= 1)
    /// but a residual fd-table reference masks the release.
    owner: PidIdentityId,
}

/// flock(2) entries: at most one entry per (inode, OFD).
type FlockLockState = StatePin<'static, InodeKey, FlockEntry>;
type FlockIndex = LockIndex<InodeKey, FlockEntry>;

// A small cache avoids allocating a new state on every uncontended LOCK_SH /
// LOCK_UN pair. Large vectors are not cached after their last reference;
// temporarily pinned empty states are revisited after their last pin drops.
const FLOCK_IDLE_LIMIT: usize = 32;
const FLOCK_CACHED_CAPACITY_LIMIT: usize = 8;
static FLOCK_LOCKS: RawSpinRwLock<FlockIndex> = RawSpinRwLock::new(FlockIndex::new(
    FLOCK_IDLE_LIMIT,
    FLOCK_CACHED_CAPACITY_LIMIT,
));

fn flock_state(key: InodeKey) -> FlockLockState {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let index = FLOCK_LOCKS.read();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    let found = index.pin(key, &FLOCK_LOCKS);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FLOCK_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    if let Some(state) = found {
        return state;
    }

    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut index = FLOCK_LOCKS.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    index.reclaim_idle();
    index
        .states
        .entry(key)
        .or_insert_with(|| Arc::new(LockState::new()));
    let state = index.pin(key, &FLOCK_LOCKS).unwrap();
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FLOCK_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    state
}

fn existing_flock_state(key: InodeKey) -> Option<FlockLockState> {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let index = FLOCK_LOCKS.read();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    let found = index.pin(key, &FLOCK_LOCKS);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FLOCK_INDEX.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    found
}

fn reap_flock_state(key: InodeKey, state: &FlockLockState) {
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut index = FLOCK_LOCKS.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    index.reap_empty(key, state);
    drop(index);
    #[cfg(feature = "qperf-metrics")]
    metrics::FLOCK_REAP.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
}

/// Per-inode waiters parked by blocking `flock(LOCK_SH/LOCK_EX)` (without
/// `LOCK_NB`) until a conflicting OFD-level entry is released. Independent
/// of [`LOCK_WAITERS`] because fcntl record locks and flock(2) live in
/// separate conflict spaces (Linux `fs/locks.c`: `FL_POSIX` vs `FL_FLOCK`).
/// Wakers fire from every path that shrinks [`FLOCK_LOCKS`] — explicit
/// `LOCK_UN`, downgrades, and OFD release on last close.
static FLOCK_WAITERS: LockWaitQueues = LockWaitQueues::new();

// ─── helpers ───────────────────────────────────────────────────────────

fn ofd_addr(arc: &Arc<dyn FileLike>) -> OfdAddr {
    Arc::as_ptr(arc) as *const () as usize
}

fn current_process_identity_id(current: &crate::task::UserTaskRef) -> PidIdentityId {
    current.as_thread().proc_data.identity().id()
}

fn current_process_pid_snapshot(current: &crate::task::UserTaskRef) -> PidSnapshot {
    current.as_thread().proc_data.identity().snapshot()
}

/// Resolve `fd` to an inode-keyed lockable file. Returns `EBADF` when the
/// file description does not expose a lock identity.
fn lockable(fd: c_int) -> StarryResult<(InodeKey, Arc<dyn FileLike>)> {
    let f = get_file_like(fd)?;
    let key = f.inode_key().ok_or(StarryError::BadFileDescriptor)?;
    Ok((key, f))
}

/// Resolve `flock64.l_start` relative to `l_whence`, matching Linux
/// `flock_to_posix_lock()`:
///   * `SEEK_SET` — absolute offset, returned unchanged.
///   * `SEEK_CUR` — relative to the fd's current read/write cursor.
///   * `SEEK_END` — relative to the file's current size.
///
/// Named FIFOs and sockets retain a zero file cursor. Socket inode size is
/// zero regardless of buffered data. Overflow returns `EINVAL`.
fn resolve_l_start(file: &Arc<dyn FileLike>, l_whence: i16, l_start: i64) -> StarryResult<i64> {
    let whence = l_whence as u32;
    if whence == SEEK_SET {
        return Ok(l_start);
    }
    if whence != SEEK_CUR && whence != SEEK_END {
        return Err(StarryError::InvalidInput);
    }
    if matches!(file.inode_key(), Some(InodeKey::Socket(_))) {
        return Ok(l_start);
    }
    let fifo = file.downcast_ref::<Pipe>().and_then(Pipe::named_file);
    let backing = fifo
        .map(Arc::as_ref)
        .or_else(|| file.downcast_ref::<File>())
        .ok_or(StarryError::InvalidInput)?;
    let base = if whence == SEEK_CUR {
        if fifo.is_some() {
            0
        } else {
            backing
                .inner()
                .position()
                .ok_or(StarryError::InvalidInput)?
        }
    } else {
        backing
            .inner()
            .location()
            .len()
            .map_err(|_| StarryError::InvalidInput)?
    };
    // Linux uses i_size / cursor as i64-relative arithmetic; reject anything
    // that does not fit in i64.
    let base_i64 = i64::try_from(base).map_err(|_| StarryError::InvalidInput)?;
    base_i64
        .checked_add(l_start)
        .ok_or(StarryError::InvalidInput)
}

/// Translate a half-open `[l_start, l_start + l_len)` description (where
/// `l_start` is *already* the absolute offset resolved by
/// [`resolve_l_start`]) into a half-open `[start, end)` range, matching
/// Linux `flock_to_posix_lock()`:
///   * `l_len > 0` — `[l_start, l_start + l_len)`.
///   * `l_len == 0` — `[l_start, i64::MAX)` (to end of file).
///   * `l_len < 0` — `[l_start + l_len, l_start)` (reverse range; the
///     resolved start must be non-negative).
///
/// Any overflow or a resolved start < 0 returns `EINVAL`.
fn flock_range(l_start: i64, l_len: i64) -> StarryResult<(i64, i64)> {
    if l_len == 0 {
        if l_start < 0 {
            return Err(StarryError::InvalidInput);
        }
        return Ok((l_start, i64::MAX));
    }
    let (start, end) = if l_len > 0 {
        let end = l_start
            .checked_add(l_len)
            .ok_or(StarryError::InvalidInput)?;
        (l_start, end)
    } else {
        let start = l_start
            .checked_add(l_len)
            .ok_or(StarryError::InvalidInput)?;
        (start, l_start)
    };
    if start < 0 {
        return Err(StarryError::InvalidInput);
    }
    Ok((start, end))
}

fn ranges_overlap(a_start: i64, a_end: i64, b_start: i64, b_end: i64) -> bool {
    a_start < b_end && b_start < a_end
}

/// Read–read is the only mutually compatible pair.
fn kinds_conflict(a: LockKind, b: LockKind) -> bool {
    !(a == LockKind::Read && b == LockKind::Read)
}

/// Linux requires the fd to be open for the matching access mode before a
/// POSIX/OFD record lock of that kind may be installed: F_RDLCK needs the
/// fd to be readable, F_WRLCK needs it to be writable. Mismatch → EBADF.
fn fd_supports_kind(file: &Arc<dyn FileLike>, kind: LockKind) -> bool {
    let acc = file.open_flags() & O_ACCMODE;
    match kind {
        LockKind::Read => acc == O_RDONLY || acc == O_RDWR,
        LockKind::Write => acc == O_WRONLY || acc == O_RDWR,
    }
}

// ─── fcntl: clear same-owner overlap so we can install a new lock ─────

/// Remove (and split where needed) any same-owner entries on `inode` that
/// overlap `[start, end)`. Used by both F_UNLCK and SETLK insert paths.
/// Returns `true` if at least one entry was touched — including the case
/// where an entry was merely shrunk by a tail/head split (the overall
/// `entries.len()` is unchanged but a previously-locked sub-range is now
/// free, so anyone parked on it must be woken).
fn clear_owner_overlap(
    entries: &mut Vec<FLockEntry>,
    owner: &FOwner,
    start: i64,
    end: i64,
) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];
        if !e.owner.same_as(owner) || !ranges_overlap(e.start, e.end, start, end) {
            i += 1;
            continue;
        }
        changed = true;
        let (es, ee, ek) = (e.start, e.end, e.kind);
        let snap_owner = e.owner.clone();
        entries.swap_remove(i);
        // Re-insert the head fragment [es, start) if any.
        if es < start {
            entries.push(FLockEntry {
                start: es,
                end: start,
                kind: ek,
                owner: snap_owner.clone(),
            });
        }
        // Re-insert the tail fragment [end, ee) if any.
        if ee > end {
            entries.push(FLockEntry {
                start: end,
                end: ee,
                kind: ek,
                owner: snap_owner,
            });
        }
        // Don't advance i — swap_remove brought a fresh entry into i.
    }
    changed
}

/// Walk `entries` and find the first record that conflicts with a request
/// of `kind` on `[start, end)` from `requester`. Dead OFD entries are
/// pruned in passing.
fn find_conflict<'a>(
    entries: &'a mut Vec<FLockEntry>,
    requester: &FOwner,
    start: i64,
    end: i64,
    kind: LockKind,
) -> Option<&'a FLockEntry> {
    entries.retain(|e| !e.owner.is_dead());
    entries.iter().find(|e| {
        !e.owner.same_as(requester)
            && ranges_overlap(e.start, e.end, start, end)
            && kinds_conflict(e.kind, kind)
    })
}

fn push_posix_conflict_pids(
    entries: &[FLockEntry],
    requester: PidIdentityId,
    start: i64,
    end: i64,
    kind: LockKind,
    out: &mut Vec<PidIdentityId>,
) {
    for entry in entries {
        if !ranges_overlap(entry.start, entry.end, start, end) || !kinds_conflict(entry.kind, kind)
        {
            continue;
        }
        let FOwner::Posix { owner } = &entry.owner else {
            continue;
        };
        let blocker = owner.identity_id();
        if blocker != requester && !out.contains(&blocker) {
            out.push(blocker);
        }
    }
}

fn posix_lock_deadlock_would_occur(
    waits: &PosixLockWaitTable,
    requester: PidIdentityId,
    request: WaitingLock,
) -> bool {
    let mut stack = Vec::new();
    let mut seen = Vec::new();

    if let Some(state) = existing_fcntl_state(request.key) {
        let entries = state.read();
        push_posix_conflict_pids(
            &entries,
            requester,
            request.start,
            request.end,
            request.kind,
            &mut stack,
        );
    }

    while let Some(blocker) = stack.pop() {
        if blocker == requester {
            return true;
        }
        if seen.contains(&blocker) {
            continue;
        }
        seen.push(blocker);

        let Some(blocker_waits) = waits.get(&blocker) else {
            continue;
        };
        for blocked_request in blocker_waits {
            if let Some(state) = existing_fcntl_state(blocked_request.key) {
                let entries = state.read();
                push_posix_conflict_pids(
                    &entries,
                    blocker,
                    blocked_request.start,
                    blocked_request.end,
                    blocked_request.kind,
                    &mut stack,
                );
            }
        }
    }

    false
}
/// Registry entries live only while a blocking operation holds a queue lease.
/// A waker may retain an Arc after removal: a new waiter always checks the
/// published lock state while registering with its own queue before sleeping.
struct LockWaitQueues {
    entries: RawSpinRwLock<BTreeMap<InodeKey, LockWaitQueue>>,
}

struct LockWaitQueue {
    queue: Arc<WaitQueue>,
    leases: usize,
}

struct LockWaitLease<'a> {
    registry: &'a LockWaitQueues,
    key: InodeKey,
    queue: Arc<WaitQueue>,
}

impl LockWaitQueues {
    const fn new() -> Self {
        Self {
            entries: RawSpinRwLock::new(BTreeMap::new()),
        }
    }

    fn lease(&self, key: InodeKey) -> LockWaitLease<'_> {
        let mut entries = self.entries.write();
        let entry = entries.entry(key).or_insert_with(|| LockWaitQueue {
            queue: Arc::new(WaitQueue::new()),
            leases: 0,
        });
        entry.leases += 1;
        LockWaitLease {
            registry: self,
            key,
            queue: entry.queue.clone(),
        }
    }

    fn wake(&self, key: InodeKey) {
        let queue = self
            .entries
            .read()
            .get(&key)
            .map(|entry| entry.queue.clone());
        // Never nest the registry lock with the queue lock or inode locks.
        if let Some(queue) = queue {
            queue.wake(usize::MAX, !0);
        }
    }
}

impl Drop for LockWaitLease<'_> {
    fn drop(&mut self) {
        let mut entries = self.registry.entries.write();
        let entry = entries
            .get_mut(&self.key)
            .expect("an active queue lease remains registered");
        entry.leases -= 1;
        if entry.leases == 0 {
            entries.remove(&self.key);
        }
        // self.queue keeps the removed queue alive until after this guard drops.
    }
}

/// Wake after publishing the new inode lock state and releasing its locks.
pub fn wake_lock_waiters(key: InodeKey) {
    LOCK_WAITERS.wake(key);
}

/// Wake after publishing the new flock state and releasing its inode lock.
pub fn wake_flock_waiters(key: InodeKey) {
    FLOCK_WAITERS.wake(key);
}

// ─── fcntl entry points ────────────────────────────────────────────────

/// Build a fresh `FOwner` for the calling thread. Called per attempt
/// inside the F_SETLKW retry loop because OFD owners snapshot the
/// `Weak<dyn FileLike>` and Posix owners need the *current* pid (which
/// won't change for a single thread, but cloning is trivial).
fn make_owner(current: &crate::task::UserTaskRef, ofd: bool, file: &Arc<dyn FileLike>) -> FOwner {
    if ofd {
        FOwner::Ofd {
            addr: ofd_addr(file),
            weak: Arc::downgrade(file),
        }
    } else {
        FOwner::Posix {
            owner: current_process_pid_snapshot(current),
        }
    }
}

/// Result of one attempt to install / clear a record lock. Wakeups happen
/// after releasing the graph and inode locks.
enum SetlkAttempt {
    Done { woke_others: bool },
    Conflict,
}

fn try_setlk_once(
    key: InodeKey,
    owner: FOwner,
    start: i64,
    end: i64,
    kind: Option<LockKind>,
) -> SetlkAttempt {
    let _graph = matches!(&owner, FOwner::Posix { .. }).then(|| POSIX_LOCK_GRAPH.read());
    let state = if kind.is_some() {
        fcntl_state(key)
    } else if let Some(state) = existing_fcntl_state(key) {
        state
    } else {
        return SetlkAttempt::Done { woke_others: false };
    };
    #[cfg(feature = "qperf-metrics")]
    let timing = if matches!(&owner, FOwner::Posix { .. }) {
        &metrics::POSIX_SET
    } else {
        &metrics::OFD_SET
    };
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut entries = state.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    entries.retain(|e| !e.owner.is_dead());

    let attempt = match kind {
        None => {
            let woke_others = clear_owner_overlap(&mut entries, &owner, start, end);
            SetlkAttempt::Done { woke_others }
        }
        Some(k) => {
            if find_conflict(&mut entries, &owner, start, end, k).is_some() {
                SetlkAttempt::Conflict
            } else {
                let woke_others = clear_owner_overlap(&mut entries, &owner, start, end);
                entries.push(FLockEntry {
                    start,
                    end,
                    kind: k,
                    owner,
                });
                SetlkAttempt::Done { woke_others }
            }
        }
    };
    let empty = entries.is_empty();
    drop(entries);
    #[cfg(feature = "qperf-metrics")]
    timing.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    if empty {
        reap_fcntl_state(key, &state);
    }
    attempt
}

/// Common impl for `F_SETLK` / `F_SETLKW` (POSIX) and `F_OFD_SETLK` /
/// `F_OFD_SETLKW` (OFD). When `wait` is true, the caller blocks on the
/// per-inode wait queue until the conflict clears or a signal arrives
/// (returning `EINTR` per POSIX). When `wait` is false, conflicts return
/// `EAGAIN` immediately.
pub fn fcntl_setlk(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    arg: usize,
    ofd: bool,
    wait: bool,
) -> crate::StarryResult<isize> {
    // SAFETY: `flock64` contains only integer ABI fields, so every copied bit
    // pattern is a valid Rust value before semantic validation below.
    let fl = unsafe { UserPtr::<flock64>::from(arg).read_abi(current)? };
    // POSIX.1-2024 / Linux: F_OFD_SETLK{,W} require l_pid to be 0.
    if ofd && fl.l_pid != 0 {
        return Err(StarryError::InvalidInput);
    }
    let (key, file) = lockable(fd)?;
    let abs_start = resolve_l_start(&file, fl.l_whence, fl.l_start)?;
    let (start, end) = flock_range(abs_start, fl.l_len)?;

    let kind = match fl.l_type as u32 {
        F_UNLCK => None,
        F_RDLCK => Some(LockKind::Read),
        F_WRLCK => Some(LockKind::Write),
        _ => return Err(StarryError::InvalidInput),
    };

    // Linux: installing a record lock requires the fd to be open for the
    // matching access mode. F_UNLCK is exempt — you can always release.
    if let Some(k) = kind
        && !fd_supports_kind(&file, k)
    {
        return Err(StarryError::BadFileDescriptor);
    }

    loop {
        let owner = make_owner(current, ofd, &file);
        match try_setlk_once(key, owner, start, end, kind) {
            SetlkAttempt::Done { woke_others } => {
                if woke_others {
                    wake_lock_waiters(key);
                }
                return Ok(0);
            }
            SetlkAttempt::Conflict => {
                if !wait {
                    return Err(StarryError::WouldBlock);
                }
                let want = kind.unwrap();
                let waiting = WaitingLock {
                    key,
                    start,
                    end,
                    kind: want,
                };
                let waiter = (!ofd).then(|| current_process_identity_id(current));
                let mut wait_guard = None;
                let mut deadlock = false;

                // Park on the inode's wait queue. The condition re-checks
                // conflict while holding the wq mutex so there is no chance of
                // missing a wakeup that lands between our outer attempt
                // and the sleep. POSIX waiters are registered only after
                // this re-check says they will really sleep, avoiding stale
                // graph edges for conflicts that already cleared.
                let wq = LOCK_WAITERS.lease(key);
                wq.queue.wait_if(current, !0u32, None, || {
                    let owner = make_owner(current, ofd, &file);
                    if let Some(waiter) = waiter {
                        match PosixLockWaitGuard::try_new(waiter, waiting, &owner) {
                            Ok(Some(guard)) => wait_guard = Some(guard),
                            Ok(None) => return false,
                            Err(Errno::EDEADLK) => {
                                deadlock = true;
                                return false;
                            }
                            Err(_) => unreachable!("try_new only reports EDEADLK"),
                        }
                    } else {
                        let Some(state) = existing_fcntl_state(key) else {
                            return false;
                        };
                        let mut entries = state.write();
                        entries.retain(|e| !e.owner.is_dead());
                        let still_blocked =
                            find_conflict(&mut entries, &owner, start, end, want).is_some();
                        if !still_blocked {
                            return false;
                        }
                    }
                    true
                })?;
                drop(wait_guard);
                if deadlock {
                    return Err(StarryError::from(Errno::EDEADLK));
                }
                // Loop and retry.
            }
        }
    }
}

/// Common impl for `F_GETLK` (POSIX) and `F_OFD_GETLK` (OFD). Reports the
/// first conflicting lock, or sets `l_type = F_UNLCK` if the requested
/// range is free.
pub fn fcntl_getlk(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    arg: usize,
    ofd: bool,
) -> crate::StarryResult<isize> {
    let user_fl = UserPtr::<flock64>::from(arg);
    // SAFETY: `flock64` contains only integer ABI fields, so every copied bit
    // pattern is a valid Rust value before semantic validation below.
    let mut fl = unsafe { user_fl.read_abi(current)? };
    // POSIX.1-2024 / Linux: F_OFD_GETLK requires l_pid to be 0.
    if ofd && fl.l_pid != 0 {
        return Err(StarryError::InvalidInput);
    }
    let req_kind = match fl.l_type as u32 {
        F_RDLCK => LockKind::Read,
        F_WRLCK => LockKind::Write,
        _ => return Err(StarryError::InvalidInput),
    };
    let (key, file) = lockable(fd)?;
    let abs_start = resolve_l_start(&file, fl.l_whence, fl.l_start)?;
    let (start, end) = flock_range(abs_start, fl.l_len)?;

    let requester = if ofd {
        FOwner::Ofd {
            addr: ofd_addr(&file),
            weak: Arc::downgrade(&file),
        }
    } else {
        FOwner::Posix {
            owner: current_process_pid_snapshot(current),
        }
    };

    let observer = current.as_thread().active_pid_namespace().id();

    let report = {
        existing_fcntl_state(key).and_then(|state| {
            #[cfg(feature = "qperf-metrics")]
            let requested = ax_runtime::hal::time::monotonic_time();
            let entries = state.read();
            #[cfg(feature = "qperf-metrics")]
            let acquired = ax_runtime::hal::time::monotonic_time();
            let mut stale = false;
            let mut report = None;
            for entry in entries.iter() {
                if entry.owner.is_dead() {
                    stale = true;
                    continue;
                }
                if report.is_none()
                    && !entry.owner.same_as(&requester)
                    && ranges_overlap(entry.start, entry.end, start, end)
                    && kinds_conflict(entry.kind, req_kind)
                {
                    report = Some((
                        entry.kind,
                        entry.owner.report_pid(observer),
                        entry.start,
                        if entry.end == i64::MAX {
                            0
                        } else {
                            entry.end - entry.start
                        },
                    ));
                }
            }
            drop(entries);
            #[cfg(feature = "qperf-metrics")]
            metrics::GETLK.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
            if stale {
                #[cfg(feature = "qperf-metrics")]
                let requested = ax_runtime::hal::time::monotonic_time();
                let mut entries = state.write();
                #[cfg(feature = "qperf-metrics")]
                let acquired = ax_runtime::hal::time::monotonic_time();
                entries.retain(|entry| !entry.owner.is_dead());
                let empty = entries.is_empty();
                drop(entries);
                #[cfg(feature = "qperf-metrics")]
                metrics::GETLK_CLEANUP.record(
                    requested,
                    acquired,
                    ax_runtime::hal::time::monotonic_time(),
                );
                if empty {
                    reap_fcntl_state(key, &state);
                }
            }
            report
        })
    };

    if let Some((kind, owner, l_start, l_len)) = report {
        fl.l_type = (if kind == LockKind::Read {
            F_RDLCK
        } else {
            F_WRLCK
        }) as i16;
        fl.l_whence = SEEK_SET as i16;
        fl.l_start = l_start;
        fl.l_len = l_len;
        fl.l_pid = owner;
    } else {
        fl.l_type = F_UNLCK as i16;
    }
    write_flock64_outputs(current, user_fl, &fl)?;
    Ok(0)
}

fn write_flock64_outputs(
    current: &crate::task::UserTaskRef,
    user_fl: UserPtr<flock64>,
    fl: &flock64,
) -> crate::StarryResult<()> {
    let base = user_fl.address().as_usize();
    UserPtr::<i16>::from(base + core::mem::offset_of!(flock64, l_type))
        .write(current, fl.l_type)?;
    UserPtr::<i16>::from(base + core::mem::offset_of!(flock64, l_whence))
        .write(current, fl.l_whence)?;
    UserPtr::<i64>::from(base + core::mem::offset_of!(flock64, l_start))
        .write(current, fl.l_start)?;
    UserPtr::<i64>::from(base + core::mem::offset_of!(flock64, l_len)).write(current, fl.l_len)?;
    UserPtr::<i32>::from(base + core::mem::offset_of!(flock64, l_pid)).write(current, fl.l_pid)
}

/// Top-level dispatch from `sys_fcntl`. Returns `Some(result)` if `cmd`
/// is one of the lock commands; otherwise `None` so the caller can fall
/// through to other fcntl handling.
pub fn dispatch_fcntl(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    cmd: c_int,
    arg: usize,
) -> Option<crate::StarryResult<isize>> {
    let cmd = cmd as u32;
    Some(match cmd {
        #[cfg(target_pointer_width = "32")]
        F_GETLK64 => fcntl_getlk(current, fd, arg, false),
        #[cfg(target_pointer_width = "32")]
        F_SETLK64 => fcntl_setlk(current, fd, arg, false, false),
        #[cfg(target_pointer_width = "32")]
        F_SETLKW64 => fcntl_setlk(current, fd, arg, false, true),
        F_SETLK => fcntl_setlk(current, fd, arg, false, false),
        F_SETLKW => fcntl_setlk(current, fd, arg, false, true),
        F_OFD_SETLK => fcntl_setlk(current, fd, arg, true, false),
        F_OFD_SETLKW => fcntl_setlk(current, fd, arg, true, true),
        F_GETLK => fcntl_getlk(current, fd, arg, false),
        F_OFD_GETLK => fcntl_getlk(current, fd, arg, true),
        _ => return None,
    })
}

/// Release every POSIX (`fcntl`) lock owned by `pid`. Called from the
/// process-exit hook (`task::ops`) so that a process that crashes or
/// exits without explicit `F_UNLCK` does not leave its records pinned in
/// `FCNTL_LOCKS`. OFD entries are untouched: their owner is the open
/// file description, which is already cleaned up by `close_all_fds`
/// dropping the underlying `Arc<dyn FileLike>`.
pub fn release_pid_locks(owner: PidIdentityId) {
    let mut affected: Vec<InodeKey> = Vec::new();
    {
        let _graph = POSIX_LOCK_GRAPH.read();
        let states: Vec<_> = {
            let index = FCNTL_LOCKS.read();
            index
                .states
                .keys()
                .filter_map(|key| index.pin(*key, &FCNTL_LOCKS).map(|pin| (*key, pin)))
                .collect()
        };
        for (inode, state) in states {
            let mut entries = state.write();
            let before = entries.len();
            entries.retain(|e| match &e.owner {
                FOwner::Posix { owner: candidate } => candidate.identity_id() != owner,
                FOwner::Ofd { .. } => true,
            });
            if entries.len() != before {
                affected.push(inode);
            }
            let empty = entries.is_empty();
            drop(entries);
            if empty {
                reap_fcntl_state(inode, &state);
            }
        }
    }
    // Wake outside the graph and inode critical sections to keep lock order.
    for key in affected {
        wake_lock_waiters(key);
    }
}

/// POSIX "close-eats-locks": closing **any** fd referring to an inode
/// drops every POSIX record lock the calling pid still holds on that
/// inode, even if the lock was acquired through a different fd. Linux
/// implements this in `fs/locks.c` via `locks_remove_posix()` driven by
/// `filp_close()`; we wire the equivalent here from `close_file_like`,
/// `sys_close_range` and the `execve` CLOEXEC sweep.
///
/// OFD entries are owned by the open file description, not the pid, so
/// they are deliberately left in place — they age out via
/// `Weak::strong_count` once the underlying `Arc<dyn FileLike>` is gone.
pub fn release_inode_posix_locks(owner: PidIdentityId, key: InodeKey) {
    let woke_someone = {
        let _graph = POSIX_LOCK_GRAPH.read();
        let Some(state) = existing_fcntl_state(key) else {
            return;
        };
        let mut entries = state.write();
        let before = entries.len();
        entries.retain(|e| match &e.owner {
            FOwner::Posix { owner: candidate } => candidate.identity_id() != owner,
            FOwner::Ofd { .. } => true,
        });
        let changed = entries.len() != before;
        let empty = entries.is_empty();
        drop(entries);
        if empty {
            reap_fcntl_state(key, &state);
        }
        changed
    };
    if woke_someone {
        wake_lock_waiters(key);
    }
}

// ─── flock(2) ──────────────────────────────────────────────────────────

/// Outcome of one [`try_flock_once`] attempt.
enum FlockAttempt {
    Done,
    Conflict,
}

/// Try to install / clear a flock entry. Returns the outcome plus a
/// `mutated` flag set whenever the table was actually shrunk or
/// downgraded — including the conflict path, because Linux's non-atomic
/// conversion drops the caller's prior entry before checking peers, which
/// on its own may unblock a peer parked waiting for that entry to go away.
///
/// Before checking conflicts, stale entries owned by the current pid whose
/// OFD is dead (weak.strong_count() <= 1) are pruned.  This matches Linux
/// `fs/locks.c` `locks_flock_remove_dead()` — the entry cannot be considered
/// held if the only remaining `Arc` reference to the file is the one backing
/// the `Weak` inside the entry itself.
fn try_flock_once(
    current: &crate::task::UserTaskRef,
    key: InodeKey,
    addr: OfdAddr,
    file: &Arc<dyn FileLike>,
    kind: Option<LockKind>,
) -> (FlockAttempt, bool) {
    let state = if kind.is_some() {
        flock_state(key)
    } else if let Some(state) = existing_flock_state(key) {
        state
    } else {
        return (FlockAttempt::Done, false);
    };
    #[cfg(feature = "qperf-metrics")]
    let requested = ax_runtime::hal::time::monotonic_time();
    let mut entries = state.write();
    #[cfg(feature = "qperf-metrics")]
    let acquired = ax_runtime::hal::time::monotonic_time();
    let before = entries.len();
    entries.retain(|e| e.weak.strong_count() != 0);

    // Prune stale same-pid entries whose OFD is dead.  A dead OFD
    // (weak.strong_count() <= 1) means no live fd references the file;
    // the only Arc is the one backing the Weak inside this FlockEntry.
    // Cross-pid entries are NOT pruned — only the owning pid can declare
    // its own entry stale, to avoid a racy process freeing another
    // process's still-valid lock.
    let owner = current_process_identity_id(current);
    entries.retain(|entry| !(entry.owner == owner && entry.weak.strong_count() < 1));
    let outcome = match kind {
        None => {
            // LOCK_UN: drop any entry held by this OFD.
            entries.retain(|e| e.addr != addr);
            FlockAttempt::Done
        }
        Some(want) => {
            // Linux flock(2) conversion is non-atomic: drop our own
            // existing entry first, THEN check conflicts. A failed
            // conversion therefore leaves the file unlocked, not rolled
            // back to the prior lock — matching `flock_lock_inode()` in
            // fs/locks.c and `man 2 flock` (NOTES, "Converting a lock").
            entries.retain(|e| e.addr != addr);
            let blocked = entries.iter().any(|e| kinds_conflict(e.kind, want));
            if blocked {
                FlockAttempt::Conflict
            } else {
                entries.push(FlockEntry {
                    addr,
                    weak: Arc::downgrade(file),
                    kind: want,
                    owner: current_process_identity_id(current),
                });
                FlockAttempt::Done
            }
        }
    };
    let mutated = entries.len() != before;
    let empty = entries.is_empty();
    drop(entries);
    #[cfg(feature = "qperf-metrics")]
    metrics::FLOCK.record(requested, acquired, ax_runtime::hal::time::monotonic_time());
    if empty {
        reap_flock_state(key, &state);
    }
    (outcome, mutated)
}

/// Performs close-time flock cleanup, consulting descriptor tables only if
/// this open file description currently owns a flock record.
///
/// The caller supplies the descriptor-liveness query. No lock-index or
/// per-inode state lock is held while it runs; its fd-table reads would
/// otherwise invert the close/lock acquisition order.
pub fn release_flock_lock_on_close(
    key: InodeKey,
    file: &Arc<dyn FileLike>,
    is_still_open: impl FnOnce() -> bool,
) {
    let addr = ofd_addr(file);
    let Some(state) = existing_flock_state(key) else {
        return;
    };
    // The pin keeps this inode's state alive across the external lookup,
    // but its read guard must be gone before acquiring any descriptor table.
    let owns_flock = state.read().iter().any(|entry| entry.addr == addr);
    if !owns_flock || is_still_open() {
        return;
    }
    let mutated = {
        let mut entries = state.write();
        let before = entries.len();
        entries.retain(|e| e.addr != addr);
        let changed = entries.len() != before;
        let empty = entries.is_empty();
        drop(entries);
        if empty {
            reap_flock_state(key, &state);
        }
        changed
    };
    if mutated {
        wake_flock_waiters(key);
    }
}

/// Release every `flock(2)` entry owned by `pid`. Called from the
/// process-exit hook, analogous to [`release_pid_locks`] for POSIX locks.
/// A process that exits without explicit `LOCK_UN` must not leave its flock
/// entries pinned in [`FLOCK_LOCKS`], because those entries would block
/// future lock attempts by other processes (or by the same pid reused).
pub fn release_pid_flock_locks(owner: PidIdentityId) {
    let mut affected: Vec<InodeKey> = Vec::new();
    {
        let states: Vec<_> = {
            let index = FLOCK_LOCKS.read();
            index
                .states
                .keys()
                .filter_map(|key| index.pin(*key, &FLOCK_LOCKS).map(|pin| (*key, pin)))
                .collect()
        };
        for (inode, state) in states {
            let mut entries = state.write();
            let before = entries.len();
            entries.retain(|entry| entry.owner != owner);
            if entries.len() != before {
                affected.push(inode);
            }
            let empty = entries.is_empty();
            drop(entries);
            if empty {
                reap_flock_state(inode, &state);
            }
        }
    }
    for key in affected {
        wake_flock_waiters(key);
    }
}

/// Implementation of `sys_flock`. Supports `LOCK_SH`, `LOCK_EX`, `LOCK_UN`,
/// optionally OR'd with `LOCK_NB`. Without `LOCK_NB`, the caller is parked
/// on the per-inode flock wait queue until the conflict clears or a signal
/// arrives (returning `EINTR`). With `LOCK_NB`, conflicts return
/// `EWOULDBLOCK` immediately.
pub fn flock_op(
    current: &crate::task::UserTaskRef,
    fd: c_int,
    operation: c_int,
) -> crate::StarryResult<isize> {
    let op = operation as u32;
    let nonblock = op & LOCK_NB != 0;
    let kind = match op & !LOCK_NB {
        LOCK_SH => Some(LockKind::Read),
        LOCK_EX => Some(LockKind::Write),
        LOCK_UN => None,
        _ => return Err(StarryError::InvalidInput),
    };

    let (key, file) = lockable(fd)?;
    let addr = ofd_addr(&file);

    loop {
        let (outcome, mutated) = try_flock_once(current, key, addr, &file, kind);
        if mutated {
            wake_flock_waiters(key);
        }
        match outcome {
            FlockAttempt::Done => return Ok(0),
            FlockAttempt::Conflict => {
                if nonblock {
                    return Err(StarryError::WouldBlock);
                }
                // Park on the inode's flock wait queue. Condition re-checks
                // conflict from inside the wq mutex (which itself takes
                // FLOCK_LOCKS), so any wake landing between our outer
                // attempt and the sleep is not lost.
                let want = kind.unwrap();
                let wq = FLOCK_WAITERS.lease(key);
                wq.queue.wait_if(current, !0u32, None, || {
                    let Some(state) = existing_flock_state(key) else {
                        return false;
                    };
                    let entries = state.read();
                    entries.iter().any(|e| {
                        e.weak.strong_count() != 0 && e.addr != addr && kinds_conflict(e.kind, want)
                    })
                })?;
                // Loop and retry.
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use alloc::sync::Arc;

    use loom::{
        sync::{
            Arc as LoomArc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    use super::{DEFERRED_REAP_BIT, LockIndex, LockState, PIN_UNIT, RawSpinRwLock};

    #[test]
    fn queue_leases_release_the_registry_even_with_an_in_flight_waker() {
        let registry = super::LockWaitQueues::new();
        let key = crate::file::InodeKey::Socket(1);
        let first = registry.lease(key);
        let second = registry.lease(key);
        assert!(Arc::ptr_eq(&first.queue, &second.queue));
        let waker = first.queue.clone();
        drop(first);
        assert_eq!(registry.entries.read().len(), 1);
        drop(second);
        assert!(registry.entries.read().is_empty());
        let next = registry.lease(key);
        assert!(!Arc::ptr_eq(&waker, &next.queue));
        drop(next);
        assert!(registry.entries.read().is_empty());
    }

    #[test]
    fn deferred_reap_and_last_pin_cannot_both_miss() {
        loom::model(|| {
            let pin_state = LoomArc::new(AtomicUsize::new(PIN_UNIT));
            let scanner = {
                let pin_state = pin_state.clone();
                thread::spawn(move || {
                    let previous = pin_state.fetch_or(DEFERRED_REAP_BIT, Ordering::AcqRel);
                    previous & !DEFERRED_REAP_BIT == 0
                })
            };
            let last_pin = thread::spawn(move || {
                let previous = pin_state.fetch_sub(PIN_UNIT, Ordering::AcqRel);
                previous == (PIN_UNIT | DEFERRED_REAP_BIT)
            });

            let scanner_reaped = scanner.join().unwrap();
            let last_pin_reaped = last_pin.join().unwrap();
            assert!(
                scanner_reaped || last_pin_reaped,
                "empty state was not reaped after its last pin was released"
            );
        });
    }

    #[test]
    fn deferred_empty_state_reclaims_after_last_pin_without_new_inode() {
        for (idle_limit, records) in [(1, 32), (0, 0)] {
            let index = RawSpinRwLock::new(LockIndex::<u64, u8>::new(idle_limit, 8));
            let state = Arc::new(LockState::new());
            state.entries.write().extend(0..records);
            index.write().states.insert(7, state);

            let first = index.read().pin(7, &index).unwrap();
            let last = index.read().pin(7, &index).unwrap();
            first.write().clear();
            index.write().reap_empty(7, &first);
            assert!(index.read().states.contains_key(&7));

            drop(first);
            assert!(index.read().states.contains_key(&7));
            drop(last);
            assert!(!index.read().states.contains_key(&7));
        }

        let index = RawSpinRwLock::new(LockIndex::<u64, u8>::new(1, 8));
        index.write().states.insert(7, Arc::new(LockState::new()));
        let cached = index.read().pin(7, &index).unwrap();
        index.write().reap_empty(7, &cached);

        index.write().states.insert(8, Arc::new(LockState::new()));
        let next = index.read().pin(8, &index).unwrap();
        index.write().reap_empty(8, &next);
        assert!(index.read().states.contains_key(&7));

        drop(cached);
        assert!(!index.read().states.contains_key(&7));
        drop(next);
    }

    #[test]
    fn reactivated_deferred_state_keeps_its_records() {
        let index = RawSpinRwLock::new(LockIndex::<u64, u8>::new(1, 8));
        let state = Arc::new(LockState::new());
        state.entries.write().extend(0..32);
        index.write().states.insert(7, state);

        let first = index.read().pin(7, &index).unwrap();
        let last = index.read().pin(7, &index).unwrap();
        first.write().clear();
        index.write().reap_empty(7, &first);
        last.write().push(42);
        drop(first);
        drop(last);

        let active = index.read().pin(7, &index).unwrap();
        assert_eq!(active.read().as_slice(), &[42]);
    }
}
