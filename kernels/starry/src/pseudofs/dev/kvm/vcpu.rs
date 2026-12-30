use alloc::{sync::Arc, vec::Vec};
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};

use ax_cpu::{
    PhysAddr,
    virtualization::{
        ControlMemory, CrAccessInfo, EptPointer, ExecutionMode, Exit, GuestXstate,
        SyscallRegisters, Vcpu, VcpuControlMemory, VmcsControl32, VmcsControl64, VmcsControlNW,
        VmcsGuest16, VmcsGuest32, VmcsGuest64, VmcsGuestNW, VmcsReadOnly32, VmcsReadOnly64,
        VmcsReadOnlyNW, VmxControl, VmxControlCapabilities, VmxControlMemory, VmxControls,
        VmxExitInfo, VmxExitReason, VmxInterruptInfo, VmxInterruptionType, VmxIoExitInfo,
        XstateLayout,
    },
};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_time::monotonic_time_nanos;
use x86::vmx::vmcs::control::{
    EntryControls, ExitControls, PinbasedControls, PrimaryControls, SecondaryControls,
};
use x86_vlapic::{EmulatedLocalApic, X86AccessWidth, X86GuestPhysAddr, X86MsrAddr};

use super::{
    abi::{
        KVM_EXIT_FAIL_ENTRY, KVM_EXIT_HLT, KVM_EXIT_INTERNAL_ERROR, KVM_EXIT_INTR, KVM_EXIT_IO,
        KVM_EXIT_IO_IN, KVM_EXIT_IO_OUT, KVM_EXIT_MMIO, KVM_EXIT_SHUTDOWN, KVM_EXIT_UNKNOWN,
        KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE, KvmCpuidEntry2, KvmDebugregs, KvmFpu, KvmLapicState, KvmMpState, KvmMsrEntry, KvmRegs,
        KvmRun, KvmRunFailEntry, KvmRunInternalError, KvmRunIo, KvmRunMmio, KvmSegment, KvmSregs,
        KvmXcr, KvmXcrs, KvmXsave,
    },
    cpuid_msr::{
        GuestMsrState, MSR_IA32_APIC_BASE, MSR_IA32_CSTAR, MSR_IA32_EFER, MSR_IA32_FMASK,
        MSR_IA32_FS_BASE, MSR_IA32_GS_BASE, MSR_IA32_KERNEL_GS_BASE, MSR_IA32_LSTAR,
        MSR_IA32_MCG_STATUS, MSR_IA32_MISC_ENABLE, MSR_IA32_MTRR_DEF_TYPE, MSR_IA32_PAT,
        MSR_IA32_STAR, MSR_IA32_SYSENTER_CS, MSR_IA32_SYSENTER_EIP, MSR_IA32_SYSENTER_ESP,
        MSR_IA32_TSC, MSR_IA32_TSC_ADJUST, MSR_IA32_TSC_AUX, MSR_KVM_SYSTEM_TIME_NEW,
        MSR_KVM_WALL_CLOCK_NEW, get_msr_from_state, is_canonical_addr, is_mtrr_fixed_msr,
        lookup_cpuid, read_host_tsc, read_host_tsc_khz, sanitize_cpuid_entries,
    },
    decode::{
        DecodedMmio, MmioWriteTarget, StringMmioStep, apply_mmio_read_result,
        apply_string_mmio_step, decode_mmio_instruction, execution_mode_from_sregs, linear_addr,
        read_gpr, read_guest_linear_into, write_gpr, write_guest_linear_bytes,
    },
    irqchip::{
        KvmIrqRouter, KvmVlapicHost, KvmVlapicRuntime, LAPIC_EOI_OFFSET, LAPIC_SIZE,
        VcpuIrqMailbox, read_lapic_state, write_lapic_state,
    },
    mem::{KernelControlPage, KvmMemorySpace, SharedControlPage},
    percpu::ensure_vmx_enabled_on_current_cpu,
};
use crate::{
    StarryError, StarryResult,
    sync::{Mutex, PreemptIrqSaveGuard},
    task::UserTaskRef,
};

static NEXT_VM_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Clone, Copy)]
struct PendingStringIoIn {
    gva: u64,
    df: bool,
    is_repeat: bool,
    remain: u32,
}

#[derive(Clone, Copy)]
struct PendingIoIn {
    size: u8,
    count: u32,
    insn_len: u8,
    string: Option<PendingStringIoIn>,
}

#[derive(Clone, Copy)]
struct PendingMmioRead {
    target: MmioWriteTarget,
    insn_len: u8,
    string_step: Option<StringMmioStep>,
}

struct KvmVcpuHw(Vcpu<SharedControlPage>);

// SAFETY: Access is serialized by `KvmVcpu::inner`, and `bind()` / `unbind()`
// (`VMCLEAR`) always bracket hardware execution inside `PreemptIrqSaveGuard`.
unsafe impl Send for KvmVcpuHw {}

struct KvmVlapic(EmulatedLocalApic<KvmVlapicHost>);

// SAFETY: Serialized by `KvmVcpu::inner` mutex; timer ingress uses IRQ-safe mailbox atomics.
unsafe impl Send for KvmVlapic {}

impl Deref for KvmVlapic {
    type Target = EmulatedLocalApic<KvmVlapicHost>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for KvmVlapic {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

struct VcpuUnbindGuard<'a, M: ControlMemory>(&'a mut Vcpu<M>);

impl<M: ControlMemory> Drop for VcpuUnbindGuard<'_, M> {
    fn drop(&mut self) {
        // SAFETY: Always paired with `Vcpu::bind` inside the same `PreemptIrqSaveGuard` section.
        let _ = unsafe { self.0.unbind() };
    }
}

pub(super) struct ActiveVcpuGuard<'a>(&'a AtomicUsize);

impl<'a> ActiveVcpuGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for ActiveVcpuGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct KvmVmShared {
    pub(super) vm_id: usize,
    pub(super) memory: Mutex<KvmMemorySpace>,
    pub(super) ept_root: AtomicU64,
    pub(super) active_vcpus: AtomicUsize,
    pub(super) memory_updating: AtomicBool,
    pub(super) irqchip: Arc<KvmIrqRouter>,
    pub(super) tss_addr: AtomicU64,
    pub(super) identity_map_addr: AtomicU64,
    pub(super) clock_offset_ns: AtomicI64,
}

impl KvmVmShared {
    pub(super) fn new() -> StarryResult<Arc<Self>> {
        let vm_id = NEXT_VM_ID.fetch_add(1, Ordering::Relaxed);
        let memory = KvmMemorySpace::new()?;
        let root = memory.root_paddr().as_usize() as u64;
        Ok(Arc::new(Self {
            vm_id,
            memory: Mutex::new(memory),
            ept_root: AtomicU64::new(root),
            active_vcpus: AtomicUsize::new(0),
            memory_updating: AtomicBool::new(false),
            irqchip: KvmIrqRouter::new(),
            tss_addr: AtomicU64::new(0),
            identity_map_addr: AtomicU64::new(0),
            clock_offset_ns: AtomicI64::new(-(monotonic_time_nanos() as i64)),
        }))
    }
}

pub(super) struct KvmVcpu {
    pub(super) vcpu_id: u32,
    vm: Arc<KvmVmShared>,
    run_page: Arc<KernelControlPage>,
    xstate_guest: Arc<KernelControlPage>,
    mailbox: Arc<VcpuIrqMailbox>,
    inner: Mutex<KvmVcpuInner>,
}

struct KvmVcpuInner {
    hw: KvmVcpuHw,
    vmcs_initialized: bool,
    regs: KvmRegs,
    sregs: KvmSregs,
    msrs: GuestMsrState,
    syscall_regs: SyscallRegisters,
    guest_cr2: u64,
    cpuid: Option<Vec<KvmCpuidEntry2>>,
    vlapic: KvmVlapic,
    pending_io_in: Option<PendingIoIn>,
    pending_mmio_read: Option<PendingMmioRead>,
    reinjection: Option<(VmxInterruptInfo, u32)>,
    pending_exception: Option<(u8, Option<u32>)>,
    tsc_khz: u32,
    debugregs: KvmDebugregs,
    vapic_addr: u64,
}

impl Drop for KvmVcpu {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        let _ = inner.vlapic.stop_timer();
    }
}

impl KvmVcpu {
    pub(super) fn new(vm: Arc<KvmVmShared>, vcpu_id: u32) -> StarryResult<Arc<Self>> {
        super::percpu::init_vmx_percpu()?;

        let run_page = Arc::new(KernelControlPage::alloc(PAGE_SIZE_4K)?);
        let vmcs = SharedControlPage(Arc::new(KernelControlPage::alloc(PAGE_SIZE_4K)?));
        let io_bitmap_a = SharedControlPage(Arc::new(KernelControlPage::alloc(PAGE_SIZE_4K)?));
        let io_bitmap_b = SharedControlPage(Arc::new(KernelControlPage::alloc(PAGE_SIZE_4K)?));
        let msr_bitmap = SharedControlPage(Arc::new(KernelControlPage::alloc(PAGE_SIZE_4K)?));

        // SAFETY: Executed at ring 0 in kernel context; `XstateLayout` is validated against the
        // host CPU again during `bind`.
        let layout = unsafe { XstateLayout::current() };
        let xstate_bytes = layout.byte_len().max(PAGE_SIZE_4K);
        let host_xstate = SharedControlPage(Arc::new(KernelControlPage::alloc(xstate_bytes)?));
        let xstate_guest_raw = Arc::new(KernelControlPage::alloc(xstate_bytes)?);
        let guest_xstate = SharedControlPage(xstate_guest_raw.clone());
        let xstate = GuestXstate::new(layout, host_xstate, guest_xstate)
            .map_err(|_| StarryError::OperationNotSupported)?;

        let control_memory = VcpuControlMemory::Vmx(VmxControlMemory {
            vmcs,
            io_bitmap_a,
            io_bitmap_b,
            msr_bitmap,
        });
        // SAFETY: Control memory pages and `GuestXstate` were freshly allocated cleanly.
        let hw = unsafe { Vcpu::new(control_memory, xstate) }
            .map_err(|_| StarryError::OperationNotSupported)?;

        let mailbox = VcpuIrqMailbox::new(vcpu_id);
        vm.irqchip.register_vcpu(mailbox.clone());
        let runtime = KvmVlapicRuntime {
            vm_id: vm.vm_id,
            vcpu_id: vcpu_id as usize,
            router: Some(vm.irqchip.clone()),
        };
        let vlapic = KvmVlapic(EmulatedLocalApic::new(runtime, vm.vm_id, vcpu_id as usize));
        let initial_apic_base = vlapic.apic_base();
        let mut sregs = KvmSregs::reset_state();
        sregs.apic_base = initial_apic_base;

        Ok(Arc::new(Self {
            vcpu_id,
            vm,
            run_page,
            xstate_guest: xstate_guest_raw,
            mailbox,
            inner: Mutex::new(KvmVcpuInner {
                hw: KvmVcpuHw(hw),
                vmcs_initialized: false,
                regs: KvmRegs {
                    rflags: 0x2,
                    ..KvmRegs::default()
                },
                sregs,
                msrs: GuestMsrState::default(),
                syscall_regs: SyscallRegisters::default(),
                guest_cr2: 0,
                cpuid: None,
                vlapic,
                pending_io_in: None,
                pending_mmio_read: None,
                reinjection: None,
                pending_exception: None,
                tsc_khz: read_host_tsc_khz(),
                debugregs: KvmDebugregs::default(),
                vapic_addr: 0,
            }),
        }))
    }

