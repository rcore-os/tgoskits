use core::{
    cell::UnsafeCell,
    fmt,
    panic::Location,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
};

#[cfg(all(
    feature = "lockdep",
    not(any(test, doctest, all(feature = "host-test", not(target_os = "none"))))
))]
use crate::runtime::task_runtime;
use crate::sync::context::IrqSaveGuard;

const MAX_LOCK_CLASSES: usize = 1024;
const MAX_HELD_LOCKS: usize = 32;
const MAX_HELD_LOCK_SNAPSHOT: usize = MAX_HELD_LOCKS;
// Two possible holders for each class. A recursive read request can
// wait on a writer only; all other requests can also wait on a reader.
const HOLDER_NODES: usize = 2 * MAX_LOCK_CLASSES;
const WORDS_PER_ROW: usize = HOLDER_NODES.div_ceil(64);
const LOCK_SUBCLASS_BITS: usize = 3;
const LOCK_SUBCLASS_MASK: usize = (1 << LOCK_SUBCLASS_BITS) - 1;

pub type LockSubclass = u32;
pub const DEFAULT_LOCK_SUBCLASS: LockSubclass = 0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeldLockKind {
    Spin,
    SpinRwLock,
    SpinRead,
    RwsemRead,
    RwsemWrite,
    Mutex,
    Other,
}

impl HeldLockKind {
    fn shared(self) -> bool {
        matches!(self, Self::SpinRead | Self::RwsemRead)
    }

    fn holder(self, class: u32) -> u32 {
        class * 2 + u32::from(self.shared())
    }

    // Linux lockdep's strong-path rule: an S -> R join cannot block.
    // A semaphore reader may wait behind a queued writer, unlike a raw
    // spin reader. Exclusive-only classes have no reader node to visit.
    fn blockers(self, class: u32) -> core::ops::RangeInclusive<u32> {
        let writer = class * 2;
        let both = matches!(self, Self::SpinRwLock | Self::RwsemRead | Self::RwsemWrite);
        writer..=writer + u32::from(both)
    }
}

impl fmt::Display for HeldLockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spin => f.write_str("spin"),
            Self::SpinRwLock => f.write_str("spin-rwlock"),
            Self::SpinRead => f.write_str("spin-rwlock-read"),
            Self::RwsemRead => f.write_str("rwsem-read"),
            Self::RwsemWrite => f.write_str("rwsem-write"),
            Self::Mutex => f.write_str("mutex"),
            Self::Other => f.write_str("other"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct HeldLock {
    pub class_id: u32,
    pub kind: HeldLockKind,
    pub sleep_forbidden: bool,
    pub addr: usize,
    pub caller: &'static Location<'static>,
}

impl HeldLock {
    #[track_caller]
    const fn placeholder() -> Self {
        Self {
            class_id: 0,
            kind: HeldLockKind::Other,
            sleep_forbidden: false,
            addr: 0,
            caller: Location::caller(),
        }
    }
}

impl fmt::Debug for HeldLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldLock")
            .field("class_id", &self.class_id)
            .field("kind", &self.kind)
            .field("sleep_forbidden", &self.sleep_forbidden)
            .field("addr", &format_args!("{:#x}", self.addr))
            .field("caller", &self.caller)
            .finish()
    }
}

impl fmt::Display for HeldLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kind={} sleep_forbidden={} class={} addr={:#x} acquired_at={}",
            self.kind, self.sleep_forbidden, self.class_id, self.addr, self.caller
        )
    }
}

#[derive(Clone, Copy)]
pub struct HeldLockStack {
    depth: usize,
    entries: [HeldLock; MAX_HELD_LOCKS],
}

