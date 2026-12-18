//! Kernel probe (kprobe) subsystem for StarryOS.
//!
//! This module provides dynamic tracing support by allowing breakpoint
//! insertion at kernel function entry/return points. It integrates the
//! [`kprobe`] crate with StarryOS kernel infrastructure.
//!
//! # Architecture Support
//!
//! All four supported architectures are enabled: x86_64, riscv64, aarch64,
//! and loongarch64. Each architecture provides UserRegisters↔PtRegs register
//! conversion to bridge the kernel's trap frame format with the kprobe
//! crate's portable `PtRegs` type.
//!
//! # Key Components
//!
//! - [`KernelKprobeOps`]: Platform-specific auxiliary operations for the kprobe crate
//! - [`handle_breakpoint`]: Entry point for breakpoint exceptions (INT3/EBREAK/BRK)
//! - [`handle_debug`]: Entry point for debug exceptions (x86_64 single-step only)

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt,
    num::NonZeroI32,
    sync::atomic::{AtomicI32, AtomicUsize, Ordering},
};

use ax_lazyinit::LazyInit;
use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_runtime::{
    hal::{
        cpu::context::{KernelTrapFrame, UserRegisters},
        paging::MappingFlags,
        percpu::this_cpu_id,
    },
    task::sync::Semaphore,
};
use kprobe::{
    KprobeAuxiliaryOps, KretprobeBuilder, ProbeBuilder, ProbePointList,
    register_kprobe as kprobe_crate_register_kprobe,
    register_kretprobe as kprobe_crate_register_kretprobe, retprobe::RetprobeInstance,
    unregister_kprobe as kprobe_crate_unregister_kprobe,
    unregister_kretprobe as kprobe_crate_unregister_kretprobe,
};

use crate::{
    StarryError, StarryResult,
    sync::{Mutex, RawSpinLock, RawSpinLockIrqSaveBackend},
    task::PidIdentity,
};

static NEXT_UPROBE_TARGET_ID: AtomicI32 = AtomicI32::new(1);
static UPROBE_TARGETS: RawSpinLock<BTreeMap<UprobeTargetId, Weak<PidIdentity>>> =
    RawSpinLock::new(BTreeMap::new());

/// Opaque handle passed through `kprobe`; it is never interpreted as a Linux PID.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(transparent)]
struct UprobeTargetId(NonZeroI32);

impl UprobeTargetId {
    fn allocate() -> StarryResult<Self> {
        let id = NEXT_UPROBE_TARGET_ID.fetch_add(1, Ordering::Relaxed);
        (id > 0)
            .then(|| NonZeroI32::new(id).map(Self))
            .flatten()
            .ok_or(StarryError::NoMemory)
    }

    const fn get(self) -> i32 {
        self.0.get()
    }
}

/// Keeps the exact uprobe target generation registered for auxiliary callbacks.
pub(crate) struct UprobeTargetLease {
    id: UprobeTargetId,
    identity: Arc<PidIdentity>,
}

impl UprobeTargetLease {
    pub(crate) fn register(identity: Arc<PidIdentity>) -> StarryResult<Self> {
        let id = UprobeTargetId::allocate()?;
        UPROBE_TARGETS
            .lock_irqsave()
            .insert(id, Arc::downgrade(&identity));
        Ok(Self { id, identity })
    }

    pub(crate) const fn opaque_id(&self) -> i32 {
        self.id.get()
    }
}

impl fmt::Debug for UprobeTargetLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UprobeTargetLease")
            .field("id", &self.id)
            .field("identity_id", &self.identity.id())
            .finish()
    }
}

impl Drop for UprobeTargetLease {
    fn drop(&mut self) {
        UPROBE_TARGETS.lock_irqsave().remove(&self.id);
    }
}

fn uprobe_target_task(opaque_id: i32) -> crate::task::UserTaskRef {
    let id = NonZeroI32::new(opaque_id)
        .map(UprobeTargetId)
        .expect("uprobe target handle must be non-zero");
    let identity = UPROBE_TARGETS
        .lock_irqsave()
        .get(&id)
        .and_then(Weak::upgrade)
        .expect("uprobe target generation is no longer registered");
    identity
        .live_task()
        .expect("uprobe target task exited while probe remained armed")
}

