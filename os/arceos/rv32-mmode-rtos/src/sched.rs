//! Minimal O(1) static-priority preemptive RTOS kernel for RV32 M-mode (no-MMU, zero `AtomicU64`).
//!
//! Features:
//! - 32 static priority levels selected in O(1) via `u32::leading_zeros()` ready bitmap
//! - Static TCB pool and static task stacks (zero heap allocation required)
//! - Priority Inheritance Mutex (`PiMutex`)
//! - Bounded `RtQueue<u32, N>` with genuine timer-IRQ `try_send_from_isr`
//! - 32-bit `EventGroup` with priority-ordered wakeup

use core::cell::UnsafeCell;

use crate::{
    arch::{self, TaskContext},
    platform,
};

pub const MAX_TASKS: usize = 8;
pub const TASK_STACK_BYTES: usize = 4096;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum TaskState {
    Unused,
    Ready,
    Running,
    Sleeping,
    Blocked,
    Exited,
}

#[repr(C, align(16))]
struct AlignedStack([u8; TASK_STACK_BYTES]);

struct TaskControlBlock {
    ctx: TaskContext,
    state: TaskState,
    base_prio: u8,
    effective_prio: u8,
    wake_tick: u32,
    entry: Option<fn(usize)>,
    arg: usize,
    wait_tag: usize,
    wait_bits_mask: u32,
    wait_bits_all: bool,
    wait_bits_clear: bool,
    wait_bits_result: u32,
}

impl TaskControlBlock {
    const fn empty() -> Self {
        Self {
            ctx: TaskContext {
                ra: 0,
                sp: 0,
                s: [0; 12],
            },
            state: TaskState::Unused,
            base_prio: 0,
            effective_prio: 0,
            wake_tick: 0,
            entry: None,
            arg: 0,
            wait_tag: 0,
            wait_bits_mask: 0,
            wait_bits_all: false,
            wait_bits_clear: false,
            wait_bits_result: 0,
        }
    }
}

struct SchedulerState {
    tasks: [TaskControlBlock; MAX_TASKS],
    ready_bitmap: u32,
    current: usize,
    tick_count: u32,
    next_deadline: u64,
    timer_isr_hook: Option<fn(u32)>,
    last_irq_timestamp: u64,
    in_idle_wfi: bool,
}

impl SchedulerState {
    const fn new() -> Self {
        Self {
            tasks: [const { TaskControlBlock::empty() }; MAX_TASKS],
            ready_bitmap: 0,
            current: 0,
            tick_count: 0,
            next_deadline: 0,
            timer_isr_hook: None,
            last_irq_timestamp: 0,
            in_idle_wfi: false,
        }
    }

    fn recompute_ready_bitmap(&mut self) {
        let mut bm = 0u32;
        for t in &self.tasks {
            if t.state == TaskState::Ready || t.state == TaskState::Running {
                bm |= 1u32 << (t.effective_prio.min(31));
            }
        }
        self.ready_bitmap = bm;
    }

    fn pick_next(&self) -> usize {
        if self.ready_bitmap == 0 {
            return 0;
        }
        let highest_prio = (31 - self.ready_bitmap.leading_zeros()) as u8;
        // Round-robin tie-break starting strictly after `self.current`.
        for offset in 1..=MAX_TASKS {
            let idx = (self.current + offset) % MAX_TASKS;
            let t = &self.tasks[idx];
            if (t.state == TaskState::Ready || t.state == TaskState::Running)
                && t.effective_prio == highest_prio
            {
                return idx;
            }
        }
        0
    }
}

struct SyncCell<T>(UnsafeCell<T>);
// SAFETY: Single-core RV32 M-mode kernel protects all accesses via `irq_save_disable()`.
unsafe impl<T> Sync for SyncCell<T> {}

static SCHED: SyncCell<SchedulerState> = SyncCell(UnsafeCell::new(SchedulerState::new()));
static STACKS: SyncCell<[AlignedStack; MAX_TASKS]> =
    SyncCell(UnsafeCell::new([const { AlignedStack([0; TASK_STACK_BYTES]) }; MAX_TASKS]));

#[inline]
unsafe fn sched_mut() -> &'static mut SchedulerState {
    // SAFETY: Called only with M-mode interrupts disabled on single core.
    unsafe { &mut *SCHED.0.get() }
}