    pub(super) fn run_page_range(&self) -> (Arc<KernelControlPage>, ax_memory_addr::PhysAddrRange) {
        (self.run_page.clone(), self.run_page.phys_range())
    }

    pub(super) fn get_regs(&self) -> KvmRegs {
        self.inner.lock().regs
    }

    pub(super) fn set_regs(&self, mut regs: KvmRegs) {
        regs.rflags = sanitize_rflags(regs.rflags);
        let mut inner = self.inner.lock();
        inner.regs = regs;
        inner.pending_io_in = None;
        inner.pending_mmio_read = None;
    }

    pub(super) fn get_sregs(&self) -> KvmSregs {
        let mut sregs = self.inner.lock().sregs;
        sregs.interrupt_bitmap = [0; 4];
        sregs
    }

    pub(super) fn set_sregs(&self, mut sregs: KvmSregs) -> StarryResult<()> {
        let mut inner = self.inner.lock();
        for (word_idx, &word) in sregs.interrupt_bitmap.iter().enumerate() {
            if word != 0 {
                for bit in 0..64 {
                    if word & (1u64 << bit) != 0 {
                        let vec = (word_idx * 64 + bit) as u8;
                        self.mailbox.push_extint(vec);
                    }
                }
            }
        }
        sregs.interrupt_bitmap = [0; 4];
        inner.guest_cr2 = sregs.cr2;
        if sregs.apic_base != 0 {
            let _ = inner.vlapic.set_apic_base(sregs.apic_base);
            sregs.apic_base = inner.vlapic.apic_base();
        }
        inner.sregs = sregs;
        inner.pending_io_in = None;
        inner.pending_mmio_read = None;
        Ok(())
    }

    pub(super) fn set_cpuid2(&self, mut entries: Vec<KvmCpuidEntry2>) {
        sanitize_cpuid_entries(&mut entries);
        self.inner.lock().cpuid = Some(entries);
    }

    pub(super) fn get_cpuid2(&self) -> Vec<KvmCpuidEntry2> {
        self.inner
            .lock()
            .cpuid
            .clone()
            .unwrap_or_else(super::cpuid_msr::supported_cpuid_entries)
    }

    pub(super) fn get_msrs(&self, entries: &mut [KvmMsrEntry]) -> usize {
        let inner = self.inner.lock();
        let mut processed = 0usize;
        for entry in entries.iter_mut() {
            if let Some(val) = Self::read_single_msr(&inner, entry.index) {
                entry.data = val;
                processed += 1;
            } else {
                break;
            }
        }
        processed
    }

    pub(super) fn set_msrs(&self, entries: &[KvmMsrEntry]) -> usize {
        let mut inner = self.inner.lock();
        let mut processed = 0usize;
        for entry in entries {
            if Self::write_single_msr(&mut inner, entry.index, entry.data) {
                processed += 1;
            } else {
                break;
            }
        }
        processed
    }

    fn read_single_msr(inner: &KvmVcpuInner, index: u32) -> Option<u64> {
        read_single_msr_fields(
            &inner.msrs,
            &inner.sregs,
            &inner.syscall_regs,
            &inner.vlapic,
            index,
        )
    }

    fn write_single_msr(inner: &mut KvmVcpuInner, index: u32, data: u64) -> bool {
        write_single_msr_fields(
            &mut inner.msrs,
            &mut inner.sregs,
            &mut inner.syscall_regs,
            &mut inner.vlapic,
            index,
            data,
        )
    }

    pub(super) fn queue_external_interrupt(&self, vector: u32) -> StarryResult<()> {
        let vec = u8::try_from(vector).map_err(|_| StarryError::InvalidInput)?;
        self.mailbox.push_extint(vec);
        Ok(())
    }

    pub(super) fn get_lapic(&self) -> KvmLapicState {
        read_lapic_state(&self.inner.lock().vlapic)
    }

    pub(super) fn set_lapic(&self, state: &KvmLapicState) {
        write_lapic_state(&mut self.inner.lock().vlapic, state);
    }

    pub(super) fn get_fpu(&self) -> KvmFpu {
        let mut raw = [0u8; 512];
        self.xstate_guest.read_bytes(0, &mut raw);
        let mut fpu = KvmFpu {
            fcw: u16::from_le_bytes([raw[0], raw[1]]),
            fsw: u16::from_le_bytes([raw[2], raw[3]]),
            ftwx: raw[4],
            last_opcode: u16::from_le_bytes([raw[6], raw[7]]),
            last_ip: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            last_dp: u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            mxcsr: u32::from_le_bytes(raw[24..28].try_into().unwrap()),
            ..Default::default()
        };
        for i in 0..8 {
            fpu.fpr[i].copy_from_slice(&raw[32 + i * 16..48 + i * 16]);
        }
        for i in 0..16 {
            fpu.xmm[i].copy_from_slice(&raw[160 + i * 16..176 + i * 16]);
        }
        fpu
    }

    pub(super) fn set_fpu(&self, fpu: &KvmFpu) {
        let _inner = self.inner.lock();
        let mut raw = [0u8; 512];
        self.xstate_guest.read_bytes(0, &mut raw);
        raw[0..2].copy_from_slice(&fpu.fcw.to_le_bytes());
        raw[2..4].copy_from_slice(&fpu.fsw.to_le_bytes());
        raw[4] = fpu.ftwx;
        raw[6..8].copy_from_slice(&fpu.last_opcode.to_le_bytes());
        raw[8..16].copy_from_slice(&fpu.last_ip.to_le_bytes());
        raw[16..24].copy_from_slice(&fpu.last_dp.to_le_bytes());
        raw[24..28].copy_from_slice(&fpu.mxcsr.to_le_bytes());
        for i in 0..8 {
            raw[32 + i * 16..48 + i * 16].copy_from_slice(&fpu.fpr[i]);
        }
        for i in 0..16 {
            raw[160 + i * 16..176 + i * 16].copy_from_slice(&fpu.xmm[i]);
        }
        self.xstate_guest.write_bytes(0, &raw);
    }

    pub(super) fn get_xsave(&self) -> KvmXsave {
        let _inner = self.inner.lock();
        let mut xsave = KvmXsave::default();
        // SAFETY: `xsave.region` is `[u32; 1024]`, 4096 bytes aligned and exclusively owned.
        let out = unsafe {
            core::slice::from_raw_parts_mut(xsave.region.as_mut_ptr().cast::<u8>(), 4096)
        };
        let len = self.xstate_guest.byte_len().min(4096);
        let f1 = core::arch::x86_64::__cpuid_count(0xd, 1);
        if (f1.eax & (1 << 3)) == 0 {
            self.xstate_guest.read_bytes(0, &mut out[..len]);
            return xsave;
        }
        let mut raw = [0u8; 4096];
        self.xstate_guest.read_bytes(0, &mut raw[..len]);
        out[..512].copy_from_slice(&raw[..512]);
        let layout = unsafe { ax_cpu::virtualization::XstateLayout::current() };
        let user = layout.user_features();
        let full_mask = user | layout.supervisor_features();
        let xstate_bv = u64::from_le_bytes(raw[512..520].try_into().unwrap_or([0; 8])) & user;
        out[512..520].copy_from_slice(&xstate_bv.to_le_bytes());
        out[520..528].fill(0);
        let mut comp_off = 576usize;
        for i in 2..63u32 {
            if (full_mask & (1u64 << i)) == 0 {
                continue;
            }
            let c = core::arch::x86_64::__cpuid_count(0xd, i);
            let sz = c.eax as usize;
            let std_off = c.ebx as usize;
            if (c.ecx & 2) != 0 {
                comp_off = (comp_off + 63) & !63;
            }
            if (user & (1u64 << i)) != 0 && std_off + sz <= 4096 && comp_off + sz <= len {
                out[std_off..std_off + sz].copy_from_slice(&raw[comp_off..comp_off + sz]);
            }
            comp_off += sz;
        }
        xsave
    }

    pub(super) fn set_xsave(&self, xsave: &KvmXsave) {
        let _inner = self.inner.lock();
        let bytes =
            unsafe { core::slice::from_raw_parts(xsave.region.as_ptr().cast::<u8>(), 4096) };
        let len = self.xstate_guest.byte_len().min(4096);
        let f1 = core::arch::x86_64::__cpuid_count(0xd, 1);
        if (f1.eax & (1 << 3)) == 0 {
            self.xstate_guest.write_bytes(0, &bytes[..len]);
            return;
        }
        let layout = unsafe { ax_cpu::virtualization::XstateLayout::current() };
        let user = layout.user_features();
        let full_mask = user | layout.supervisor_features();
        let mut buf = [0u8; 4096];
        buf[..512].copy_from_slice(&bytes[..512]);
        let xstate_bv = u64::from_le_bytes(bytes[512..520].try_into().unwrap_or([0; 8])) & user;
        let xcomp_bv = (1u64 << 63) | full_mask;
        buf[512..520].copy_from_slice(&xstate_bv.to_le_bytes());
        buf[520..528].copy_from_slice(&xcomp_bv.to_le_bytes());
        let mut comp_off = 576usize;
        for i in 2..63u32 {
            if (full_mask & (1u64 << i)) == 0 {
                continue;
            }
            let c = core::arch::x86_64::__cpuid_count(0xd, i);
            let sz = c.eax as usize;
            let std_off = c.ebx as usize;
            if (c.ecx & 2) != 0 {
                comp_off = (comp_off + 63) & !63;
            }
            if (user & (1u64 << i)) != 0 && std_off + sz <= 4096 && comp_off + sz <= len {
                buf[comp_off..comp_off + sz].copy_from_slice(&bytes[std_off..std_off + sz]);
            }
            comp_off += sz;
        }
        self.xstate_guest.write_bytes(0, &buf[..len]);
    }

    pub(super) fn get_xcrs(&self) -> KvmXcrs {
        let inner = self.inner.lock();
        let mut xcrs = KvmXcrs {
            nr_xcrs: 1,
            ..Default::default()
        };
        xcrs.xcrs[0] = KvmXcr {
            xcr: 0,
            reserved: 0,
            value: inner.hw.0.extended_state().xcr0(),
        };
        xcrs
    }

    pub(super) fn set_xcrs(&self, xcrs: &KvmXcrs) -> StarryResult<()> {
        let mut inner = self.inner.lock();
        for xcr in &xcrs.xcrs[..(xcrs.nr_xcrs as usize).min(16)] {
            if xcr.xcr == 0 {
                inner
                    .hw
                    .0
                    .extended_state_mut()
                    .set_xcr0(xcr.value)
                    .map_err(|_| StarryError::InvalidInput)?;
            }
        }
        Ok(())
    }

    pub(super) fn get_mp_state(&self) -> KvmMpState {
        KvmMpState {
            mp_state: self.mailbox.mp_state.load(Ordering::Acquire),
        }
    }

    pub(super) fn set_mp_state(&self, state: KvmMpState) {
        self.mailbox
            .mp_state
            .store(state.mp_state, Ordering::Release);
        self.mailbox.wake();
    }

    pub(super) fn get_debugregs(&self) -> KvmDebugregs {
        self.inner.lock().debugregs
    }

    pub(super) fn set_debugregs(&self, regs: KvmDebugregs) {
        self.inner.lock().debugregs = regs;
    }

