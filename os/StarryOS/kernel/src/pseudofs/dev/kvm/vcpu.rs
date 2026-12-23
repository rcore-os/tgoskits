//! Virtual processor state machine (`KvmVcpu` & `KvmVcpuFile`), `kvm_run`
//! zero-copy `mmap`, AMD SVM hardware run loop, register/MSR/CPUID/XSAVE sync,
//! and multi-vCPU `INIT`/`SIPI` lifecycle.

use alloc::{borrow::Cow, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    arch::x86_64::_rdtsc,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

use ax_cpu::virtualization::{
    Backend, Exit as CpuVmExit, GuestXstate, Readable, SvmControlMemory, SvmExitCode, SvmExitInfo,
    SvmIntercept, Vcpu as CpuVcpu, VcpuControlMemory, VmcbCleanBits, VmcbNestedControl,
    VmcbSegment, VmcbTlbControl, VmxControlMemory, Writeable,
};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_runtime::hal::mem::phys_to_virt;
use ax_std::os::arceos::guard::IrqSaveGuard;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use bytemuck::Zeroable;
use kvm_uapi::*;
use linux_raw_sys::general::{ANON_INODE_FS_MAGIC, O_RDWR, kernel_sigset_t};
use starry_signal::SignalSet;
use x86_vlapic::{EmulatedLocalApic, X86AccessWidth, X86GuestPhysAddr, X86MsrAddr};

use super::{
    control_mem::{KvmControlPages, KvmRunArena},
    cpuid::build_supported_cpuid,
    irqchip::{KvmIrqSubsystem, StarryKvmHostOps, StarryKvmVlapicRuntime},
    mmio::{
        ArchGprs, DecodedMmio, GuestPagingState, MmioReadCompletion, MmioRmwOp, StringAdvance,
        apply_mmio_read_completion, apply_mmio_rmw_completion, apply_string_write_advance,
        decode_mmio_instruction, fetch_instruction_bytes, translate_gva_to_gpa,
    },
    percpu::{max_guest_asid, swap_current_cpu_vcpu_uid, with_current_cpu_enabled},
    stats::{self, VcpuStats},
    vm::KvmVm,
};
use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, StatfsIdentity},
    mm::{OffsetMode, SharedMapping, VmMutPtr, VmPtr, vm_load, vm_write_slice},
    sync::{Mutex, RawSpinLock},
    task::{UserTaskRef, future::block_on_user, wait_on_pollset, with_blocked_signals},
};

const EFER_SVME: u64 = 1 << 12;
const EFER_LMA: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;
const CR0_PE: u64 = 1 << 0;
const CR0_PG: u64 = 1 << 31;
const RFLAGS_IF: u64 = 1 << 9;

const SVM_INT_CTL_V_IRQ: u32 = 1 << 8;
const SVM_INT_CTL_V_INTR_PRIO_MASK: u32 = 0xf << 16;
const SVM_INT_CTL_V_IGN_TPR: u32 = 1 << 20;
const SVM_INT_CTL_V_INTR_MASKING: u32 = 1 << 24;
const SVM_INT_STATE_SHADOW: u32 = 1 << 0;

const EVENTINJ_VALID: u32 = 1 << 31;
const EVENTINJ_ERROR_VALID: u32 = 1 << 11;
const EVENTINJ_TYPE_MASK: u32 = 0x7 << 8;
const EVENTINJ_TYPE_INTR: u32 = 0 << 8;
const EVENTINJ_TYPE_NMI: u32 = 2 << 8;
const EVENTINJ_TYPE_EXCP: u32 = 3 << 8;
const EVENTINJ_TYPE_SOFT: u32 = 4 << 8;

const MSR_IA32_TSC: u32 = 0x0000_0010;
const MSR_IA32_APIC_BASE: u32 = 0x0000_001b;
const MSR_IA32_TSC_ADJUST: u32 = 0x0000_003b;
const MSR_IA32_MTRRCAP: u32 = 0x0000_00fe;
const MSR_IA32_ARCH_CAPABILITIES: u32 = 0x0000_010a;
const MSR_IA32_SYSENTER_CS: u32 = 0x0000_0174;
const MSR_IA32_SYSENTER_ESP: u32 = 0x0000_0175;
const MSR_IA32_SYSENTER_EIP: u32 = 0x0000_0176;
const MSR_IA32_MCG_CAP: u32 = 0x0000_0179;
const MSR_IA32_MCG_STATUS: u32 = 0x0000_017a;
const MSR_IA32_MCG_CTL: u32 = 0x0000_017b;
const MSR_IA32_MISC_ENABLE: u32 = 0x0000_01a0;
const MSR_IA32_DEBUGCTL: u32 = 0x0000_01d9;
const MSR_IA32_PAT: u32 = 0x0000_0277;
const MSR_IA32_MTRR_DEF_TYPE: u32 = 0x0000_02ff;
const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
const MSR_KVM_WALL_CLOCK_OLD: u32 = 0x0000_0011;
const MSR_KVM_SYSTEM_TIME_OLD: u32 = 0x0000_0012;
const MSR_IA32_EFER: u32 = 0xc000_0080;
const MSR_IA32_STAR: u32 = 0xc000_0081;
const MSR_IA32_LSTAR: u32 = 0xc000_0082;
const MSR_IA32_CSTAR: u32 = 0xc000_0083;
const MSR_IA32_FMASK: u32 = 0xc000_0084;
const MSR_IA32_FS_BASE: u32 = 0xc000_0100;
const MSR_IA32_GS_BASE: u32 = 0xc000_0101;
const MSR_IA32_KERNEL_GS_BASE: u32 = 0xc000_0102;
const MSR_IA32_TSC_AUX: u32 = 0xc000_0103;
const MSR_VM_CR: u32 = 0xc001_0114;
const MSR_VM_HSAVE_PA: u32 = 0xc001_0117;
const MSR_AMD64_DE_CFG: u32 = 0xc001_1029;

/// Direct guest-owned MSRs that may execute without VM-exit because `VMSAVE`/`VMLOAD`
/// isolates their host and guest values across `VMRUN`.
const DIRECT_SVM_MSRS: &[u32] = &[
    MSR_IA32_SYSENTER_CS,
    MSR_IA32_SYSENTER_ESP,
    MSR_IA32_SYSENTER_EIP,
    MSR_IA32_STAR,
    MSR_IA32_LSTAR,
    MSR_IA32_CSTAR,
    MSR_IA32_FMASK,
    MSR_IA32_FS_BASE,
    MSR_IA32_GS_BASE,
    MSR_IA32_KERNEL_GS_BASE,
];

#[derive(Clone, Copy, Debug)]
enum PendingUserspaceIo {
    PioInScalar {
        size: u8,
        next_rip: u64,
    },
    PioInString {
        size: u8,
        dst_gpa: u64,
        step: i64,
        rep: bool,
        next_rip: u64,
    },
    MmioRead {
        len: u8,
        insn_len: u8,
        completion: MmioReadCompletion,
    },
    MmioRmwRead {
        gpa: u64,
        len: u8,
        insn_len: u8,
        op: MmioRmwOp,
    },
}

#[derive(Clone, Copy, Debug)]
struct QueuedIrq {
    vector: u8,
    level_triggered: bool,
    from_apic: bool,
}

#[derive(Clone, Copy, Debug)]
struct PendingException {
    vector: u8,
    error_code: Option<u32>,
}

/// Exclusive mutable execution state protected by `KvmVcpu::exec_lock`.
struct KvmVcpuState {
    cpu: CpuVcpu<KvmControlPages>,
    vlapic: EmulatedLocalApic<StarryKvmHostOps>,
    cpuid_entries: Vec<KvmCpuidEntry2>,
    pending_io: Option<PendingUserspaceIo>,
    reinjection_irq: Option<QueuedIrq>,
    injected_irq: Option<QueuedIrq>,
    pending_exception: Option<PendingException>,
    debugregs: [u64; 4],
    tsc_aux: u64,
    tsc_adjust: u64,
    misc_enable: u64,
    mtrr_def_type: u64,
    mcg_cap: u64,
    mcg_status: u64,
    mcg_ctl: u64,
    kvm_system_time_msr: u64,
    kvm_wall_clock_msr: u64,
    pvclock_version: u32,
    cr8: u64,
    last_host_cpu: i32,
    last_tlb_gen: u64,
    force_tlb_flush: bool,
}

// SAFETY: `CpuVcpu` and `GuestXstate` carry `PhantomData<*mut ()>` solely to forbid
// migrating a *currently bound* hardware VMCS/VMCB across CPUs. `KvmVcpuState` always
// binds, executes one `Vcpu::run`, and unbinds inside a single IRQ-masked critical
// section (`IrqSaveGuard`) while holding `exec_lock`; outside that critical section
// `cpu` is unbound and inactive, so transferring exclusive ownership via `Mutex` is sound.
unsafe impl Send for KvmVcpuState {}

impl Drop for KvmVcpuState {
    fn drop(&mut self) {
        let _ = self.vlapic.stop_timer();
    }
}

/// Shared vCPU handle stored on `KvmVm` and exposed to userspace via `KvmVcpuFile`.
pub(crate) struct KvmVcpu {
    pub(crate) uid: u64,
    pub(crate) guest_asid: u32,
    pub(crate) vm: Arc<KvmVm>,
    pub(crate) vcpu_id: u32,
    pub(crate) run_arena: Arc<KvmRunArena>,
    exec_lock: Mutex<KvmVcpuState>,
    sigmask: RawSpinLock<Option<SignalSet>>,
    irq_queue: RawSpinLock<VecDeque<QueuedIrq>>,
    nmi_pending: AtomicU8,
    mp_state: AtomicU32,
    sipi_vector: AtomicU8,
    wake_pending: AtomicBool,
    kick_requested: AtomicBool,
    running_host_cpu: AtomicI32,
    wait_event: PollSet,
    stats: VcpuStats,
}

impl Drop for KvmVcpu {
    fn drop(&mut self) {
        self.stats.report(self.vm.id, self.vcpu_id);
    }
}

impl KvmVcpu {
    pub(crate) fn new(vm: Arc<KvmVm>, vcpu_id: u32, is_bsp: bool) -> StarryResult<Arc<Self>> {
        static NEXT_VCPU_UID: AtomicU64 = AtomicU64::new(1);
        let uid = NEXT_VCPU_UID.fetch_add(1, Ordering::Relaxed);
        let guest_asid = (((uid - 1) % u64::from(max_guest_asid())) as u32) + 1;
        let backend = vm.backend;
        let xstate_layout = with_current_cpu_enabled(|_, _, layout| Ok(*layout))?;
        let xstate_pages = xstate_layout
            .byte_len()
            .max(PAGE_SIZE_4K)
            .div_ceil(PAGE_SIZE_4K);
        let mut xstate = GuestXstate::new(
            xstate_layout,
            KvmControlPages::alloc(xstate_pages)?,
            KvmControlPages::alloc(xstate_pages)?,
        )
        .map_err(|_| StarryError::InvalidInput)?;
        // Architectural x86 power-on reset initializes XCR0 to 0x1 (x87 enabled only).
        let _ = xstate.set_xcr0(1);

        let ctrl_mem = match backend {
            Backend::Svm => VcpuControlMemory::Svm(SvmControlMemory {
                guest: KvmControlPages::alloc(1)?,
                host: KvmControlPages::alloc(1)?,
                io_permissions: KvmControlPages::alloc(3)?,
                msr_permissions: KvmControlPages::alloc(2)?,
            }),
            Backend::Vmx => VcpuControlMemory::Vmx(VmxControlMemory {
                vmcs: KvmControlPages::alloc(1)?,
                io_bitmap_a: KvmControlPages::alloc(1)?,
                io_bitmap_b: KvmControlPages::alloc(1)?,
                msr_bitmap: KvmControlPages::alloc(1)?,
            }),
        };

        // Ensure the current CPU (in case migration occurred during allocation) has
        // hardware virtualization active before `CpuVcpu::new`.
        with_current_cpu_enabled(|_, _, _| Ok(()))?;
        // SAFETY: Executed at ring 0 on a virtualization-enabled CPU with freshly
        // allocated, disjoint, exclusively owned `KvmControlPages`.
        let mut cpu =
            unsafe { CpuVcpu::new(ctrl_mem, xstate).map_err(|_| StarryError::InvalidInput)? };

        if backend == Backend::Svm {
            init_svm_reset_state(
                &mut cpu,
                vm.memory.lock().root_paddr().as_usize() as u64,
                guest_asid,
            );
        }

        let apic_base = 0xfee0_0800u64 | if is_bsp { 1 << 8 } else { 0 };
        let initial_mp = if is_bsp {
            KVM_MP_STATE_RUNNABLE
        } else {
            KVM_MP_STATE_UNINITIALIZED
        };

        let run_arena = Arc::new(KvmRunArena::new()?);
        let mut initial_run = KvmRun::zeroed();
        initial_run.apic_base = apic_base;
        run_arena.write_run(&initial_run);

        Ok(Arc::new_cyclic(|weak_self| {
            let runtime = StarryKvmVlapicRuntime::bound_vcpu(&vm, vcpu_id, weak_self.clone());
            let mut vlapic = EmulatedLocalApic::new(runtime, vm.id, vcpu_id as usize);
            let _ = vlapic.set_apic_base(apic_base);

            Self {
                uid,
                guest_asid,
                vm,
                vcpu_id,
                run_arena,
                exec_lock: Mutex::new(KvmVcpuState {
                    cpu,
                    vlapic,
                    cpuid_entries: build_supported_cpuid(),
                    pending_io: None,
                    reinjection_irq: None,
                    injected_irq: None,
                    pending_exception: None,
                    debugregs: [0; 4],
                    tsc_aux: 0,
                    tsc_adjust: 0,
                    misc_enable: (1 << 0) | (1 << 11) | (1 << 12),
                    mtrr_def_type: 0x0c06,
                    mcg_cap: 0x0100_0120,
                    mcg_status: 0,
                    mcg_ctl: 0,
                    kvm_system_time_msr: 0,
                    kvm_wall_clock_msr: 0,
                    pvclock_version: 0,
                    cr8: 0,
                    last_host_cpu: -1,
                    last_tlb_gen: 0,
                    force_tlb_flush: true,
                }),
                sigmask: RawSpinLock::new(None),
                irq_queue: RawSpinLock::new(VecDeque::with_capacity(32)),
                nmi_pending: AtomicU8::new(0),
                mp_state: AtomicU32::new(initial_mp),
                sipi_vector: AtomicU8::new(0),
                wake_pending: AtomicBool::new(false),
                kick_requested: AtomicBool::new(false),
                running_host_cpu: AtomicI32::new(-1),
                wait_event: PollSet::new(),
                stats: VcpuStats::new(),
            }
        }))
    }