#[derive(Debug)]
pub struct KernelKprobeOps;

impl KprobeAuxiliaryOps for KernelKprobeOps {
    fn copy_memory(src: *const u8, dst: *mut u8, len: usize, user_pid: Option<i32>) {
        if let Some(pid) = user_pid {
            // Uprobe arm/disarm reads the target process' original text bytes
            // while the per-process kprobe manager spin-lock is held (IRQs
            // disabled), so the faultable user-access path (`vm_read_slice`,
            // which asserts IRQs enabled) cannot be used. Read through the
            // *kernel* direct-map alias of the target page's physical frame
            // instead — the same aliasing `set_writeable_for_address` uses to
            // write. The text page is already resident (the loader executes the
            // probed function before arming).
            let task = uprobe_target_task(pid);
            let Ok(aspace) = task.as_thread().proc_data.pin_aspace() else {
                warn!("kprobe copy_memory: target address space is retiring");
                return;
            };
            let mm = aspace.lock();
            let mut copied = 0;
            while copied < len {
                let vaddr = VirtAddr::from(src as usize + copied);
                let Ok(paddr) = mm.translate(vaddr) else {
                    warn!(
                        "kprobe copy_memory: user addr {:#x} not mapped",
                        vaddr.as_usize()
                    );
                    return;
                };
                let page_off = vaddr.as_usize() & (PAGE_SIZE_4K - 1);
                let chunk = core::cmp::min(len - copied, PAGE_SIZE_4K - page_off);
                let kvaddr = ax_runtime::hal::mem::phys_to_virt(paddr);
                unsafe {
                    core::ptr::copy_nonoverlapping(kvaddr.as_ptr(), dst.add(copied), chunk);
                }
                copied += chunk;
            }
        } else {
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
        }
    }

    fn set_writeable_for_address<F: FnOnce(*mut u8)>(
        address: usize,
        len: usize,
        user_pid: Option<i32>,
        action: F,
    ) {
        if let Some(pid) = user_pid {
            // User-space probe (uprobe): patch the target process' text by
            // writing through the *kernel* direct-map alias of the page's
            // physical frame. The user PTE keeps its read-only/exec flags
            // untouched (no per-fire `protect` dance needed — uprobe single-step
            // is out-of-line, see `alloc_user_exec_memory`). This runs at
            // arm/disarm time (syscall context), so taking the sleeping aspace
            // lock is fine. The instruction patch (≤ a few bytes) stays within
            // the resolved page.
            let task = uprobe_target_task(pid);
            let Ok(aspace) = task.as_thread().proc_data.pin_aspace() else {
                warn!("uprobe patch skipped: target address space is retiring");
                return;
            };
            let mm = aspace.lock();
            let vaddr = VirtAddr::from(address);
            let paddr = mm
                .translate(vaddr)
                .expect("uprobe: target address not mapped");
            let kvaddr = ax_runtime::hal::mem::phys_to_virt(paddr);
            action(kvaddr.as_mut_ptr());
            ax_cpu::cache::sync_kernel_text(vaddr.align_down_4k(), PAGE_SIZE_4K);
            return;
        }
        let addr = VirtAddr::from(address);
        crate::mm::patch_kernel_text(addr, len, action)
            .expect("kprobe: set_writeable: patch kernel text failed");
    }

    fn alloc_kernel_exec_memory() -> *mut u8 {
        let hint = ax_runtime::hal::mem::virtual_address_space()
            .expect("kernel virtual address layout is initialized")
            .kernel()
            .start;
        let vaddr = ax_runtime::kernel_mapping::allocate_kernel_range(
            hint,
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE,
            true,
        )
        .expect("kprobe: map_alloc for exec memory failed");
        vaddr.as_mut_ptr()
    }

    fn free_kernel_exec_memory(ptr: *mut u8) {
        let vaddr = VirtAddr::from(ptr as usize);
        ax_runtime::kernel_mapping::unmap_kernel_range(vaddr, PAGE_SIZE_4K)
            .expect("kprobe: unmap exec memory failed");
    }