    pub(super) fn get_tsc_khz(&self) -> u32 {
        self.inner.lock().tsc_khz
    }

    pub(super) fn set_tsc_khz(&self, khz: u32) {
        if khz > 0 {
            self.inner.lock().tsc_khz = khz;
        }
    }

    pub(super) fn set_vapic_addr(&self, addr: u64) {
        self.inner.lock().vapic_addr = addr;
    }

    fn complete_pending_userspace_exit(&self, inner: &mut KvmVcpuInner) -> StarryResult<()> {
        if let Some(pending) = inner.pending_io_in.take() {
            let max_bytes = usize::from(pending.size) * usize::try_from(pending.count).unwrap_or(1);
            if let Some(str_in) = pending.string {
                let mut buf = alloc::vec![0u8; max_bytes];
                // SAFETY: `run_page` covers `DATA_OFFSET + max_bytes <= size`.
                self.run_page.read_bytes(KvmRun::DATA_OFFSET, &mut buf);
                let mem = self.vm.memory.lock();
                let step_sz = isize::from(pending.size);
                let mut cur_gva = str_in.gva;
                for chunk in buf.chunks_exact(usize::from(pending.size)) {
                    write_guest_linear_bytes(&mem, &inner.sregs, cur_gva, chunk)?;
                    cur_gva = cur_gva.wrapping_add_signed(if str_in.df {
                        -step_sz as i64
                    } else {
                        step_sz as i64
                    });
                }
                let delta = if str_in.df {
                    -(i64::from(pending.count) * i64::from(pending.size))
                } else {
                    i64::from(pending.count) * i64::from(pending.size)
                };
                inner.regs.rdi = inner.regs.rdi.wrapping_add_signed(delta);
                if str_in.is_repeat {
                    inner.regs.rcx = inner.regs.rcx.saturating_sub(u64::from(pending.count));
                }
                if str_in.remain == 0 {
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(pending.insn_len));
                }
            } else {
                let mut buf = [0u8; 4];
                let len = usize::from(pending.size).min(4);
                self.run_page
                    .read_bytes(KvmRun::DATA_OFFSET, &mut buf[..len]);
                let val = u32::from_le_bytes(buf) as u64;
                inner.regs.rax = match pending.size {
                    1 => (inner.regs.rax & !0xff) | (val & 0xff),
                    2 => (inner.regs.rax & !0xffff) | (val & 0xffff),
                    4 => val & 0xffff_ffff,
                    _ => inner.regs.rax,
                };
                inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(pending.insn_len));
            }
        }

        if let Some(pending) = inner.pending_mmio_read.take() {
            let mut mmio_bytes = [0u8; 8];
            self.run_page
                .read_bytes(KvmRun::EXIT_PAYLOAD_OFFSET + 8, &mut mmio_bytes);
            let raw_val = u64::from_le_bytes(mmio_bytes);
            apply_mmio_read_result(&mut inner.regs, pending.target, raw_val);
            if let Some(step) = pending.string_step {
                apply_string_mmio_step(&mut inner.regs, step);
            }
            inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(pending.insn_len));
        }

        Ok(())
    }

    pub(super) fn run(&self, current: &UserTaskRef) -> StarryResult<usize> {
        let mut inner = self.inner.lock();
        self.complete_pending_userspace_exit(&mut inner)?;

        loop {
            if self.run_page.read_u8_volatile(KvmRun::IMMEDIATE_EXIT_OFFSET) != 0
                || current.as_thread().signal().has_pending_signal_work()
            {
                self.run_page
                    .write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_INTR);
                return Err(StarryError::Interrupted);
            }

            if let Some(timer_vec) = inner.vlapic.take_pending_timer_interrupt() {
                self.mailbox.push_apic(timer_vec, false);
            }

            if self.mailbox.mp_state.load(Ordering::Acquire) == KVM_MP_STATE_HALTED {
                if self.mailbox.has_pending() {
                    self.mailbox
                        .mp_state
                        .store(KVM_MP_STATE_RUNNABLE, Ordering::Release);
                } else {
                    self.run_page
                        .write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_HLT);
                    return Ok(0);
                }
            }

            let Some(capture) = ({
                let _active_vcpu = ActiveVcpuGuard::enter(&self.vm.active_vcpus);
                if self.vm.memory_updating.load(Ordering::SeqCst) {
                    None
                } else {
                    let ept_root =
                        PhysAddr::from_usize(self.vm.ept_root.load(Ordering::Acquire) as usize);
                    let KvmVcpuInner {
                        hw,
                        vmcs_initialized,
                        regs,
                        sregs,
                        msrs,
                        syscall_regs,
                        guest_cr2,
                        vlapic,
                        reinjection,
                        pending_exception,
                        debugregs,
                        cpuid,
                        ..
                    } = &mut *inner;

                    let _irq_guard = PreemptIrqSaveGuard::new();
                    // SAFETY: `PreemptIrqSaveGuard` disables preemption & IRQs on the active CPU.
                    unsafe { ensure_vmx_enabled_on_current_cpu()? };
                    // SAFETY: VMXON is active on this CPU and IRQs remain masked until unbind.
                    unsafe { hw.0.bind() }.map_err(|_| StarryError::BadState)?;
                    let inner_guard = VcpuUnbindGuard(&mut hw.0);

                if !*vmcs_initialized {
                    let controls = inner_guard
                        .0
                        .vmx_controls_mut()
                        .ok_or(StarryError::BadState)?;
                    init_vmcs_controls(controls, ept_root)?;
                    *vmcs_initialized = true;
                } else {
                    let controls = inner_guard
                        .0
                        .vmx_controls_mut()
                        .ok_or(StarryError::BadState)?;
                    let eptp = unsafe { EptPointer::for_current_cpu(ept_root, false) }
                        .map_err(|_| StarryError::OperationNotSupported)?;
                    controls
                        .write(VmcsControl64::EPTP, eptp.bits())
                        .map_err(|_| StarryError::BadState)?;
                    let _ = unsafe { eptp.invalidate() };
                }

                let mut fast_iters = 0u32;
                let mut dirty_full_sync = true;
                let capture = loop {
                    if let Some(timer_vec) = vlapic.take_pending_timer_interrupt() {
                        self.mailbox.push_apic(timer_vec, false);
                    }
                    if dirty_full_sync {
                        sync_state_to_vmcs(
                            inner_guard.0,
                            regs,
                            sregs,
                            msrs,
                            syscall_regs,
                            *guest_cr2,
                            debugregs.dr7,
                        )?;
                        dirty_full_sync = false;
                    } else {
                        sync_fast_to_vmcs(inner_guard.0, regs)?;
                    }
                    inject_pending_events(
                        inner_guard.0,
                        regs,
                        vlapic,
                        &self.mailbox,
                        reinjection,
                        pending_exception,
                    )?;

                    let hw_exit = unsafe { inner_guard.0.run() };
                    let cap = match hw_exit {
                        Ok(Exit::Vmx(exit_info)) => {
                            sync_fast_from_vmcs(inner_guard.0, regs)?;
                            capture_vmx_exit(inner_guard.0, exit_info)
                        }
                        Ok(Exit::Svm(_)) => return Err(StarryError::OperationNotSupported),
                        Err(err) => {
                            warn!("kvm vCPU run error: {err:?}");
                            break VmxExitCapture::RunError;
                        }
                    };

                    if fast_iters >= 128
                        || self.run_page.read_u8_volatile(KvmRun::IMMEDIATE_EXIT_OFFSET) != 0
                        || current.as_thread().signal().has_pending_signal_work()
                    {
                        sync_sregs_from_vmcs(inner_guard.0, sregs, msrs, syscall_regs, guest_cr2)?;
                        break cap;
                    }

                    let handled_fast = match &cap {
                        VmxExitCapture::Vmx(vmx_cap) if !vmx_cap.exit_info.entry_failure => {
                            let mut handled = true;
                            match vmx_cap.exit_info.exit_reason {
                                Ok(VmxExitReason::InterruptWindow) => {}
                                Ok(VmxExitReason::Init) => {
                                    regs.rip = 0xfff0;
                                    *sregs = KvmSregs::reset_state();
                                    dirty_full_sync = true;
                                }
                                Ok(VmxExitReason::Cpuid) => {
                                    let leaf = regs.rax as u32;
                                    let subleaf = regs.rcx as u32;
                                    let apic_enabled = (vlapic.apic_base() & (1 << 11)) != 0;
                                    let x2apic_enabled = (vlapic.apic_base() & (1 << 10)) != 0;
                                    let res = lookup_cpuid(
                                        cpuid.as_deref(),
                                        leaf,
                                        subleaf,
                                        sregs.cr4,
                                        apic_enabled,
                                        x2apic_enabled,
                                    );
                                    regs.rax = u64::from(res.eax);
                                    regs.rbx = u64::from(res.ebx);
                                    regs.rcx = u64::from(res.ecx);
                                    regs.rdx = u64::from(res.edx);
                                    regs.rip = regs.rip.wrapping_add(u64::from(
                                        vmx_cap.exit_info.exit_instruction_length,
                                    ));
                                }
                                Ok(VmxExitReason::Xsetbv) => {
                                    let index = regs.rcx as u32;
                                    let val =
                                        (regs.rdx & 0xffff_ffff) << 32 | (regs.rax & 0xffff_ffff);
                                    if index == 0 {
                                        let _ = inner_guard.0.extended_state_mut().set_xcr0(val);
                                        regs.rip = regs.rip.wrapping_add(u64::from(
                                            vmx_cap.exit_info.exit_instruction_length,
                                        ));
                                    } else {
                                        *pending_exception = Some((13, Some(0)));
                                    }
                                }
                                Ok(VmxExitReason::CrAccess) => {
                                    sync_sregs_from_vmcs(
                                        inner_guard.0,
                                        sregs,
                                        msrs,
                                        syscall_regs,
                                        guest_cr2,
                                    )?;
                                    apply_cr_access(regs, sregs, vlapic, vmx_cap);
                                    dirty_full_sync = true;
                                }
                                Ok(VmxExitReason::IoInstruction) => {
                                    handled = try_handle_fast_pio(&self.vm.irqchip, regs, vmx_cap);
                                }
                                Ok(VmxExitReason::MsrRead) => {
                                    sync_sregs_from_vmcs(
                                        inner_guard.0,
                                        sregs,
                                        msrs,
                                        syscall_regs,
                                        guest_cr2,
                                    )?;
                                    let index = regs.rcx as u32;
                                    match read_single_msr_fields(
                                        msrs,
                                        sregs,
                                        syscall_regs,
                                        vlapic,
                                        index,
                                    ) {
                                        Some(val) => {
                                            regs.rax = val & 0xffff_ffff;
                                            regs.rdx = val >> 32;
                                            regs.rip = regs.rip.wrapping_add(u64::from(
                                                vmx_cap.exit_info.exit_instruction_length,
                                            ));
                                        }
                                        None => {
                                            *pending_exception = Some((13, Some(0)));
                                        }
                                    }
                                }
                                Ok(VmxExitReason::MsrWrite) => {
                                    sync_sregs_from_vmcs(
                                        inner_guard.0,
                                        sregs,
                                        msrs,
                                        syscall_regs,
                                        guest_cr2,
                                    )?;
                                    let index = regs.rcx as u32;
                                    let val =
                                        (regs.rdx & 0xffff_ffff) << 32 | (regs.rax & 0xffff_ffff);
                                    if !write_single_msr_fields(
                                        msrs,
                                        sregs,
                                        syscall_regs,
                                        vlapic,
                                        index,
                                        val,
                                    ) {
                                        *pending_exception = Some((13, Some(0)));
                                    } else {
                                        regs.rip = regs.rip.wrapping_add(u64::from(
                                            vmx_cap.exit_info.exit_instruction_length,
                                        ));
                                        dirty_full_sync = true;
                                    }
                                }
                                _ => {
                                    handled = false;
                                }
                            }
                            if handled
                                && let Some(reinj) = vmx_cap.idt_vectoring
                                && reinj.valid
                            {
                                let ilen = if reinj.int_type.is_soft() {
                                    vmx_cap.exit_info.exit_instruction_length
                                } else {
                                    0
                                };
                                *reinjection = Some((reinj, ilen));
                            }
                            handled
                        }
                        _ => false,
                    };
                    if !handled_fast {
                        sync_sregs_from_vmcs(inner_guard.0, sregs, msrs, syscall_regs, guest_cr2)?;
                        break cap;
                    }
                    fast_iters += 1;
                };
                drop(inner_guard);
                Some(capture)
                }
            }) else {
                crate::task::yield_now();
                continue;
            };

            let step = self.handle_captured_exit(&mut inner, capture)?;
            match step {
                RunLoopAction::Continue => continue,
                RunLoopAction::YieldContinue => {
                    crate::task::yield_now();
                    continue;
                }
                RunLoopAction::HltWait => {
                    if !self.mailbox.has_pending() && !inner.vlapic.has_pending_timer_interrupt() {
                        let seq = self.mailbox.irq_seq.load(Ordering::Acquire);
                        self.mailbox
                            .waitq
                            .wait_timeout_until(Duration::from_millis(10), || {
                                self.mailbox.irq_seq.load(Ordering::Acquire) != seq
                                    || self.mailbox.has_pending()
                                    || inner.vlapic.has_pending_timer_interrupt()
                                    || self
                                        .run_page
                                        .read_u8_volatile(KvmRun::IMMEDIATE_EXIT_OFFSET)
                                        != 0
                                    || current.as_thread().signal().has_pending_signal_work()
                            });
                    }
                    continue;
                }
                RunLoopAction::ExitUserspace(exit) => {
                    write_userspace_exit(&self.run_page, &inner, &exit, self.vcpu_id);
                    if let UserspaceExit::IoIn {
                        size,
                        count,
                        insn_len,
                        string,
                        ..
                    } = exit
                    {
                        inner.pending_io_in = Some(PendingIoIn {
                            size,
                            count,
                            insn_len,
                            string,
                        });
                    }
                    return Ok(0);
                }
            }
        }
    }

    fn handle_captured_exit(
        &self,
        inner: &mut KvmVcpuInner,
        capture: VmxExitCapture,
    ) -> StarryResult<RunLoopAction> {
        let capture = match capture {
            VmxExitCapture::RunError => {
                return Ok(RunLoopAction::ExitUserspace(UserspaceExit::InternalError(
                    1,
                )));
            }
            VmxExitCapture::Vmx(cap) => cap,
        };

        if let Some(reinj) = capture.idt_vectoring
            && reinj.valid
        {
            let ilen = if reinj.int_type.is_soft() {
                capture.exit_info.exit_instruction_length
            } else {
                0
            };
            inner.reinjection = Some((reinj, ilen));
        }

        if capture.exit_info.entry_failure {
            return Ok(RunLoopAction::ExitUserspace(UserspaceExit::FailEntry(
                capture.exit_qualification as u64,
            )));
        }

        let Ok(reason) = capture.exit_info.exit_reason else {
            return Ok(RunLoopAction::ExitUserspace(UserspaceExit::Unknown(
                u64::from(capture.exit_info.exit_reason.unwrap_err()),
            )));
        };

        match reason {
            VmxExitReason::ExternalInterrupt => Ok(RunLoopAction::YieldContinue),
            VmxExitReason::InterruptWindow => Ok(RunLoopAction::Continue),
            VmxExitReason::PauseInstruction => {
                inner.regs.rip = inner
                    .regs
                    .rip
                    .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                Ok(RunLoopAction::YieldContinue)
            }
            VmxExitReason::Init => {
                inner.regs.rip = 0xfff0;
                inner.sregs = KvmSregs::reset_state();
                Ok(RunLoopAction::Continue)
            }
            VmxExitReason::Hlt => {
                inner.regs.rip = inner
                    .regs
                    .rip
                    .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                if self.vm.irqchip.has_irqchip() && (inner.regs.rflags & (1 << 9)) != 0 {
                    Ok(RunLoopAction::HltWait)
                } else {
                    self.mailbox
                        .mp_state
                        .store(KVM_MP_STATE_HALTED, Ordering::Release);
                    Ok(RunLoopAction::ExitUserspace(UserspaceExit::Hlt))
                }
            }
            VmxExitReason::TripleFault => Ok(RunLoopAction::ExitUserspace(UserspaceExit::Shutdown)),
            VmxExitReason::Cpuid => {
                let leaf = inner.regs.rax as u32;
                let subleaf = inner.regs.rcx as u32;
                let apic_enabled = (inner.vlapic.apic_base() & (1 << 11)) != 0;
                let x2apic_enabled = (inner.vlapic.apic_base() & (1 << 10)) != 0;
                let res = lookup_cpuid(
                    inner.cpuid.as_deref(),
                    leaf,
                    subleaf,
                    inner.sregs.cr4,
                    apic_enabled,
                    x2apic_enabled,
                );
                inner.regs.rax = u64::from(res.eax);
                inner.regs.rbx = u64::from(res.ebx);
                inner.regs.rcx = u64::from(res.ecx);
                inner.regs.rdx = u64::from(res.edx);
                inner.regs.rip = inner
                    .regs
                    .rip
                    .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                Ok(RunLoopAction::Continue)
            }
            VmxExitReason::Xsetbv => {
                let index = inner.regs.rcx as u32;
                let val = (inner.regs.rdx & 0xffff_ffff) << 32 | (inner.regs.rax & 0xffff_ffff);
                if index == 0 {
                    let _ = inner.hw.0.extended_state_mut().set_xcr0(val);
                    inner.regs.rip = inner
                        .regs
                        .rip
                        .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                    Ok(RunLoopAction::Continue)
                } else {
                    inner.pending_exception = Some((13, Some(0)));
                    Ok(RunLoopAction::Continue)
                }
            }
            VmxExitReason::CrAccess => {
                self.handle_cr_access(inner, &capture);
                Ok(RunLoopAction::Continue)
            }
            VmxExitReason::MsrRead => {
                let index = inner.regs.rcx as u32;
                match Self::read_single_msr(inner, index) {
                    Some(val) => {
                        inner.regs.rax = val & 0xffff_ffff;
                        inner.regs.rdx = val >> 32;
                        inner.regs.rip = inner
                            .regs
                            .rip
                            .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                    }
                    None => {
                        inner.pending_exception = Some((13, Some(0)));
                    }
                }
                Ok(RunLoopAction::Continue)
            }
            VmxExitReason::MsrWrite => {
                let index = inner.regs.rcx as u32;
                let val = (inner.regs.rdx & 0xffff_ffff) << 32 | (inner.regs.rax & 0xffff_ffff);
                if !Self::write_single_msr(inner, index, val) {
                    inner.pending_exception = Some((13, Some(0)));
                } else {
                    inner.regs.rip = inner
                        .regs
                        .rip
                        .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
                }
                Ok(RunLoopAction::Continue)
            }
            VmxExitReason::IoInstruction => self.handle_io_exit(inner, &capture),
            VmxExitReason::EptViolation => self.handle_ept_violation(inner, &capture),
            other => {
                warn!(
                    "kvm: unhandled VMX exit {other:?} at rip={:#x}",
                    inner.regs.rip
                );
                Ok(RunLoopAction::ExitUserspace(UserspaceExit::Unknown(
                    other as u64,
                )))
            }
        }
    }

    fn handle_cr_access(&self, inner: &mut KvmVcpuInner, capture: &CapturedVmxExit) {
        apply_cr_access(
            &mut inner.regs,
            &mut inner.sregs,
            &mut inner.vlapic,
            capture,
        );
    }

    fn handle_io_exit(
        &self,
        inner: &mut KvmVcpuInner,
        capture: &CapturedVmxExit,
    ) -> StarryResult<RunLoopAction> {
        let Some(ref io) = capture.io_info else {
            return Err(StarryError::BadState);
        };
        let insn_len = capture.exit_info.exit_instruction_length as u8;
        let width = match io.access_size {
            1 => X86AccessWidth::Byte,
            2 => X86AccessWidth::Word,
            4 => X86AccessWidth::Dword,
            _ => return Err(StarryError::InvalidInput),
        };

        if !io.is_string {
            if io.port == 0x80 {
                if io.is_in {
                    inner.regs.rax = match io.access_size {
                        1 => (inner.regs.rax & !0xff) | 0xff,
                        2 => (inner.regs.rax & !0xffff) | 0xffff,
                        4 => 0xffff_ffff,
                        _ => inner.regs.rax,
                    };
                }
                inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                return Ok(RunLoopAction::Continue);
            }
            if io.is_in {
                let mut data = [0u8; 4];
                if let Some(true) = self.vm.irqchip.handle_pio(io.port, width, true, &mut data) {
                    let val = u32::from_le_bytes(data) as u64;
                    inner.regs.rax = match io.access_size {
                        1 => (inner.regs.rax & !0xff) | (val & 0xff),
                        2 => (inner.regs.rax & !0xffff) | (val & 0xffff),
                        4 => val & 0xffff_ffff,
                        _ => inner.regs.rax,
                    };
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                    return Ok(RunLoopAction::Continue);
                }
                return Ok(RunLoopAction::ExitUserspace(UserspaceExit::IoIn {
                    size: io.access_size,
                    port: io.port,
                    count: 1,
                    insn_len,
                    string: None,
                }));
            } else {
                let mut data = (inner.regs.rax as u32).to_le_bytes();
                if let Some(true) = self.vm.irqchip.handle_pio(io.port, width, false, &mut data) {
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                    return Ok(RunLoopAction::Continue);
                }
                inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                return Ok(RunLoopAction::ExitUserspace(UserspaceExit::IoOut {
                    size: io.access_size,
                    port: io.port,
                    count: 1,
                    inline_data: data,
                    string_bytes: None,
                }));
            }
        }

        // String I/O (INS / OUTS / REP INS / REP OUTS)
        let mode = execution_mode_from_sregs(&inner.sregs);
        let df = (inner.regs.rflags & (1 << 10)) != 0;
        let total = if io.is_repeat {
            let cnt = match mode {
                ExecutionMode::Mode64 => inner.regs.rcx,
                ExecutionMode::Protected | ExecutionMode::Compatibility => {
                    inner.regs.rcx & 0xffff_ffff
                }
                ExecutionMode::Real => inner.regs.rcx & 0xffff,
            };
            if cnt == 0 {
                inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                return Ok(RunLoopAction::Continue);
            }
            cnt.min(u64::from(u32::MAX)) as u32
        } else {
            1
        };

        let max_buf_bytes = self.run_page.byte_len().saturating_sub(KvmRun::DATA_OFFSET);
        let max_items = (max_buf_bytes / usize::from(io.access_size)).max(1) as u32;
        let batch = total.min(max_items);
        let remain = total - batch;
        let gva = if io.is_in {
            linear_addr(mode, &inner.sregs.es, inner.regs.rdi)
        } else {
            linear_addr(mode, &inner.sregs.ds, inner.regs.rsi)
        };

        if io.is_in {
            return Ok(RunLoopAction::ExitUserspace(UserspaceExit::IoIn {
                size: io.access_size,
                port: io.port,
                count: batch,
                insn_len,
                string: Some(PendingStringIoIn {
                    gva,
                    df,
                    is_repeat: io.is_repeat,
                    remain,
                }),
            }));
        }

        // String OUT: read batch elements from guest memory now
        let elem_sz = usize::from(io.access_size);
        let mut out_bytes = alloc::vec![0u8; elem_sz * (batch as usize)];
        {
            let mem = self.vm.memory.lock();
            let mut cur_gva = gva;
            for chunk in out_bytes.chunks_exact_mut(elem_sz) {
                read_guest_linear_into(&mem, &inner.sregs, cur_gva, chunk)?;
                cur_gva = cur_gva.wrapping_add_signed(if df {
                    -(elem_sz as i64)
                } else {
                    elem_sz as i64
                });
            }
        }
        let delta = if df {
            -(i64::from(batch) * i64::from(io.access_size))
        } else {
            i64::from(batch) * i64::from(io.access_size)
        };
        inner.regs.rsi = inner.regs.rsi.wrapping_add_signed(delta);
        if io.is_repeat {
            inner.regs.rcx = inner.regs.rcx.saturating_sub(u64::from(batch));
        }
        if remain == 0 {
            inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
        }
        Ok(RunLoopAction::ExitUserspace(UserspaceExit::IoOut {
            size: io.access_size,
            port: io.port,
            count: batch,
            inline_data: [0; 4],
            string_bytes: Some(out_bytes),
        }))
    }

    fn handle_ept_violation(
        &self,
        inner: &mut KvmVcpuInner,
        capture: &CapturedVmxExit,
    ) -> StarryResult<RunLoopAction> {
        let gpa = capture.guest_phys_addr;
        let is_write = (capture.exit_qualification & (1 << 1)) != 0;

        let decoded = {
            let mem = self.vm.memory.lock();
            decode_mmio_instruction(&mem, &inner.regs, &inner.sregs, is_write)
        };
        let Some(decoded) = decoded else {
            warn!(
                "kvm: failed to decode EPT violation at gpa={gpa:#x} rip={:#x} write={is_write}",
                inner.regs.rip
            );
            return Ok(RunLoopAction::ExitUserspace(UserspaceExit::InternalError(
                3,
            )));
        };

        let lapic_base = inner.vlapic.apic_base() & !0xfff;
        if self.vm.irqchip.has_irqchip() && (lapic_base..lapic_base + LAPIC_SIZE).contains(&gpa) {
            let off = gpa - lapic_base;
            let mapped = X86GuestPhysAddr::from_usize(
                inner.vlapic.mmio_address_range().start.as_usize() + off as usize,
            );
            match decoded {
                DecodedMmio::Read {
                    width,
                    target,
                    insn_len,
                    string_step,
                } => {
                    let val = inner.vlapic.handle_mmio_read(mapped, width).unwrap_or(0) as u64;
                    apply_mmio_read_result(&mut inner.regs, target, val);
                    if let Some(step) = string_step {
                        apply_string_mmio_step(&mut inner.regs, step);
                    }
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                }
                DecodedMmio::Write {
                    width,
                    data,
                    insn_len,
                    string_step,
                } => {
                    if off == LAPIC_EOI_OFFSET {
                        if let Some(vec) = inner.vlapic.handle_eoi() {
                            self.vm.irqchip.broadcast_ioapic_eoi(vec);
                        }
                    } else {
                        let _ = inner.vlapic.handle_mmio_write(mapped, width, data as usize);
                    }
                    if let Some(step) = string_step {
                        apply_string_mmio_step(&mut inner.regs, step);
                    }
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                }
            }
            return Ok(RunLoopAction::Continue);
        }

        let width_val = match decoded {
            DecodedMmio::Read { width, .. } | DecodedMmio::Write { width, .. } => width,
        };
        let write_val = match decoded {
            DecodedMmio::Write { data, .. } => data,
            DecodedMmio::Read { .. } => 0,
        };
        if let Some(ioapic_val) = self
            .vm
            .irqchip
            .handle_ioapic_mmio(gpa, width_val, is_write, write_val)
        {
            match decoded {
                DecodedMmio::Read {
                    target,
                    insn_len,
                    string_step,
                    ..
                } => {
                    apply_mmio_read_result(&mut inner.regs, target, ioapic_val);
                    if let Some(step) = string_step {
                        apply_string_mmio_step(&mut inner.regs, step);
                    }
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                }
                DecodedMmio::Write {
                    insn_len,
                    string_step,
                    ..
                } => {
                    if let Some(step) = string_step {
                        apply_string_mmio_step(&mut inner.regs, step);
                    }
                    inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                }
            }
            return Ok(RunLoopAction::Continue);
        }

        let width_bytes = match width_val {
            X86AccessWidth::Byte => 1u32,
            X86AccessWidth::Word => 2,
            X86AccessWidth::Dword => 4,
            X86AccessWidth::Qword => 8,
        };
        match decoded {
            DecodedMmio::Write {
                data,
                insn_len,
                string_step,
                ..
            } => {
                if let Some(step) = string_step {
                    apply_string_mmio_step(&mut inner.regs, step);
                }
                inner.regs.rip = inner.regs.rip.wrapping_add(u64::from(insn_len));
                Ok(RunLoopAction::ExitUserspace(UserspaceExit::Mmio {
                    phys_addr: gpa,
                    data: data.to_le_bytes(),
                    len: width_bytes,
                    is_write: 1,
                }))
            }
            DecodedMmio::Read {
                target,
                insn_len,
                string_step,
                ..
            } => {
                inner.pending_mmio_read = Some(PendingMmioRead {
                    target,
                    insn_len,
                    string_step,
                });
                Ok(RunLoopAction::ExitUserspace(UserspaceExit::Mmio {
                    phys_addr: gpa,
                    data: [0; 8],
                    len: width_bytes,
                    is_write: 0,
                }))
            }
        }
    }
}