/// Initializes the scheduler with task 0 bound to the boot thread at priority 0.
pub fn init(boot_prio: u8) {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    unsafe {
        let s = sched_mut();
        s.tasks[0].state = TaskState::Running;
        s.tasks[0].base_prio = boot_prio.min(31);
        s.tasks[0].effective_prio = boot_prio.min(31);
        s.current = 0;
        s.tick_count = 0;
        s.recompute_ready_bitmap();
        let now = platform::timer_now();
        s.next_deadline = now.wrapping_add(platform::TICKS_PER_INTERVAL);
        platform::timer_set_next(s.next_deadline);
    }
    arch::enable_machine_timer_irq();
    arch::irq_restore(flags);
}

/// Installs an optional hook invoked directly inside the M-mode timer ISR.
pub fn set_timer_isr_hook(hook: Option<fn(u32)>) {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    unsafe {
        sched_mut().timer_isr_hook = hook;
    }
    arch::irq_restore(flags);
}

/// Returns the current 1 kHz system tick count.
pub fn ticks() -> u32 {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    let t = unsafe { sched_mut().tick_count };
    arch::irq_restore(flags);
    t
}

/// Returns the `mcycle` captured at the start of the most recent timer ISR.
pub fn last_irq_mcycle() -> u64 {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    let ts = unsafe { sched_mut().last_irq_timestamp };
    arch::irq_restore(flags);
    ts
}

/// Returns the current task's effective priority.
pub fn current_effective_priority() -> u8 {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    let prio = unsafe {
        let s = sched_mut();
        s.tasks[s.current].effective_prio
    };
    arch::irq_restore(flags);
    prio
}

/// Returns the effective priority of task `tid`.
pub fn task_effective_priority(tid: usize) -> u8 {
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    let prio = unsafe { sched_mut().tasks[tid].effective_prio };
    arch::irq_restore(flags);
    prio
}

/// Spawns a new static-priority task (`prio` in `0..=31`, higher runs first).
pub fn spawn(prio: u8, entry: fn(usize), arg: usize) -> usize {
    let flags = arch::irq_save_disable();
    let tid = unsafe {
        let s = sched_mut();
        let mut slot = None;
        for (i, task) in s.tasks.iter().enumerate().skip(1) {
            if task.state == TaskState::Unused || task.state == TaskState::Exited {
                slot = Some(i);
                break;
            }
        }
        let id = slot.expect("no free RV32 TCB slots");
        let stack_base = (&raw mut (*STACKS.0.get())[id].0) as usize;
        let stack_top = (stack_base + TASK_STACK_BYTES) & !0xF;

        let tcb = &mut s.tasks[id];
        *tcb = TaskControlBlock::empty();
        tcb.ctx.ra = task_trampoline as *const () as usize as u32;
        tcb.ctx.sp = stack_top as u32;
        tcb.state = TaskState::Ready;
        tcb.base_prio = prio.min(31);
        tcb.effective_prio = prio.min(31);
        tcb.entry = Some(entry);
        tcb.arg = arg;
        s.recompute_ready_bitmap();
        id
    };
    schedule_locked();
    arch::irq_restore(flags);
    tid
}

extern "C" fn task_trampoline() -> ! {
    let (entry, arg) = {
        let flags = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled.
        let pair = unsafe {
            let s = sched_mut();
            let t = &s.tasks[s.current];
            (t.entry.expect("task entry missing"), t.arg)
        };
        arch::irq_restore(flags);
        pair
    };
    arch::irq_enable();
    entry(arg);

    // Mark exited and yield forever.
    let _flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    unsafe {
        let s = sched_mut();
        let cur = s.current;
        s.tasks[cur].state = TaskState::Exited;
        s.recompute_ready_bitmap();
    }
    schedule_locked();
    loop {
        arch::wfi();
    }
}

/// Voluntarily yields the CPU to any equal-or-higher priority ready task.
pub fn yield_now() {
    let flags = arch::irq_save_disable();
    schedule_locked();
    arch::irq_restore(flags);
}