    /// Wakes a sleeping (`HLT` or AP `INIT`/`SIPI`) vCPU thread, or forces an immediate
    /// `#VMEXIT(SVM_EXIT_INTR)` via physical host IPI when the vCPU is actively executing
    /// inside `VMRUN` on a remote host CPU.
    pub(crate) fn kick(&self) {
        self.wake_pending.store(true, Ordering::Release);
        // Dekker store-load partner to `execute_one_guest_window`: publish `kick_requested`
        // with `SeqCst` before reading `running_host_cpu` so no kick can slip into the
        // pre-`VMRUN` window unannounced.
        self.kick_requested.store(true, Ordering::SeqCst);
        let host_cpu = self.running_host_cpu.load(Ordering::SeqCst);
        self.stats.note_kick(host_cpu >= 0);
        if host_cpu >= 0 {
            let target_cpu = host_cpu as usize;
            if target_cpu != ax_runtime::hal::percpu::this_cpu_id() {
                let _ = ax_std::os::arceos::irq::notify_cpu(target_cpu);
            }
        }
        // SAFETY: Invoked in task or deferred timer context after publishing `wake_pending`
        // (and any interrupt/MP state) with Release ordering, holding no re-entrant locks.
        unsafe { self.wait_event.wake(IoEvents::IN) };
    }

    /// Queues a fixed APIC/MSI/IOAPIC external interrupt vector and wakes the vCPU.
    ///
    /// Note: maskable interrupts do not blindly force `KVM_MP_STATE_HALTED -> RUNNABLE`
    /// here because `CLI; HLT` (`RFLAGS.IF == 0`) must remain halted until `NMI`,
    /// `INIT`, or `SIPI`; the vCPU thread evaluates `RFLAGS.IF` under `exec_lock`.
    pub(crate) fn enqueue_apic_interrupt(&self, vector: u8, level_triggered: bool) {
        if vector < 16 {
            return;
        }
        {
            let mut q = self.irq_queue.lock_irqsave();
            if !q.iter().any(|item| item.vector == vector) {
                q.push_back(QueuedIrq {
                    vector,
                    level_triggered,
                    from_apic: true,
                });
            }
        }
        self.kick();
    }

    /// Queues a Non-Maskable Interrupt on this vCPU.
    pub(crate) fn enqueue_nmi(&self) {
        let _ = self
            .nmi_pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_add(1).min(2))
            });
        let _ = self.mp_state.compare_exchange(
            KVM_MP_STATE_HALTED,
            KVM_MP_STATE_RUNNABLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.kick();
    }

    /// Transitions an AP into `KVM_MP_STATE_INIT_RECEIVED` and discards stale pending interrupts.
    pub(crate) fn receive_init(&self) {
        self.irq_queue.lock_irqsave().clear();
        self.nmi_pending.store(0, Ordering::Release);
        self.mp_state
            .store(KVM_MP_STATE_INIT_RECEIVED, Ordering::Release);
        self.kick();
    }

    /// Latches a `STARTUP` (`SIPI`) vector on an AP waiting in `INIT_RECEIVED` or `UNINITIALIZED`.
    pub(crate) fn receive_sipi(&self, vector: u8) {
        let cur = self.mp_state.load(Ordering::Acquire);
        if cur == KVM_MP_STATE_INIT_RECEIVED || cur == KVM_MP_STATE_UNINITIALIZED {
            self.sipi_vector.store(vector, Ordering::Release);
            let _ = self.mp_state.compare_exchange(
                cur,
                KVM_MP_STATE_SIPI_RECEIVED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            self.kick();
        }
    }

    /// Blocks an AP parked in `UNINITIALIZED` or `INIT_RECEIVED` (`Wait-for-SIPI`)
    /// without spinning on queued timer/device interrupts.
    fn sleep_for_sipi(&self, current: &UserTaskRef) -> StarryResult {
        if current.interrupted() || self.run_arena.immediate_exit() {
            return Err(StarryError::InterruptedNoRestart);
        }
        block_on_user(
            current,
            wait_on_pollset(&self.wait_event, || {
                let _ = self.wake_pending.swap(false, Ordering::AcqRel);
                (!matches!(
                    self.mp_state.load(Ordering::Acquire),
                    KVM_MP_STATE_UNINITIALIZED | KVM_MP_STATE_INIT_RECEIVED
                ) || self.run_arena.immediate_exit())
                .then_some(())
            }),
        )
        .into_result()
        .map_err(|err| match StarryError::from(err) {
            StarryError::Interrupted => StarryError::InterruptedNoRestart,
            other => other,
        })
    }

    /// Blocks a `HALTED` vCPU until an architectural `HLT` wakeup condition arrives.
    fn sleep_for_halt_wakeup(&self, current: &UserTaskRef, rflags_if: bool) -> StarryResult {
        if current.interrupted() || self.run_arena.immediate_exit() {
            return Err(StarryError::InterruptedNoRestart);
        }
        block_on_user(
            current,
            wait_on_pollset(&self.wait_event, || {
                let kicked = self.wake_pending.swap(false, Ordering::AcqRel);
                let non_maskable = self.mp_state.load(Ordering::Acquire) != KVM_MP_STATE_HALTED
                    || self.nmi_pending.load(Ordering::Acquire) > 0
                    || self.run_arena.immediate_exit();
                let maskable = rflags_if && (kicked || !self.irq_queue.lock_irqsave().is_empty());
                (non_maskable || maskable).then_some(())
            }),
        )
        .into_result()
        .map_err(|err| match StarryError::from(err) {
            StarryError::Interrupted => StarryError::InterruptedNoRestart,
            other => other,
        })
    }
}

/// Anonymous file description returned by `KVM_CREATE_VCPU`.
pub(crate) struct KvmVcpuFile {
    vcpu: Arc<KvmVcpu>,
}

impl KvmVcpuFile {
    pub(crate) fn new(vcpu: Arc<KvmVcpu>) -> Self {
        vcpu.vm.retain_file();
        Self { vcpu }
    }
}

impl Drop for KvmVcpuFile {
    fn drop(&mut self) {
        self.vcpu.vm.release_file();
    }
}

impl Pollable for KvmVcpuFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(&self, _sink: &mut dyn SharedRegistrationSink, _events: IoEvents) {}

    unsafe fn register_exclusive(
        &self,
        _sink: &mut dyn ExclusiveRegistrationSink,
        _events: IoEvents,
    ) {
    }
}

