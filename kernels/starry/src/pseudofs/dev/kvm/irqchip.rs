//! In-kernel PIC, IOAPIC, PIT2, and per-vCPU LAPIC emulation backed by `x86_vlapic`.

use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};

use ax_cpu::PhysAddr;
use ax_lazyinit::OnceLock;
use ax_plat::mem::{phys_to_virt, virt_to_phys};
use ax_time::monotonic_time_nanos;
use ax_task::{
    sync::{RawSpinLock, WaitQueue},
    thread::ThreadBuilder,
};
use x86_vlapic::{
    EmulatedIoApic, EmulatedLocalApic, EmulatedPic, EmulatedPit, IoApicInterrupt, X86AccessWidth,
    X86GuestPhysAddr, X86HostPhysAddr, X86HostVirtAddr, X86InterruptVector, X86Port,
    X86TimerAction, X86TimerCallback, X86VcpuId, X86VlapicHostOps, X86VlapicResult,
    X86VlapicRuntimeOps, X86VmId,
};

use super::{
    abi::{
        KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER,
        KVM_IRQCHIP_PIC_SLAVE, KVM_MP_STATE_RUNNABLE, KvmIrqRoutingEntry, KvmLapicState, KvmMsi,
    },
    mem::{alloc_zeroed_frame_4k, dealloc_frame_4k},
};
use crate::{StarryError, StarryResult, sync::Mutex};

// Standard PC IOAPIC / LAPIC GPA bases
pub const LAPIC_SIZE: u64 = 0x1000;
pub const LAPIC_EOI_OFFSET: u64 = 0x0b0;
pub const IOAPIC_DEFAULT_BASE: u64 = 0xfec0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;

struct TimerEntry {
    id: u64,
    deadline_ns: u64,
    cancelled: Arc<AtomicBool>,
    callback: X86TimerCallback,
}

struct TimerQueueState {
    next_id: u64,
    running_id: Option<u64>,
    entries: Vec<TimerEntry>,
}

impl TimerQueueState {
    const fn new() -> Self {
        Self {
            next_id: 1,
            running_id: None,
            entries: Vec::new(),
        }
    }
}

static KVM_TIMER_LOCK: RawSpinLock<TimerQueueState> = RawSpinLock::new(TimerQueueState::new());
static KVM_TIMER_WAITQ: WaitQueue = WaitQueue::new();
static KVM_TIMER_EPOCH: AtomicU64 = AtomicU64::new(0);
static KVM_TIMER_STARTED: OnceLock<()> = OnceLock::new();

fn ensure_kvm_timer_worker() -> StarryResult<()> {
    KVM_TIMER_STARTED
        .get_or_try_init(|| {
            let mut name = String::new();
            name.try_reserve_exact(9)
                .map_err(|_| StarryError::NoMemory)?;
            name.push_str("kvm-timer");
            let handle = ThreadBuilder::new(name)
                .spawn(kvm_timer_worker)
                .map_err(|_| StarryError::ResourceBusy)?;
            drop(handle);
            Ok::<(), StarryError>(())
        })
        .copied()
}