    fn alloc_user_exec_memory<F: FnOnce(*mut u8)>(pid: Option<i32>, action: F) -> *mut u8 {
        // Allocate one anonymous, user-executable page in the target process for
        // out-of-line single-stepping (the displaced original instruction is
        // copied here so the planted `int3` can stay armed). `action` writes
        // that instruction through the kernel alias of the freshly-mapped frame.
        let pid = pid.expect("uprobe: alloc_user_exec_memory needs a pid");
        let task = uprobe_target_task(pid);
        let Ok(aspace) = task.as_thread().proc_data.pin_aspace() else {
            warn!("uprobe exec allocation rejected for a retiring address space");
            return core::ptr::null_mut();
        };
        let mut mm = aspace.lock();
        let range = VirtAddrRange::new(mm.base(), mm.end());
        let vaddr = mm
            .find_free_area(mm.base(), PAGE_SIZE_4K, range, PAGE_SIZE_4K)
            .expect("uprobe: no free user va for exec memory");
        let backend = crate::mm::MappingOperation::new_alloc(vaddr, PAGE_SIZE_4K, "uprobe-ols");
        mm.map(
            vaddr,
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER,
            true,
            backend,
        )
        .expect("uprobe: map user exec memory failed");
        let paddr = mm
            .translate(vaddr)
            .expect("uprobe: exec page not mapped after populate");
        let kvaddr = ax_runtime::hal::mem::phys_to_virt(paddr);
        action(kvaddr.as_mut_ptr());
        ax_cpu::cache::sync_kernel_text(vaddr, PAGE_SIZE_4K);
        vaddr.as_mut_ptr()
    }

    fn free_user_exec_memory(pid: Option<i32>, ptr: *mut u8) {
        let pid = pid.expect("uprobe: free_user_exec_memory needs a pid");
        let task = uprobe_target_task(pid);
        let Ok(aspace) = task.as_thread().proc_data.pin_aspace() else {
            warn!("uprobe exec free skipped for a retiring address space");
            return;
        };
        let mut mm = aspace.lock();
        mm.unmap(VirtAddr::from(ptr as usize), PAGE_SIZE_4K)
            .expect("uprobe: unmap user exec memory failed");
    }

    fn insert_kretprobe_instance_to_task(instance: RetprobeInstance) {
        if let Some(task) = crate::task::try_current_user_irq_view() {
            task.push_kretprobe(instance);
            return;
        }
        let Some(mut instances) = kernel_kretprobe_stack().try_lock_irqsave() else {
            panic!("nested kretprobe tried to re-enter the kernel stack");
        };
        if instances.len() == KERNEL_KRETPROBE_STACK_CAPACITY {
            core::mem::forget(instance);
            panic!("kernel task exceeded its fixed kretprobe nesting capacity");
        }
        instances.push(instance);
    }

    fn pop_kretprobe_instance_from_task() -> RetprobeInstance {
        if let Some(task) = crate::task::try_current_user_irq_view() {
            return task.pop_kretprobe();
        }
        let Some(mut instances) = kernel_kretprobe_stack().try_lock_irqsave() else {
            panic!("nested kretprobe tried to re-enter the kernel stack");
        };
        instances.pop().expect("kernel kretprobe stack underflow")
    }
}

/// Manager for the kernel's global kprobes.
///
/// The `kprobe` crate parameterizes `ProbeManager`, `Kprobe` and `Kretprobe` on
/// a raw-mutex backend. Starry uses [`RawSpinLockIrqSaveBackend`], which
/// disables kernel preemption and local IRQs across the critical section (the
/// same `PreemptIrqSaveGuard` semantics as the rest of the kernel's spin
/// locks). This matters because the lock is taken on trap / kprobe-callback
/// paths: a plain atomic spin lock that left preemption and IRQs enabled could
/// be re-entered on the same CPU and would then deadlock spinning on a lock it
/// already holds.
pub(crate) type KprobeManager = kprobe::ProbeManager<RawSpinLockIrqSaveBackend, KernelKprobeOps>;
pub(crate) type KprobePointList = ProbePointList<KernelKprobeOps>;