impl FileLike for KvmVcpuFile {
    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("anon_inode:kvm-vcpu")
    }

    fn open_flags(&self) -> u32 {
        O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(ANON_INODE_FS_MAGIC))
    }

    fn shared_mapping(&self, offset: u64, _length: u64) -> StarryResult<Option<SharedMapping>> {
        let max_bytes = (KVM_VCPU_MMAP_PAGES * PAGE_SIZE_4K) as u64;
        if offset >= max_bytes || !offset.is_multiple_of(PAGE_SIZE_4K as u64) {
            return Err(StarryError::InvalidInput);
        }
        Ok(Some(SharedMapping::linear(
            self.vcpu.run_arena.phys_range(),
            Some(self.vcpu.run_arena.clone()),
            OffsetMode::Bytes,
            false,
        )))
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        self.vcpu.vm.check_owner(current)?;
        match cmd {
            KVM_CHECK_EXTENSION => Ok(super::system::check_extension_value(arg as u32)),
            KVM_RUN => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let sigmask = *self.vcpu.sigmask.lock_irqsave();
                with_blocked_signals(sigmask, || vcpu_run_loop(&self.vcpu, current))
            }
            KVM_GET_REGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = self.vcpu.exec_lock.lock();
                let regs = export_kvm_regs(&state);
                drop(state);
                (arg as *mut KvmRegs).vm_write(current, regs)?;
                Ok(0)
            }
            KVM_SET_REGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let regs = (arg as *const KvmRegs).vm_read(current)?;
                let mut state = self.vcpu.exec_lock.lock();
                state.pending_io = None;
                import_kvm_regs(&mut state, &regs);
                Ok(0)
            }
            KVM_GET_SREGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = self.vcpu.exec_lock.lock();
                let sregs = export_kvm_sregs(&state);
                drop(state);
                (arg as *mut KvmSregs).vm_write(current, sregs)?;
                Ok(0)
            }
            KVM_SET_SREGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let sregs = (arg as *const KvmSregs).vm_read(current)?;
                let mut state = self.vcpu.exec_lock.lock();
                import_kvm_sregs(&self.vcpu, &mut state, &sregs)?;
                Ok(0)
            }
            KVM_GET_FPU => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let mut fx = [0u8; 512];
                {
                    let state = self.vcpu.exec_lock.lock();
                    state.cpu.extended_state().export_fxsave(&mut fx);
                }
                let fpu = fxsave_to_kvm_fpu(&fx);
                (arg as *mut KvmFpu).vm_write(current, fpu)?;
                Ok(0)
            }
            KVM_SET_FPU => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let fpu = (arg as *const KvmFpu).vm_read(current)?;
                let fx = kvm_fpu_to_fxsave(&fpu);
                let mut state = self.vcpu.exec_lock.lock();
                state
                    .cpu
                    .extended_state_mut()
                    .import_fxsave(&fx)
                    .map_err(|_| StarryError::InvalidInput)?;
                Ok(0)
            }
            KVM_GET_XSAVE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let mut buf = [0u8; 4096];
                {
                    let state = self.vcpu.exec_lock.lock();
                    state
                        .cpu
                        .extended_state()
                        .export_uncompacted_xsave(&mut buf);
                }
                vm_write_slice(current, arg as *mut u8, &buf)?;
                Ok(0)
            }
            KVM_SET_XSAVE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let xsave = (arg as *const KvmXsave).vm_read(current)?;
                let raw_bytes: &[u8; 4096] = bytemuck::cast_ref(&xsave.region);
                let mut state = self.vcpu.exec_lock.lock();
                state
                    .cpu
                    .extended_state_mut()
                    .import_uncompacted_xsave(raw_bytes)
                    .map_err(|_| StarryError::InvalidInput)?;
                Ok(0)
            }
            KVM_GET_XCRS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let xcr0 = self.vcpu.exec_lock.lock().cpu.extended_state().xcr0();
                let mut xcrs = KvmXcrs {
                    nr_xcrs: 1,
                    ..KvmXcrs::default()
                };
                xcrs.xcrs[0] = KvmXcr {
                    xcr: 0,
                    reserved: 0,
                    value: xcr0,
                };
                (arg as *mut KvmXcrs).vm_write(current, xcrs)?;
                Ok(0)
            }
            KVM_SET_XCRS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let xcrs = (arg as *const KvmXcrs).vm_read(current)?;
                if xcrs.flags != 0 || xcrs.nr_xcrs as usize > KVM_MAX_XCRS {
                    return Err(StarryError::InvalidInput);
                }
                let mut state = self.vcpu.exec_lock.lock();
                for entry in &xcrs.xcrs[..xcrs.nr_xcrs as usize] {
                    if entry.xcr == 0 {
                        let _ = state.cpu.extended_state_mut().set_xcr0(entry.value);
                    } else {
                        return Err(StarryError::InvalidInput);
                    }
                }
                Ok(0)
            }
            KVM_GET_MSRS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let hdr = (arg as *const KvmMsrsHeader).vm_read(current)?;
                if hdr.nmsrs > 1024 {
                    return Err(StarryError::from(Errno::E2BIG));
                }
                let entries_addr = arg
                    .checked_add(size_of::<KvmMsrsHeader>())
                    .ok_or(StarryError::BadAddress)?;
                let mut entries = if hdr.nmsrs > 0 {
                    vm_load::<KvmMsrEntry>(
                        current,
                        entries_addr as *const KvmMsrEntry,
                        hdr.nmsrs as usize,
                    )?
                } else {
                    Vec::new()
                };
                let processed = {
                    let state = self.vcpu.exec_lock.lock();
                    let mut done = 0usize;
                    for item in &mut entries {
                        item.data = read_guest_msr(&self.vcpu, &state, item.index)?;
                        done += 1;
                    }
                    done
                };
                if !entries.is_empty() {
                    vm_write_slice(current, entries_addr as *mut KvmMsrEntry, &entries)?;
                }
                Ok(processed)
            }
            KVM_SET_MSRS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let hdr = (arg as *const KvmMsrsHeader).vm_read(current)?;
                if hdr.nmsrs > 1024 {
                    return Err(StarryError::from(Errno::E2BIG));
                }
                let entries_addr = arg
                    .checked_add(size_of::<KvmMsrsHeader>())
                    .ok_or(StarryError::BadAddress)?;
                let entries = if hdr.nmsrs > 0 {
                    vm_load::<KvmMsrEntry>(
                        current,
                        entries_addr as *const KvmMsrEntry,
                        hdr.nmsrs as usize,
                    )?
                } else {
                    Vec::new()
                };
                let processed = {
                    let mut state = self.vcpu.exec_lock.lock();
                    let mut done = 0usize;
                    for item in &entries {
                        write_guest_msr(&self.vcpu, &mut state, item.index, item.data)?;
                        done += 1;
                    }
                    done
                };
                Ok(processed)
            }
            KVM_SET_CPUID2 => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let hdr = (arg as *const KvmCpuid2Header).vm_read(current)?;
                if hdr.nent > 512 {
                    return Err(StarryError::from(Errno::E2BIG));
                }
                let entries = if hdr.nent > 0 {
                    let addr = arg
                        .checked_add(size_of::<KvmCpuid2Header>())
                        .ok_or(StarryError::BadAddress)?;
                    vm_load::<KvmCpuidEntry2>(
                        current,
                        addr as *const KvmCpuidEntry2,
                        hdr.nent as usize,
                    )?
                } else {
                    Vec::new()
                };
                self.vcpu.exec_lock.lock().cpuid_entries = entries;
                Ok(0)
            }
            KVM_GET_CPUID2 => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let hdr_ptr = arg as *mut KvmCpuid2Header;
                let mut hdr = (hdr_ptr as *const KvmCpuid2Header).vm_read(current)?;
                let entries = self.vcpu.exec_lock.lock().cpuid_entries.clone();
                let needed = entries.len() as u32;
                if hdr.nent < needed {
                    hdr.nent = needed;
                    hdr_ptr.vm_write(current, hdr)?;
                    return Err(StarryError::from(Errno::E2BIG));
                }
                if !entries.is_empty() {
                    let addr = arg
                        .checked_add(size_of::<KvmCpuid2Header>())
                        .ok_or(StarryError::BadAddress)?;
                    vm_write_slice(current, addr as *mut KvmCpuidEntry2, &entries)?;
                }
                hdr.nent = needed;
                hdr_ptr.vm_write(current, hdr)?;
                Ok(0)
            }
            KVM_GET_LAPIC => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                if !self.vcpu.vm.irq.lock().has_irqchip() {
                    return Err(StarryError::InvalidInput);
                }
                let mut lapic = KvmLapicState::default();
                {
                    let state = self.vcpu.exec_lock.lock();
                    let pa = state.vlapic.virtual_apic_page_addr();
                    // SAFETY: `virtual_apic_page_addr` names the 4 KiB `PhysFrame` owned by `state.vlapic`.
                    let src = unsafe {
                        core::slice::from_raw_parts(
                            phys_to_virt(ax_memory_addr::PhysAddr::from_usize(pa.as_usize()))
                                .as_ptr(),
                            KVM_APIC_REG_SIZE,
                        )
                    };
                    lapic.regs.copy_from_slice(src);
                }
                vm_write_slice(current, arg as *mut u8, &lapic.regs)?;
                Ok(0)
            }
            KVM_SET_LAPIC => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                if !self.vcpu.vm.irq.lock().has_irqchip() {
                    return Err(StarryError::InvalidInput);
                }
                let lapic = (arg as *const KvmLapicState).vm_read(current)?;
                let mut state = self.vcpu.exec_lock.lock();
                let pa = state.vlapic.virtual_apic_page_addr();
                // SAFETY: `virtual_apic_page_addr` names the 4 KiB `PhysFrame` exclusively owned under `exec_lock`.
                let dst = unsafe {
                    core::slice::from_raw_parts_mut(
                        phys_to_virt(ax_memory_addr::PhysAddr::from_usize(pa.as_usize()))
                            .as_mut_ptr(),
                        KVM_APIC_REG_SIZE,
                    )
                };
                dst.copy_from_slice(&lapic.regs);
                // Re-apply SVR via `handle_mmio_write` so software-enable state syncs cleanly.
                let svr = u32::from_le_bytes([
                    lapic.regs[0xf0],
                    lapic.regs[0xf1],
                    lapic.regs[0xf2],
                    lapic.regs[0xf3],
                ]);
                let _ = state.vlapic.handle_mmio_write(
                    X86GuestPhysAddr::from_usize(0xfee0_00f0),
                    X86AccessWidth::Dword,
                    svr as usize,
                );
                Ok(0)
            }
            KVM_GET_MP_STATE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let mp = KvmMpState {
                    mp_state: self.vcpu.mp_state.load(Ordering::Acquire),
                };
                (arg as *mut KvmMpState).vm_write(current, mp)?;
                Ok(0)
            }
            KVM_SET_MP_STATE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let mp = (arg as *const KvmMpState).vm_read(current)?;
                if mp.mp_state > KVM_MP_STATE_SIPI_RECEIVED {
                    return Err(StarryError::InvalidInput);
                }
                self.vcpu.mp_state.store(mp.mp_state, Ordering::Release);
                self.vcpu.kick();
                Ok(0)
            }
            KVM_GET_VCPU_EVENTS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = self.vcpu.exec_lock.lock();
                let mut ev = KvmVcpuEvents {
                    flags: KVM_VCPUEVENT_VALID_NMI_PENDING
                        | KVM_VCPUEVENT_VALID_SIPI_VECTOR
                        | KVM_VCPUEVENT_VALID_SHADOW,
                    sipi_vector: u32::from(self.vcpu.sipi_vector.load(Ordering::Acquire)),
                    ..KvmVcpuEvents::default()
                };
                ev.nmi.pending = self.vcpu.nmi_pending.load(Ordering::Acquire);
                if let Some(irq) = state.reinjection_irq {
                    ev.interrupt.injected = 1;
                    ev.interrupt.nr = irq.vector;
                }
                if let Some(ex) = state.pending_exception {
                    ev.exception.pending = 1;
                    ev.exception.nr = ex.vector;
                    if let Some(code) = ex.error_code {
                        ev.exception.has_error_code = 1;
                        ev.exception.error_code = code;
                    }
                }
                drop(state);
                (arg as *mut KvmVcpuEvents).vm_write(current, ev)?;
                Ok(0)
            }
            KVM_SET_VCPU_EVENTS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let ev = (arg as *const KvmVcpuEvents).vm_read(current)?;
                let mut state = self.vcpu.exec_lock.lock();
                if ev.flags & KVM_VCPUEVENT_VALID_NMI_PENDING != 0 {
                    self.vcpu
                        .nmi_pending
                        .store(ev.nmi.pending, Ordering::Release);
                }
                if ev.flags & KVM_VCPUEVENT_VALID_SIPI_VECTOR != 0 {
                    self.vcpu
                        .sipi_vector
                        .store(ev.sipi_vector as u8, Ordering::Release);
                }
                if ev.interrupt.injected != 0 {
                    state.reinjection_irq = Some(QueuedIrq {
                        vector: ev.interrupt.nr,
                        level_triggered: false,
                        from_apic: false,
                    });
                }
                if ev.exception.injected != 0 || ev.exception.pending != 0 {
                    state.pending_exception = Some(PendingException {
                        vector: ev.exception.nr,
                        error_code: (ev.exception.has_error_code != 0)
                            .then_some(ev.exception.error_code),
                    });
                }
                Ok(0)
            }
            KVM_GET_DEBUGREGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = self.vcpu.exec_lock.lock();
                let (dr6, dr7) = if let Some(svm) = state.cpu.svm_controls() {
                    (svm.image().state.dr6.get(), svm.image().state.dr7.get())
                } else {
                    (0xffff_0ff0, 0x0000_0400)
                };
                let dregs = KvmDebugregs {
                    db: state.debugregs,
                    dr6,
                    dr7,
                    flags: 0,
                    reserved: [0; 9],
                };
                drop(state);
                (arg as *mut KvmDebugregs).vm_write(current, dregs)?;
                Ok(0)
            }
            KVM_SET_DEBUGREGS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let dregs = (arg as *const KvmDebugregs).vm_read(current)?;
                if dregs.flags != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let mut state = self.vcpu.exec_lock.lock();
                state.debugregs = dregs.db;
                if let Some(svm) = state.cpu.svm_controls_mut() {
                    svm.image_mut().state.dr6.set(dregs.dr6);
                    svm.image_mut().state.dr7.set(dregs.dr7);
                }
                Ok(0)
            }
            KVM_X86_GET_MCE_CAP_SUPPORTED => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let cap: u64 = 0x0100_0120; // MCG_SER_P | MCG_CTL_P | 32 banks
                (arg as *mut u64).vm_write(current, cap)?;
                Ok(0)
            }
            KVM_X86_SETUP_MCE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let mcg_cap = (arg as *const u64).vm_read(current)?;
                self.vcpu.exec_lock.lock().mcg_cap = mcg_cap;
                Ok(0)
            }
            KVM_X86_SET_MCE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let _mce = (arg as *const KvmX86Mce).vm_read(current)?;
                Ok(0)
            }
            KVM_TRANSLATE => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let ptr = arg as *mut KvmTranslation;
                let mut req = (ptr as *const KvmTranslation).vm_read(current)?;
                let paging = snapshot_guest_paging(&self.vcpu.exec_lock.lock())?;
                let mem = self.vcpu.vm.memory.lock();
                if let Some(tr) = translate_gva_to_gpa(&mem, &paging, req.linear_address) {
                    req.physical_address = tr.gpa;
                    req.valid = 1;
                    req.writeable = u8::from(tr.writable);
                    req.usermode = u8::from(tr.usermode);
                } else {
                    req.valid = 0;
                }
                drop(mem);
                ptr.vm_write(current, req)?;
                Ok(0)
            }
            KVM_INTERRUPT => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                if self.vcpu.vm.irq.lock().has_irqchip() {
                    return Err(StarryError::InvalidInput);
                }
                let intr = (arg as *const KvmInterrupt).vm_read(current)?;
                if intr.irq > 255 {
                    return Err(StarryError::InvalidInput);
                }
                self.vcpu.irq_queue.lock_irqsave().push_back(QueuedIrq {
                    vector: intr.irq as u8,
                    level_triggered: false,
                    from_apic: false,
                });
                self.vcpu.kick();
                Ok(0)
            }
            KVM_NMI => {
                self.vcpu.enqueue_nmi();
                Ok(0)
            }
            KVM_SMI | KVM_KVMCLOCK_CTRL => Ok(0),
            KVM_SET_SIGNAL_MASK => {
                if arg == 0 {
                    *self.vcpu.sigmask.lock_irqsave() = None;
                    return Ok(0);
                }
                let hdr = (arg as *const KvmSignalMaskHeader).vm_read(current)?;
                if hdr.len != size_of::<SignalSet>() as u32 {
                    return Err(StarryError::InvalidInput);
                }
                let sigset_addr = arg
                    .checked_add(size_of::<KvmSignalMaskHeader>())
                    .ok_or(StarryError::BadAddress)?;
                let raw = (sigset_addr as *const [u8; size_of::<SignalSet>()]).vm_read(current)?;
                let mask = SignalSet::from(kernel_sigset_t {
                    sig: [u64::from_ne_bytes(raw)],
                });
                *self.vcpu.sigmask.lock_irqsave() = Some(mask);
                Ok(0)
            }
            KVM_SET_VAPIC_ADDR => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let _vapic = (arg as *const KvmVapicAddr).vm_read(current)?;
                Ok(0)
            }
            KVM_SET_GUEST_DEBUG => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let _dbg = (arg as *const KvmGuestDebug).vm_read(current)?;
                Ok(0)
            }
            KVM_SET_TSC_KHZ => {
                let khz = if arg == 0 {
                    self.vcpu.vm.tsc_khz.load(Ordering::Acquire)
                } else {
                    u32::try_from(arg).map_err(|_| StarryError::InvalidInput)?
                };
                self.vcpu.vm.tsc_khz.store(khz, Ordering::Release);
                Ok(0)
            }
            KVM_GET_TSC_KHZ => Ok(self.vcpu.vm.tsc_khz.load(Ordering::Acquire) as usize),
            KVM_ENABLE_CAP => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let cap = (arg as *const KvmEnableCap).vm_read(current)?;
                if cap.flags != 0 {
                    return Err(StarryError::InvalidInput);
                }
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

// --- Core KVM_RUN execution loop ---