struct CapturedVmxExit {
    exit_info: VmxExitInfo,
    exit_qualification: usize,
    guest_phys_addr: u64,
    idt_vectoring: Option<VmxInterruptInfo>,
    io_info: Option<VmxIoExitInfo>,
    cr_access: Option<CrAccessInfo>,
}

enum VmxExitCapture {
    Vmx(CapturedVmxExit),
    RunError,
}

fn capture_vmx_exit(hw: &Vcpu<SharedControlPage>, exit_info: VmxExitInfo) -> VmxExitCapture {
    let controls = hw.vmx_controls();
    let exit_qualification = controls
        .and_then(|c| c.read(VmcsReadOnlyNW::EXIT_QUALIFICATION).ok())
        .unwrap_or(0);
    let guest_phys_addr = controls
        .and_then(|c| c.read(VmcsReadOnly64::GUEST_PHYSICAL_ADDR).ok())
        .unwrap_or(0);
    let idt_vectoring = controls.and_then(|c| c.idt_vectoring_info().ok());
    let io_info = if exit_info.exit_reason == Ok(VmxExitReason::IoInstruction) {
        controls.and_then(|c| c.io_exit_info().ok())
    } else {
        None
    };
    let cr_access = if exit_info.exit_reason == Ok(VmxExitReason::CrAccess) {
        Some(CrAccessInfo::decode(exit_qualification))
    } else {
        None
    };
    let _ = controls.and_then(|c| c.read(VmcsReadOnlyNW::GUEST_LINEAR_ADDR).ok());
    let _ = controls.and_then(|c| c.read(VmcsReadOnly32::VMEXIT_INTERRUPTION_INFO).ok());
    let _ = controls.and_then(|c| c.read(VmcsReadOnly32::VMEXIT_INTERRUPTION_ERR_CODE).ok());

    VmxExitCapture::Vmx(CapturedVmxExit {
        exit_info,
        exit_qualification,
        guest_phys_addr,
        idt_vectoring,
        io_info,
        cr_access,
    })
}