impl HeldLockStack {
    pub const fn new() -> Self {
        Self {
            depth: 0,
            entries: [HeldLock::placeholder(); MAX_HELD_LOCKS],
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = HeldLock> + '_ {
        self.entries[..self.depth].iter().copied()
    }

    pub fn push(&mut self, held: HeldLock) {
        if self
            .iter()
            .any(|entry| entry.addr == held.addr && !(entry.kind.shared() && held.kind.shared()))
        {
            lockdep_fatal(format_args!(
                "lockdep: duplicate held lock push while acquiring {:?}; stack {:?}",
                held, self
            ));
        }
        if self.depth >= MAX_HELD_LOCKS {
            lockdep_fatal(format_args!(
                "lockdep: held lock stack overflow while acquiring {:?}",
                held
            ));
        }
        self.entries[self.depth] = held;
        self.depth += 1;
    }

    pub fn pop_checked(&mut self, addr: usize) {
        if self.depth == 0 {
            lockdep_fatal(format_args!(
                "lockdep: releasing lock {addr:#x} with empty held lock stack"
            ));
        }
        let top = self.entries[self.depth - 1];
        if top.addr != addr {
            lockdep_fatal(format_args!(
                "lockdep: unlock order violation, releasing addr={:#x} while top of stack is {:?}",
                addr, top
            ));
        }
        self.depth -= 1;
    }
}

impl Default for HeldLockStack {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HeldLockStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        for held in self.iter() {
            list.entry(&held);
        }
        list.finish()
    }
}

#[derive(Clone, Copy)]
pub struct HeldLockSnapshot {
    depth: usize,
    entries: [HeldLock; MAX_HELD_LOCK_SNAPSHOT],
}

impl HeldLockSnapshot {
    pub const fn new() -> Self {
        Self {
            depth: 0,
            entries: [HeldLock::placeholder(); MAX_HELD_LOCK_SNAPSHOT],
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = HeldLock> + '_ {
        self.entries[..self.depth].iter().copied()
    }

    // A snapshot is a temporary set-like view used for acquire checks, so
    // duplicate lock addresses are filtered out when extending/pushing into it.
    pub fn contains_addr(&self, addr: usize) -> bool {
        self.iter().any(|held| held.addr == addr)
    }

    pub fn extend(&mut self, stack: &HeldLockStack) {
        for held in stack.iter() {
            self.push(held);
        }
    }

    pub fn push(&mut self, held: HeldLock) {
        if self.contains_addr(held.addr) {
            return;
        }

        if self.depth >= MAX_HELD_LOCK_SNAPSHOT {
            lockdep_fatal(format_args!(
                "lockdep: combined held lock snapshot overflow while acquiring {:?}",
                held
            ));
        }
        self.entries[self.depth] = held;
        self.depth += 1;
    }
}

impl Default for HeldLockSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HeldLockSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        for held in self.iter() {
            list.entry(&held);
        }
        list.finish()
    }
}

impl fmt::Display for HeldLockSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.depth == 0 {
            return f.write_str("[]");
        }

        f.write_str("[")?;
        for (index, held) in self.iter().enumerate() {
            if index != 0 {
                f.write_str("; ")?;
            }
            let relation = if index + 1 == self.depth {
                "top"
            } else {
                "held"
            };
            write!(f, "#{index} {relation}: {held}")?;
        }
        f.write_str("]")
    }
}

#[derive(Clone, Copy)]
struct HeldLockSubclassSnapshot {
    values: [LockSubclass; MAX_HELD_LOCK_SNAPSHOT],
}

impl HeldLockSubclassSnapshot {
    fn get(&self, index: usize) -> LockSubclass {
        self.values
            .get(index)
            .copied()
            .unwrap_or(DEFAULT_LOCK_SUBCLASS)
    }
}

struct HeldLockDisplay<'a> {
    held: &'a HeldLock,
    subclass: LockSubclass,
}

impl fmt::Display for HeldLockDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kind={} sleep_forbidden={} class={} subclass={} addr={:#x} acquired_at={}",
            self.held.kind,
            self.held.sleep_forbidden,
            self.held.class_id,
            self.subclass,
            self.held.addr,
            self.held.caller
        )
    }
}

struct HeldLockStackDisplay<'a> {
    snapshot: &'a HeldLockSnapshot,
    subclasses: &'a HeldLockSubclassSnapshot,
}

impl fmt::Display for HeldLockStackDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.snapshot.depth == 0 {
            return write!(f, "  (empty)");
        }

        for (index, held) in self.snapshot.iter().enumerate() {
            let relation = if index + 1 == self.snapshot.depth {
                "top"
            } else {
                "held"
            };
            writeln!(
                f,
                "  [{}] {}: {}",
                index,
                relation,
                HeldLockDisplay {
                    held: &held,
                    subclass: self.subclasses.get(index),
                }
            )?;
        }
        Ok(())
    }
}