fn vcpu_run_loop(vcpu: &Arc<KvmVcpu>, current: &UserTaskRef) -> StarryResult<usize> {
    if vcpu.vm.backend != Backend::Svm {
        return Err(StarryError::OperationNotSupported);
    }

    vcpu.stats.note_run_ioctl();
    let mut state = vcpu.exec_lock.lock();
    let mut run = vcpu.run_arena.read_run();

    // Apply any `kvm_dirty_regs` written by QEMU into `sync_regs`.
    if run.kvm_dirty_regs != 0 {
        let sync = run.read_sync_regs();
        if run.kvm_dirty_regs & KVM_SYNC_X86_REGS != 0 {
            state.pending_io = None;
            import_kvm_regs(&mut state, &sync.regs);
        }
        if run.kvm_dirty_regs & KVM_SYNC_X86_SREGS != 0 {
            import_kvm_sregs(vcpu, &mut state, &sync.sregs)?;
        }
        run.kvm_dirty_regs = 0;
    }
    if !vcpu.vm.irq.lock().has_irqchip() {
        state.cr8 = run.cr8 & 0xf;
    }

    // Complete any deferred userspace PIO IN, MMIO Read, or MMIO RMW Read from the previous exit
    // BEFORE checking `immediate_exit` (matching Linux `kvm_arch_vcpu_ioctl_run`), so a `SIG_IPI`
    // setting `immediate_exit = 1` during an MMIO read never strands or corrupts `pending_io`.
    if let Some(pending) = state.pending_io.take()
        && let Some(exit_code_to_user) =
            complete_pending_userspace_io(vcpu, &mut state, &mut run, pending)?
    {
        publish_exit_metadata(vcpu, &state, &mut run, exit_code_to_user);
        vcpu.run_arena.write_run(&run);
        return Ok(0);
    }

    if run.immediate_exit != 0 {
        publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_INTR);
        vcpu.run_arena.write_run(&run);
        return Err(StarryError::InterruptedNoRestart);
    }

    loop {
        if current.interrupted() || vcpu.run_arena.immediate_exit() {
            publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_INTR);
            vcpu.run_arena.write_run(&run);
            return Err(StarryError::InterruptedNoRestart);
        }

        // Handle MP states (`UNINITIALIZED`, `INIT_RECEIVED`, `SIPI_RECEIVED`, `HALTED`).
        match vcpu.mp_state.load(Ordering::Acquire) {
            KVM_MP_STATE_SIPI_RECEIVED => {
                let vec = vcpu.sipi_vector.load(Ordering::Acquire);
                apply_sipi_entry(vcpu, &mut state, vec)?;
                let _ = vcpu.mp_state.compare_exchange(
                    KVM_MP_STATE_SIPI_RECEIVED,
                    KVM_MP_STATE_RUNNABLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            KVM_MP_STATE_UNINITIALIZED | KVM_MP_STATE_INIT_RECEIVED => {
                drop(state);
                let sleep_res = vcpu.sleep_for_sipi(current);
                state = vcpu.exec_lock.lock();
                if let Err(err) = sleep_res {
                    if matches!(
                        err,
                        StarryError::Interrupted | StarryError::InterruptedNoRestart
                    ) {
                        publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_INTR);
                        vcpu.run_arena.write_run(&run);
                        return Err(StarryError::InterruptedNoRestart);
                    }
                    return Err(err);
                }
                continue;
            }
            KVM_MP_STATE_HALTED => {
                let has_irqchip = vcpu.vm.irq.lock().has_irqchip();
                if !has_irqchip {
                    publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_HLT);
                    vcpu.run_arena.write_run(&run);
                    return Ok(0);
                }
                let rflags_if = state
                    .cpu
                    .svm_controls()
                    .is_some_and(|svm| svm.image().state.rflags.get() & RFLAGS_IF != 0);
                // Clear `wake_pending` before evaluating `should_wake_from_halt` so any
                // concurrent `vcpu.kick()` (e.g. from the vLAPIC hard-timer callback) arriving
                // after this check is guaranteed to remain latched for `sleep_for_halt_wakeup`.
                vcpu.wake_pending.store(false, Ordering::Release);
                if should_wake_from_halt(vcpu, &mut state, has_irqchip, rflags_if) {
                    let _ = vcpu.mp_state.compare_exchange(
                        KVM_MP_STATE_HALTED,
                        KVM_MP_STATE_RUNNABLE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                } else {
                    drop(state);
                    let sleep_start = stats::now_ns();
                    let sleep_res = vcpu.sleep_for_halt_wakeup(current, rflags_if);
                    vcpu.stats.note_halt_sleep(sleep_start);
                    state = vcpu.exec_lock.lock();
                    if let Err(err) = sleep_res {
                        if matches!(
                            err,
                            StarryError::Interrupted | StarryError::InterruptedNoRestart
                        ) {
                            publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_INTR);
                            vcpu.run_arena.write_run(&run);
                            return Err(StarryError::InterruptedNoRestart);
                        }
                        return Err(err);
                    }
                    continue;
                }
            }
            _ => {}
        }

        let npt_root = vcpu.vm.memory.lock().root_paddr().as_usize() as u64;
        let has_irqchip = vcpu.vm.irq.lock().has_irqchip();

        // Check userspace `request_interrupt_window` when not using in-kernel irqchip.
        if !has_irqchip && run.request_interrupt_window != 0 && can_inject_external_irq(&state) {
            publish_exit_metadata(vcpu, &state, &mut run, KVM_EXIT_IRQ_WINDOW_OPEN);
            vcpu.run_arena.write_run(&run);
            return Ok(0);
        }

        vcpu.kick_requested.store(false, Ordering::Release);
        prepare_svm_entry(vcpu, &mut state, npt_root, has_irqchip, &run)?;

        let Some(svm_exit) = execute_one_guest_window(vcpu, &mut state)? else {
            // `VMRUN` was not entered because a concurrent `vcpu.kick()` or
            // `immediate_exit` arrived after `prepare_svm_entry`. Roll back any
            // staged `EVENTINJ` payload (since hardware never copied it to
            // `EXITINTINFO`) and re-run the loop immediately.
            rollback_unentered_injection(vcpu, &mut state);
            continue;
        };

        // Rescue any injected or in-flight IDT event interrupted before hardware delivery.
        recover_interrupted_injection(vcpu, &mut state);

        if let Some(exit_code_to_user) =
            handle_svm_exit(vcpu, &mut state, &mut run, svm_exit, has_irqchip)?
        {
            publish_exit_metadata(vcpu, &state, &mut run, exit_code_to_user);
            vcpu.run_arena.write_run(&run);
            return Ok(0);
        }
    }
}

fn execute_one_guest_window(
    vcpu: &KvmVcpu,
    state: &mut KvmVcpuState,
) -> StarryResult<Option<SvmExitInfo>> {
    let _irq_guard = IrqSaveGuard::new();
    let cpu_id = ax_runtime::hal::percpu::this_cpu_id();
    // Dekker store-load pair with `KvmVcpu::kick`: publish `running_host_cpu` with
    // `SeqCst` before checking `kick_requested`.
    vcpu.running_host_cpu.store(cpu_id as i32, Ordering::SeqCst);
    if vcpu.kick_requested.load(Ordering::SeqCst) || vcpu.run_arena.immediate_exit() {
        vcpu.running_host_cpu.store(-1, Ordering::Release);
        return Ok(None);
    }
    let prev_uid = swap_current_cpu_vcpu_uid(cpu_id, vcpu.uid);
    let obs_tlb_gen = vcpu.vm.tlb_generation.load(Ordering::Acquire);
    let need_tlb_flush = prev_uid != vcpu.uid
        || state.last_host_cpu != (cpu_id as i32)
        || state.last_tlb_gen != obs_tlb_gen
        || state.force_tlb_flush;
    let (svm_tlb, svm_clean) = if need_tlb_flush {
        (VmcbTlbControl::FlushAll, VmcbCleanBits::empty())
    } else {
        (
            VmcbTlbControl::DoNothing,
            VmcbCleanBits::IOPM | VmcbCleanBits::ASID | VmcbCleanBits::NP,
        )
    };
    state.last_host_cpu = cpu_id as i32;
    state.last_tlb_gen = obs_tlb_gen;
    state.force_tlb_flush = false;
    let entry_ns = vcpu.stats.note_entry();
    if let Err(err) = with_current_cpu_enabled(|_, percpu, _| {
        // SAFETY: `percpu` is enabled on `cpu_id` and `_irq_guard` masks local IRQs
        // across the complete `bind_on_percpu -> run_with_svm_tlb -> unbind` window.
        unsafe {
            state
                .cpu
                .bind_on_percpu(percpu)
                .map_err(|_| StarryError::OperationNotSupported)
        }
    }) {
        vcpu.running_host_cpu.store(-1, Ordering::Release);
        return Err(err);
    }
    // SAFETY: `state.cpu` is bound to `cpu_id` with local IRQs disabled (`_irq_guard`).
    // `need_tlb_flush` forces `FlushAll` and empty `clean_bits` whenever `tlb_generation`
    // changed, `g_pat`/sregs were reloaded, or another vCPU ran on `cpu_id`.
    let run_res = unsafe {
        let res = state.cpu.run_with_svm_tlb(svm_tlb, svm_clean);
        let _ = state.cpu.unbind();
        res
    };
    vcpu.running_host_cpu.store(-1, Ordering::Release);
    match run_res {
        Ok(CpuVmExit::Svm(info)) => {
            vcpu.stats.note_exit(entry_ns, info.exit_code);
            Ok(Some(info))
        }
        _ => Err(StarryError::InvalidInput),
    }
}

fn prepare_svm_entry(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    npt_root: u64,
    has_irqchip: bool,
    run: &KvmRun,
) -> StarryResult {
    // Drain expired vLAPIC timer edge into `irq_queue`.
    if let Some(timer_vec) = state.vlapic.take_pending_timer_interrupt() {
        vcpu.enqueue_apic_interrupt(timer_vec, false);
    }

    let can_inject_irq = can_inject_external_irq(state);
    let mut event_inj: u32 = 0;
    let mut event_err: u32 = 0;
    let mut need_irq_window = !has_irqchip && run.request_interrupt_window != 0;
    state.injected_irq = None;

    if let Some(ex) = state.pending_exception.take() {
        event_inj = EVENTINJ_VALID | EVENTINJ_TYPE_EXCP | u32::from(ex.vector);
        if let Some(code) = ex.error_code {
            event_inj |= EVENTINJ_ERROR_VALID;
            event_err = code;
        }
    } else if vcpu
        .nmi_pending
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n > 0).then(|| n - 1)
        })
        .is_ok()
    {
        event_inj = EVENTINJ_VALID | EVENTINJ_TYPE_NMI | 2;
    } else if let Some(reinj) = state.reinjection_irq.take() {
        if can_inject_irq {
            event_inj = EVENTINJ_VALID | EVENTINJ_TYPE_INTR | u32::from(reinj.vector);
            state.injected_irq = Some(reinj);
        } else {
            state.reinjection_irq = Some(reinj);
            need_irq_window = true;
        }
    } else if can_inject_irq {
        let next_irq = pop_deliverable_irq(vcpu, state, has_irqchip);
        if let Some(irq) = next_irq {
            if irq.from_apic {
                state
                    .vlapic
                    .accept_interrupt(irq.vector, irq.level_triggered);
            }
            event_inj = EVENTINJ_VALID | EVENTINJ_TYPE_INTR | u32::from(irq.vector);
            state.injected_irq = Some(irq);
        } else if !vcpu.irq_queue.lock_irqsave().is_empty() {
            need_irq_window = true;
        }
    } else if !vcpu.irq_queue.lock_irqsave().is_empty() {
        need_irq_window = true;
    }

    let svm = state
        .cpu
        .svm_controls_mut()
        .ok_or(StarryError::OperationNotSupported)?;
    let img = svm.image_mut();
    img.control.nested_cr3.set(npt_root);
    img.control
        .nested_ctl
        .set(VmcbNestedControl::NP_ENABLE.bits());
    img.control.guest_asid.set(vcpu.guest_asid);
    img.state.efer.set(img.state.efer.get() | EFER_SVME);
    img.control.event_inj.set(event_inj);
    img.control.event_inj_err.set(event_err);

    if need_irq_window && event_inj == 0 {
        img.control.int_control.set(
            SVM_INT_CTL_V_INTR_MASKING
                | SVM_INT_CTL_V_IRQ
                | SVM_INT_CTL_V_INTR_PRIO_MASK
                | SVM_INT_CTL_V_IGN_TPR
                | (state.cr8 as u32 & 0xf),
        );
        img.control.set_intercept(SvmIntercept::Vintr, true);
    } else {
        img.control
            .int_control
            .set(SVM_INT_CTL_V_INTR_MASKING | (state.cr8 as u32 & 0xf));
        img.control.set_intercept(SvmIntercept::Vintr, false);
    }
    Ok(())
}

fn pop_deliverable_irq(
    vcpu: &Arc<KvmVcpu>,
    state: &KvmVcpuState,
    has_irqchip: bool,
) -> Option<QueuedIrq> {
    {
        let mut q = vcpu.irq_queue.lock_irqsave();
        if let Some(pos) = q
            .iter()
            .position(|item| !item.from_apic || state.vlapic.can_accept_interrupt(item.vector))
        {
            return q.remove(pos);
        }
    }
    if has_irqchip
        && vcpu.vcpu_id == vcpu.vm.boot_cpu_id.load(Ordering::Acquire)
        && let Some(pic_vec) = vcpu.vm.irq.lock().pop_pending_pic_vector()
    {
        return Some(QueuedIrq {
            vector: pic_vec,
            level_triggered: false,
            from_apic: false,
        });
    }
    None
}

fn can_inject_external_irq(state: &KvmVcpuState) -> bool {
    let Some(svm) = state.cpu.svm_controls() else {
        return false;
    };
    let img = svm.image();
    (img.state.rflags.get() & RFLAGS_IF != 0)
        && (img.control.int_state.get() & SVM_INT_STATE_SHADOW == 0)
}

fn rollback_unentered_injection(vcpu: &Arc<KvmVcpu>, state: &mut KvmVcpuState) {
    let prev_injected_irq = state.injected_irq.take();
    let Some(svm) = state.cpu.svm_controls_mut() else {
        return;
    };
    let event_inj = svm.image().control.event_inj.get();
    let event_err = svm.image().control.event_inj_err.get();
    svm.image_mut().control.event_inj.set(0);
    svm.image_mut().control.event_inj_err.set(0);
    if event_inj & EVENTINJ_VALID == 0 {
        return;
    }
    let vector = (event_inj & 0xff) as u8;
    let err_valid = event_inj & EVENTINJ_ERROR_VALID != 0;
    match event_inj & EVENTINJ_TYPE_MASK {
        EVENTINJ_TYPE_INTR => {
            state.reinjection_irq = Some(prev_injected_irq.unwrap_or(QueuedIrq {
                vector,
                level_triggered: false,
                from_apic: false,
            }));
        }
        EVENTINJ_TYPE_NMI => {
            vcpu.enqueue_nmi();
        }
        EVENTINJ_TYPE_EXCP => {
            state.pending_exception = Some(PendingException {
                vector,
                error_code: err_valid.then_some(event_err),
            });
        }
        _ => {}
    }
}

fn recover_interrupted_injection(vcpu: &Arc<KvmVcpu>, state: &mut KvmVcpuState) {
    let Some(svm) = state.cpu.svm_controls_mut() else {
        return;
    };
    state.cr8 = u64::from(svm.image().control.int_control.get() & 0xf);
    let exit_int = svm.image().control.exit_int_info.get();
    let exit_int_err = svm.image().control.exit_int_info_err.get();
    svm.image_mut().control.exit_int_info.set(0);
    svm.image_mut().control.exit_int_info_err.set(0);

    let prev_injected_irq = state.injected_irq.take();
    if exit_int & EVENTINJ_VALID == 0 {
        return;
    }

    let vector = (exit_int & 0xff) as u8;
    let err_valid = exit_int & EVENTINJ_ERROR_VALID != 0;
    match exit_int & EVENTINJ_TYPE_MASK {
        EVENTINJ_TYPE_INTR => {
            state.reinjection_irq = Some(prev_injected_irq.unwrap_or(QueuedIrq {
                vector,
                level_triggered: false,
                from_apic: false,
            }));
        }
        EVENTINJ_TYPE_NMI => {
            vcpu.enqueue_nmi();
        }
        EVENTINJ_TYPE_EXCP => {
            if vector == 2 {
                vcpu.enqueue_nmi();
            } else if vector != 14 {
                // Match Linux `svm_complete_interrupts`: `#PF` (14) is regenerated
                // cleanly with an authoritative `CR2` when the faulting instruction
                // re-executes, whereas all other intercepted exceptions must be
                // explicitly re-injected.
                state.pending_exception = Some(PendingException {
                    vector,
                    error_code: err_valid.then_some(exit_int_err),
                });
            }
        }
        EVENTINJ_TYPE_SOFT => {
            // Re-executing the software interrupt instruction regenerates it when
            // `RIP` still points to the instruction; nothing extra to queue.
        }
        _ => {}
    }
}