enum RunLoopAction {
    Continue,
    YieldContinue,
    HltWait,
    ExitUserspace(UserspaceExit),
}

enum UserspaceExit {
    Hlt,
    Shutdown,
    FailEntry(u64),
    Unknown(u64),
    InternalError(u32),
    IoOut {
        size: u8,
        port: u16,
        count: u32,
        inline_data: [u8; 4],
        string_bytes: Option<Vec<u8>>,
    },
    IoIn {
        size: u8,
        port: u16,
        count: u32,
        insn_len: u8,
        string: Option<PendingStringIoIn>,
    },
    Mmio {
        phys_addr: u64,
        data: [u8; 8],
        len: u32,
        is_write: u8,
    },
}

fn sanitize_rflags(rflags: u64) -> u64 {
    ((rflags & 0x003f_ffff) | 0x2) & !0x8028
}

fn filter_allowed(cap: VmxControlCapabilities, candidates: &[u32]) -> u32 {
    let mut mask = 0u32;
    for &bit in candidates {
        if cap.allows(bit) {
            mask |= bit;
        }
    }
    mask
}

fn init_vmcs_controls(
    controls: &mut VmxControls<SharedControlPage>,
    ept_root: PhysAddr,
) -> StarryResult<()> {
    // SAFETY: Caller holds bound VMCS on an active VMX CPU.
    unsafe {
        let pin_cap = VmxControl::PinBased
            .capabilities()
            .map_err(|_| StarryError::OperationNotSupported)?;
        let pin_set = filter_allowed(
            pin_cap,
            &[
                PinbasedControls::EXTERNAL_INTERRUPT_EXITING.bits(),
                PinbasedControls::NMI_EXITING.bits(),
            ],
        );
        controls
            .initialize_control(VmxControl::PinBased, pin_set, 0)
            .map_err(|_| StarryError::OperationNotSupported)?;

        let pri_cap = VmxControl::Primary
            .capabilities()
            .map_err(|_| StarryError::OperationNotSupported)?;
        let pri_req = PrimaryControls::HLT_EXITING.bits()
            | PrimaryControls::USE_IO_BITMAPS.bits()
            | PrimaryControls::USE_MSR_BITMAPS.bits()
            | PrimaryControls::SECONDARY_CONTROLS.bits()
            | filter_allowed(
                pri_cap,
                &[
                    PrimaryControls::CR8_LOAD_EXITING.bits(),
                    PrimaryControls::CR8_STORE_EXITING.bits(),
                ],
            );
        if !pri_cap.allows(
            PrimaryControls::HLT_EXITING.bits()
                | PrimaryControls::USE_IO_BITMAPS.bits()
                | PrimaryControls::USE_MSR_BITMAPS.bits()
                | PrimaryControls::SECONDARY_CONTROLS.bits(),
        ) {
            return Err(StarryError::OperationNotSupported);
        }
        let pri_clear = filter_allowed(
            pri_cap,
            &[
                PrimaryControls::CR3_LOAD_EXITING.bits(),
                PrimaryControls::CR3_STORE_EXITING.bits(),
                PrimaryControls::INVLPG_EXITING.bits(),
                PrimaryControls::UNCOND_IO_EXITING.bits(),
                PrimaryControls::INTERRUPT_WINDOW_EXITING.bits(),
                PrimaryControls::PAUSE_EXITING.bits(),
                PrimaryControls::RDTSC_EXITING.bits(),
            ],
        );
        controls
            .initialize_control(VmxControl::Primary, pri_req, pri_clear)
            .map_err(|_| StarryError::OperationNotSupported)?;

        let sec_cap = VmxControl::Secondary
            .capabilities()
            .map_err(|_| StarryError::OperationNotSupported)?;
        let sec_req =
            SecondaryControls::ENABLE_EPT.bits() | SecondaryControls::UNRESTRICTED_GUEST.bits();
        if !sec_cap.allows(sec_req) {
            return Err(StarryError::OperationNotSupported);
        }
        let sec_opt = filter_allowed(
            sec_cap,
            &[
                SecondaryControls::ENABLE_RDTSCP.bits(),
                SecondaryControls::ENABLE_INVPCID.bits(),
                SecondaryControls::ENABLE_XSAVES_XRSTORS.bits(),
            ],
        );
        controls
            .initialize_control(VmxControl::Secondary, sec_req | sec_opt, 0)
            .map_err(|_| StarryError::OperationNotSupported)?;

        let exit_cap = VmxControl::Exit
            .capabilities()
            .map_err(|_| StarryError::OperationNotSupported)?;
        let exit_req = ExitControls::HOST_ADDRESS_SPACE_SIZE.bits();
        if !exit_cap.allows(exit_req) {
            return Err(StarryError::OperationNotSupported);
        }
        let exit_opt = filter_allowed(
            exit_cap,
            &[
                ExitControls::SAVE_DEBUG_CONTROLS.bits(),
                ExitControls::SAVE_IA32_PAT.bits(),
                ExitControls::LOAD_IA32_PAT.bits(),
                ExitControls::SAVE_IA32_EFER.bits(),
                ExitControls::LOAD_IA32_EFER.bits(),
            ],
        );
        controls
            .initialize_control(VmxControl::Exit, exit_req | exit_opt, 0)
            .map_err(|_| StarryError::OperationNotSupported)?;

        let entry_cap = VmxControl::Entry
            .capabilities()
            .map_err(|_| StarryError::OperationNotSupported)?;
        let entry_opt = filter_allowed(
            entry_cap,
            &[
                EntryControls::LOAD_DEBUG_CONTROLS.bits(),
                EntryControls::LOAD_IA32_PAT.bits(),
                EntryControls::LOAD_IA32_EFER.bits(),
            ],
        );
        controls
            .initialize_control(
                VmxControl::Entry,
                entry_opt,
                EntryControls::IA32E_MODE_GUEST.bits(),
            )
            .map_err(|_| StarryError::OperationNotSupported)?;
    }

    // Pass through MSRs atomically saved/restored by VMCS + `vmx.S`.
    for msr in [
        MSR_IA32_STAR,
        MSR_IA32_LSTAR,
        MSR_IA32_CSTAR,
        MSR_IA32_FMASK,
        MSR_IA32_KERNEL_GS_BASE,
        MSR_IA32_FS_BASE,
        MSR_IA32_GS_BASE,
        MSR_IA32_SYSENTER_CS,
        MSR_IA32_SYSENTER_ESP,
        MSR_IA32_SYSENTER_EIP,
    ] {
        let _ = controls.set_msr_read_intercept(msr, false);
        let _ = controls.set_msr_write_intercept(msr, false);
    }
    let _ = controls.set_msr_read_intercept(MSR_IA32_TSC, false);

    let [io_a, io_b] = controls.io_addresses();
    controls
        .write(VmcsControl64::IO_BITMAP_A_ADDR, io_a.as_usize() as u64)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsControl64::IO_BITMAP_B_ADDR, io_b.as_usize() as u64)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(
            VmcsControl64::MSR_BITMAPS_ADDR,
            controls.msr_address().as_usize() as u64,
        )
        .map_err(|_| StarryError::BadState)?;

    let eptp = unsafe { EptPointer::for_current_cpu(ept_root, false) }
        .map_err(|_| StarryError::OperationNotSupported)?;
    controls
        .write(VmcsControl64::EPTP, eptp.bits())
        .map_err(|_| StarryError::BadState)?;
    let _ = unsafe { eptp.invalidate() };
    controls
        .write(VmcsControl32::EXCEPTION_BITMAP, 0)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsControl32::CR3_TARGET_COUNT, 0)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest64::LINK_PTR, u64::MAX)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest64::IA32_DEBUGCTL, 0)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest32::ACTIVITY_STATE, 0)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest32::INTERRUPTIBILITY_STATE, 0)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::PENDING_DBG_EXCEPTIONS, 0)
        .map_err(|_| StarryError::BadState)?;
    Ok(())
}