/// Concrete `kprobe::Kprobe` parameterized on the kernel's `RawMutex` and
/// auxiliary ops, named to match what the perf module expects.
pub type KernelKprobe = kprobe::Kprobe<RawSpinLockIrqSaveBackend, KernelKprobeOps>;
/// Concrete `kprobe::Kretprobe`.
pub type KernelKretprobe = kprobe::Kretprobe<RawSpinLockIrqSaveBackend, KernelKprobeOps>;
/// The `KprobeAuxiliaryOps` impl, aliased under the name the perf module uses.
pub type KprobeAuxiliary = KernelKprobeOps;

static KPROBE_MANAGER: KprobeManager = KprobeManager::new();
// Probe points are only added and removed from task context; the trap handlers
// look probes up through `KPROBE_MANAGER`. Installing or removing a point patches
// kernel text through `stop_machine`, which sleeps, so this lock must too.
static KPROBE_POINT_LIST: Mutex<KprobePointList> = Mutex::new(KprobePointList::new());
// Serializes probe-point updates so that `KPROBE_POINT_LIST` is never
// contended. A semaphore, whose waiters sleep, because a holder waits in
// `stop_machine` for every CPU's stopper thread to run.
static KPROBE_POINT_UPDATE: Semaphore = Semaphore::new(1);
const KERNEL_KRETPROBE_STACK_CAPACITY: usize = 64;
static INSTANCE: LazyInit<RawSpinLock<Vec<RetprobeInstance>>> = LazyInit::new();

fn kernel_kretprobe_stack() -> &'static RawSpinLock<Vec<RetprobeInstance>> {
    INSTANCE
        .get()
        .expect("kernel kretprobe stack must be prepared before probes are armed")
}

/// Kprobe trap handlers running on one CPU.
///
/// A trap handler works on clones of the probes registered at the trapping
/// address, and of their event callbacks. Unregistration waits for the
/// handlers that may have found a probe before it was removed, so that the
/// last reference, whose drop restores kernel text, is released in task
/// context. Linux `unregister_kprobe()` waits with `synchronize_rcu()` for the
/// same reason.
struct TrapHandlerCount {
    depth: AtomicUsize,
    exits: AtomicUsize,
}

static KPROBE_TRAP_HANDLERS: LazyInit<Box<[TrapHandlerCount]>> = LazyInit::new();

fn with_trap_handler<F, R>(f: F) -> R
where
    F: FnOnce(&KprobeManager) -> R,
{
    let Some(counts) = KPROBE_TRAP_HANDLERS.get() else {
        return f(&KPROBE_MANAGER);
    };
    let count = &counts[this_cpu_id()];
    count.depth.fetch_add(1, Ordering::AcqRel);
    let result = f(&KPROBE_MANAGER);
    if count.depth.fetch_sub(1, Ordering::AcqRel) == 1 {
        count.exits.fetch_add(1, Ordering::AcqRel);
    }
    result
}

/// Waits until the trap handlers running on any CPU when it is called have
/// returned. Handlers that start later cannot find the probes removed before.
fn wait_for_trap_handlers() {
    let Some(counts) = KPROBE_TRAP_HANDLERS.get() else {
        return;
    };
    for count in counts.iter() {
        if count.depth.load(Ordering::Acquire) != 0 {
            wait_for_trap_handler_exit(count);
        }
    }
}

/// Waits until the trap handlers running on one CPU have returned.
///
/// Only called while a handler is running there. Kept out of line so that the
/// point where an unregistration starts waiting can be probed; the
/// `kprobe-perf-register` regression relies on it.
#[inline(never)]
fn wait_for_trap_handler_exit(count: &TrapHandlerCount) {
    let exits = count.exits.load(Ordering::Acquire);
    while count.depth.load(Ordering::Acquire) != 0 && count.exits.load(Ordering::Acquire) == exits
    {
        crate::task::yield_now();
    }
}

fn with_manager_and_list<F, R>(f: F) -> R
where
    F: FnOnce(&KprobeManager, &mut KprobePointList) -> R,
{
    KPROBE_POINT_UPDATE
        .down()
        .expect("kprobe updates require a sleepable task context");
    KPROBE_TRAP_HANDLERS.get_or_init(|| {
        (0..ax_runtime::hal::cpu_num())
            .map(|_| TrapHandlerCount {
                depth: AtomicUsize::new(0),
                exits: AtomicUsize::new(0),
            })
            .collect()
    });
    let result = f(&KPROBE_MANAGER, &mut KPROBE_POINT_LIST.lock());
    KPROBE_POINT_UPDATE
        .up()
        .expect("kprobe update semaphore overflow");
    result
}