pub struct LockdepMap {
    class_id: AtomicU32,
    class_key: AtomicPtr<Location<'static>>,
}

#[derive(Clone, Copy)]
pub(crate) struct LockdepMapView<'map> {
    class_id: &'map AtomicU32,
    class_key: &'map AtomicPtr<Location<'static>>,
}

impl<'map> LockdepMapView<'map> {
    pub(crate) const fn new(
        class_id: &'map AtomicU32,
        class_key: &'map AtomicPtr<Location<'static>>,
    ) -> Self {
        Self {
            class_id,
            class_key,
        }
    }
}

impl LockdepMap {
    #[track_caller]
    pub const fn new() -> Self {
        Self::new_with_class_key(Location::caller() as *const Location<'static>)
    }

    const fn new_with_class_key(class_key: *const Location<'static>) -> Self {
        Self {
            class_id: AtomicU32::new(0),
            class_key: AtomicPtr::new(class_key as *mut Location<'static>),
        }
    }

    pub(crate) fn view(&self) -> LockdepMapView<'_> {
        LockdepMapView::new(&self.class_id, &self.class_key)
    }
}

impl Default for LockdepMap {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PreparedAcquire<'map> {
    map: LockdepMapView<'map>,
    subclass: LockSubclass,
    caller: &'static Location<'static>,
    addr: usize,
    kind: HeldLockKind,
    sleep_forbidden: bool,
    blocking: Option<BlockingAcquire>,
}

#[derive(Clone, Copy)]
struct BlockingAcquire {
    class_id: u32,
    held_before: HeldLockSnapshot,
}

#[derive(Clone, Copy)]
struct LockdepState {
    class_id: u32,
    caller: &'static Location<'static>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockdepCheckError {
    Recursive,
    OrderInversion,
}

struct ClassRegistry {
    keys: [usize; MAX_LOCK_CLASSES],
}

impl ClassRegistry {
    const fn new() -> Self {
        Self {
            keys: [0; MAX_LOCK_CLASSES],
        }
    }

    fn find_or_register(&mut self, key: usize) -> u32 {
        let max_id = NEXT_CLASS_ID
            .load(Ordering::Acquire)
            .min(MAX_LOCK_CLASSES as u32);

        for class_id in 1..max_id {
            if self.keys[class_id as usize] == key {
                return class_id;
            }
        }

        let new_id = NEXT_CLASS_ID.fetch_add(1, Ordering::AcqRel);
        if (new_id as usize) >= MAX_LOCK_CLASSES {
            lockdep_fatal(format_args!(
                "lockdep: exceeded maximum tracked lock classes ({MAX_LOCK_CLASSES})"
            ));
        }

        self.keys[new_id as usize] = key;
        new_id
    }

    fn subclass(&self, class_id: u32) -> LockSubclass {
        self.keys
            .get(class_id as usize)
            .copied()
            .filter(|key| *key != 0)
            .map(class_key_subclass)
            .unwrap_or(DEFAULT_LOCK_SUBCLASS)
    }
}

struct LockGraph {
    reachability: [[u64; WORDS_PER_ROW]; HOLDER_NODES],
}

impl LockGraph {
    const fn new() -> Self {
        Self {
            reachability: [[0; WORDS_PER_ROW]; HOLDER_NODES],
        }
    }

    fn reaches(&self, from: u32, to: u32) -> bool {
        let Some(row) = self.reachability.get(from as usize) else {
            return false;
        };
        let word = (to as usize) / 64;
        let bit = (to as usize) % 64;
        row.get(word)
            .is_some_and(|entry| (*entry & (1u64 << bit)) != 0)
    }

    fn add_order(&mut self, before: u32, after: u32, max_id: u32) {
        if self.reaches(before, after) {
            return;
        }
        let mut closure = self.reachability[after as usize];
        let word = (after as usize) / 64;
        let bit = (after as usize) % 64;
        closure[word] |= 1u64 << bit;

        for row in 2..max_id * 2 {
            if row == before || self.reaches(row, before) {
                for (slot, extra) in self.reachability[row as usize].iter_mut().zip(closure) {
                    *slot |= extra;
                }
            }
        }
    }