fn write_user_segment(
    controls: &mut VmxControls<SharedControlPage>,
    sel_field: ax_cpu::virtualization::VmcsField<u16, ax_cpu::virtualization::VmcsReadWrite>,
    base_field: ax_cpu::virtualization::VmcsField<usize, ax_cpu::virtualization::VmcsReadWrite>,
    limit_field: ax_cpu::virtualization::VmcsField<u32, ax_cpu::virtualization::VmcsReadWrite>,
    ar_field: ax_cpu::virtualization::VmcsField<u32, ax_cpu::virtualization::VmcsReadWrite>,
    mut seg: KvmSegment,
    force_accessed: bool,
) -> StarryResult<()> {
    if seg.unusable == 0 && force_accessed {
        seg.type_ |= 1;
    }
    controls
        .write(sel_field, seg.selector)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(base_field, seg.base as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(limit_field, seg.limit)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(ar_field, seg.to_vmx_access_rights())
        .map_err(|_| StarryError::BadState)?;
    Ok(())
}

fn read_vmx_segment(
    controls: &VmxControls<SharedControlPage>,
    sel_field: ax_cpu::virtualization::VmcsField<u16, ax_cpu::virtualization::VmcsReadWrite>,
    base_field: ax_cpu::virtualization::VmcsField<usize, ax_cpu::virtualization::VmcsReadWrite>,
    limit_field: ax_cpu::virtualization::VmcsField<u32, ax_cpu::virtualization::VmcsReadWrite>,
    ar_field: ax_cpu::virtualization::VmcsField<u32, ax_cpu::virtualization::VmcsReadWrite>,
) -> StarryResult<KvmSegment> {
    let sel = controls
        .read(sel_field)
        .map_err(|_| StarryError::BadState)?;
    let base = controls
        .read(base_field)
        .map_err(|_| StarryError::BadState)? as u64;
    let limit = controls
        .read(limit_field)
        .map_err(|_| StarryError::BadState)?;
    let ar = controls.read(ar_field).map_err(|_| StarryError::BadState)?;
    Ok(KvmSegment::from_vmx_access_rights(base, limit, sel, ar))
}

fn sync_state_to_vmcs(
    hw: &mut Vcpu<SharedControlPage>,
    regs: &KvmRegs,
    sregs: &mut KvmSregs,
    msrs: &GuestMsrState,
    syscall_regs: &SyscallRegisters,
    guest_cr2: u64,
    dr7: u64,
) -> StarryResult<()> {
    {
        let g = hw.registers_mut();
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
    hw.set_page_fault_address(guest_cr2);
    if let Some(sys) = hw.syscall_registers_mut() {
        *sys = *syscall_regs;
    }

    let controls = hw.vmx_controls_mut().ok_or(StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RSP, regs.rsp as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RIP, regs.rip as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RFLAGS, sanitize_rflags(regs.rflags) as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::DR7, dr7 as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest64::IA32_PAT, msrs.pat)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest32::IA32_SYSENTER_CS, msrs.sysenter_cs as u32)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::IA32_SYSENTER_ESP, msrs.sysenter_esp as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::IA32_SYSENTER_EIP, msrs.sysenter_eip as usize)
        .map_err(|_| StarryError::BadState)?;

    write_user_segment(
        controls,
        VmcsGuest16::CS_SELECTOR,
        VmcsGuestNW::CS_BASE,
        VmcsGuest32::CS_LIMIT,
        VmcsGuest32::CS_ACCESS_RIGHTS,
        sregs.cs,
        true,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::DS_SELECTOR,
        VmcsGuestNW::DS_BASE,
        VmcsGuest32::DS_LIMIT,
        VmcsGuest32::DS_ACCESS_RIGHTS,
        sregs.ds,
        true,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::ES_SELECTOR,
        VmcsGuestNW::ES_BASE,
        VmcsGuest32::ES_LIMIT,
        VmcsGuest32::ES_ACCESS_RIGHTS,
        sregs.es,
        true,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::FS_SELECTOR,
        VmcsGuestNW::FS_BASE,
        VmcsGuest32::FS_LIMIT,
        VmcsGuest32::FS_ACCESS_RIGHTS,
        sregs.fs,
        true,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::GS_SELECTOR,
        VmcsGuestNW::GS_BASE,
        VmcsGuest32::GS_LIMIT,
        VmcsGuest32::GS_ACCESS_RIGHTS,
        sregs.gs,
        true,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::SS_SELECTOR,
        VmcsGuestNW::SS_BASE,
        VmcsGuest32::SS_LIMIT,
        VmcsGuest32::SS_ACCESS_RIGHTS,
        sregs.ss,
        true,
    )?;

    let mut tr = sregs.tr;
    if tr.unusable != 0 || tr.present == 0 {
        tr = KvmSegment::tss_reset();
    } else {
        tr.type_ |= 2;
    }
    write_user_segment(
        controls,
        VmcsGuest16::TR_SELECTOR,
        VmcsGuestNW::TR_BASE,
        VmcsGuest32::TR_LIMIT,
        VmcsGuest32::TR_ACCESS_RIGHTS,
        tr,
        false,
    )?;
    write_user_segment(
        controls,
        VmcsGuest16::LDTR_SELECTOR,
        VmcsGuestNW::LDTR_BASE,
        VmcsGuest32::LDTR_LIMIT,
        VmcsGuest32::LDTR_ACCESS_RIGHTS,
        sregs.ldt,
        false,
    )?;

    controls
        .write(VmcsGuestNW::GDTR_BASE, sregs.gdt.base as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest32::GDTR_LIMIT, u32::from(sregs.gdt.limit))
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::IDTR_BASE, sregs.idt.base as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuest32::IDTR_LIMIT, u32::from(sregs.idt.limit))
        .map_err(|_| StarryError::BadState)?;

    const PE: u64 = 1 << 0;
    const NW: u64 = 1 << 29;
    const CD: u64 = 1 << 30;
    const PG: u64 = 1 << 31;
    const VMXE: u64 = 1 << 13;

    // SAFETY: Running at ring 0 on a VMX-capable CPU.
    let (cr0_fixed0, cr0_fixed1, cr4_fixed0, cr4_fixed1) = unsafe {
        (
            x86::msr::rdmsr(0x486) & !(PE | PG),
            x86::msr::rdmsr(0x487) & !(NW | CD),
            x86::msr::rdmsr(0x488),
            x86::msr::rdmsr(0x489),
        )
    };
    let guest_cr0 = (sregs.cr0 & cr0_fixed1) | cr0_fixed0;
    controls
        .write(VmcsGuestNW::CR0, guest_cr0 as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsControlNW::CR0_READ_SHADOW, sregs.cr0 as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(
            VmcsControlNW::CR0_GUEST_HOST_MASK,
            (cr0_fixed0 | !cr0_fixed1) as usize,
        )
        .map_err(|_| StarryError::BadState)?;

    let guest_cr4 = ((sregs.cr4 | VMXE) & cr4_fixed1) | cr4_fixed0;
    controls
        .write(VmcsGuestNW::CR4, guest_cr4 as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsControlNW::CR4_READ_SHADOW, sregs.cr4 as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(
            VmcsControlNW::CR4_GUEST_HOST_MASK,
            (cr4_fixed0 | !cr4_fixed1 | VMXE) as usize,
        )
        .map_err(|_| StarryError::BadState)?;

    controls
        .write(VmcsGuestNW::CR3, sregs.cr3 as usize)
        .map_err(|_| StarryError::BadState)?;
    if (sregs.cr0 & PG) != 0 && (sregs.efer & (1 << 8)) != 0 {
        sregs.efer |= 1 << 10;
    } else if (sregs.cr0 & PG) == 0 {
        sregs.efer &= !(1 << 10);
    }
    controls
        .write(VmcsGuest64::IA32_EFER, sregs.efer)
        .map_err(|_| StarryError::BadState)?;
    controls
        .synchronize_long_mode(sregs.cr0)
        .map_err(|_| StarryError::InvalidInput)?;

    Ok(())
}

fn inject_pending_events(
    hw: &mut Vcpu<SharedControlPage>,
    regs: &KvmRegs,
    vlapic: &mut EmulatedLocalApic<KvmVlapicHost>,
    mailbox: &VcpuIrqMailbox,
    reinjection: &mut Option<(VmxInterruptInfo, u32)>,
    pending_exception: &mut Option<(u8, Option<u32>)>,
) -> StarryResult<()> {
    let controls = hw.vmx_controls_mut().ok_or(StarryError::BadState)?;

    if let Some((info, insn_len)) = reinjection.take() {
        let ctrl = controls
            .read(VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS)
            .map_err(|_| StarryError::BadState)?;
        let _ = controls.write(
            VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS,
            ctrl & !PrimaryControls::INTERRUPT_WINDOW_EXITING.bits(),
        );
        controls
            .inject_interrupt(info, insn_len)
            .map_err(|_| StarryError::BadState)?;
        return Ok(());
    }

    if let Some((vec, err)) = pending_exception.take() {
        controls
            .inject_interrupt(
                VmxInterruptInfo {
                    vector: vec,
                    int_type: VmxInterruptionType::HardException,
                    err_code: err,
                    valid: true,
                },
                0,
            )
            .map_err(|_| StarryError::BadState)?;
        return Ok(());
    }

    let intr_state = controls
        .read(VmcsGuest32::INTERRUPTIBILITY_STATE)
        .map_err(|_| StarryError::BadState)?;
    let irq_allowed = (regs.rflags & (1 << 9)) != 0 && (intr_state & 0b11) == 0;

    let ctrl = controls
        .read(VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS)
        .map_err(|_| StarryError::BadState)?;

    if irq_allowed {
        let chosen =
            if let Some((vec, level)) = mailbox.pop_apic(|v| vlapic.can_accept_interrupt(v)) {
                vlapic.accept_interrupt(vec, level);
                Some(vec)
            } else {
                mailbox.pop_extint()
            };

        if let Some(vec) = chosen {
            let _ = controls.write(
                VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS,
                ctrl & !PrimaryControls::INTERRUPT_WINDOW_EXITING.bits(),
            );
            controls
                .inject_interrupt(
                    VmxInterruptInfo {
                        vector: vec,
                        int_type: VmxInterruptionType::External,
                        err_code: None,
                        valid: true,
                    },
                    0,
                )
                .map_err(|_| StarryError::BadState)?;
            return Ok(());
        }
    }

    let wants_window = mailbox.has_pending() || vlapic.has_pending_timer_interrupt();
    let new_ctrl = if wants_window {
        ctrl | PrimaryControls::INTERRUPT_WINDOW_EXITING.bits()
    } else {
        ctrl & !PrimaryControls::INTERRUPT_WINDOW_EXITING.bits()
    };
    if new_ctrl != ctrl {
        let _ = controls.write(VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS, new_ctrl);
    }
    Ok(())
}

fn sync_fast_from_vmcs(hw: &Vcpu<SharedControlPage>, regs: &mut KvmRegs) -> StarryResult<()> {
    let g = hw.registers();
    regs.rax = g.rax;
    regs.rbx = g.rbx;
    regs.rcx = g.rcx;
    regs.rdx = g.rdx;
    regs.rsi = g.rsi;
    regs.rdi = g.rdi;
    regs.rbp = g.rbp;
    regs.r8 = g.r8;
    regs.r9 = g.r9;
    regs.r10 = g.r10;
    regs.r11 = g.r11;
    regs.r12 = g.r12;
    regs.r13 = g.r13;
    regs.r14 = g.r14;
    regs.r15 = g.r15;

    let controls = hw.vmx_controls().ok_or(StarryError::BadState)?;
    regs.rsp = controls
        .read(VmcsGuestNW::RSP)
        .map_err(|_| StarryError::BadState)? as u64;
    regs.rip = controls
        .read(VmcsGuestNW::RIP)
        .map_err(|_| StarryError::BadState)? as u64;
    regs.rflags = controls
        .read(VmcsGuestNW::RFLAGS)
        .map_err(|_| StarryError::BadState)? as u64;
    Ok(())
}

fn sync_fast_to_vmcs(hw: &mut Vcpu<SharedControlPage>, regs: &KvmRegs) -> StarryResult<()> {
    {
        let g = hw.registers_mut();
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
    let controls = hw.vmx_controls_mut().ok_or(StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RSP, regs.rsp as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RIP, regs.rip as usize)
        .map_err(|_| StarryError::BadState)?;
    controls
        .write(VmcsGuestNW::RFLAGS, regs.rflags as usize)
        .map_err(|_| StarryError::BadState)?;
    Ok(())
}

fn sync_sregs_from_vmcs(
    hw: &Vcpu<SharedControlPage>,
    sregs: &mut KvmSregs,
    msrs: &mut GuestMsrState,
    syscall_regs: &mut SyscallRegisters,
    guest_cr2: &mut u64,
) -> StarryResult<()> {
    *guest_cr2 = hw.page_fault_address();
    *syscall_regs = hw.syscall_registers();

    let controls = hw.vmx_controls().ok_or(StarryError::BadState)?;

    msrs.pat = controls
        .read(VmcsGuest64::IA32_PAT)
        .map_err(|_| StarryError::BadState)?;
    msrs.sysenter_cs = u64::from(
        controls
            .read(VmcsGuest32::IA32_SYSENTER_CS)
            .map_err(|_| StarryError::BadState)?,
    );
    msrs.sysenter_esp = controls
        .read(VmcsGuestNW::IA32_SYSENTER_ESP)
        .map_err(|_| StarryError::BadState)? as u64;
    msrs.sysenter_eip = controls
        .read(VmcsGuestNW::IA32_SYSENTER_EIP)
        .map_err(|_| StarryError::BadState)? as u64;

    sregs.cs = read_vmx_segment(
        controls,
        VmcsGuest16::CS_SELECTOR,
        VmcsGuestNW::CS_BASE,
        VmcsGuest32::CS_LIMIT,
        VmcsGuest32::CS_ACCESS_RIGHTS,
    )?;
    sregs.ds = read_vmx_segment(
        controls,
        VmcsGuest16::DS_SELECTOR,
        VmcsGuestNW::DS_BASE,
        VmcsGuest32::DS_LIMIT,
        VmcsGuest32::DS_ACCESS_RIGHTS,
    )?;
    sregs.es = read_vmx_segment(
        controls,
        VmcsGuest16::ES_SELECTOR,
        VmcsGuestNW::ES_BASE,
        VmcsGuest32::ES_LIMIT,
        VmcsGuest32::ES_ACCESS_RIGHTS,
    )?;
    sregs.fs = read_vmx_segment(
        controls,
        VmcsGuest16::FS_SELECTOR,
        VmcsGuestNW::FS_BASE,
        VmcsGuest32::FS_LIMIT,
        VmcsGuest32::FS_ACCESS_RIGHTS,
    )?;
    sregs.gs = read_vmx_segment(
        controls,
        VmcsGuest16::GS_SELECTOR,
        VmcsGuestNW::GS_BASE,
        VmcsGuest32::GS_LIMIT,
        VmcsGuest32::GS_ACCESS_RIGHTS,
    )?;
    sregs.ss = read_vmx_segment(
        controls,
        VmcsGuest16::SS_SELECTOR,
        VmcsGuestNW::SS_BASE,
        VmcsGuest32::SS_LIMIT,
        VmcsGuest32::SS_ACCESS_RIGHTS,
    )?;
    sregs.tr = read_vmx_segment(
        controls,
        VmcsGuest16::TR_SELECTOR,
        VmcsGuestNW::TR_BASE,
        VmcsGuest32::TR_LIMIT,
        VmcsGuest32::TR_ACCESS_RIGHTS,
    )?;
    sregs.ldt = read_vmx_segment(
        controls,
        VmcsGuest16::LDTR_SELECTOR,
        VmcsGuestNW::LDTR_BASE,
        VmcsGuest32::LDTR_LIMIT,
        VmcsGuest32::LDTR_ACCESS_RIGHTS,
    )?;

    sregs.gdt.base = controls
        .read(VmcsGuestNW::GDTR_BASE)
        .map_err(|_| StarryError::BadState)? as u64;
    sregs.gdt.limit = controls
        .read(VmcsGuest32::GDTR_LIMIT)
        .map_err(|_| StarryError::BadState)? as u16;
    sregs.idt.base = controls
        .read(VmcsGuestNW::IDTR_BASE)
        .map_err(|_| StarryError::BadState)? as u64;
    sregs.idt.limit = controls
        .read(VmcsGuest32::IDTR_LIMIT)
        .map_err(|_| StarryError::BadState)? as u16;

    let cr0_hw = controls
        .read(VmcsGuestNW::CR0)
        .map_err(|_| StarryError::BadState)? as u64;
    let cr0_shadow = controls
        .read(VmcsControlNW::CR0_READ_SHADOW)
        .map_err(|_| StarryError::BadState)? as u64;
    let cr0_mask = controls
        .read(VmcsControlNW::CR0_GUEST_HOST_MASK)
        .map_err(|_| StarryError::BadState)? as u64;
    sregs.cr0 = (cr0_shadow & cr0_mask) | (cr0_hw & !cr0_mask);

    let cr4_hw = controls
        .read(VmcsGuestNW::CR4)
        .map_err(|_| StarryError::BadState)? as u64;
    let cr4_shadow = controls
        .read(VmcsControlNW::CR4_READ_SHADOW)
        .map_err(|_| StarryError::BadState)? as u64;
    let cr4_mask = controls
        .read(VmcsControlNW::CR4_GUEST_HOST_MASK)
        .map_err(|_| StarryError::BadState)? as u64;
    sregs.cr4 = (cr4_shadow & cr4_mask) | (cr4_hw & !cr4_mask);

    sregs.cr2 = *guest_cr2;
    sregs.cr3 = controls
        .read(VmcsGuestNW::CR3)
        .map_err(|_| StarryError::BadState)? as u64;
    sregs.efer = controls
        .read(VmcsGuest64::IA32_EFER)
        .map_err(|_| StarryError::BadState)?;
    Ok(())
}

fn write_userspace_exit(
    run_page: &KernelControlPage,
    inner: &KvmVcpuInner,
    exit: &UserspaceExit,
    vcpu_id: u32,
) {
    let if_flag = u8::from(inner.regs.rflags & (1 << 9) != 0);
    run_page.write_u8_volatile(KvmRun::READY_FOR_IRQ_OFFSET, if_flag);
    run_page.write_u8_volatile(KvmRun::IF_FLAG_OFFSET, if_flag);
    run_page.write_u64_volatile(KvmRun::CR8_OFFSET, inner.sregs.cr8);
    run_page.write_u64_volatile(KvmRun::APIC_BASE_OFFSET, inner.sregs.apic_base);

    match exit {
        UserspaceExit::Hlt => {
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_HLT);
        }
        UserspaceExit::Shutdown => {
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_SHUTDOWN);
        }
        UserspaceExit::FailEntry(reason) => {
            let fail = KvmRunFailEntry {
                hardware_entry_failure_reason: *reason,
                cpu: vcpu_id,
                padding: 0,
            };
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_FAIL_ENTRY);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                bytemuck::bytes_of(&fail),
            );
        }
        UserspaceExit::Unknown(reason) => {
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_UNKNOWN);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                &reason.to_le_bytes(),
            );
        }
        UserspaceExit::InternalError(suberror) => {
            let err = KvmRunInternalError {
                suberror: *suberror,
                ndata: 0,
                data: [0; 16],
            };
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_INTERNAL_ERROR);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                bytemuck::bytes_of(&err),
            );
        }
        UserspaceExit::IoOut {
            size,
            port,
            count,
            inline_data,
            string_bytes,
        } => {
            if let Some(bytes) = string_bytes {
                run_page.write_bytes(KvmRun::DATA_OFFSET, bytes);
            } else {
                let len = usize::from(*size).min(4);
                let mut padded = [0u8; 4];
                padded[..len].copy_from_slice(&inline_data[..len]);
                run_page.write_bytes(KvmRun::DATA_OFFSET, &padded);
            }
            let io = KvmRunIo {
                direction: KVM_EXIT_IO_OUT,
                size: *size,
                port: *port,
                count: *count,
                data_offset: KvmRun::DATA_OFFSET as u64,
            };
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_IO);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                bytemuck::bytes_of(&io),
            );
        }
        UserspaceExit::IoIn {
            size, port, count, ..
        } => {
            let io = KvmRunIo {
                direction: KVM_EXIT_IO_IN,
                size: *size,
                port: *port,
                count: *count,
                data_offset: KvmRun::DATA_OFFSET as u64,
            };
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_IO);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                bytemuck::bytes_of(&io),
            );
        }
        UserspaceExit::Mmio {
            phys_addr,
            data,
            len,
            is_write,
        } => {
            let mmio = KvmRunMmio {
                phys_addr: *phys_addr,
                data: *data,
                len: *len,
                is_write: *is_write,
                padding: [0; 3],
            };
            run_page.write_u32_volatile(KvmRun::EXIT_REASON_OFFSET, KVM_EXIT_MMIO);
            run_page.write_payload_volatile(
                KvmRun::EXIT_PAYLOAD_OFFSET,
                KvmRun::EXIT_PAYLOAD_LEN,
                bytemuck::bytes_of(&mmio),
            );
        }
    }
}