/// Blocks the current task for `delay_ticks` system ticks.
pub fn sleep_ticks(delay_ticks: u32) {
    if delay_ticks == 0 {
        yield_now();
        return;
    }
    let flags = arch::irq_save_disable();
    // SAFETY: Interrupts are disabled.
    unsafe {
        let s = sched_mut();
        let cur = s.current;
        s.tasks[cur].wake_tick = s.tick_count.wrapping_add(delay_ticks);
        s.tasks[cur].state = TaskState::Sleeping;
        s.recompute_ready_bitmap();
    }
    schedule_locked();
    arch::irq_restore(flags);
}

/// Waits until task `tid` reaches [`TaskState::Exited`].
pub fn join(tid: usize) {
    loop {
        let done = {
            let flags = arch::irq_save_disable();
            // SAFETY: Interrupts are disabled.
            let state = unsafe { sched_mut().tasks[tid].state };
            arch::irq_restore(flags);
            state == TaskState::Exited || state == TaskState::Unused
        };
        if done {
            return;
        }
        sleep_ticks(1);
    }
}

/// Must be called with M-mode interrupts disabled (`mstatus.MIE == 0`).
fn schedule_locked() {
    loop {
        // SAFETY: Single core with interrupts disabled; drop `&mut` before enabling IRQs.
        let has_ready = unsafe {
            let s = sched_mut();
            if s.ready_bitmap != 0 {
                true
            } else {
                s.in_idle_wfi = true;
                false
            }
        };
        if has_ready {
            break;
        }
        arch::irq_enable();
        arch::wfi();
        let _ = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled again before touching scheduler state.
        unsafe {
            sched_mut().in_idle_wfi = false;
        }
    }

    // SAFETY: Single core with interrupts disabled.
    unsafe {
        let s = sched_mut();
        let cur = s.current;
        let next = s.pick_next();
        if next == cur {
            if s.tasks[cur].state == TaskState::Ready {
                s.tasks[cur].state = TaskState::Running;
            }
            return;
        }
        if s.tasks[cur].state == TaskState::Running {
            s.tasks[cur].state = TaskState::Ready;
        }
        s.tasks[next].state = TaskState::Running;
        s.current = next;
        let old_ctx = &raw mut s.tasks[cur].ctx;
        let new_ctx = &raw const s.tasks[next].ctx;
        arch::__rv32_switch_context(old_ctx, new_ctx);
    }
}

/// M-mode trap handler invoked from `trap_vector` with `mstatus.MIE == 0`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_trap_handler(mcause: u32, mepc: u32) {
    if mcause == arch::MCAUSE_MACHINE_TIMER {
        let irq_cycle = arch::read_mcycle();
        platform::timer_ack();
        let (hook, now_tick, in_idle) = unsafe {
            let s = sched_mut();
            s.last_irq_timestamp = irq_cycle;
            s.tick_count = s.tick_count.wrapping_add(1);
            let now_tick = s.tick_count;
            let now_hw = platform::timer_now();
            let mut next_dl = s.next_deadline.wrapping_add(platform::TICKS_PER_INTERVAL);
            if next_dl <= now_hw {
                next_dl = now_hw.wrapping_add(platform::TICKS_PER_INTERVAL);
            }
            s.next_deadline = next_dl;
            platform::timer_set_next(next_dl);

            // Wake sleeping tasks whose deadline arrived.
            for t in &mut s.tasks {
                if t.state == TaskState::Sleeping
                    && (now_tick.wrapping_sub(t.wake_tick) as i32) >= 0
                {
                    t.state = TaskState::Ready;
                }
            }
            s.recompute_ready_bitmap();
            (s.timer_isr_hook, now_tick, s.in_idle_wfi)
        };
        if let Some(f) = hook {
            f(now_tick);
        }
        // Preempt immediately if a higher-priority task became runnable and we
        // are not already inside the outer `schedule_locked()` idle WFI loop.
        if !in_idle {
            schedule_locked();
        }
        return;
    }

    crate::kprintln!("FATAL RV32 M-mode trap: mcause={:#010x}, mepc={:#010x}", mcause, mepc);
    platform::shutdown(false);
}

/// Priority Inheritance Mutex for RV32 M-mode RTOS.
pub struct PiMutex {
    owner: UnsafeCell<Option<usize>>,
}