// --- VM-Exit dispatcher ---

fn handle_svm_exit(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    run: &mut KvmRun,
    exit: SvmExitInfo,
    has_irqchip: bool,
) -> StarryResult<Option<u32>> {
    let code = match exit.exit_code {
        Ok(c) => c,
        Err(raw) => {
            run.write_payload(&KvmExitHw {
                hardware_exit_reason: raw,
            });
            return Ok(Some(KVM_EXIT_UNKNOWN));
        }
    };

    match code {
        SvmExitCode::Intr | SvmExitCode::Nmi | SvmExitCode::Smi | SvmExitCode::Vintr => {
            if code == SvmExitCode::Vintr && !has_irqchip && run.request_interrupt_window != 0 {
                return Ok(Some(KVM_EXIT_IRQ_WINDOW_OPEN));
            }
            Ok(None)
        }
        SvmExitCode::Invalid | SvmExitCode::Busy => {
            run.write_payload(&KvmExitFailEntry {
                hardware_entry_failure_reason: u64::MAX,
                cpu: vcpu.vcpu_id,
                pad: 0,
            });
            Ok(Some(KVM_EXIT_FAIL_ENTRY))
        }
        SvmExitCode::Shutdown => Ok(Some(KVM_EXIT_SHUTDOWN)),
        SvmExitCode::Hlt => {
            advance_svm_rip(state, exit, 1);
            if has_irqchip {
                let _ = vcpu.mp_state.compare_exchange(
                    KVM_MP_STATE_RUNNABLE,
                    KVM_MP_STATE_HALTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                Ok(None)
            } else {
                Ok(Some(KVM_EXIT_HLT))
            }
        }
        SvmExitCode::Cpuid => {
            emulate_cpuid(state, exit)?;
            Ok(None)
        }
        SvmExitCode::Msr => {
            emulate_msr(vcpu, state, exit)?;
            Ok(None)
        }
        SvmExitCode::Xsetbv => {
            let ecx = state.cpu.registers().rcx as u32;
            let val = (state.cpu.registers().rax & 0xffff_ffff) | (state.cpu.registers().rdx << 32);
            if ecx == 0 && state.cpu.extended_state_mut().set_xcr0(val).is_ok() {
                advance_svm_rip(state, exit, 3);
            } else {
                state.pending_exception = Some(PendingException {
                    vector: 13, // #GP(0)
                    error_code: Some(0),
                });
            }
            Ok(None)
        }
        SvmExitCode::Wbinvd | SvmExitCode::Invd => {
            advance_svm_rip(state, exit, 2);
            Ok(None)
        }
        SvmExitCode::Monitor | SvmExitCode::Mwait | SvmExitCode::MwaitConditional => {
            advance_svm_rip(state, exit, 3);
            Ok(None)
        }
        SvmExitCode::Vmmcall => {
            advance_svm_rip(state, exit, 3);
            state.cpu.registers_mut().rax = (-1000i64) as u64; // -KVM_ENOSYS
            Ok(None)
        }
        SvmExitCode::Vmrun
        | SvmExitCode::Vmload
        | SvmExitCode::Vmsave
        | SvmExitCode::Stgi
        | SvmExitCode::Clgi
        | SvmExitCode::Skinit => {
            state.pending_exception = Some(PendingException {
                vector: 6, // #UD
                error_code: None,
            });
            Ok(None)
        }
        SvmExitCode::Ioio => handle_ioio_exit(vcpu, state, run, exit),
        SvmExitCode::Npf => handle_npf_exit(vcpu, state, run, exit),
        _ => {
            let mut internal = KvmExitInternal {
                suberror: KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON,
                ndata: 3,
                ..KvmExitInternal::default()
            };
            internal.data[0] = exit.exit_info_1;
            internal.data[1] = exit.exit_info_2;
            internal.data[2] = exit.guest_rip;
            run.write_payload(&internal);
            Ok(Some(KVM_EXIT_INTERNAL_ERROR))
        }
    }
}

fn handle_ioio_exit(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    run: &mut KvmRun,
    exit: SvmExitInfo,
) -> StarryResult<Option<u32>> {
    let info1 = exit.exit_info_1;
    let is_in = (info1 & 1) != 0;
    let is_str = (info1 & (1 << 2)) != 0;
    let is_rep = (info1 & (1 << 3)) != 0;
    let size: u8 = if info1 & (1 << 4) != 0 {
        1
    } else if info1 & (1 << 5) != 0 {
        2
    } else {
        4
    };
    let addr_bits: u8 = if info1 & (1 << 7) != 0 {
        16
    } else if info1 & (1 << 8) != 0 {
        32
    } else {
        64
    };
    let port = ((info1 >> 16) & 0xffff) as u16;
    // In AMD SVM, `exit_info_2` on `VMEXIT_IOIO` always holds the next sequential RIP!
    let next_rip = if exit.exit_info_2 != 0 {
        exit.exit_info_2
    } else if exit.guest_next_rip != 0 {
        exit.guest_next_rip
    } else {
        exit.guest_rip + 1
    };

    if !is_str {
        if is_in {
            let pio_val = vcpu.vm.irq.lock().try_handle_pio_read(port, size as usize);
            if let Some(val) = pio_val {
                merge_rax_pio(state, size, val);
                set_svm_rip(state, next_rip);
                return Ok(None);
            }
            state.pending_io = Some(PendingUserspaceIo::PioInScalar { size, next_rip });
            run.write_payload(&KvmExitIo {
                direction: KVM_EXIT_IO_IN,
                size,
                port,
                count: 1,
                data_offset: (KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K) as u64,
            });
            return Ok(Some(KVM_EXIT_IO));
        } else {
            let val = read_rax_pio(state, size);
            let matched_efd =
                vcpu.vm
                    .irq
                    .lock()
                    .match_ioeventfd(true, u64::from(port), size as usize, val);
            if let Some(efd) = matched_efd {
                efd.signal_kernel_saturating(1);
                set_svm_rip(state, next_rip);
                if ax_runtime::hal::cpu_num() <= 1 {
                    crate::task::yield_now();
                }
                return Ok(None);
            }
            if vcpu
                .vm
                .irq
                .lock()
                .try_handle_pio_write(port, size as usize, val)
            {
                set_svm_rip(state, next_rip);
                return Ok(None);
            }
            let bytes = val.to_le_bytes();
            vcpu.run_arena.write_pio_data(0, &bytes[..size as usize])?;
            set_svm_rip(state, next_rip);
            run.write_payload(&KvmExitIo {
                direction: KVM_EXIT_IO_OUT,
                size,
                port,
                count: 1,
                data_offset: (KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K) as u64,
            });
            return Ok(Some(KVM_EXIT_IO));
        }
    }

    // String PIO (`INS` / `OUTS`), handled one datum at a time for clean page boundaries.
    let addr_mask = match addr_bits {
        16 => 0xffff,
        32 => 0xffff_ffff,
        _ => u64::MAX,
    };
    if is_rep && (state.cpu.registers().rcx & addr_mask) == 0 {
        set_svm_rip(state, next_rip);
        return Ok(None);
    }

    let paging = snapshot_guest_paging(state)?;
    let rflags = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?
        .image()
        .state
        .rflags
        .get();
    let step: i64 = if rflags & (1 << 10) != 0 {
        -(size as i64)
    } else {
        size as i64
    };
    let mode64 = (paging.efer & EFER_LMA != 0) && paging.cs_l;

    if is_in {
        let gva = (if mode64 { 0 } else { paging.es_base })
            .wrapping_add(state.cpu.registers().rdi & addr_mask);
        let Some(tr) = translate_gva_to_gpa(&vcpu.vm.memory.lock(), &paging, gva) else {
            state.pending_exception = Some(PendingException {
                vector: 14,
                error_code: Some(0x2),
            });
            return Ok(None);
        };
        state.pending_io = Some(PendingUserspaceIo::PioInString {
            size,
            dst_gpa: tr.gpa,
            step,
            rep: is_rep,
            next_rip,
        });
        run.write_payload(&KvmExitIo {
            direction: KVM_EXIT_IO_IN,
            size,
            port,
            count: 1,
            data_offset: (KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K) as u64,
        });
        Ok(Some(KVM_EXIT_IO))
    } else {
        let seg_num = ((info1 >> 10) & 0x7) as u8;
        let seg_base = if mode64 {
            match seg_num {
                4 => paging.fs_base,
                5 => paging.gs_base,
                _ => 0,
            }
        } else {
            match seg_num {
                0 => paging.es_base,
                1 => paging.cs_base,
                2 => paging.ss_base,
                4 => paging.fs_base,
                5 => paging.gs_base,
                _ => paging.ds_base,
            }
        };
        let gva = seg_base.wrapping_add(state.cpu.registers().rsi & addr_mask);
        let mut buf = [0u8; 4];
        {
            let mem = vcpu.vm.memory.lock();
            let Some(tr) = translate_gva_to_gpa(&mem, &paging, gva) else {
                state.pending_exception = Some(PendingException {
                    vector: 14,
                    error_code: Some(0),
                });
                return Ok(None);
            };
            if !mem.read_gpa(tr.gpa, &mut buf[..size as usize]) {
                return Err(StarryError::InvalidInput);
            }
        }
        vcpu.run_arena.write_pio_data(0, &buf[..size as usize])?;
        let regs = state.cpu.registers_mut();
        regs.rsi = regs.rsi.wrapping_add(step as u64);
        if is_rep {
            regs.rcx = regs.rcx.wrapping_sub(1);
            if (regs.rcx & addr_mask) == 0 {
                set_svm_rip(state, next_rip);
            }
        } else {
            set_svm_rip(state, next_rip);
        }
        run.write_payload(&KvmExitIo {
            direction: KVM_EXIT_IO_OUT,
            size,
            port,
            count: 1,
            data_offset: (KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K) as u64,
        });
        Ok(Some(KVM_EXIT_IO))
    }
}

fn handle_npf_exit(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    run: &mut KvmRun,
    exit: SvmExitInfo,
) -> StarryResult<Option<u32>> {
    let gpa = exit.exit_info_2;
    let paging = snapshot_guest_paging(state)?;
    let mut insn_buf = [0u8; 15];
    let hw_len = {
        let svm = state
            .cpu
            .svm_controls()
            .ok_or(StarryError::OperationNotSupported)?;
        let len = (svm.image().control.insn_len.get() as usize).min(15);
        if len > 0 {
            for (i, slot) in insn_buf.iter_mut().enumerate().take(len) {
                *slot = svm.image().control.insn_bytes[i].get();
            }
        }
        len
    };

    let decoded = {
        let mem = vcpu.vm.memory.lock();
        let valid_len = if hw_len > 0 {
            hw_len
        } else {
            fetch_instruction_bytes(&mem, &paging, exit.guest_rip, &mut insn_buf)
        };
        let gprs = export_arch_gprs(state);
        let rflags = state
            .cpu
            .svm_controls()
            .ok_or(StarryError::OperationNotSupported)?
            .image()
            .state
            .rflags
            .get();
        decode_mmio_instruction(&insn_buf[..valid_len], &paging, &mem, &gprs, rflags)
    };

    let Some(decoded) = decoded else {
        let mut internal = KvmExitInternal {
            suberror: KVM_INTERNAL_ERROR_EMULATION,
            ndata: 3,
            ..KvmExitInternal::default()
        };
        internal.data[0] = gpa;
        internal.data[1] = exit.guest_rip;
        internal.data[2] = u64::from_le_bytes([
            insn_buf[0],
            insn_buf[1],
            insn_buf[2],
            insn_buf[3],
            insn_buf[4],
            insn_buf[5],
            insn_buf[6],
            insn_buf[7],
        ]);
        run.write_payload(&internal);
        return Ok(Some(KVM_EXIT_INTERNAL_ERROR));
    };

    match decoded {
        DecodedMmio::Read {
            len,
            insn_len,
            completion,
        } => {
            let has_irqchip = vcpu.vm.irq.lock().has_irqchip();
            if has_irqchip && (0xfee0_0000..0xfee0_1000).contains(&gpa) {
                let width = access_width_from_len(len);
                let val = state
                    .vlapic
                    .handle_mmio_read(X86GuestPhysAddr::from_usize(gpa as usize), width)
                    .unwrap_or(0) as u64;
                finish_in_kernel_mmio_read(vcpu, state, completion, val, insn_len)?;
                return Ok(None);
            }
            let ioapic_val = vcpu.vm.irq.lock().try_handle_ioapic_read(gpa, len as usize);
            if let Some(val) = ioapic_val {
                finish_in_kernel_mmio_read(vcpu, state, completion, val, insn_len)?;
                return Ok(None);
            }

            state.pending_io = Some(PendingUserspaceIo::MmioRead {
                len,
                insn_len,
                completion,
            });
            run.write_payload(&KvmExitMmio {
                phys_addr: gpa,
                data: [0; 8],
                len: u32::from(len),
                is_write: 0,
                pad: [0; 3],
            });
            Ok(Some(KVM_EXIT_MMIO))
        }
        DecodedMmio::Write {
            len,
            data,
            insn_len,
            string_advance,
        } => {
            let matched_efd = vcpu
                .vm
                .irq
                .lock()
                .match_ioeventfd(false, gpa, len as usize, data);
            if let Some(efd) = matched_efd {
                efd.signal_kernel_saturating(1);
                finish_mmio_write_advance(state, string_advance, insn_len)?;
                if ax_runtime::hal::cpu_num() <= 1 {
                    crate::task::yield_now();
                }
                return Ok(None);
            }

            let has_irqchip = vcpu.vm.irq.lock().has_irqchip();
            if has_irqchip && (0xfee0_0000..0xfee0_1000).contains(&gpa) {
                handle_vlapic_mmio_write(vcpu, state, gpa, len, data);
                finish_mmio_write_advance(state, string_advance, insn_len)?;
                return Ok(None);
            }
            if vcpu
                .vm
                .irq
                .lock()
                .try_handle_ioapic_write(gpa, len as usize, data)
            {
                finish_mmio_write_advance(state, string_advance, insn_len)?;
                return Ok(None);
            }

            finish_mmio_write_advance(state, string_advance, insn_len)?;
            run.write_payload(&KvmExitMmio {
                phys_addr: gpa,
                data: data.to_le_bytes(),
                len: u32::from(len),
                is_write: 1,
                pad: [0; 3],
            });
            Ok(Some(KVM_EXIT_MMIO))
        }
        DecodedMmio::Rmw { len, insn_len, op } => {
            let has_irqchip = vcpu.vm.irq.lock().has_irqchip();
            if has_irqchip && (0xfee0_0000..0xfee0_1000).contains(&gpa) {
                let width = access_width_from_len(len);
                let old_val = state
                    .vlapic
                    .handle_mmio_read(X86GuestPhysAddr::from_usize(gpa as usize), width)
                    .unwrap_or(0) as u64;
                let new_val = finish_mmio_rmw_compute(state, op, old_val, len, insn_len)?;
                handle_vlapic_mmio_write(vcpu, state, gpa, len, new_val);
                return Ok(None);
            }
            let ioapic_old = vcpu.vm.irq.lock().try_handle_ioapic_read(gpa, len as usize);
            if let Some(old_val) = ioapic_old {
                let new_val = finish_mmio_rmw_compute(state, op, old_val, len, insn_len)?;
                let _ = vcpu
                    .vm
                    .irq
                    .lock()
                    .try_handle_ioapic_write(gpa, len as usize, new_val);
                return Ok(None);
            }

            state.pending_io = Some(PendingUserspaceIo::MmioRmwRead {
                gpa,
                len,
                insn_len,
                op,
            });
            run.write_payload(&KvmExitMmio {
                phys_addr: gpa,
                data: [0; 8],
                len: u32::from(len),
                is_write: 0,
                pad: [0; 3],
            });
            Ok(Some(KVM_EXIT_MMIO))
        }
    }
}

fn finish_in_kernel_mmio_read(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    completion: MmioReadCompletion,
    val: u64,
    insn_len: u8,
) -> StarryResult {
    let mut gprs = export_arch_gprs(state);
    let svm = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?;
    let mut rflags = svm.image().state.rflags.get();
    let mut rip = svm.image().state.rip.get();
    {
        let mem = vcpu.vm.memory.lock();
        apply_mmio_read_completion(
            completion,
            val,
            insn_len,
            &mut gprs,
            &mut rflags,
            &mut rip,
            &mem,
        );
    }
    import_arch_gprs(state, &gprs);
    state
        .cpu
        .svm_controls_mut()
        .ok_or(StarryError::OperationNotSupported)?
        .image_mut()
        .state
        .rflags
        .set(rflags);
    set_svm_rip(state, rip);
    Ok(())
}

fn finish_mmio_write_advance(
    state: &mut KvmVcpuState,
    string_advance: Option<StringAdvance>,
    insn_len: u8,
) -> StarryResult {
    let mut gprs = export_arch_gprs(state);
    let mut rip = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?
        .image()
        .state
        .rip
        .get();
    apply_string_write_advance(string_advance, insn_len, &mut gprs, &mut rip);
    import_arch_gprs(state, &gprs);
    set_svm_rip(state, rip);
    Ok(())
}

fn finish_mmio_rmw_compute(
    state: &mut KvmVcpuState,
    op: MmioRmwOp,
    old_val: u64,
    len: u8,
    insn_len: u8,
) -> StarryResult<u64> {
    let mut gprs = export_arch_gprs(state);
    let svm = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?;
    let mut rflags = svm.image().state.rflags.get();
    let mut rip = svm.image().state.rip.get();
    let new_val =
        apply_mmio_rmw_completion(op, old_val, len, insn_len, &mut gprs, &mut rflags, &mut rip);
    import_arch_gprs(state, &gprs);
    state
        .cpu
        .svm_controls_mut()
        .ok_or(StarryError::OperationNotSupported)?
        .image_mut()
        .state
        .rflags
        .set(rflags);
    set_svm_rip(state, rip);
    Ok(new_val)
}

fn complete_pending_userspace_io(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    run: &mut KvmRun,
    pending: PendingUserspaceIo,
) -> StarryResult<Option<u32>> {
    match pending {
        PendingUserspaceIo::PioInScalar { size, next_rip } => {
            let mut buf = [0u8; 8];
            vcpu.run_arena.read_pio_data(0, &mut buf[..size as usize])?;
            merge_rax_pio(state, size, u64::from_le_bytes(buf));
            set_svm_rip(state, next_rip);
            Ok(None)
        }
        PendingUserspaceIo::PioInString {
            size,
            dst_gpa,
            step,
            rep,
            next_rip,
        } => {
            let mut buf = [0u8; 4];
            vcpu.run_arena.read_pio_data(0, &mut buf[..size as usize])?;
            let _ = vcpu
                .vm
                .memory
                .lock()
                .write_gpa(dst_gpa, &buf[..size as usize]);
            let regs = state.cpu.registers_mut();
            regs.rdi = regs.rdi.wrapping_add(step as u64);
            if rep {
                regs.rcx = regs.rcx.wrapping_sub(1);
                if regs.rcx == 0 {
                    set_svm_rip(state, next_rip);
                }
            } else {
                set_svm_rip(state, next_rip);
            }
            Ok(None)
        }
        PendingUserspaceIo::MmioRead {
            len,
            insn_len,
            completion,
        } => {
            let mmio: KvmExitMmio = run.read_payload();
            let mut bytes = [0u8; 8];
            let copy_len = (len as usize).min(8);
            bytes[..copy_len].copy_from_slice(&mmio.data[..copy_len]);
            finish_in_kernel_mmio_read(
                vcpu,
                state,
                completion,
                u64::from_le_bytes(bytes),
                insn_len,
            )?;
            Ok(None)
        }
        PendingUserspaceIo::MmioRmwRead {
            gpa,
            len,
            insn_len,
            op,
        } => {
            let mmio: KvmExitMmio = run.read_payload();
            let mut bytes = [0u8; 8];
            let copy_len = (len as usize).min(8);
            bytes[..copy_len].copy_from_slice(&mmio.data[..copy_len]);
            let new_val =
                finish_mmio_rmw_compute(state, op, u64::from_le_bytes(bytes), len, insn_len)?;
            let matched_efd = vcpu
                .vm
                .irq
                .lock()
                .match_ioeventfd(false, gpa, len as usize, new_val);
            if let Some(efd) = matched_efd {
                efd.signal_kernel_saturating(1);
                return Ok(None);
            }
            run.write_payload(&KvmExitMmio {
                phys_addr: gpa,
                data: new_val.to_le_bytes(),
                len: u32::from(len),
                is_write: 1,
                pad: [0; 3],
            });
            Ok(Some(KVM_EXIT_MMIO))
        }
    }
}

// --- CPUID, MSR, and Local APIC ICR (`INIT`/`SIPI`) emulation ---

fn emulate_cpuid(state: &mut KvmVcpuState, exit: SvmExitInfo) -> StarryResult {
    let function = state.cpu.registers().rax as u32;
    let index = state.cpu.registers().rcx as u32;

    let found = find_cpuid_entry(&state.cpuid_entries, function, index);
    let (eax, mut ebx, mut ecx, edx) = if let Some(e) = found {
        (e.eax, e.ebx, e.ecx, e.edx)
    } else if function == 0xd {
        let r = state.cpu.extended_state().cpuid(index);
        (r.eax, r.ebx, r.ecx, r.edx)
    } else {
        (0, 0, 0, 0)
    };

    // Reflect live guest XCR0 into CPUID.0DH:{0,1}.EBX (matching Linux
    // `kvm_update_cpuid_runtime` and Intel SDM Vol. 2 `CPUID` leaf 0DH, where
    // EBX reports the XSAVE area size required by features currently enabled in
    // guest XCR0 rather than the static maximum across all supported features).
    if function == 0xd && (index == 0 || index == 1) && eax != 0 {
        ebx = state.cpu.extended_state().cpuid(index).ebx;
    }

    // Reflect live guest CR4.OSXSAVE into CPUID.01H:ECX.OSXSAVE (bit 27).
    if function == 1 {
        let cr4 = state
            .cpu
            .svm_controls()
            .ok_or(StarryError::OperationNotSupported)?
            .image()
            .state
            .cr4
            .get();
        if cr4 & (1 << 18) != 0 && (ecx & (1 << 26) != 0) {
            ecx |= 1 << 27;
        } else {
            ecx &= !(1 << 27);
        }
    }

    let regs = state.cpu.registers_mut();
    regs.rax = u64::from(eax);
    regs.rbx = u64::from(ebx);
    regs.rcx = u64::from(ecx);
    regs.rdx = u64::from(edx);
    advance_svm_rip(state, exit, 2);
    Ok(())
}

fn find_cpuid_entry(
    entries: &[KvmCpuidEntry2],
    function: u32,
    index: u32,
) -> Option<KvmCpuidEntry2> {
    if let Some(&exact) = entries.iter().find(|e| {
        e.function == function
            && ((e.flags & KVM_CPUID_FLAG_SIGNIFCANT_INDEX == 0) || e.index == index)
    }) {
        return Some(exact);
    }
    // x86 CPUID architectural fallback: unknown leaves return the highest basic leaf's output
    // or all zeros when above max extended leaf.
    let max_basic = entries
        .iter()
        .find(|e| e.function == 0)
        .map_or(0, |e| e.eax);
    if function < 0x4000_0000 && function > max_basic && max_basic > 0 {
        return entries
            .iter()
            .find(|e| e.function == max_basic && e.index == 0)
            .copied();
    }
    None
}

fn emulate_msr(vcpu: &Arc<KvmVcpu>, state: &mut KvmVcpuState, exit: SvmExitInfo) -> StarryResult {
    let is_write = exit.exit_info_1 != 0;
    let index = state.cpu.registers().rcx as u32;
    if is_write {
        let val = (state.cpu.registers().rax & 0xffff_ffff) | (state.cpu.registers().rdx << 32);
        write_guest_msr(vcpu, state, index, val)?;
    } else {
        let val = read_guest_msr(vcpu, state, index)?;
        let regs = state.cpu.registers_mut();
        regs.rax = val & 0xffff_ffff;
        regs.rdx = val >> 32;
    }
    advance_svm_rip(state, exit, 2);
    Ok(())
}

fn read_guest_msr(vcpu: &Arc<KvmVcpu>, state: &KvmVcpuState, index: u32) -> StarryResult<u64> {
    let svm = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?;
    let st = &svm.image().state;
    let val = match index {
        MSR_IA32_TSC => {
            // SAFETY: `_rdtsc` reads the non-trapping 64-bit timestamp counter.
            unsafe { _rdtsc() }.wrapping_add(state.tsc_adjust)
        }
        MSR_IA32_TSC_ADJUST => state.tsc_adjust,
        MSR_IA32_APIC_BASE => state.vlapic.apic_base(),
        MSR_IA32_EFER => st.efer.get() & !EFER_SVME,
        MSR_IA32_STAR => st.star.get(),
        MSR_IA32_LSTAR => st.lstar.get(),
        MSR_IA32_CSTAR => st.cstar.get(),
        MSR_IA32_FMASK => st.sfmask.get(),
        MSR_IA32_FS_BASE => st.fs.base.get(),
        MSR_IA32_GS_BASE => st.gs.base.get(),
        MSR_IA32_KERNEL_GS_BASE => st.kernel_gs_base.get(),
        MSR_IA32_SYSENTER_CS => st.sysenter_cs.get(),
        MSR_IA32_SYSENTER_ESP => st.sysenter_esp.get(),
        MSR_IA32_SYSENTER_EIP => st.sysenter_eip.get(),
        MSR_IA32_PAT => st.g_pat.get(),
        MSR_IA32_DEBUGCTL => st.dbgctl.get(),
        MSR_IA32_TSC_AUX => state.tsc_aux,
        MSR_IA32_MISC_ENABLE => state.misc_enable,
        MSR_IA32_MTRRCAP => 0x0508, // WC + 8 variable MTRRs + fixed MTRRs
        MSR_IA32_MTRR_DEF_TYPE => state.mtrr_def_type,
        MSR_IA32_MCG_CAP => state.mcg_cap,
        MSR_IA32_MCG_STATUS => state.mcg_status,
        MSR_IA32_MCG_CTL => state.mcg_ctl,
        MSR_IA32_ARCH_CAPABILITIES => 0,
        MSR_KVM_SYSTEM_TIME_NEW | MSR_KVM_SYSTEM_TIME_OLD => state.kvm_system_time_msr,
        MSR_KVM_WALL_CLOCK_NEW | MSR_KVM_WALL_CLOCK_OLD => state.kvm_wall_clock_msr,
        MSR_VM_CR => (1 << 3) | (1 << 4), // LOCK | SVMDIS (nested SVM disabled cleanly)
        MSR_VM_HSAVE_PA | MSR_AMD64_DE_CFG => 0,
        0x0802 => u64::from(vcpu.vcpu_id),
        0x0800..=0x083f => state
            .vlapic
            .handle_msr_read(X86MsrAddr::new(index as usize), X86AccessWidth::Qword)
            .unwrap_or(0) as u64,
        _ => 0,
    };
    Ok(val)
}

fn write_guest_msr(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    index: u32,
    val: u64,
) -> StarryResult {
    match index {
        MSR_IA32_TSC_ADJUST => state.tsc_adjust = val,
        MSR_IA32_APIC_BASE => {
            let _ = state.vlapic.set_apic_base(val);
        }
        MSR_IA32_EFER => {
            let svm = state
                .cpu
                .svm_controls_mut()
                .ok_or(StarryError::OperationNotSupported)?;
            let cr0 = svm.image().state.cr0.get();
            let mut efer = val | EFER_SVME;
            if (cr0 & CR0_PG != 0) && (efer & EFER_LME != 0) {
                efer |= EFER_LMA;
            } else {
                efer &= !EFER_LMA;
            }
            svm.image_mut().state.efer.set(efer);
            state.force_tlb_flush = true;
        }
        MSR_IA32_STAR => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .star
            .set(val),
        MSR_IA32_LSTAR => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .lstar
            .set(val),
        MSR_IA32_CSTAR => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .cstar
            .set(val),
        MSR_IA32_FMASK => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .sfmask
            .set(val),
        MSR_IA32_FS_BASE => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .fs
            .base
            .set(val),
        MSR_IA32_GS_BASE => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .gs
            .base
            .set(val),
        MSR_IA32_KERNEL_GS_BASE => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .kernel_gs_base
            .set(val),
        MSR_IA32_SYSENTER_CS => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .sysenter_cs
            .set(val),
        MSR_IA32_SYSENTER_ESP => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .sysenter_esp
            .set(val),
        MSR_IA32_SYSENTER_EIP => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .sysenter_eip
            .set(val),
        MSR_IA32_PAT => {
            state
                .cpu
                .svm_controls_mut()
                .ok_or(StarryError::OperationNotSupported)?
                .image_mut()
                .state
                .g_pat
                .set(val);
            state.force_tlb_flush = true;
        }
        MSR_IA32_DEBUGCTL => state
            .cpu
            .svm_controls_mut()
            .ok_or(StarryError::OperationNotSupported)?
            .image_mut()
            .state
            .dbgctl
            .set(val),
        MSR_IA32_TSC_AUX => state.tsc_aux = val,
        MSR_IA32_MISC_ENABLE => state.misc_enable = val,
        MSR_IA32_MTRR_DEF_TYPE => state.mtrr_def_type = val,
        MSR_IA32_MCG_STATUS => state.mcg_status = val,
        MSR_IA32_MCG_CTL => state.mcg_ctl = val,
        MSR_KVM_WALL_CLOCK_NEW | MSR_KVM_WALL_CLOCK_OLD => {
            state.kvm_wall_clock_msr = val;
            let gpa = val & !0x3;
            let wall = [0u8; 16];
            let _ = vcpu.vm.memory.lock().write_gpa(gpa, &wall);
        }
        MSR_KVM_SYSTEM_TIME_NEW | MSR_KVM_SYSTEM_TIME_OLD => {
            state.kvm_system_time_msr = val;
            if val & 1 != 0 {
                update_pvclock_page(vcpu, state, val & !0x3f);
            }
        }
        0x0800..=0x083f => {
            if index == 0x080b {
                // x2APIC EOI MSR
                if let Some(eoi_vec) = state.vlapic.handle_eoi() {
                    KvmIrqSubsystem::notify_lapic_eoi(&vcpu.vm, eoi_vec);
                }
            } else if index == 0x0830 {
                vcpu.stats.note_guest_ipi();
                let dest = (val >> 32) as u32;
                let icr_lo = val as u32;
                dispatch_icr_ipi(&vcpu.vm, vcpu.vcpu_id, dest, icr_lo);
                let _ = state.vlapic.handle_msr_write(
                    X86MsrAddr::new(index as usize),
                    X86AccessWidth::Qword,
                    val as usize,
                );
            } else {
                let _ = state.vlapic.handle_msr_write(
                    X86MsrAddr::new(index as usize),
                    X86AccessWidth::Qword,
                    val as usize,
                );
            }
        }
        _ => {}
    }
    Ok(())
}

fn handle_vlapic_mmio_write(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    gpa: u64,
    len: u8,
    data: u64,
) {
    let off = (gpa & 0xfff) as usize;
    if off == 0xb0 {
        if let Some(eoi_vec) = state.vlapic.handle_eoi() {
            KvmIrqSubsystem::notify_lapic_eoi(&vcpu.vm, eoi_vec);
        }
        return;
    }
    if off == 0x300 {
        vcpu.stats.note_guest_ipi();
        let icr_hi = state
            .vlapic
            .handle_mmio_read(
                X86GuestPhysAddr::from_usize(0xfee0_0310),
                X86AccessWidth::Dword,
            )
            .unwrap_or(0) as u32;
        dispatch_icr_ipi(&vcpu.vm, vcpu.vcpu_id, icr_hi >> 24, data as u32);
    }
    let width = access_width_from_len(len);
    let _ = state.vlapic.handle_mmio_write(
        X86GuestPhysAddr::from_usize(gpa as usize),
        width,
        data as usize,
    );
}

fn dispatch_icr_ipi(vm: &Arc<KvmVm>, self_id: u32, dest_apic_id: u32, icr_lo: u32) {
    let delivery_mode = (icr_lo >> 8) & 0b111;
    // Fixed IPIs (0b000) are already routed by `x86_vlapic` via `inject_interrupt`.
    // Handle `NMI` (0b100), `INIT` (0b101), and `SIPI` (0b110) here for SMP bring-up!
    if !matches!(delivery_mode, 0b100..=0b110) {
        return;
    }
    let shorthand = (icr_lo >> 18) & 0b11;
    let vector = (icr_lo & 0xff) as u8;
    let level_assert = (icr_lo & (1 << 14)) != 0;
    if delivery_mode == 0b101 && !level_assert && (icr_lo & (1 << 15)) != 0 {
        // Ignore INIT level de-assert broadcast.
        return;
    }
    for target in vm.snapshot_vcpus() {
        let matches = match shorthand {
            0b00 => {
                target.vcpu_id == dest_apic_id
                    || dest_apic_id == 0xff
                    || dest_apic_id == 0xffff_ffff
            }
            0b01 => target.vcpu_id == self_id,
            0b10 => true,
            0b11 => target.vcpu_id != self_id,
            _ => false,
        };
        if !matches {
            continue;
        }
        match delivery_mode {
            0b100 => target.enqueue_nmi(),
            0b101 => target.receive_init(),
            0b110 => target.receive_sipi(vector),
            _ => {}
        }
    }
}

fn update_pvclock_page(vcpu: &Arc<KvmVcpu>, state: &mut KvmVcpuState, gpa: u64) {
    let tsc_khz = u64::from(vcpu.vm.tsc_khz.load(Ordering::Acquire).max(100_000));
    let tsc_hz = tsc_khz * 1000;
    // Compute `(10^9 << 32) / tsc_hz` for `tsc_to_system_mul` with `tsc_shift = 0`.
    let mul = (((1_000_000_000u128) << 32) / u128::from(tsc_hz)) as u32;
    // SAFETY: Non-trapping hardware timestamp read.
    let tsc_now = unsafe { _rdtsc() }.wrapping_add(state.tsc_adjust);
    let sys_ns = vcpu.vm.guest_clock_ns();
    state.pvclock_version = state.pvclock_version.wrapping_add(2);
    if state.pvclock_version == 0 {
        state.pvclock_version = 2;
    }

    let mut page = [0u8; 32];
    page[0..4].copy_from_slice(&state.pvclock_version.to_le_bytes());
    page[8..16].copy_from_slice(&tsc_now.to_le_bytes());
    page[16..24].copy_from_slice(&sys_ns.to_le_bytes());
    page[24..28].copy_from_slice(&mul.to_le_bytes());
    page[28] = 0; // tsc_shift
    page[29] = 1; // PVCLOCK_TSC_STABLE_BIT
    let _ = vcpu.vm.memory.lock().write_gpa(gpa, &page);
}

// --- Register, segment, FPU, and VMCB state helpers ---

fn init_svm_reset_state(cpu: &mut CpuVcpu<KvmControlPages>, npt_root: u64, guest_asid: u32) {
    let Some(svm) = cpu.svm_controls_mut() else {
        return;
    };
    for &msr in DIRECT_SVM_MSRS {
        let _ = svm.set_msr_read_intercept(msr, false);
        let _ = svm.set_msr_write_intercept(msr, false);
    }

    let iopm_pa = svm.io_address().as_usize() as u64;
    let msrpm_pa = svm.msr_address().as_usize() as u64;
    let img = svm.image_mut();
    img.clear_control();
    img.control.iopm_base_pa.set(iopm_pa);
    img.control.msrpm_base_pa.set(msrpm_pa);
    img.control.guest_asid.set(guest_asid);
    img.control
        .nested_ctl
        .set(VmcbNestedControl::NP_ENABLE.bits());
    img.control.nested_cr3.set(npt_root);
    img.control.int_control.set(SVM_INT_CTL_V_INTR_MASKING);

    for ic in [
        SvmIntercept::Intr,
        SvmIntercept::Nmi,
        SvmIntercept::Smi,
        SvmIntercept::Init,
        SvmIntercept::Cpuid,
        SvmIntercept::Hlt,
        SvmIntercept::IoioProt,
        SvmIntercept::MsrProt,
        SvmIntercept::Shutdown,
        SvmIntercept::Vmrun,
        SvmIntercept::Vmmcall,
        SvmIntercept::Vmload,
        SvmIntercept::Vmsave,
        SvmIntercept::Stgi,
        SvmIntercept::Clgi,
        SvmIntercept::Skinit,
        SvmIntercept::Wbinvd,
        SvmIntercept::Invd,
        SvmIntercept::Monitor,
        SvmIntercept::Mwait,
        SvmIntercept::MwaitConditional,
        SvmIntercept::Xsetbv,
    ] {
        img.control.set_intercept(ic, true);
    }

    img.state.cs.selector.set(0xf000);
    img.state.cs.base.set(0xffff_0000);
    img.state.cs.limit.set(0xffff);
    img.state.cs.attr.set(0x009b);

    for seg in [
        &mut img.state.ds,
        &mut img.state.es,
        &mut img.state.fs,
        &mut img.state.gs,
        &mut img.state.ss,
    ] {
        seg.selector.set(0);
        seg.base.set(0);
        seg.limit.set(0xffff);
        seg.attr.set(0x0093);
    }
    img.state.ldtr.selector.set(0);
    img.state.ldtr.base.set(0);
    img.state.ldtr.limit.set(0xffff);
    img.state.ldtr.attr.set(0x0082);

    img.state.tr.selector.set(0);
    img.state.tr.base.set(0);
    img.state.tr.limit.set(0xffff);
    img.state.tr.attr.set(0x008b);

    img.state.gdtr.base.set(0);
    img.state.gdtr.limit.set(0xffff);
    img.state.idtr.base.set(0);
    img.state.idtr.limit.set(0xffff);

    img.state.cpl.set(0);
    img.state.efer.set(EFER_SVME);
    img.state.cr0.set(0x6000_0010);
    img.state.cr2.set(0);
    img.state.cr3.set(0);
    img.state.cr4.set(0);
    img.state.dr6.set(0xffff_0ff0);
    img.state.dr7.set(0x0000_0400);
    img.state.rflags.set(0x2);
    img.state.rip.set(0xfff0);
    img.state.rsp.set(0);
    img.state.rax.set(0);
    img.state.g_pat.set(0x0007_0406_0007_0406);

    cpu.registers_mut().rdx = 0x0000_0600;
}

fn should_wake_from_halt(
    vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    has_irqchip: bool,
    rflags_if: bool,
) -> bool {
    if vcpu.mp_state.load(Ordering::Acquire) != KVM_MP_STATE_HALTED
        || vcpu.nmi_pending.load(Ordering::Acquire) > 0
        || state.pending_exception.is_some()
    {
        return true;
    }
    if !rflags_if {
        return false;
    }
    if state.reinjection_irq.is_some() || state.vlapic.has_pending_timer_interrupt() {
        return true;
    }
    {
        let q = vcpu.irq_queue.lock_irqsave();
        if q.iter()
            .any(|item| !item.from_apic || state.vlapic.can_accept_interrupt(item.vector))
        {
            return true;
        }
    }
    if has_irqchip && vcpu.vcpu_id == vcpu.vm.boot_cpu_id.load(Ordering::Acquire) {
        let pic_vec = vcpu.vm.irq.lock().pop_pending_pic_vector();
        if let Some(vec) = pic_vec {
            state.reinjection_irq = Some(QueuedIrq {
                vector: vec,
                level_triggered: false,
                from_apic: false,
            });
            return true;
        }
    }
    false
}

fn apply_sipi_entry(vcpu: &Arc<KvmVcpu>, state: &mut KvmVcpuState, vector: u8) -> StarryResult {
    let _ = state.vlapic.stop_timer();
    let runtime = StarryKvmVlapicRuntime::bound_vcpu(&vcpu.vm, vcpu.vcpu_id, Arc::downgrade(vcpu));
    let mut fresh_vlapic = EmulatedLocalApic::new(runtime, vcpu.vm.id, vcpu.vcpu_id as usize);
    let _ = fresh_vlapic.set_apic_base(0xfee0_0800);
    state.vlapic = fresh_vlapic;
    state.pending_io = None;
    state.reinjection_irq = None;
    state.injected_irq = None;
    state.pending_exception = None;
    state.cr8 = 0;
    state.force_tlb_flush = true;

    let npt_root = vcpu.vm.memory.lock().root_paddr().as_usize() as u64;
    init_svm_reset_state(&mut state.cpu, npt_root, vcpu.guest_asid);
    let svm = state
        .cpu
        .svm_controls_mut()
        .ok_or(StarryError::OperationNotSupported)?;
    let img = svm.image_mut();
    img.state.cs.selector.set(u16::from(vector) << 8);
    img.state.cs.base.set(u64::from(vector) << 12);
    img.state.cs.limit.set(0xffff);
    img.state.cs.attr.set(0x009b);
    img.state.rip.set(0);
    Ok(())
}

fn publish_exit_metadata(
    vcpu: &Arc<KvmVcpu>,
    state: &KvmVcpuState,
    run: &mut KvmRun,
    exit_reason: u32,
) {
    vcpu.stats.note_user_exit(exit_reason);
    run.exit_reason = exit_reason;
    run.cr8 = state.cr8;
    run.apic_base = state.vlapic.apic_base();
    if let Some(svm) = state.cpu.svm_controls() {
        let rflags = svm.image().state.rflags.get();
        run.if_flag = u8::from(rflags & RFLAGS_IF != 0);
        run.ready_for_interrupt_injection = u8::from(can_inject_external_irq(state));
    }
    if run.kvm_valid_regs != 0 {
        let mut sync = KvmSyncRegs::default();
        if run.kvm_valid_regs & KVM_SYNC_X86_REGS != 0 {
            sync.regs = export_kvm_regs(state);
        }
        if run.kvm_valid_regs & KVM_SYNC_X86_SREGS != 0 {
            sync.sregs = export_kvm_sregs(state);
        }
        run.write_sync_regs(&sync);
    }
}

fn export_kvm_regs(state: &KvmVcpuState) -> KvmRegs {
    let g = state.cpu.registers();
    let (rsp, rip, rflags) = if let Some(svm) = state.cpu.svm_controls() {
        let st = &svm.image().state;
        (st.rsp.get(), st.rip.get(), st.rflags.get())
    } else {
        (0, 0, 2)
    };
    KvmRegs {
        rax: g.rax,
        rbx: g.rbx,
        rcx: g.rcx,
        rdx: g.rdx,
        rsi: g.rsi,
        rdi: g.rdi,
        rsp,
        rbp: g.rbp,
        r8: g.r8,
        r9: g.r9,
        r10: g.r10,
        r11: g.r11,
        r12: g.r12,
        r13: g.r13,
        r14: g.r14,
        r15: g.r15,
        rip,
        rflags,
    }
}

fn import_kvm_regs(state: &mut KvmVcpuState, regs: &KvmRegs) {
    {
        let g = state.cpu.registers_mut();
        g.rax = regs.rax;
        g.rbx = regs.rbx;
        g.rcx = regs.rcx;
        g.rdx = regs.rdx;
        g.rsi = regs.rsi;
        g.rdi = regs.rdi;
        g.rbp = regs.rbp;
        g.r8 = regs.r8;
        g.r9 = regs.r9;
        g.r10 = regs.r10;
        g.r11 = regs.r11;
        g.r12 = regs.r12;
        g.r13 = regs.r13;
        g.r14 = regs.r14;
        g.r15 = regs.r15;
    }
    if let Some(svm) = state.cpu.svm_controls_mut() {
        let st = &mut svm.image_mut().state;
        st.rax.set(regs.rax);
        st.rsp.set(regs.rsp);
        st.rip.set(regs.rip);
        st.rflags.set(regs.rflags | 0x2);
    }
}

fn export_kvm_sregs(state: &KvmVcpuState) -> KvmSregs {
    let Some(svm) = state.cpu.svm_controls() else {
        return KvmSregs::default();
    };
    let st = &svm.image().state;
    KvmSregs {
        cs: vmcb_to_kvm_seg(&st.cs),
        ds: vmcb_to_kvm_seg(&st.ds),
        es: vmcb_to_kvm_seg(&st.es),
        fs: vmcb_to_kvm_seg(&st.fs),
        gs: vmcb_to_kvm_seg(&st.gs),
        ss: vmcb_to_kvm_seg(&st.ss),
        tr: vmcb_to_kvm_seg(&st.tr),
        ldt: vmcb_to_kvm_seg(&st.ldtr),
        gdt: KvmDtable {
            base: st.gdtr.base.get(),
            limit: st.gdtr.limit.get() as u16,
            padding: [0; 3],
        },
        idt: KvmDtable {
            base: st.idtr.base.get(),
            limit: st.idtr.limit.get() as u16,
            padding: [0; 3],
        },
        cr0: st.cr0.get(),
        cr2: st.cr2.get(),
        cr3: st.cr3.get(),
        cr4: st.cr4.get(),
        cr8: state.cr8,
        efer: st.efer.get() & !EFER_SVME,
        apic_base: state.vlapic.apic_base(),
        interrupt_bitmap: [0; 4],
    }
}

fn import_kvm_sregs(
    _vcpu: &Arc<KvmVcpu>,
    state: &mut KvmVcpuState,
    sregs: &KvmSregs,
) -> StarryResult {
    state.cr8 = sregs.cr8 & 0xf;
    let _ = state.vlapic.set_apic_base(sregs.apic_base);

    let Some(svm) = state.cpu.svm_controls_mut() else {
        return Err(StarryError::OperationNotSupported);
    };
    let st = &mut svm.image_mut().state;
    kvm_to_vmcb_seg(&sregs.cs, &mut st.cs);
    kvm_to_vmcb_seg(&sregs.ds, &mut st.ds);
    kvm_to_vmcb_seg(&sregs.es, &mut st.es);
    kvm_to_vmcb_seg(&sregs.fs, &mut st.fs);
    kvm_to_vmcb_seg(&sregs.gs, &mut st.gs);
    kvm_to_vmcb_seg(&sregs.ss, &mut st.ss);
    kvm_to_vmcb_seg(&sregs.tr, &mut st.tr);
    kvm_to_vmcb_seg(&sregs.ldt, &mut st.ldtr);

    st.gdtr.base.set(sregs.gdt.base);
    st.gdtr.limit.set(u32::from(sregs.gdt.limit));
    st.idtr.base.set(sregs.idt.base);
    st.idtr.limit.set(u32::from(sregs.idt.limit));

    st.cr0.set(sregs.cr0 | 0x10); // ET bit architectural hardwire
    st.cr2.set(sregs.cr2);
    st.cr3.set(sregs.cr3);
    st.cr4.set(sregs.cr4);

    let mut efer = sregs.efer | EFER_SVME;
    if (sregs.cr0 & CR0_PG != 0) && (efer & EFER_LME != 0) {
        efer |= EFER_LMA;
    } else {
        efer &= !EFER_LMA;
    }
    st.efer.set(efer);

    let cpl = if sregs.cr0 & CR0_PE == 0 {
        0
    } else if st.rflags.get() & (1 << 17) != 0 {
        3
    } else {
        sregs.ss.dpl & 3
    };
    st.cpl.set(cpl);
    state.force_tlb_flush = true;
    Ok(())
}

fn vmcb_to_kvm_seg(seg: &VmcbSegment) -> KvmSegment {
    let attr = seg.attr.get();
    let present = ((attr >> 7) & 1) as u8;
    KvmSegment {
        base: seg.base.get(),
        limit: seg.limit.get(),
        selector: seg.selector.get(),
        segment_type: (attr & 0xf) as u8,
        present,
        dpl: ((attr >> 5) & 0x3) as u8,
        db: ((attr >> 10) & 1) as u8,
        s: ((attr >> 4) & 1) as u8,
        l: ((attr >> 9) & 1) as u8,
        g: ((attr >> 11) & 1) as u8,
        avl: ((attr >> 8) & 1) as u8,
        unusable: u8::from(present == 0),
        padding: 0,
    }
}

fn kvm_to_vmcb_seg(src: &KvmSegment, dst: &mut VmcbSegment) {
    dst.selector.set(src.selector);
    dst.base.set(src.base);
    dst.limit.set(src.limit);
    if src.unusable != 0 || src.present == 0 {
        dst.attr.set(0);
        return;
    }
    let attr = u16::from(src.segment_type & 0xf)
        | (u16::from(src.s & 1) << 4)
        | (u16::from(src.dpl & 3) << 5)
        | (u16::from(src.present & 1) << 7)
        | (u16::from(src.avl & 1) << 8)
        | (u16::from(src.l & 1) << 9)
        | (u16::from(src.db & 1) << 10)
        | (u16::from(src.g & 1) << 11);
    dst.attr.set(attr);
}

fn export_arch_gprs(state: &KvmVcpuState) -> ArchGprs {
    let g = state.cpu.registers();
    let rsp = state
        .cpu
        .svm_controls()
        .map_or(0, |svm| svm.image().state.rsp.get());
    [
        g.rax, g.rcx, g.rdx, g.rbx, rsp, g.rbp, g.rsi, g.rdi, g.r8, g.r9, g.r10, g.r11, g.r12,
        g.r13, g.r14, g.r15,
    ]
}

fn import_arch_gprs(state: &mut KvmVcpuState, gprs: &ArchGprs) {
    {
        let g = state.cpu.registers_mut();
        g.rax = gprs[0];
        g.rcx = gprs[1];
        g.rdx = gprs[2];
        g.rbx = gprs[3];
        g.rbp = gprs[5];
        g.rsi = gprs[6];
        g.rdi = gprs[7];
        g.r8 = gprs[8];
        g.r9 = gprs[9];
        g.r10 = gprs[10];
        g.r11 = gprs[11];
        g.r12 = gprs[12];
        g.r13 = gprs[13];
        g.r14 = gprs[14];
        g.r15 = gprs[15];
    }
    if let Some(svm) = state.cpu.svm_controls_mut() {
        svm.image_mut().state.rax.set(gprs[0]);
        svm.image_mut().state.rsp.set(gprs[4]);
    }
}

fn snapshot_guest_paging(state: &KvmVcpuState) -> StarryResult<GuestPagingState> {
    let svm = state
        .cpu
        .svm_controls()
        .ok_or(StarryError::OperationNotSupported)?;
    let st = &svm.image().state;
    let cs_attr = st.cs.attr.get();
    Ok(GuestPagingState {
        cr0: st.cr0.get(),
        cr3: st.cr3.get(),
        cr4: st.cr4.get(),
        efer: st.efer.get(),
        cs_l: cs_attr & (1 << 9) != 0,
        cs_db: cs_attr & (1 << 10) != 0,
        cs_base: st.cs.base.get(),
        ss_base: st.ss.base.get(),
        ds_base: st.ds.base.get(),
        es_base: st.es.base.get(),
        fs_base: st.fs.base.get(),
        gs_base: st.gs.base.get(),
    })
}

fn advance_svm_rip(state: &mut KvmVcpuState, exit: SvmExitInfo, fallback_len: u64) {
    let next = if exit.guest_next_rip > exit.guest_rip {
        exit.guest_next_rip
    } else {
        exit.guest_rip.wrapping_add(fallback_len)
    };
    set_svm_rip(state, next);
}

fn set_svm_rip(state: &mut KvmVcpuState, next_rip: u64) {
    let Some(svm) = state.cpu.svm_controls_mut() else {
        return;
    };
    let img = svm.image_mut();
    img.state.rip.set(next_rip);
    // Retiring an emulated instruction (especially `HLT` immediately following `STI`)
    // architecturally expires any 1-instruction `STI`/`MOV SS` interrupt shadow,
    // matching Linux `svm_set_interrupt_shadow(vcpu, 0)` in `skip_emulated_instruction`.
    let int_state = img.control.int_state.get() & !SVM_INT_STATE_SHADOW;
    img.control.int_state.set(int_state);
}

fn read_rax_pio(state: &KvmVcpuState, size: u8) -> u64 {
    let rax = state.cpu.registers().rax;
    match size {
        1 => rax & 0xff,
        2 => rax & 0xffff,
        _ => rax & 0xffff_ffff,
    }
}

fn merge_rax_pio(state: &mut KvmVcpuState, size: u8, val: u64) {
    let old = state.cpu.registers().rax;
    let next = match size {
        1 => (old & !0xff) | (val & 0xff),
        2 => (old & !0xffff) | (val & 0xffff),
        _ => val & 0xffff_ffff,
    };
    state.cpu.registers_mut().rax = next;
    if let Some(svm) = state.cpu.svm_controls_mut() {
        svm.image_mut().state.rax.set(next);
    }
}

fn access_width_from_len(len: u8) -> X86AccessWidth {
    match len {
        1 => X86AccessWidth::Byte,
        2 => X86AccessWidth::Word,
        4 => X86AccessWidth::Dword,
        _ => X86AccessWidth::Qword,
    }
}

fn fxsave_to_kvm_fpu(fx: &[u8; 512]) -> KvmFpu {
    let mut fpu = KvmFpu {
        fcw: u16::from_le_bytes([fx[0], fx[1]]),
        fsw: u16::from_le_bytes([fx[2], fx[3]]),
        ftwx: fx[4],
        last_opcode: u16::from_le_bytes([fx[6], fx[7]]),
        last_ip: u64::from_le_bytes(fx[8..16].try_into().unwrap_or([0; 8])),
        last_dp: u64::from_le_bytes(fx[16..24].try_into().unwrap_or([0; 8])),
        mxcsr: u32::from_le_bytes(fx[24..28].try_into().unwrap_or([0; 4])),
        ..KvmFpu::default()
    };
    for i in 0..8 {
        fpu.fpr[i].copy_from_slice(&fx[32 + i * 16..32 + (i + 1) * 16]);
    }
    for i in 0..16 {
        fpu.xmm[i].copy_from_slice(&fx[160 + i * 16..160 + (i + 1) * 16]);
    }
    fpu
}

fn kvm_fpu_to_fxsave(fpu: &KvmFpu) -> [u8; 512] {
    let mut fx = [0u8; 512];
    fx[0..2].copy_from_slice(&fpu.fcw.to_le_bytes());
    fx[2..4].copy_from_slice(&fpu.fsw.to_le_bytes());
    fx[4] = fpu.ftwx;
    fx[6..8].copy_from_slice(&fpu.last_opcode.to_le_bytes());
    fx[8..16].copy_from_slice(&fpu.last_ip.to_le_bytes());
    fx[16..24].copy_from_slice(&fpu.last_dp.to_le_bytes());
    fx[24..28].copy_from_slice(&(fpu.mxcsr & 0xffff).to_le_bytes());
    for i in 0..8 {
        fx[32 + i * 16..32 + (i + 1) * 16].copy_from_slice(&fpu.fpr[i]);
    }
    for i in 0..16 {
        fx[160 + i * 16..160 + (i + 1) * 16].copy_from_slice(&fpu.xmm[i]);
    }
    fx
}