    fn check_can_acquire(
        &self,
        held_locks: &HeldLockSnapshot,
        addr: usize,
        class_id: u32,
        kind: HeldLockKind,
    ) -> Result<(), LockdepCheckError> {
        if held_locks
            .iter()
            .any(|held| held.addr == addr && !(kind == HeldLockKind::SpinRead && held.kind == kind))
        {
            return Err(LockdepCheckError::Recursive);
        }

        for held in held_locks.iter() {
            if self.inverts(kind, class_id, held) {
                return Err(LockdepCheckError::OrderInversion);
            }
        }
        Ok(())
    }

    fn inverts(&self, kind: HeldLockKind, class_id: u32, held: HeldLock) -> bool {
        kind.blockers(class_id)
            .any(|node| self.reaches(node, held.kind.holder(held.class_id)))
    }

    fn record_edges(&mut self, held_before: &HeldLockSnapshot, class_id: u32, kind: HeldLockKind) {
        let max_id = NEXT_CLASS_ID
            .load(Ordering::Acquire)
            .min(MAX_LOCK_CLASSES as u32);

        for held in held_before.iter() {
            for blocker in kind.blockers(class_id) {
                self.add_order(held.kind.holder(held.class_id), blocker, max_id);
            }
        }
    }
}

struct GraphState {
    lock: AtomicBool,
    graph: UnsafeCell<LockGraph>,
    classes: UnsafeCell<ClassRegistry>,
}

unsafe impl Sync for GraphState {}

struct GraphGuard {
    _irq_guard: IrqSaveGuard,
}

impl GraphGuard {
    fn acquire() -> Self {
        let irq_guard = IrqSaveGuard::new();
        while GRAPH_STATE
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while GRAPH_STATE.lock.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        Self {
            _irq_guard: irq_guard,
        }
    }
}

impl Drop for GraphGuard {
    fn drop(&mut self) {
        GRAPH_STATE.lock.store(false, Ordering::Release);
    }
}

static NEXT_CLASS_ID: AtomicU32 = AtomicU32::new(1);

static GRAPH_STATE: GraphState = GraphState {
    lock: AtomicBool::new(false),
    graph: UnsafeCell::new(LockGraph::new()),
    classes: UnsafeCell::new(ClassRegistry::new()),
};

fn with_graph<R>(f: impl FnOnce(&mut LockGraph) -> R) -> R {
    let _guard = GraphGuard::acquire();

    // SAFETY: Protected by the global graph spinlock above.
    let graph = unsafe { &mut *GRAPH_STATE.graph.get() };
    f(graph)
}

fn ensure_class(
    map: LockdepMapView<'_>,
    class_key: *const Location<'static>,
    subclass: LockSubclass,
) -> LockdepState {
    let existing_class = map.class_id.load(Ordering::Acquire);
    if subclass == DEFAULT_LOCK_SUBCLASS && existing_class != 0 {
        return LockdepState {
            class_id: existing_class,
            caller: class_key_to_location(class_key),
        };
    }

    let _guard = GraphGuard::acquire();

    let key = match map.class_key.load(Ordering::Acquire) {
        ptr if ptr.is_null() => {
            map.class_key
                .store(class_key as *mut Location<'static>, Ordering::Release);
            class_key
        }
        ptr => ptr as *const Location<'static>,
    };

    let default_class_id = match map.class_id.load(Ordering::Acquire) {
        0 => {
            // SAFETY: protected by the global graph spinlock above.
            let classes = unsafe { &mut *GRAPH_STATE.classes.get() };
            let id = classes.find_or_register(pack_class_key(key, DEFAULT_LOCK_SUBCLASS));
            map.class_id.store(id, Ordering::Release);
            id
        }
        id => id,
    };

    let class_id = if subclass == DEFAULT_LOCK_SUBCLASS {
        default_class_id
    } else {
        // SAFETY: protected by the global graph spinlock above.
        let classes = unsafe { &mut *GRAPH_STATE.classes.get() };
        classes.find_or_register(pack_class_key(key, subclass))
    };

    LockdepState {
        class_id,
        caller: class_key_to_location(class_key),
    }
}

fn pack_class_key(class_key: *const Location<'static>, subclass: LockSubclass) -> usize {
    let key = class_key as usize;
    let subclass = subclass as usize;
    if subclass > LOCK_SUBCLASS_MASK {
        lockdep_fatal(format_args!(
            "lockdep: subclass {subclass} exceeds maximum {}",
            LOCK_SUBCLASS_MASK
        ));
    }
    if key & LOCK_SUBCLASS_MASK != 0 {
        lockdep_fatal(format_args!(
            "lockdep: class key {key:#x} is not aligned enough to encode subclasses"
        ));
    }
    key | subclass
}

fn class_key_subclass(key: usize) -> LockSubclass {
    (key & LOCK_SUBCLASS_MASK) as LockSubclass
}

fn class_subclass(class_id: u32) -> LockSubclass {
    let _guard = GraphGuard::acquire();
    // SAFETY: protected by the global graph spinlock above.
    let classes = unsafe { &*GRAPH_STATE.classes.get() };
    classes.subclass(class_id)
}

fn held_lock_subclass_snapshot(snapshot: &HeldLockSnapshot) -> HeldLockSubclassSnapshot {
    let _guard = GraphGuard::acquire();
    // SAFETY: protected by the global graph spinlock above.
    let classes = unsafe { &*GRAPH_STATE.classes.get() };
    let mut values = [DEFAULT_LOCK_SUBCLASS; MAX_HELD_LOCK_SNAPSHOT];
    for (index, held) in snapshot.iter().enumerate() {
        values[index] = classes.subclass(held.class_id);
    }
    HeldLockSubclassSnapshot { values }
}

fn class_key_to_location(class_key: *const Location<'static>) -> &'static Location<'static> {
    // SAFETY: class keys are constructed from `Location::caller()` references.
    unsafe { &*class_key }
}

fn collect_current_task_held_locks(snapshot: &mut HeldLockSnapshot) {
    crate::sync::lockdep::current::collect_current_task_held_locks(snapshot);
}

fn push_current_task_held_lock(held: HeldLock) {
    crate::sync::lockdep::current::push_current_task_held_lock(held);
}

fn pop_current_task_held_lock(lock_addr: usize) {
    crate::sync::lockdep::current::pop_current_task_held_lock(lock_addr);
}

#[cfg(all(
    feature = "lockdep",
    not(any(test, doctest, all(feature = "host-test", not(target_os = "none"))))
))]
fn lockdep_fatal(message: fmt::Arguments<'_>) -> ! {
    let _oops_guard = axpanic::enter_oops();

    struct ConsoleWriter;

    impl fmt::Write for ConsoleWriter {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            emergency_write_str(s);
            Ok(())
        }
    }

    let mut writer = ConsoleWriter;
    let _ = fmt::Write::write_fmt(&mut writer, message);
    let _ = fmt::Write::write_str(&mut writer, "\n");
    emergency_write_str("lockdep fatal violation\n");
    task_runtime::fatal_invariant(0x4c44_0001, 0)
}