fn kvm_timer_worker() {
    loop {
        let epoch = KVM_TIMER_EPOCH.load(Ordering::Acquire);
        enum NextAction {
            Sleep(Option<u64>),
            Fire(TimerEntry),
        }
        let next = {
            let mut q = KVM_TIMER_LOCK.lock_irqsave();
            q.entries.retain(|e| !e.cancelled.load(Ordering::Acquire));
            let best = q
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.deadline_ns)
                .map(|(idx, e)| (idx, e.deadline_ns));
            match best {
                None => NextAction::Sleep(None),
                Some((idx, dl)) => {
                    let now = monotonic_time_nanos();
                    if dl > now {
                        NextAction::Sleep(Some(dl - now))
                    } else {
                        let entry = q.entries.swap_remove(idx);
                        q.running_id = Some(entry.id);
                        NextAction::Fire(entry)
                    }
                }
            }
        };

        match next {
            NextAction::Sleep(None) => {
                KVM_TIMER_WAITQ.wait_until(|| KVM_TIMER_EPOCH.load(Ordering::Acquire) != epoch);
            }
            NextAction::Sleep(Some(delta_ns)) => {
                KVM_TIMER_WAITQ.wait_timeout_until(Duration::from_nanos(delta_ns), || {
                    KVM_TIMER_EPOCH.load(Ordering::Acquire) != epoch
                });
            }
            NextAction::Fire(mut entry) => {
                let rearm = if !entry.cancelled.load(Ordering::Acquire) {
                    let now = monotonic_time_nanos();
                    match (entry.callback)(now) {
                        X86TimerAction::Complete => None,
                        X86TimerAction::Rearm(next_dl) => Some(next_dl),
                    }
                } else {
                    None
                };
                {
                    let mut q = KVM_TIMER_LOCK.lock_irqsave();
                    q.running_id = None;
                    if let Some(next_dl) = rearm
                        && !entry.cancelled.load(Ordering::Acquire)
                    {
                        let min_dl = monotonic_time_nanos().saturating_add(10_000_000);
                        entry.deadline_ns = next_dl.max(min_dl);
                        q.entries.push(entry);
                    }
                }
                KVM_TIMER_EPOCH.fetch_add(1, Ordering::Release);
                KVM_TIMER_WAITQ.notify_all();
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct KvmTimerHandle {
    id: u64,
}

#[derive(Clone)]
pub struct KvmVlapicRuntime {
    pub(super) vm_id: X86VmId,
    pub(super) vcpu_id: X86VcpuId,
    pub(super) router: Option<Arc<KvmIrqRouter>>,
}

pub struct KvmVlapicHost;

impl X86VlapicHostOps for KvmVlapicHost {
    type TimerHandle = KvmTimerHandle;
    type Runtime = KvmVlapicRuntime;

    fn alloc_frame() -> Option<X86HostPhysAddr> {
        alloc_zeroed_frame_4k().map(|p| X86HostPhysAddr::from_usize(p.as_usize()))
    }

    fn dealloc_frame(paddr: X86HostPhysAddr) {
        dealloc_frame_4k(PhysAddr::from_usize(paddr.as_usize()));
    }

    fn phys_to_virt(paddr: X86HostPhysAddr) -> X86HostVirtAddr {
        X86HostVirtAddr::from_usize(phys_to_virt(PhysAddr::from_usize(paddr.as_usize())).as_usize())
    }

    fn virt_to_phys(vaddr: X86HostVirtAddr) -> X86HostPhysAddr {
        X86HostPhysAddr::from_usize(
            virt_to_phys(ax_cpu::VirtAddr::from_usize(vaddr.as_usize())).as_usize(),
        )
    }

    fn unbound_runtime(vm_id: X86VmId, vcpu_id: X86VcpuId) -> Self::Runtime {
        KvmVlapicRuntime {
            vm_id,
            vcpu_id,
            router: None,
        }
    }

    fn current_time_nanos() -> u64 {
        monotonic_time_nanos()
    }
}

impl X86VlapicRuntimeOps for KvmVlapicRuntime {
    type TimerHandle = KvmTimerHandle;

    fn vm_id(&self) -> X86VmId {
        self.vm_id
    }

    fn vcpu_id(&self) -> X86VcpuId {
        self.vcpu_id
    }

    fn vcpu_count(&self) -> usize {
        self.router
            .as_ref()
            .map_or(1, |r| r.targets.lock_irqsave().len().max(1))
    }

    fn active_vcpu_mask(&self) -> usize {
        let count = self.vcpu_count().min(usize::BITS as usize);
        if count == usize::BITS as usize {
            usize::MAX
        } else {
            (1usize << count) - 1
        }
    }

    fn inject_interrupt(
        &self,
        target_vcpu_id: X86VcpuId,
        vector: X86InterruptVector,
    ) -> X86VlapicResult {
        if let Some(router) = &self.router {
            router.queue_apic_interrupt(target_vcpu_id, vector, false);
        }
        Ok(())
    }

    fn inject_pit_irq(&self) -> X86VlapicResult {
        if let Some(router) = &self.router {
            router.deliver_pit_irq();
        }
        Ok(())
    }

    fn register_timer(
        &self,
        deadline_nanos: u64,
        callback: X86TimerCallback,
    ) -> X86VlapicResult<Self::TimerHandle> {
        ensure_kvm_timer_worker().map_err(|_| x86_vlapic::X86VlapicError::TimerUnavailable)?;
        unsafe { self.register_hard_timer(deadline_nanos, callback) }
    }

    unsafe fn register_hard_timer(
        &self,
        deadline_nanos: u64,
        callback: X86TimerCallback,
    ) -> X86VlapicResult<Self::TimerHandle> {
        let id = {
            let mut q = KVM_TIMER_LOCK.lock_irqsave();
            let id = q.next_id;
            q.next_id = q.next_id.wrapping_add(1).max(1);
            q.entries.push(TimerEntry {
                id,
                deadline_ns: deadline_nanos,
                cancelled: Arc::new(AtomicBool::new(false)),
                callback,
            });
            id
        };
        KVM_TIMER_EPOCH.fetch_add(1, Ordering::Release);
        KVM_TIMER_WAITQ.notify_all();
        Ok(KvmTimerHandle { id })
    }

    fn wait_timer_progress(&self) {
        crate::task::yield_now();
    }

    fn cancel_timer(&self, handle: Self::TimerHandle) -> X86VlapicResult {
        self.cancel_timer_nowait(handle)?;
        let deadline = monotonic_time_nanos().saturating_add(50_000_000);
        while KVM_TIMER_LOCK.lock_irqsave().running_id == Some(handle.id) {
            if monotonic_time_nanos() >= deadline {
                return Err(x86_vlapic::X86VlapicError::TimerUnavailable);
            }
            crate::task::yield_now();
        }
        Ok(())
    }

    fn cancel_timer_nowait(&self, handle: Self::TimerHandle) -> X86VlapicResult {
        {
            let mut q = KVM_TIMER_LOCK.lock_irqsave();
            for entry in &q.entries {
                if entry.id == handle.id {
                    entry.cancelled.store(true, Ordering::Release);
                }
            }
            q.entries.retain(|e| e.id != handle.id);
        }
        KVM_TIMER_EPOCH.fetch_add(1, Ordering::Release);
        KVM_TIMER_WAITQ.notify_all();
        Ok(())
    }
}

pub(super) struct VcpuIrqMailbox {
    pending_apic: RawSpinLock<VecDeque<(u8, bool)>>,
    pending_extint: RawSpinLock<VecDeque<u8>>,
    pub mp_state: AtomicU32,
    pub irq_seq: AtomicU64,
    pub waitq: WaitQueue,
}

impl VcpuIrqMailbox {
    pub(super) fn new(_vcpu_id: u32) -> Arc<Self> {
        Arc::new(Self {
            pending_apic: RawSpinLock::new(VecDeque::new()),
            pending_extint: RawSpinLock::new(VecDeque::new()),
            mp_state: AtomicU32::new(KVM_MP_STATE_RUNNABLE),
            irq_seq: AtomicU64::new(0),
            waitq: WaitQueue::new(),
        })
    }

    pub(super) fn wake(&self) {
        self.irq_seq.fetch_add(1, Ordering::Release);
        self.waitq.notify_all();
    }

    pub(super) fn push_apic(&self, vector: u8, level: bool) {
        {
            let mut q = self.pending_apic.lock_irqsave();
            if !q.iter().any(|&(v, _)| v == vector) {
                q.push_back((vector, level));
            }
        }
        self.wake();
    }

    pub(super) fn push_extint(&self, vector: u8) {
        {
            let mut q = self.pending_extint.lock_irqsave();
            if !q.contains(&vector) {
                q.push_back(vector);
            }
        }
        self.wake();
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending_apic.lock_irqsave().is_empty()
            || !self.pending_extint.lock_irqsave().is_empty()
    }

    pub(super) fn pop_apic(&self, can_accept: impl Fn(u8) -> bool) -> Option<(u8, bool)> {
        let mut q = self.pending_apic.lock_irqsave();
        if let Some(pos) = q.iter().position(|&(vec, _)| can_accept(vec)) {
            q.remove(pos)
        } else {
            None
        }
    }

    pub(super) fn pop_extint(&self) -> Option<u8> {
        self.pending_extint.lock_irqsave().pop_front()
    }
}

pub struct KvmIrqRouter {
    pub(super) irqchip_enabled: AtomicBool,
    pub(super) pic: EmulatedPic,
    pub(super) ioapic: EmulatedIoApic,
    pub(super) pit: Mutex<Option<EmulatedPit<KvmVlapicHost>>>,
    targets: RawSpinLock<Vec<Arc<VcpuIrqMailbox>>>,
    routing: Mutex<Vec<KvmIrqRoutingEntry>>,
    gsi_levels: RawSpinLock<[bool; 24]>,
}

impl KvmIrqRouter {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            irqchip_enabled: AtomicBool::new(false),
            pic: EmulatedPic::new(),
            ioapic: EmulatedIoApic::new_default(),
            pit: Mutex::new(None),
            targets: RawSpinLock::new(Vec::new()),
            routing: Mutex::new(Vec::new()),
            gsi_levels: RawSpinLock::new([false; 24]),
        })
    }

    pub(super) fn register_vcpu(&self, mailbox: Arc<VcpuIrqMailbox>) {
        self.targets.lock_irqsave().push(mailbox);
    }

    pub(super) fn create_irqchip(&self) -> StarryResult<()> {
        ensure_kvm_timer_worker()?;
        self.irqchip_enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn create_pit2(self: &Arc<Self>, vm_id: usize) -> StarryResult<()> {
        ensure_kvm_timer_worker()?;
        let mut pit_guard = self.pit.lock();
        if pit_guard.is_some() {
            return Err(StarryError::AlreadyExists);
        }
        let runtime = KvmVlapicRuntime {
            vm_id,
            vcpu_id: 0,
            router: Some(self.clone()),
        };
        *pit_guard = Some(EmulatedPit::new_for_vcpu_with_runtime(runtime, vm_id, 0));
        Ok(())
    }

    pub(super) fn has_irqchip(&self) -> bool {
        self.irqchip_enabled.load(Ordering::Acquire)
    }

    pub(super) fn queue_apic_interrupt(&self, target_vcpu_id: usize, vector: u8, level: bool) {
        let target = {
            let guard = self.targets.lock_irqsave();
            guard.get(target_vcpu_id).cloned()
        };
        if let Some(mb) = target {
            mb.push_apic(vector, level);
        }
    }

    fn deliver_ioapic_interrupt(&self, intr: IoApicInterrupt) {
        self.queue_apic_interrupt(0, intr.vector, intr.level_triggered);
    }

    pub(super) fn deliver_pit_irq(&self) {
        if !self.has_irqchip() {
            return;
        }
        if let Some(claim) = self.pic.claim_irq(0) {
            let target = self.targets.lock_irqsave().first().cloned();
            if let Some(mb) = target {
                mb.push_extint(claim.vector());
            }
        }
        // Standard PC MPS/ACPI routes PIT IRQ0 to IOAPIC pin 2 (and legacy pin 0 if unmasked).
        // Pulse the line (assert then deassert) so level-triggered pin configurations do not
        // re-fire infinitely on every LAPIC EOI.
        if let Some(intr) = self.ioapic.set_gsi_level(2, true) {
            self.deliver_ioapic_interrupt(intr);
        } else if let Some(intr) = self.ioapic.set_gsi_level(0, true) {
            self.deliver_ioapic_interrupt(intr);
        }
        let _ = self.ioapic.set_gsi_level(2, false);
        let _ = self.ioapic.set_gsi_level(0, false);
    }

    pub(super) fn set_gsi_routing(&self, entries: Vec<KvmIrqRoutingEntry>) {
        *self.routing.lock() = entries;
    }

    pub(super) fn set_irq_line(&self, gsi: u32, level: u32) -> i32 {
        if !self.has_irqchip() {
            return 0;
        }
        let asserted = level != 0;
        let idx = gsi as usize;
        if idx < 24 {
            let prev = {
                let mut lv = self.gsi_levels.lock_irqsave();
                let old = lv[idx];
                lv[idx] = asserted;
                old
            };
            if idx < 16
                && asserted
                && !prev
                && let Some(claim) = self.pic.claim_irq(idx as u8)
            {
                let target = self.targets.lock_irqsave().first().cloned();
                if let Some(mb) = target {
                    mb.push_extint(claim.vector());
                }
            }
        }

        let routes = self.routing.lock().clone();
        if routes.is_empty() {
            if idx < 24
                && let Some(intr) = self.ioapic.set_gsi_level(idx, asserted)
            {
                self.deliver_ioapic_interrupt(intr);
                return 1;
            }
            return 0;
        }

        let mut delivered = 0;
        for entry in routes {
            if entry.gsi != gsi {
                continue;
            }
            match entry.kind {
                KVM_IRQ_ROUTING_IRQCHIP => {
                    let chip = entry.payload[0];
                    let pin = entry.payload[1] as usize;
                    if chip == KVM_IRQCHIP_IOAPIC && pin < 24 {
                        if let Some(intr) = self.ioapic.set_gsi_level(pin, asserted) {
                            self.deliver_ioapic_interrupt(intr);
                            delivered = 1;
                        }
                    } else if (chip == KVM_IRQCHIP_PIC_MASTER || chip == KVM_IRQCHIP_PIC_SLAVE)
                        && asserted
                    {
                        let irq = if chip == KVM_IRQCHIP_PIC_MASTER {
                            pin
                        } else {
                            pin + 8
                        };
                        if irq < 16
                            && let Some(claim) = self.pic.claim_irq(irq as u8)
                        {
                            let target = self.targets.lock_irqsave().first().cloned();
                            if let Some(mb) = target {
                                mb.push_extint(claim.vector());
                                delivered = 1;
                            }
                        }
                    }
                }
                KVM_IRQ_ROUTING_MSI if asserted => {
                    let addr_lo = entry.payload[0];
                    let data = entry.payload[2];
                    self.signal_msi_raw(addr_lo, data);
                    delivered = 1;
                }
                _ => {}
            }
        }
        delivered
    }

    pub(super) fn signal_msi(&self, msi: KvmMsi) -> StarryResult<()> {
        self.signal_msi_raw(msi.address_lo, msi.data);
        Ok(())
    }

    fn signal_msi_raw(&self, addr_lo: u32, data: u32) {
        let dest_id = ((addr_lo >> 12) & 0xff) as usize;
        let vector = (data & 0xff) as u8;
        let level = (data & (1 << 15)) != 0;
        if vector >= 16 {
            self.queue_apic_interrupt(dest_id, vector, level);
        }
    }

    pub(super) fn broadcast_ioapic_eoi(&self, vector: u8) {
        if let Some(eoi) = self.ioapic.end_of_interrupt(vector)
            && let Some(intr) = eoi.pending
        {
            self.deliver_ioapic_interrupt(intr);
        }
    }

    pub(super) fn handle_pio(
        &self,
        port: u16,
        width: X86AccessWidth,
        is_in: bool,
        data: &mut [u8],
    ) -> Option<bool> {
        if !self.has_irqchip() {
            return None;
        }
        let pic_hit = matches!(port, 0x20 | 0x21 | 0xa0 | 0xa1);
        if pic_hit {
            if is_in {
                let v = self
                    .pic
                    .handle_read(X86Port::new(port), width)
                    .unwrap_or(0xff);
                data[0] = v as u8;
            } else {
                let _ = self
                    .pic
                    .handle_write(X86Port::new(port), width, usize::from(data[0]));
                if let Some(claim) = self.pic.claim_pending_interrupt() {
                    let target = self.targets.lock_irqsave().first().cloned();
                    if let Some(mb) = target {
                        mb.push_extint(claim.vector());
                    }
                }
            }
            return Some(true);
        }

        let pit_hit = matches!(port, 0x40..=0x43 | 0x61);
        if pit_hit {
            let pit_guard = self.pit.lock();
            if let Some(pit) = pit_guard.as_ref() {
                if is_in {
                    let v = pit.handle_read(X86Port::new(port), width).unwrap_or(0);
                    data[0] = v as u8;
                } else {
                    let _ = pit.handle_write(X86Port::new(port), width, usize::from(data[0]));
                }
                return Some(true);
            }
        }
        None
    }

    pub(super) fn handle_ioapic_mmio(
        &self,
        addr: u64,
        width: X86AccessWidth,
        is_write: bool,
        val: u64,
    ) -> Option<u64> {
        if !self.has_irqchip()
            || !(IOAPIC_DEFAULT_BASE..IOAPIC_DEFAULT_BASE + IOAPIC_SIZE).contains(&addr)
        {
            return None;
        }
        let gpa = X86GuestPhysAddr::from_usize(addr as usize);
        if is_write {
            let _ = self.ioapic.handle_write(gpa, width, val as usize);
            Some(0)
        } else {
            Some(self.ioapic.handle_read(gpa, width).unwrap_or(0) as u64)
        }
    }
}

impl Drop for KvmIrqRouter {
    fn drop(&mut self) {
        if let Some(pit) = self.pit.lock().take() {
            let _ = pit.suspend();
        }
    }
}

pub(super) fn read_lapic_state<H: X86VlapicHostOps>(
    vlapic: &EmulatedLocalApic<H>,
) -> KvmLapicState {
    let mut state = KvmLapicState::default();
    let base = vlapic.mmio_address_range().start.as_usize();
    // Copy standard xAPIC register backing page (1024 bytes).
    let page_paddr = vlapic.virtual_apic_page_addr();
    let src: *const u8 = phys_to_virt(PhysAddr::from_usize(page_paddr.as_usize())).as_ptr();
    // SAFETY: `virtual_apic_page_addr` points to a 4 KiB LAPIC register page.
    unsafe {
        core::ptr::copy_nonoverlapping(src, state.regs.as_mut_ptr(), 1024);
    }
    let _ = base;
    state
}

pub(super) fn write_lapic_state<H: X86VlapicHostOps>(
    vlapic: &mut EmulatedLocalApic<H>,
    state: &KvmLapicState,
) {
    let base = vlapic.mmio_address_range().start.as_usize();
    // Replay standard writable architectural registers through `handle_mmio_write`.
    for off in [
        0x020usize, 0x080, 0x0d0, 0x0e0, 0x0f0, 0x2f0, 0x320, 0x330, 0x340, 0x350, 0x360, 0x370,
        0x3e0, 0x380,
    ] {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&state.regs[off..off + 4]);
        let val = u32::from_le_bytes(bytes) as usize;
        let _ = vlapic.handle_mmio_write(
            X86GuestPhysAddr::from_usize(base + off),
            X86AccessWidth::Dword,
            val,
        );
    }
}