/// Register a kprobe into the global manager, returning the live handle.
///
/// # Errors
///
/// Returns [`StarryError::InvalidInput`] when the target address cannot host a
/// breakpoint: the instruction at the entry could not be decoded, relocated or
/// patched, or is not supported by the architecture.  Attaching a probe is a
/// diagnostic action, so a rejected probe point must not take the kernel down.
///
/// The rejection is reported as a bad argument rather than as an absent
/// feature, which is what the callers of `perf_event_open` act on: an address
/// that cannot host a breakpoint is one they chose, not a capability this
/// kernel lacks.
#[inline(never)]
pub fn register_kprobe(
    builder: ProbeBuilder<KernelKprobeOps>,
) -> StarryResult<Arc<KernelKprobe>> {
    with_manager_and_list(|mgr, list| {
        kprobe_crate_register_kprobe(mgr, list, builder).map_err(|error| {
            warn!("kprobe registration rejected: {error:?}");
            StarryError::InvalidInput
        })
    })
}

/// Unregister a previously registered kprobe.
///
/// Returns once no trap handler holds a clone of the probe or of its event
/// callbacks.
#[inline(never)]
pub fn unregister_kprobe(kprobe: Arc<KernelKprobe>) {
    with_manager_and_list(|mgr, list| kprobe_crate_unregister_kprobe(mgr, list, kprobe));
    wait_for_trap_handlers();
}

/// Register a kretprobe and return its live handle.
///
/// # Errors
///
/// Returns [`StarryError::InvalidInput`] under the same conditions as
/// [`register_kprobe`].
#[inline(never)]
pub fn register_kretprobe(
    builder: KretprobeBuilder<RawSpinLockIrqSaveBackend>,
) -> StarryResult<Arc<KernelKretprobe>> {
    INSTANCE.get_or_init(|| RawSpinLock::new(Vec::with_capacity(KERNEL_KRETPROBE_STACK_CAPACITY)));
    with_manager_and_list(|mgr, list| {
        kprobe_crate_register_kretprobe(mgr, list, builder).map_err(|error| {
            warn!("kretprobe registration rejected: {error:?}");
            StarryError::InvalidInput
        })
    })
}

/// Unregister a previously registered kretprobe.
///
/// Waits for trap handlers like [`unregister_kprobe`].
#[inline(never)]
pub fn unregister_kretprobe(kretprobe: Arc<KernelKretprobe>) {
    with_manager_and_list(|mgr, list| kprobe_crate_unregister_kretprobe(mgr, list, kretprobe));
    wait_for_trap_handlers();
}