// SAFETY: Synchronized via `irq_save_disable()` on single-core RV32.
unsafe impl Sync for PiMutex {}

impl PiMutex {
    pub const fn new() -> Self {
        Self {
            owner: UnsafeCell::new(None),
        }
    }

    fn tag(&self) -> usize {
        (self as *const Self) as usize
    }

    pub fn lock(&self) {
        let tag = self.tag();
        loop {
            let flags = arch::irq_save_disable();
            // SAFETY: Interrupts are disabled.
            let acquired = unsafe {
                let owner_slot = &mut *self.owner.get();
                let s = sched_mut();
                let cur = s.current;
                if owner_slot.is_none() {
                    *owner_slot = Some(cur);
                    true
                } else {
                    // Donate current task's priority to the mutex owner!
                    if let Some(owner_id) = *owner_slot {
                        let cur_prio = s.tasks[cur].effective_prio;
                        if cur_prio > s.tasks[owner_id].effective_prio {
                            s.tasks[owner_id].effective_prio = cur_prio;
                        }
                    }
                    s.tasks[cur].wait_tag = tag;
                    s.tasks[cur].state = TaskState::Blocked;
                    s.recompute_ready_bitmap();
                    false
                }
            };
            if acquired {
                arch::irq_restore(flags);
                return;
            }
            schedule_locked();
            arch::irq_restore(flags);
        }
    }

    pub fn unlock(&self) {
        let tag = self.tag();
        let flags = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled.
        unsafe {
            let owner_slot = &mut *self.owner.get();
            let s = sched_mut();
            let cur = s.current;
            assert_eq!(*owner_slot, Some(cur), "PiMutex unlock by non-owner");
            *owner_slot = None;
            // Restore owner's base priority.
            s.tasks[cur].effective_prio = s.tasks[cur].base_prio;
            // Wake highest-priority blocked waiter.
            let mut best: Option<(usize, u8)> = None;
            for (idx, t) in s.tasks.iter().enumerate() {
                if t.state == TaskState::Blocked
                    && t.wait_tag == tag
                    && best.is_none_or(|(_, p)| t.effective_prio > p)
                {
                    best = Some((idx, t.effective_prio));
                }
            }
            if let Some((idx, _)) = best {
                s.tasks[idx].wait_tag = 0;
                s.tasks[idx].state = TaskState::Ready;
            }
            s.recompute_ready_bitmap();
        }
        schedule_locked();
        arch::irq_restore(flags);
    }
}

/// Fixed-capacity bounded queue with priority-ordered blocking receive and `FromISR` send.
pub struct RtQueue<const N: usize> {
    inner: UnsafeCell<RingQueue<N>>,
}

struct RingQueue<const N: usize> {
    buf: [u32; N],
    head: usize,
    tail: usize,
    len: usize,
}

// SAFETY: Synchronized via `irq_save_disable()` on single-core RV32.
unsafe impl<const N: usize> Sync for RtQueue<N> {}

impl<const N: usize> RtQueue<N> {
    pub const fn new() -> Self {
        Self {
            inner: UnsafeCell::new(RingQueue {
                buf: [0; N],
                head: 0,
                tail: 0,
                len: 0,
            }),
        }
    }

    fn rx_tag(&self) -> usize {
        (self as *const Self) as usize
    }