fn read_single_msr_fields(
    msrs: &GuestMsrState,
    sregs: &KvmSregs,
    syscall_regs: &SyscallRegisters,
    vlapic: &KvmVlapic,
    index: u32,
) -> Option<u64> {
    let apic_base = vlapic.apic_base();
    if (0x800..=0x83f).contains(&index) {
        return vlapic
            .handle_msr_read(X86MsrAddr::new(index as usize), X86AccessWidth::Qword)
            .ok()
            .map(|v| v as u64);
    }
    get_msr_from_state(
        msrs,
        index,
        sregs.efer,
        apic_base,
        sregs.fs.base,
        sregs.gs.base,
        syscall_regs,
    )
}

fn write_single_msr_fields(
    msrs: &mut GuestMsrState,
    sregs: &mut KvmSregs,
    syscall_regs: &mut SyscallRegisters,
    vlapic: &mut KvmVlapic,
    index: u32,
    data: u64,
) -> bool {
    if (0x800..=0x83f).contains(&index) {
        return vlapic
            .handle_msr_write(
                X86MsrAddr::new(index as usize),
                X86AccessWidth::Qword,
                data as usize,
            )
            .is_ok();
    }
    if let Some(slot) = is_mtrr_fixed_msr(index) {
        msrs.mtrr_fixed[slot] = data;
        return true;
    }
    if (0x200..0x210).contains(&index) {
        let pair = ((index - 0x200) / 2) as usize;
        if index & 1 == 0 {
            msrs.mtrr_phys_base[pair] = data;
        } else {
            msrs.mtrr_phys_mask[pair] = data;
        }
        return true;
    }
    match index {
        MSR_IA32_TSC => {
            msrs.tsc_offset = (data as i64).wrapping_sub(read_host_tsc() as i64);
            true
        }
        MSR_IA32_TSC_ADJUST => {
            msrs.tsc_adjust = data;
            true
        }
        MSR_IA32_TSC_AUX => {
            msrs.tsc_aux = data;
            true
        }
        MSR_IA32_APIC_BASE => {
            if vlapic.set_apic_base(data).is_ok() {
                sregs.apic_base = vlapic.apic_base();
                true
            } else {
                false
            }
        }
        MSR_IA32_SYSENTER_CS => {
            msrs.sysenter_cs = data;
            true
        }
        MSR_IA32_SYSENTER_ESP => {
            msrs.sysenter_esp = data;
            true
        }
        MSR_IA32_SYSENTER_EIP => {
            msrs.sysenter_eip = data;
            true
        }
        MSR_IA32_MISC_ENABLE => {
            msrs.misc_enable = data;
            true
        }
        MSR_IA32_PAT => {
            msrs.pat = data;
            true
        }
        MSR_IA32_MTRR_DEF_TYPE => {
            msrs.mtrr_def_type = data;
            true
        }
        MSR_IA32_MCG_STATUS => {
            msrs.mcg_status = data;
            true
        }
        MSR_IA32_EFER => {
            sregs.efer = data & ((1 << 0) | (1 << 8) | (1 << 10) | (1 << 11));
            true
        }
        MSR_IA32_STAR => {
            syscall_regs.star = data;
            true
        }
        MSR_IA32_LSTAR => {
            if !is_canonical_addr(data) {
                return false;
            }
            syscall_regs.lstar = data;
            true
        }
        MSR_IA32_CSTAR => {
            if !is_canonical_addr(data) {
                return false;
            }
            syscall_regs.cstar = data;
            true
        }
        MSR_IA32_FMASK => {
            syscall_regs.fmask = data;
            true
        }
        MSR_IA32_FS_BASE => {
            if !is_canonical_addr(data) {
                return false;
            }
            sregs.fs.base = data;
            true
        }
        MSR_IA32_GS_BASE => {
            if !is_canonical_addr(data) {
                return false;
            }
            sregs.gs.base = data;
            true
        }
        MSR_IA32_KERNEL_GS_BASE => {
            if !is_canonical_addr(data) {
                return false;
            }
            syscall_regs.kernel_gs_base = data;
            true
        }
        MSR_KVM_WALL_CLOCK_NEW => {
            msrs.kvm_wall_clock = data;
            true
        }
        MSR_KVM_SYSTEM_TIME_NEW => {
            msrs.kvm_system_time = data;
            true
        }
        _ => false,
    }
}