pub(crate) fn trapframe_to_ptregs(tf: &UserRegisters) -> kprobe::PtRegs {
    #[cfg(target_arch = "x86_64")]
    {
        kprobe::PtRegs {
            r15: tf.regs.r15 as usize,
            r14: tf.regs.r14 as usize,
            r13: tf.regs.r13 as usize,
            r12: tf.regs.r12 as usize,
            rbp: tf.regs.rbp as usize,
            rbx: tf.regs.rbx as usize,
            r11: tf.regs.r11 as usize,
            r10: tf.regs.r10 as usize,
            r9: tf.regs.r9 as usize,
            r8: tf.regs.r8 as usize,
            rax: tf.regs.rax as usize,
            rcx: tf.regs.rcx as usize,
            rdx: tf.regs.rdx as usize,
            rsi: tf.regs.rsi as usize,
            rdi: tf.regs.rdi as usize,
            orig_rax: tf.vector as usize,
            rip: tf.rip as usize,
            cs: tf.cs as usize,
            rflags: tf.rflags as usize,
            rsp: tf.rsp as usize,
            ss: tf.ss as usize,
        }
    }
    #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))]
    {
        kprobe::PtRegs {
            epc: tf.sepc,
            ra: tf.regs.ra,
            sp: tf.regs.sp,
            gp: tf.regs.gp,
            tp: tf.regs.tp,
            t0: tf.regs.t0,
            t1: tf.regs.t1,
            t2: tf.regs.t2,
            s0: tf.regs.s0,
            s1: tf.regs.s1,
            a0: tf.regs.a0,
            a1: tf.regs.a1,
            a2: tf.regs.a2,
            a3: tf.regs.a3,
            a4: tf.regs.a4,
            a5: tf.regs.a5,
            a6: tf.regs.a6,
            a7: tf.regs.a7,
            s2: tf.regs.s2,
            s3: tf.regs.s3,
            s4: tf.regs.s4,
            s5: tf.regs.s5,
            s6: tf.regs.s6,
            s7: tf.regs.s7,
            s8: tf.regs.s8,
            s9: tf.regs.s9,
            s10: tf.regs.s10,
            s11: tf.regs.s11,
            t3: tf.regs.t3,
            t4: tf.regs.t4,
            t5: tf.regs.t5,
            t6: tf.regs.t6,
            status: tf.sstatus.bits(),
            badaddr: 0,
            cause: 0,
            orig_a0: tf.regs.a0,
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        kprobe::PtRegs {
            regs: tf.x,
            sp: 0, // aarch64 SP is not saved in TrapFrame
            pc: tf.elr,
            pstate: tf.spsr,
            orig_x0: tf.x[0],
            syscallno: -1,
            unused2: 0,
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        kprobe::PtRegs {
            regs: [
                tf.regs.zero,
                tf.regs.ra,
                tf.regs.tp,
                tf.regs.sp,
                tf.regs.a0,
                tf.regs.a1,
                tf.regs.a2,
                tf.regs.a3,
                tf.regs.a4,
                tf.regs.a5,
                tf.regs.a6,
                tf.regs.a7,
                tf.regs.t0,
                tf.regs.t1,
                tf.regs.t2,
                tf.regs.t3,
                tf.regs.t4,
                tf.regs.t5,
                tf.regs.t6,
                tf.regs.t7,
                tf.regs.t8,
                tf.regs.u0,
                tf.regs.fp,
                tf.regs.s0,
                tf.regs.s1,
                tf.regs.s2,
                tf.regs.s3,
                tf.regs.s4,
                tf.regs.s5,
                tf.regs.s6,
                tf.regs.s7,
                tf.regs.s8,
            ],
            orig_a0: 0,
            csr_era: tf.era,
            csr_badvaddr: 0,
            csr_crmd: 0,
            csr_prmd: tf.prmd,
            csr_euen: 0,
            csr_ecfg: 0,
            csr_estat: 0,
        }
    }
}

pub(crate) fn ptregs_write_back(pt: &kprobe::PtRegs, tf: &mut UserRegisters) {
    #[cfg(target_arch = "x86_64")]
    {
        tf.regs.r15 = pt.r15 as u64;
        tf.regs.r14 = pt.r14 as u64;
        tf.regs.r13 = pt.r13 as u64;
        tf.regs.r12 = pt.r12 as u64;
        tf.regs.rbp = pt.rbp as u64;
        tf.regs.rbx = pt.rbx as u64;
        tf.regs.r11 = pt.r11 as u64;
        tf.regs.r10 = pt.r10 as u64;
        tf.regs.r9 = pt.r9 as u64;
        tf.regs.r8 = pt.r8 as u64;
        tf.regs.rax = pt.rax as u64;
        tf.regs.rcx = pt.rcx as u64;
        tf.regs.rdx = pt.rdx as u64;
        tf.regs.rsi = pt.rsi as u64;
        tf.regs.rdi = pt.rdi as u64;
        tf.rip = pt.rip as u64;
        tf.cs = pt.cs as u64;
        tf.vector = pt.orig_rax as u64;
        tf.rflags = pt.rflags as u64;
        tf.rsp = pt.rsp as u64;
        tf.ss = pt.ss as u64;
    }
    #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))]
    {
        tf.sepc = pt.epc;
        tf.regs.ra = pt.ra;
        tf.regs.sp = pt.sp;
        tf.regs.gp = pt.gp;
        tf.regs.tp = pt.tp;
        tf.regs.t0 = pt.t0;
        tf.regs.t1 = pt.t1;
        tf.regs.t2 = pt.t2;
        tf.regs.s0 = pt.s0;
        tf.regs.s1 = pt.s1;
        tf.regs.a0 = pt.a0;
        tf.regs.a1 = pt.a1;
        tf.regs.a2 = pt.a2;
        tf.regs.a3 = pt.a3;
        tf.regs.a4 = pt.a4;
        tf.regs.a5 = pt.a5;
        tf.regs.a6 = pt.a6;
        tf.regs.a7 = pt.a7;
        tf.regs.s2 = pt.s2;
        tf.regs.s3 = pt.s3;
        tf.regs.s4 = pt.s4;
        tf.regs.s5 = pt.s5;
        tf.regs.s6 = pt.s6;
        tf.regs.s7 = pt.s7;
        tf.regs.s8 = pt.s8;
        tf.regs.s9 = pt.s9;
        tf.regs.s10 = pt.s10;
        tf.regs.s11 = pt.s11;
        tf.regs.t3 = pt.t3;
        tf.regs.t4 = pt.t4;
        tf.regs.t5 = pt.t5;
        tf.regs.t6 = pt.t6;
    }
    #[cfg(target_arch = "aarch64")]
    {
        tf.x = pt.regs;
        tf.elr = pt.pc;
        tf.spsr = pt.pstate;
    }
    #[cfg(target_arch = "loongarch64")]
    {
        tf.regs.zero = pt.regs[0];
        tf.regs.ra = pt.regs[1];
        tf.regs.tp = pt.regs[2];
        tf.regs.sp = pt.regs[3];
        tf.regs.a0 = pt.regs[4];
        tf.regs.a1 = pt.regs[5];
        tf.regs.a2 = pt.regs[6];
        tf.regs.a3 = pt.regs[7];
        tf.regs.a4 = pt.regs[8];
        tf.regs.a5 = pt.regs[9];
        tf.regs.a6 = pt.regs[10];
        tf.regs.a7 = pt.regs[11];
        tf.regs.t0 = pt.regs[12];
        tf.regs.t1 = pt.regs[13];
        tf.regs.t2 = pt.regs[14];
        tf.regs.t3 = pt.regs[15];
        tf.regs.t4 = pt.regs[16];
        tf.regs.t5 = pt.regs[17];
        tf.regs.t6 = pt.regs[18];
        tf.regs.t7 = pt.regs[19];
        tf.regs.t8 = pt.regs[20];
        tf.regs.u0 = pt.regs[21];
        tf.regs.fp = pt.regs[22];
        tf.regs.s0 = pt.regs[23];
        tf.regs.s1 = pt.regs[24];
        tf.regs.s2 = pt.regs[25];
        tf.regs.s3 = pt.regs[26];
        tf.regs.s4 = pt.regs[27];
        tf.regs.s5 = pt.regs[28];
        tf.regs.s6 = pt.regs[29];
        tf.regs.s7 = pt.regs[30];
        tf.regs.s8 = pt.regs[31];
        tf.era = pt.csr_era;
        tf.prmd = pt.csr_prmd;
    }
}

pub fn handle_breakpoint(tf: &mut KernelTrapFrame<'_>) -> bool {
    let mut updated = tf.snapshot();
    let mut pt_regs = trapframe_to_ptregs(&updated);
    let handled = with_trap_handler(|manager| kprobe::kprobe_handler_from_break(manager, &mut pt_regs));
    if handled.is_some() {
        ptregs_write_back(&pt_regs, &mut updated);
        tf.apply_registers(&updated);
        return true;
    }
    false
}

#[cfg(target_arch = "x86_64")]
pub fn handle_debug(tf: &mut KernelTrapFrame<'_>) -> bool {
    let mut updated = tf.snapshot();
    let mut pt_regs = trapframe_to_ptregs(&updated);
    let handled =
        with_trap_handler(|manager| kprobe::kprobe_handler_from_debug(manager, &mut pt_regs));
    if handled.is_some() {
        ptregs_write_back(&pt_regs, &mut updated);
        tf.apply_registers(&updated);
        return true;
    }
    false
}