#[cfg(all(
    feature = "lockdep",
    not(any(test, doctest, all(feature = "host-test", not(target_os = "none")))),
    target_arch = "riscv64"
))]
fn emergency_write_str(s: &str) {
    for &byte in s.as_bytes() {
        #[allow(deprecated)]
        {
            sbi_rt::legacy::console_putchar(byte as usize);
        }
    }
}

#[cfg(all(
    feature = "lockdep",
    not(any(test, doctest, all(feature = "host-test", not(target_os = "none")))),
    not(target_arch = "riscv64")
))]
fn emergency_write_str(s: &str) {
    task_runtime::emergency_console_write(s);
}

#[cfg(any(
    not(feature = "lockdep"),
    test,
    doctest,
    all(feature = "host-test", not(target_os = "none"))
))]
fn lockdep_fatal(message: fmt::Arguments<'_>) -> ! {
    panic!("{message}")
}

pub fn current_task_held_lock_snapshot() -> HeldLockSnapshot {
    let mut snapshot = HeldLockSnapshot::new();
    collect_current_task_held_locks(&mut snapshot);
    snapshot
}

pub(crate) fn prepare_acquire<'map>(
    map: LockdepMapView<'map>,
    lock_kind: HeldLockKind,
    addr: usize,
    caller: &'static Location<'static>,
    subclass: LockSubclass,
    is_try: bool,
    sleep_forbidden: bool,
) -> PreparedAcquire<'map> {
    // Only blocking requests can wait. For trylocks, defer even class
    // registration until the physical acquisition succeeds.
    let blocking = (!is_try).then(|| {
        let held_before = current_task_held_lock_snapshot();
        let state = ensure_class(map, caller, subclass);
        if let Err(err) = with_graph(|graph| {
            graph.check_can_acquire(&held_before, addr, state.class_id, lock_kind)
        }) {
            fatal_on_lockdep_error(err, lock_kind, state, addr, &held_before);
        }
        BlockingAcquire {
            class_id: state.class_id,
            held_before,
        }
    });
    PreparedAcquire {
        map,
        subclass,
        caller,
        addr,
        kind: lock_kind,
        sleep_forbidden,
        blocking,
    }
}