fn apply_cr_access(
    regs: &mut KvmRegs,
    sregs: &mut KvmSregs,
    vlapic: &mut KvmVlapic,
    capture: &CapturedVmxExit,
) {
    let Some(info) = capture.cr_access.as_ref() else {
        return;
    };
    const CR0_PE: u64 = 1 << 0;
    const CR0_TS: u64 = 1 << 3;
    const CR0_PG: u64 = 1 << 31;
    const EFER_LME: u64 = 1 << 8;
    const EFER_LMA: u64 = 1 << 10;

    match info.access_type {
        0 => {
            let val = read_gpr(regs, info.gpr);
            match info.cr_number {
                0 => {
                    sregs.cr0 = val;
                    if (val & CR0_PG) != 0 && (sregs.efer & EFER_LME) != 0 {
                        sregs.efer |= EFER_LMA;
                    } else if (val & CR0_PG) == 0 {
                        sregs.efer &= !EFER_LMA;
                    }
                }
                3 => sregs.cr3 = val,
                4 => sregs.cr4 = val,
                8 => {
                    let cr8 = val & 0xf;
                    sregs.cr8 = cr8;
                    let lapic_base = vlapic.mmio_address_range().start.as_usize();
                    let _ = vlapic.handle_mmio_write(
                        X86GuestPhysAddr::from_usize(lapic_base + 0x80),
                        X86AccessWidth::Dword,
                        (cr8 << 4) as usize,
                    );
                }
                _ => {}
            }
        }
        1 => {
            let val = match info.cr_number {
                0 => sregs.cr0,
                3 => sregs.cr3,
                4 => sregs.cr4,
                8 => sregs.cr8 & 0xf,
                _ => 0,
            };
            write_gpr(regs, info.gpr, val);
        }
        2 => {
            sregs.cr0 &= !CR0_TS;
        }
        3 => {
            let pe = sregs.cr0 & CR0_PE;
            sregs.cr0 = (sregs.cr0 & !0xf) | u64::from(info.lmsw_source_data & 0xf) | pe;
        }
        _ => {}
    }
    regs.rip = regs
        .rip
        .wrapping_add(u64::from(capture.exit_info.exit_instruction_length));
}

fn try_handle_fast_pio(
    irqchip: &KvmIrqRouter,
    regs: &mut KvmRegs,
    capture: &CapturedVmxExit,
) -> bool {
    let Some(ref io) = capture.io_info else {
        return false;
    };
    if io.is_string {
        return false;
    }
    if !matches!(io.port, 0x20 | 0x21 | 0xa0 | 0xa1 | 0x80) {
        return false;
    }
    let insn_len = capture.exit_info.exit_instruction_length as u8;
    let width = match io.access_size {
        1 => X86AccessWidth::Byte,
        2 => X86AccessWidth::Word,
        4 => X86AccessWidth::Dword,
        _ => return false,
    };
    if io.port == 0x80 {
        if io.is_in {
            regs.rax = match io.access_size {
                1 => (regs.rax & !0xff) | 0xff,
                2 => (regs.rax & !0xffff) | 0xffff,
                4 => 0xffff_ffff,
                _ => regs.rax,
            };
        }
        regs.rip = regs.rip.wrapping_add(u64::from(insn_len));
        return true;
    }
    if !irqchip.has_irqchip() {
        return false;
    }
    if io.is_in {
        let mut data = [0u8; 4];
        if let Some(true) = irqchip.handle_pio(io.port, width, true, &mut data) {
            let val = u32::from_le_bytes(data) as u64;
            regs.rax = match io.access_size {
                1 => (regs.rax & !0xff) | (val & 0xff),
                2 => (regs.rax & !0xffff) | (val & 0xffff),
                4 => val & 0xffff_ffff,
                _ => regs.rax,
            };
            regs.rip = regs.rip.wrapping_add(u64::from(insn_len));
            return true;
        }
    } else {
        let mut data = (regs.rax as u32).to_le_bytes();
        if let Some(true) = irqchip.handle_pio(io.port, width, false, &mut data) {
            regs.rip = regs.rip.wrapping_add(u64::from(insn_len));
            return true;
        }
    }
    false
}