    /// Hard-IRQ-safe, allocation-free send. Returns `Ok(woke_waiter)` or `Err(())` if full.
    pub fn try_send_from_isr(&self, item: u32) -> Result<bool, ()> {
        let tag = self.rx_tag();
        let flags = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled.
        let result = unsafe {
            let q = &mut *self.inner.get();
            if q.len >= N {
                Err(())
            } else {
                q.buf[q.tail] = item;
                q.tail = (q.tail + 1) % N;
                q.len += 1;

                let s = sched_mut();
                let mut best: Option<(usize, u8)> = None;
                for (idx, t) in s.tasks.iter().enumerate() {
                    if t.state == TaskState::Blocked
                        && t.wait_tag == tag
                        && best.is_none_or(|(_, p)| t.effective_prio > p)
                    {
                        best = Some((idx, t.effective_prio));
                    }
                }
                if let Some((idx, _)) = best {
                    s.tasks[idx].wait_tag = 0;
                    s.tasks[idx].state = TaskState::Ready;
                    s.recompute_ready_bitmap();
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        };
        arch::irq_restore(flags);
        result
    }

    /// Task-context blocking receive; wakes in descending priority order.
    pub fn recv(&self) -> u32 {
        let tag = self.rx_tag();
        loop {
            let flags = arch::irq_save_disable();
            // SAFETY: Interrupts are disabled.
            let got = unsafe {
                let q = &mut *self.inner.get();
                if q.len > 0 {
                    let val = q.buf[q.head];
                    q.head = (q.head + 1) % N;
                    q.len -= 1;
                    Some(val)
                } else {
                    let s = sched_mut();
                    let cur = s.current;
                    s.tasks[cur].wait_tag = tag;
                    s.tasks[cur].state = TaskState::Blocked;
                    s.recompute_ready_bitmap();
                    None
                }
            };
            if let Some(val) = got {
                arch::irq_restore(flags);
                return val;
            }
            schedule_locked();
            arch::irq_restore(flags);
        }
    }
}

/// 32-bit RTOS event group with priority-ordered `clear_on_exit` wakeup.
pub struct EventGroup {
    bits: UnsafeCell<u32>,
}

// SAFETY: Synchronized via `irq_save_disable()` on single-core RV32.
unsafe impl Sync for EventGroup {}

impl EventGroup {
    pub const fn new() -> Self {
        Self {
            bits: UnsafeCell::new(0),
        }
    }

    fn tag(&self) -> usize {
        (self as *const Self) as usize
    }

    #[inline]
    fn matches(bits: u32, mask: u32, all: bool) -> bool {
        if all { (bits & mask) == mask } else { (bits & mask) != 0 }
    }

    pub fn set_bits(&self, set_mask: u32) -> u32 {
        let tag = self.tag();
        let flags = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled.
        let remaining = unsafe {
            let b = &mut *self.bits.get();
            *b |= set_mask;
            let s = sched_mut();
            loop {
                let mut best: Option<(usize, u8)> = None;
                for (idx, t) in s.tasks.iter().enumerate() {
                    if t.state == TaskState::Blocked
                        && t.wait_tag == tag
                        && Self::matches(*b, t.wait_bits_mask, t.wait_bits_all)
                        && best.is_none_or(|(_, p)| t.effective_prio > p)
                    {
                        best = Some((idx, t.effective_prio));
                    }
                }
                let Some((idx, _)) = best else {
                    break;
                };
                let observed = *b;
                if s.tasks[idx].wait_bits_clear {
                    *b &= !s.tasks[idx].wait_bits_mask;
                }
                s.tasks[idx].wait_bits_result = observed;
                s.tasks[idx].wait_tag = 0;
                s.tasks[idx].state = TaskState::Ready;
            }
            s.recompute_ready_bitmap();
            *b
        };
        schedule_locked();
        arch::irq_restore(flags);
        remaining
    }

    pub fn wait_bits(&self, mask: u32, wait_all: bool, clear_on_exit: bool) -> u32 {
        let tag = self.tag();
        let flags = arch::irq_save_disable();
        // SAFETY: Interrupts are disabled.
        let immediate = unsafe {
            let b = &mut *self.bits.get();
            if Self::matches(*b, mask, wait_all) {
                let obs = *b;
                if clear_on_exit {
                    *b &= !mask;
                }
                Some(obs)
            } else {
                let s = sched_mut();
                let cur = s.current;
                s.tasks[cur].wait_tag = tag;
                s.tasks[cur].wait_bits_mask = mask;
                s.tasks[cur].wait_bits_all = wait_all;
                s.tasks[cur].wait_bits_clear = clear_on_exit;
                s.tasks[cur].wait_bits_result = 0;
                s.tasks[cur].state = TaskState::Blocked;
                s.recompute_ready_bitmap();
                None
            }
        };
        if let Some(obs) = immediate {
            arch::irq_restore(flags);
            return obs;
        }
        schedule_locked();
        // SAFETY: Interrupts remain disabled until `irq_restore`.
        let res = unsafe {
            let s = sched_mut();
            s.tasks[s.current].wait_bits_result
        };
        arch::irq_restore(flags);
        res
    }
}