fn fatal_on_lockdep_error(
    err: LockdepCheckError,
    lock_kind: HeldLockKind,
    state: LockdepState,
    addr: usize,
    held_before: &HeldLockSnapshot,
) -> ! {
    let requested_class = state.class_id;
    let requested_subclass = class_subclass(requested_class);
    let held_subclasses = held_lock_subclass_snapshot(held_before);
    match err {
        LockdepCheckError::Recursive => {
            let (held_index, held) = conflicting_held_lock(
                held_before,
                |held| held.addr == addr,
                "lockdep: recursive acquire without held lock snapshot",
            );
            lockdep_fatal(format_args!(
                "lockdep: recursive {lock_kind} acquisition detected\nrequested:\n  class={} \
                 subclass={} addr={:#x} acquire_at={}\nalready held:\n  {}\nheld stack:\n{}",
                requested_class,
                requested_subclass,
                addr,
                state.caller,
                HeldLockDisplay {
                    held: &held,
                    subclass: held_subclasses.get(held_index),
                },
                HeldLockStackDisplay {
                    snapshot: held_before,
                    subclasses: &held_subclasses,
                }
            ))
        }
        LockdepCheckError::OrderInversion => {
            let (held_index, held) = conflicting_held_lock(
                held_before,
                |held| with_graph(|graph| graph.inverts(lock_kind, requested_class, held)),
                "lockdep: order inversion without held lock snapshot",
            );
            lockdep_fatal(format_args!(
                "lockdep: lock order inversion detected\nrequested:\n  kind={} class={} \
                 subclass={} addr={:#x} acquire_at={}\nconflicting held lock:\n  {}\nheld \
                 stack:\n{}",
                lock_kind,
                requested_class,
                requested_subclass,
                addr,
                state.caller,
                HeldLockDisplay {
                    held: &held,
                    subclass: held_subclasses.get(held_index),
                },
                HeldLockStackDisplay {
                    snapshot: held_before,
                    subclasses: &held_subclasses,
                }
            ));
        }
    }
}

fn conflicting_held_lock(
    held_before: &HeldLockSnapshot,
    matches: impl Fn(HeldLock) -> bool,
    empty_message: &'static str,
) -> (usize, HeldLock) {
    for (index, held) in held_before.iter().enumerate() {
        if matches(held) {
            return (index, held);
        }
    }

    if let Some((index, held)) = held_before.iter().enumerate().next() {
        return (index, held);
    }

    lockdep_fatal(format_args!("{empty_message}"))
}

pub(crate) fn finish_acquire_task(prepared: &PreparedAcquire<'_>) {
    let class_id = match &prepared.blocking {
        Some(checked) => {
            with_graph(|graph| {
                graph.record_edges(&checked.held_before, checked.class_id, prepared.kind)
            });
            checked.class_id
        }
        None => ensure_class(prepared.map, prepared.caller, prepared.subclass).class_id,
    };
    // Later blocking acquisitions must still see every successful trylock.
    push_current_task_held_lock(HeldLock {
        class_id,
        kind: prepared.kind,
        sleep_forbidden: prepared.sleep_forbidden,
        addr: prepared.addr,
        caller: prepared.caller,
    });
}

pub fn release_task(lock_addr: usize) {
    pop_current_task_held_lock(lock_addr);
}

pub fn force_release_task(lock_addr: usize) {
    release_task(lock_addr);
}
