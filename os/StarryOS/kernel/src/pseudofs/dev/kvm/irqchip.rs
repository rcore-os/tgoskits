//! In-kernel `x86_64` interrupt controller subsystem (`PIC`, `IOAPIC`, `PIT`,
//! GSI routing, `KVM_SIGNAL_MSI`, `KVM_IOEVENTFD`, and `KVM_IRQFD`) built on
//! top of `virtualization/x86_vlapic` and StarryOS `EventFd`.

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    task::Wake,
    vec::Vec,
};
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Waker,
    time::Duration,
};

use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::{PhysAddr, VirtAddr};
use ax_runtime::hal::{
    mem::{phys_to_virt, virt_to_phys},
    time::monotonic_time,
};
use ax_std::os::arceos::task::sync::WaitQueue;
use axpoll::{IoEvents, PollRegistrar, Pollable, SharedObserver};
use kvm_uapi::*;
use x86_vlapic::{
    EmulatedIoApic, EmulatedPic, EmulatedPit, X86AccessWidth, X86GuestPhysAddr, X86HostPhysAddr,
    X86HostVirtAddr, X86InterruptVector, X86Port, X86TimerAction, X86TimerCallback, X86VcpuId,
    X86VlapicError, X86VlapicHostOps, X86VlapicResult, X86VlapicRuntimeOps, X86VmId,
};

use super::{vcpu::KvmVcpu, vm::KvmVm};
use crate::{
    StarryError, StarryResult,
    file::{FileLike, event::EventFd},
    sync::RawSpinLock,
    task::kernel_thread_builder,
};

// --- Dedicated non-sleeping timer wheel for x86_vlapic (LAPIC timer + 8254 PIT) ---

struct KvmTimerSlot {
    deadline_ns: u64,
    callback: Option<X86TimerCallback>,
    in_flight: bool,
    cancelled: bool,
}

static KVM_TIMERS: RawSpinLock<BTreeMap<u64, KvmTimerSlot>> = RawSpinLock::new(BTreeMap::new());
static KVM_TIMER_WAIT: WaitQueue = WaitQueue::new();
static KVM_TIMER_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_KVM_TIMER_ID: AtomicU64 = AtomicU64::new(1);
static KVM_TIMER_STARTED: AtomicBool = AtomicBool::new(false);

fn ensure_kvm_timer_worker() {
    if KVM_TIMER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Err(err) = kernel_thread_builder(String::from("kvm-timer")).spawn(kvm_timer_worker) {
        KVM_TIMER_STARTED.store(false, Ordering::Release);
        warn!("failed to spawn kvm-timer worker: {err}");
    }
}

fn now_nanos() -> u64 {
    monotonic_time().as_nanos().min(u64::MAX as u128) as u64
}

fn kvm_timer_worker() {
    loop {
        let observed_epoch = KVM_TIMER_EPOCH.load(Ordering::Acquire);
        let now = now_nanos();
        let mut due: Vec<(u64, u64, X86TimerCallback)> = Vec::new();
        let next_deadline = {
            let mut map = KVM_TIMERS.lock_irqsave();
            let due_ids: Vec<u64> = map
                .iter()
                .filter_map(|(&id, slot)| {
                    (!slot.cancelled && !slot.in_flight && slot.deadline_ns <= now).then_some(id)
                })
                .collect();
            for id in due_ids {
                if let Some(slot) = map.get_mut(&id)
                    && let Some(cb) = slot.callback.take()
                {
                    slot.in_flight = true;
                    due.push((id, slot.deadline_ns, cb));
                }
            }
            map.values()
                .filter(|slot| !slot.cancelled && !slot.in_flight)
                .map(|slot| slot.deadline_ns)
                .min()
        };

        if !due.is_empty() {
            for (id, deadline_ns, mut cb) in due {
                let fire_now = now_nanos();
                super::stats::note_timer_fire(deadline_ns, fire_now);
                let action = cb(fire_now);
                let mut map = KVM_TIMERS.lock_irqsave();
                if let Some(slot) = map.get_mut(&id) {
                    slot.in_flight = false;
                    if slot.cancelled {
                        map.remove(&id);
                    } else {
                        match action {
                            X86TimerAction::Complete => {
                                map.remove(&id);
                            }
                            X86TimerAction::Rearm(new_deadline) => {
                                slot.deadline_ns = new_deadline;
                                slot.callback = Some(cb);
                            }
                        }
                    }
                }
            }
            continue;
        }

        match next_deadline {
            Some(dl) => {
                let cur = now_nanos();
                if dl > cur {
                    let wait_dur = Duration::from_nanos(dl - cur);
                    let _ = KVM_TIMER_WAIT.wait_timeout_until(wait_dur, || {
                        KVM_TIMER_EPOCH.load(Ordering::Acquire) != observed_epoch
                    });
                }
            }
            None => {
                KVM_TIMER_WAIT
                    .wait_until(|| KVM_TIMER_EPOCH.load(Ordering::Acquire) != observed_epoch);
            }
        }
    }
}

fn register_kvm_timer(deadline_ns: u64, callback: X86TimerCallback) -> u64 {
    ensure_kvm_timer_worker();
    let id = NEXT_KVM_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut map = KVM_TIMERS.lock_irqsave();
        map.insert(
            id,
            KvmTimerSlot {
                deadline_ns,
                callback: Some(callback),
                in_flight: false,
                cancelled: false,
            },
        );
    }
    KVM_TIMER_EPOCH.fetch_add(1, Ordering::AcqRel);
    KVM_TIMER_WAIT.notify_one();
    id
}

fn cancel_kvm_timer(id: u64, wait: bool) {
    loop {
        let still_in_flight = {
            let mut map = KVM_TIMERS.lock_irqsave();
            match map.get_mut(&id) {
                Some(slot) if slot.in_flight => {
                    slot.cancelled = true;
                    true
                }
                Some(_) => {
                    map.remove(&id);
                    false
                }
                None => false,
            }
        };
        if !wait || !still_in_flight {
            break;
        }
        crate::task::yield_now();
    }
    KVM_TIMER_EPOCH.fetch_add(1, Ordering::AcqRel);
    KVM_TIMER_WAIT.notify_one();
}

/// Host adapter connecting `x86_vlapic` (`EmulatedLocalApic` + `EmulatedPit`) to StarryOS.
pub(crate) struct StarryKvmHostOps;

/// Per-vCPU / per-VM runtime port passed to `EmulatedLocalApic` and `EmulatedPit`.
#[derive(Clone)]
pub(crate) struct StarryKvmVlapicRuntime {
    vm: Option<Weak<KvmVm>>,
    vcpu: Option<Weak<KvmVcpu>>,
    vm_id: X86VmId,
    vcpu_id: X86VcpuId,
}

impl StarryKvmVlapicRuntime {
    pub(crate) fn bound_vm(vm: &Arc<KvmVm>, vcpu_id: u32) -> Self {
        Self {
            vm: Some(Arc::downgrade(vm)),
            vcpu: None,
            vm_id: vm.id,
            vcpu_id: vcpu_id as usize,
        }
    }

    pub(crate) fn bound_vcpu(vm: &Arc<KvmVm>, vcpu_id: u32, vcpu: Weak<KvmVcpu>) -> Self {
        Self {
            vm: Some(Arc::downgrade(vm)),
            vcpu: Some(vcpu),
            vm_id: vm.id,
            vcpu_id: vcpu_id as usize,
        }
    }
}

impl X86VlapicRuntimeOps for StarryKvmVlapicRuntime {
    type TimerHandle = u64;

    fn vm_id(&self) -> X86VmId {
        self.vm_id
    }

    fn vcpu_id(&self) -> X86VcpuId {
        self.vcpu_id
    }

    fn vcpu_count(&self) -> usize {
        self.vm
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or(1, |vm| vm.vcpus.lock().len().max(1))
    }

    fn active_vcpu_mask(&self) -> usize {
        let Some(vm) = self.vm.as_ref().and_then(Weak::upgrade) else {
            return 1;
        };
        let mut mask = 0usize;
        for vcpu in vm.vcpus.lock().iter() {
            if (vcpu.vcpu_id as usize) < usize::BITS as usize {
                mask |= 1usize << vcpu.vcpu_id;
            }
        }
        mask.max(1)
    }

    fn inject_interrupt(
        &self,
        target_vcpu_id: X86VcpuId,
        vector: X86InterruptVector,
    ) -> X86VlapicResult {
        let Some(vm) = self.vm.as_ref().and_then(Weak::upgrade) else {
            return Err(X86VlapicError::BadState);
        };
        let Some(vcpu) = vm.get_vcpu(target_vcpu_id as u32) else {
            return Err(X86VlapicError::InvalidInput);
        };
        vcpu.enqueue_apic_interrupt(vector, false);
        Ok(())
    }

    fn inject_pit_irq(&self) -> X86VlapicResult {
        let Some(vm) = self.vm.as_ref().and_then(Weak::upgrade) else {
            return Err(X86VlapicError::BadState);
        };
        let _ = KvmIrqSubsystem::pulse_gsi(&vm, 0);
        Ok(())
    }

    fn register_timer(
        &self,
        deadline_nanos: u64,
        mut callback: X86TimerCallback,
    ) -> X86VlapicResult<Self::TimerHandle> {
        let weak_vcpu = self.vcpu.clone();
        Ok(register_kvm_timer(
            deadline_nanos,
            alloc::boxed::Box::new(move |now_ns| {
                let action = callback(now_ns);
                if let Some(vcpu) = weak_vcpu.as_ref().and_then(Weak::upgrade) {
                    vcpu.kick();
                }
                action
            }),
        ))
    }

    unsafe fn register_hard_timer(
        &self,
        deadline_nanos: u64,
        mut callback: X86TimerCallback,
    ) -> X86VlapicResult<Self::TimerHandle> {
        let weak_vcpu = self.vcpu.clone();
        Ok(register_kvm_timer(
            deadline_nanos,
            alloc::boxed::Box::new(move |now_ns| {
                let action = callback(now_ns);
                if let Some(vcpu) = weak_vcpu.as_ref().and_then(Weak::upgrade) {
                    vcpu.kick();
                }
                action
            }),
        ))
    }

    fn wait_timer_progress(&self) {
        crate::task::yield_now();
    }

    fn cancel_timer(&self, handle: Self::TimerHandle) -> X86VlapicResult {
        cancel_kvm_timer(handle, true);
        Ok(())
    }

    fn cancel_timer_nowait(&self, handle: Self::TimerHandle) -> X86VlapicResult {
        cancel_kvm_timer(handle, false);
        Ok(())
    }
}

impl X86VlapicHostOps for StarryKvmHostOps {
    type TimerHandle = u64;
    type Runtime = StarryKvmVlapicRuntime;

    fn alloc_frame() -> Option<X86HostPhysAddr> {
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(
                NonZeroUsize::MIN,
                UsageKind::VirtMem,
            ))
            .ok()?;
        pages.zero();
        let segment = pages.into_raw_contiguous().ok()?;
        Some(X86HostPhysAddr::from_usize(
            segment.physical_start.as_usize(),
        ))
    }

    fn dealloc_frame(paddr: X86HostPhysAddr) {
        let physical_start = PhysAddr::from_usize(paddr.as_usize());
        let segment = PageSegment {
            physical_start,
            virtual_start: phys_to_virt(physical_start),
            page_count: NonZeroUsize::MIN,
        };
        // SAFETY: `paddr` is the physical start of a one-page contiguous block
        // transferred by `StarryKvmHostOps::alloc_frame` on `global_allocator()`
        // with `UsageKind::VirtMem`, `phys_to_virt` restores its direct-map virtual
        // start, and `EmulatedLocalApic` only calls `dealloc_frame` on teardown after
        // the vLAPIC register backing page is no longer accessed.
        unsafe {
            global_allocator().release_raw_contiguous(segment, UsageKind::VirtMem);
        }
    }

    fn phys_to_virt(paddr: X86HostPhysAddr) -> X86HostVirtAddr {
        let vaddr = phys_to_virt(PhysAddr::from_usize(paddr.as_usize()));
        X86HostVirtAddr::from_usize(vaddr.as_usize())
    }

    fn virt_to_phys(vaddr: X86HostVirtAddr) -> X86HostPhysAddr {
        let paddr = virt_to_phys(VirtAddr::from_usize(vaddr.as_usize()));
        X86HostPhysAddr::from_usize(paddr.as_usize())
    }

    fn unbound_runtime(vm_id: X86VmId, vcpu_id: X86VcpuId) -> Self::Runtime {
        StarryKvmVlapicRuntime {
            vm: None,
            vcpu: None,
            vm_id,
            vcpu_id,
        }
    }

    fn current_time_nanos() -> u64 {
        now_nanos()
    }
}

// --- Reactive background irqfd eventfd -> GSI router ---

struct IrqfdEntry {
    fd_num: u32,
    gsi: u32,
    eventfd: Arc<EventFd>,
    resamplefd: Option<Arc<EventFd>>,
    vm: Weak<KvmVm>,
    active: AtomicBool,
    registrar: RawSpinLock<Option<PollRegistrar<SharedObserver>>>,
}

static ACTIVE_IRQFDS: RawSpinLock<Vec<Arc<IrqfdEntry>>> = RawSpinLock::new(Vec::new());
static IRQFD_WAIT: WaitQueue = WaitQueue::new();
static IRQFD_EPOCH: AtomicU64 = AtomicU64::new(0);
static IRQFD_STARTED: AtomicBool = AtomicBool::new(false);

impl Wake for IrqfdEntry {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.active.load(Ordering::Acquire) {
            IRQFD_EPOCH.fetch_add(1, Ordering::AcqRel);
            IRQFD_WAIT.notify_one();
        }
    }
}

impl IrqfdEntry {
    fn arm_observer(self: &Arc<Self>) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let waker = Waker::from(self.clone());
        let mut registrar = PollRegistrar::<SharedObserver>::new(&waker);
        // SAFETY: Called in task context (`configure_irqfd` or `kvm-irqfd` worker);
        // `self.eventfd` is retained by `Arc<EventFd>` for at least the registrar's lifetime.
        unsafe {
            self.eventfd.register_shared(&mut registrar, IoEvents::IN);
        }
        *self.registrar.lock_irqsave() = Some(registrar);
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        *self.registrar.lock_irqsave() = None;
    }
}

fn ensure_irqfd_worker() {
    if IRQFD_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if let Err(err) = kernel_thread_builder(String::from("kvm-irqfd")).spawn(irqfd_worker) {
        IRQFD_STARTED.store(false, Ordering::Release);
        warn!("failed to spawn kvm-irqfd worker: {err}");
    }
}

fn irqfd_worker() {
    loop {
        let observed = IRQFD_EPOCH.load(Ordering::Acquire);
        let snapshot: Vec<Arc<IrqfdEntry>> = {
            let mut list = ACTIVE_IRQFDS.lock_irqsave();
            list.retain(|e| e.active.load(Ordering::Acquire) && e.vm.strong_count() > 0);
            list.clone()
        };

        let mut fired_any = false;
        for entry in snapshot {
            if !entry.active.load(Ordering::Acquire) {
                continue;
            }
            entry.arm_observer();
            if entry.eventfd.try_consume_kernel().is_some()
                && let Some(vm) = entry.vm.upgrade()
            {
                fired_any = true;
                super::stats::note_irqfd_fire();
                if entry.resamplefd.is_some() {
                    let _ = KvmIrqSubsystem::set_irq_line(&vm, entry.gsi, true);
                } else {
                    let _ = KvmIrqSubsystem::pulse_gsi(&vm, entry.gsi);
                }
            }
        }

        if !fired_any {
            IRQFD_WAIT.wait_until(|| IRQFD_EPOCH.load(Ordering::Acquire) != observed);
        }
    }
}

// --- ioeventfd registration record ---

#[derive(Clone)]
struct IoeventfdBinding {
    is_pio: bool,
    addr: u64,
    len: u32,
    datamatch: Option<u64>,
    fd_num: i32,
    eventfd: Arc<EventFd>,
}

impl IoeventfdBinding {
    fn matches(&self, is_pio: bool, addr: u64, len: usize, val: u64) -> bool {
        if self.is_pio != is_pio || self.addr != addr {
            return false;
        }
        if self.len != 0 && self.len as usize != len {
            return false;
        }
        if let Some(expected) = self.datamatch {
            let mask = match len {
                1 => 0xff,
                2 => 0xffff,
                4 => 0xffff_ffff,
                _ => u64::MAX,
            };
            if (val & mask) != (expected & mask) {
                return false;
            }
        }
        true
    }
}

/// Per-VM interrupt and doorbell routing subsystem.
pub(crate) struct KvmIrqSubsystem {
    has_irqchip: bool,
    pic: EmulatedPic,
    ioapic: EmulatedIoApic,
    elcr: [u8; 2],
    pit: Option<EmulatedPit<StarryKvmHostOps>>,
    gsi_routes: Vec<KvmIrqRoutingEntry>,
    ioeventfds: Vec<IoeventfdBinding>,
    irqfds: Vec<Arc<IrqfdEntry>>,
}

impl KvmIrqSubsystem {
    pub(crate) fn new() -> Self {
        Self {
            has_irqchip: false,
            pic: EmulatedPic::new(),
            ioapic: EmulatedIoApic::new_default(),
            elcr: [0, 0],
            pit: None,
            gsi_routes: default_pc_gsi_routes(),
            ioeventfds: Vec::new(),
            irqfds: Vec::new(),
        }
    }

    pub(crate) fn has_irqchip(&self) -> bool {
        self.has_irqchip
    }

    pub(crate) fn create_irqchip(&mut self, _vm: &Arc<KvmVm>) -> StarryResult {
        if self.has_irqchip {
            return Err(StarryError::AlreadyExists);
        }
        self.has_irqchip = true;
        Ok(())
    }

    pub(crate) fn create_pit(&mut self, vm: &Arc<KvmVm>, _flags: u32) -> StarryResult {
        if self.pit.is_some() {
            return Err(StarryError::AlreadyExists);
        }
        let runtime = StarryKvmVlapicRuntime::bound_vm(vm, 0);
        self.pit = Some(EmulatedPit::new_for_vcpu_with_runtime(runtime, vm.id, 0));
        Ok(())
    }

    pub(crate) fn get_irqchip(&self, chip: &mut KvmIrqchip) -> StarryResult {
        if !self.has_irqchip {
            return Err(StarryError::InvalidInput);
        }
        match chip.chip_id {
            KVM_IRQCHIP_PIC_MASTER => {
                let pic = KvmPicState {
                    imr: self
                        .pic
                        .handle_read(X86Port::new(0x21), X86AccessWidth::Byte)
                        .unwrap_or(0xff) as u8,
                    elcr: self.elcr[0],
                    elcr_mask: 0xf8,
                    ..KvmPicState::default()
                };
                chip.set_pic(&pic);
                Ok(())
            }
            KVM_IRQCHIP_PIC_SLAVE => {
                let pic = KvmPicState {
                    imr: self
                        .pic
                        .handle_read(X86Port::new(0xa1), X86AccessWidth::Byte)
                        .unwrap_or(0xff) as u8,
                    elcr: self.elcr[1],
                    elcr_mask: 0xde,
                    ..KvmPicState::default()
                };
                chip.set_pic(&pic);
                Ok(())
            }
            KVM_IRQCHIP_IOAPIC => {
                let base = X86GuestPhysAddr::from_usize(0xfec0_0000);
                let saved_sel = self
                    .ioapic
                    .handle_read(base, X86AccessWidth::Dword)
                    .unwrap_or(0) as u32;
                let _ = self.ioapic.handle_write(base, X86AccessWidth::Dword, 0);
                let id = self
                    .ioapic
                    .handle_read(
                        X86GuestPhysAddr::from_usize(0xfec0_0010),
                        X86AccessWidth::Dword,
                    )
                    .unwrap_or(0) as u32;
                let mut ioapic = KvmIoapicState {
                    base_address: 0xfec0_0000,
                    ioregsel: saved_sel,
                    id,
                    ..KvmIoapicState::default()
                };
                for (pin, slot) in ioapic.redirtbl.iter_mut().enumerate() {
                    let reg_lo = 0x10 + (pin * 2);
                    let _ = self
                        .ioapic
                        .handle_write(base, X86AccessWidth::Dword, reg_lo);
                    let lo = self
                        .ioapic
                        .handle_read(
                            X86GuestPhysAddr::from_usize(0xfec0_0010),
                            X86AccessWidth::Dword,
                        )
                        .unwrap_or(0x1_0000) as u64;
                    let _ = self
                        .ioapic
                        .handle_write(base, X86AccessWidth::Dword, reg_lo + 1);
                    let hi = self
                        .ioapic
                        .handle_read(
                            X86GuestPhysAddr::from_usize(0xfec0_0010),
                            X86AccessWidth::Dword,
                        )
                        .unwrap_or(0) as u64;
                    *slot = lo | (hi << 32);
                }
                let _ = self
                    .ioapic
                    .handle_write(base, X86AccessWidth::Dword, saved_sel as usize);
                chip.set_ioapic(&ioapic);
                Ok(())
            }
            _ => Err(StarryError::InvalidInput),
        }
    }

    pub(crate) fn set_irqchip(&mut self, chip: &KvmIrqchip) -> StarryResult {
        if !self.has_irqchip {
            return Err(StarryError::InvalidInput);
        }
        match chip.chip_id {
            KVM_IRQCHIP_PIC_MASTER => {
                let pic = chip.pic();
                self.elcr[0] = pic.elcr & 0xf8;
                let _ = self.pic.handle_write(
                    X86Port::new(0x21),
                    X86AccessWidth::Byte,
                    pic.imr as usize,
                );
                Ok(())
            }
            KVM_IRQCHIP_PIC_SLAVE => {
                let pic = chip.pic();
                self.elcr[1] = pic.elcr & 0xde;
                let _ = self.pic.handle_write(
                    X86Port::new(0xa1),
                    X86AccessWidth::Byte,
                    pic.imr as usize,
                );
                Ok(())
            }
            KVM_IRQCHIP_IOAPIC => {
                let ioapic = chip.ioapic();
                let base = X86GuestPhysAddr::from_usize(0xfec0_0000);
                let iowin = X86GuestPhysAddr::from_usize(0xfec0_0010);
                for (pin, &entry) in ioapic.redirtbl.iter().enumerate() {
                    let reg_lo = 0x10 + (pin * 2);
                    let _ = self
                        .ioapic
                        .handle_write(base, X86AccessWidth::Dword, reg_lo);
                    let _ = self.ioapic.handle_write(
                        iowin,
                        X86AccessWidth::Dword,
                        (entry & 0xffff_ffff) as usize,
                    );
                    let _ = self
                        .ioapic
                        .handle_write(base, X86AccessWidth::Dword, reg_lo + 1);
                    let _ = self.ioapic.handle_write(
                        iowin,
                        X86AccessWidth::Dword,
                        (entry >> 32) as usize,
                    );
                }
                let _ =
                    self.ioapic
                        .handle_write(base, X86AccessWidth::Dword, ioapic.ioregsel as usize);
                Ok(())
            }
            _ => Err(StarryError::InvalidInput),
        }
    }

    pub(crate) fn get_pit2(&self) -> StarryResult<KvmPitState2> {
        if self.pit.is_none() {
            return Err(StarryError::InvalidInput);
        }
        Ok(KvmPitState2::default())
    }

    pub(crate) fn set_pit2(&mut self, _state: &KvmPitState2) -> StarryResult {
        if self.pit.is_none() {
            return Err(StarryError::InvalidInput);
        }
        Ok(())
    }

    pub(crate) fn set_gsi_routing(&mut self, entries: Vec<KvmIrqRoutingEntry>) -> StarryResult {
        for entry in &entries {
            if entry.entry_type != KVM_IRQ_ROUTING_IRQCHIP
                && entry.entry_type != KVM_IRQ_ROUTING_MSI
            {
                return Err(StarryError::InvalidInput);
            }
        }
        self.gsi_routes = entries;
        Ok(())
    }

    pub(crate) fn configure_ioeventfd(&mut self, req: &KvmIoeventfd) -> StarryResult {
        if req.flags & !KVM_IOEVENTFD_VALID_FLAG_MASK != 0 {
            return Err(StarryError::InvalidInput);
        }
        if !matches!(req.len, 0 | 1 | 2 | 4 | 8) {
            return Err(StarryError::InvalidInput);
        }
        let is_pio = req.flags & KVM_IOEVENTFD_FLAG_PIO != 0;
        let datamatch = (req.flags & KVM_IOEVENTFD_FLAG_DATAMATCH != 0).then_some(req.datamatch);
        if req.flags & KVM_IOEVENTFD_FLAG_DEASSIGN != 0 {
            let before = self.ioeventfds.len();
            self.ioeventfds.retain(|b| {
                !(b.is_pio == is_pio
                    && b.addr == req.addr
                    && b.len == req.len
                    && b.fd_num == req.fd
                    && b.datamatch == datamatch)
            });
            if self.ioeventfds.len() == before {
                return Err(StarryError::NotFound);
            }
            return Ok(());
        }
        let eventfd = EventFd::from_fd(req.fd)?;
        self.ioeventfds.push(IoeventfdBinding {
            is_pio,
            addr: req.addr,
            len: req.len,
            datamatch,
            fd_num: req.fd,
            eventfd,
        });
        Ok(())
    }

    pub(crate) fn match_ioeventfd(
        &self,
        is_pio: bool,
        addr: u64,
        len: usize,
        val: u64,
    ) -> Option<Arc<EventFd>> {
        self.ioeventfds
            .iter()
            .find(|b| b.matches(is_pio, addr, len, val))
            .map(|b| b.eventfd.clone())
    }

    pub(crate) fn configure_irqfd(vm: &Arc<KvmVm>, req: &KvmIrqfd) -> StarryResult {
        if req.flags & !(KVM_IRQFD_FLAG_DEASSIGN | KVM_IRQFD_FLAG_RESAMPLE) != 0 {
            return Err(StarryError::InvalidInput);
        }
        if req.flags & KVM_IRQFD_FLAG_DEASSIGN != 0 {
            let mut irq = vm.irq.lock();
            let mut removed = false;
            irq.irqfds.retain(|entry| {
                if entry.fd_num == req.fd && entry.gsi == req.gsi {
                    entry.deactivate();
                    removed = true;
                    false
                } else {
                    true
                }
            });
            return if removed {
                Ok(())
            } else {
                Err(StarryError::NotFound)
            };
        }

        let eventfd = EventFd::from_fd(req.fd as i32)?;
        let resamplefd = if req.flags & KVM_IRQFD_FLAG_RESAMPLE != 0 {
            Some(EventFd::from_fd(req.resamplefd as i32)?)
        } else {
            None
        };

        ensure_irqfd_worker();
        let entry = Arc::new(IrqfdEntry {
            fd_num: req.fd,
            gsi: req.gsi,
            eventfd,
            resamplefd,
            vm: Arc::downgrade(vm),
            active: AtomicBool::new(true),
            registrar: RawSpinLock::new(None),
        });
        entry.arm_observer();
        vm.irq.lock().irqfds.push(entry.clone());
        ACTIVE_IRQFDS.lock_irqsave().push(entry);
        IRQFD_EPOCH.fetch_add(1, Ordering::AcqRel);
        IRQFD_WAIT.notify_one();
        Ok(())
    }

    /// Pulses an edge GSI (`1 -> 0`) for timers (`PIT`) and edge `irqfd`s.
    pub(crate) fn pulse_gsi(vm: &Arc<KvmVm>, gsi: u32) -> StarryResult<i32> {
        let delivered = Self::set_irq_line(vm, gsi, true)?;
        let _ = Self::set_irq_line(vm, gsi, false);
        Ok(delivered)
    }

    /// Routes a GSI assertion/deassertion across configured `KVM_SET_GSI_ROUTING` entries.
    pub(crate) fn set_irq_line(vm: &Arc<KvmVm>, gsi: u32, level: bool) -> StarryResult<i32> {
        let mut apic_targets: Vec<(u32, u8, bool)> = Vec::new();
        let mut msi_routes: Vec<KvmIrqRoutingMsi> = Vec::new();
        let mut kick_bsp = false;
        {
            let irq = vm.irq.lock();
            if !irq.has_irqchip {
                return Err(StarryError::InvalidInput);
            }
            for route in &irq.gsi_routes {
                if route.gsi != gsi {
                    continue;
                }
                match route.entry_type {
                    KVM_IRQ_ROUTING_IRQCHIP => {
                        let ic = route.irqchip();
                        match ic.irqchip {
                            KVM_IRQCHIP_PIC_MASTER if ic.pin < 8 => {
                                if level && irq.pic.pulse_irq(ic.pin as u8).is_some() {
                                    kick_bsp = true;
                                }
                            }
                            KVM_IRQCHIP_PIC_SLAVE if ic.pin < 8 => {
                                if level && irq.pic.pulse_irq((ic.pin as u8) + 8).is_some() {
                                    kick_bsp = true;
                                }
                            }
                            KVM_IRQCHIP_IOAPIC if (ic.pin as usize) < KVM_IOAPIC_NUM_PINS => {
                                let dest = ioapic_dest_for_pin(&irq.ioapic, ic.pin as usize);
                                if let Some(intr) = irq.ioapic.set_gsi_level(ic.pin as usize, level)
                                {
                                    apic_targets.push((dest, intr.vector, intr.level_triggered));
                                }
                            }
                            _ => {}
                        }
                    }
                    KVM_IRQ_ROUTING_MSI if level => {
                        msi_routes.push(route.msi());
                    }
                    _ => {}
                }
            }
        }

        let mut delivered = 0i32;
        if kick_bsp && let Some(bsp) = vm.get_vcpu(vm.boot_cpu_id.load(Ordering::Acquire)) {
            bsp.kick();
            delivered += 1;
        }
        for (dest_apic_id, vector, level_triggered) in apic_targets {
            if let Some(vcpu) = vm.get_vcpu(dest_apic_id).or_else(|| vm.get_vcpu(0)) {
                vcpu.enqueue_apic_interrupt(vector, level_triggered);
                delivered += 1;
            }
        }
        for msi in msi_routes {
            if Self::deliver_msi(vm, msi.address_lo, msi.address_hi, msi.data)? {
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Delivers a PCI MSI/MSI-X message to one or more vCPUs, matching Linux
    /// `arch/x86/kvm/irq_comm.c` (`kvm_send_userspace_msi` -> `kvm_msi_to_lapic_irq`).
    ///
    /// Note: QEMU's `kvm_apic_mem_write` (`hw/i386/kvm/apic.c`) dispatches writes
    /// against the `0xfee0_0000` `kvm-apic-msi` `MemoryRegion` (`1 MiB`), passing
    /// the region-relative offset `0x000X_XXXX` (`address_lo[31:20] == 0x000`),
    /// whereas `KVM_IRQ_ROUTING_MSI` passes the full GPA `0xfeeX_XXXX`. Like
    /// Linux `kvm_msi_to_lapic_irq`, we require an in-kernel irqchip and decode
    /// `dest_id`, `logical_mode`, `vector`, `delivery_mode`, and `level_triggered`
    /// without rejecting `address_lo[31:20] == 0x000`.
    pub(crate) fn deliver_msi(
        vm: &Arc<KvmVm>,
        address_lo: u32,
        address_hi: u32,
        data: u32,
    ) -> StarryResult<bool> {
        if !vm.irq.lock().has_irqchip {
            return Err(StarryError::InvalidInput);
        }
        let upper = address_lo & 0xfff0_0000;
        if upper != 0xfee0_0000 && upper != 0 {
            return Ok(false);
        }
        let dest_id = ((address_lo >> 12) & 0xff) | (address_hi & 0xffff_ff00);
        let logical_mode = (address_lo & (1 << 2)) != 0;
        let vector = (data & 0xff) as u8;
        let delivery_mode = (data >> 8) & 0b111;
        let level_triggered = (data & (1 << 15)) != 0;

        let vcpus = vm.snapshot_vcpus();
        let mut any_delivered = false;
        for vcpu in vcpus {
            let matches = if dest_id == 0xff || dest_id == 0xffff {
                true
            } else if logical_mode {
                dest_id != 0 && (dest_id & (1 << (vcpu.vcpu_id.min(31)))) != 0
            } else {
                vcpu.vcpu_id == dest_id
            };
            if !matches {
                continue;
            }
            match delivery_mode {
                0b000 | 0b001 => {
                    if vector >= 16 {
                        super::stats::note_msi();
                        vcpu.enqueue_apic_interrupt(vector, level_triggered);
                        any_delivered = true;
                    }
                }
                0b100 => {
                    vcpu.enqueue_nmi();
                    any_delivered = true;
                }
                0b101 => {
                    vcpu.receive_init();
                    any_delivered = true;
                }
                0b110 => {
                    vcpu.receive_sipi(vector);
                    any_delivered = true;
                }
                _ => {}
            }
        }
        Ok(any_delivered)
    }

    /// Claims the next pending legacy 8259A PIC vector for the BSP when APIC software
    /// mode has not masked ExtINT.
    pub(crate) fn pop_pending_pic_vector(&self) -> Option<u8> {
        if !self.has_irqchip {
            return None;
        }
        self.pic.next_interrupt()
    }

    /// Notifies the in-kernel IOAPIC (and any `resamplefd` irqfd) of a Local APIC EOI.
    pub(crate) fn notify_lapic_eoi(vm: &Arc<KvmVm>, vector: u8) {
        let mut redeliver: Option<(u32, u8, bool)> = None;
        let mut resamples: Vec<Arc<EventFd>> = Vec::new();
        {
            let irq = vm.irq.lock();
            if !irq.has_irqchip {
                return;
            }
            if let Some(eoi) = irq.ioapic.end_of_interrupt(vector) {
                let gsi = eoi.gsi as u32;
                for entry in &irq.irqfds {
                    if entry.gsi == gsi
                        && let Some(rfd) = entry.resamplefd.as_ref()
                    {
                        resamples.push(rfd.clone());
                    }
                }
                if !resamples.is_empty() {
                    let _ = irq.ioapic.set_gsi_level(eoi.gsi, false);
                } else if let Some(intr) = eoi.pending {
                    let dest = ioapic_dest_for_pin(&irq.ioapic, eoi.gsi);
                    redeliver = Some((dest, intr.vector, intr.level_triggered));
                }
            }
        }
        for rfd in resamples {
            rfd.signal_kernel_saturating(1);
        }
        if let Some((dest, vec, level)) = redeliver
            && let Some(vcpu) = vm.get_vcpu(dest).or_else(|| vm.get_vcpu(0))
        {
            vcpu.enqueue_apic_interrupt(vec, level);
        }
    }

    /// Intercepts in-kernel PIO ports owned by PIC (`0x20..0x21`, `0xa0..0xa1`,
    /// `0x4d0..0x4d1`) and PIT (`0x40..0x43`, `0x61`).
    pub(crate) fn try_handle_pio_read(&self, port: u16, size: usize) -> Option<u64> {
        if size != 1 {
            return None;
        }
        if self.has_irqchip {
            match port {
                0x20 | 0x21 | 0xa0 | 0xa1 => {
                    return self
                        .pic
                        .handle_read(X86Port::new(port), X86AccessWidth::Byte)
                        .ok()
                        .map(|v| v as u64);
                }
                0x4d0 => return Some(self.elcr[0] as u64),
                0x4d1 => return Some(self.elcr[1] as u64),
                _ => {}
            }
        }
        if matches!(port, 0x40..=0x43 | 0x61)
            && let Some(pit) = self.pit.as_ref()
        {
            return pit
                .handle_read(X86Port::new(port), X86AccessWidth::Byte)
                .ok()
                .map(|v| v as u64);
        }
        None
    }

    /// Intercepts in-kernel PIO writes owned by PIC and PIT.
    pub(crate) fn try_handle_pio_write(&mut self, port: u16, size: usize, value: u64) -> bool {
        if size != 1 {
            return false;
        }
        if self.has_irqchip {
            match port {
                0x20 | 0x21 | 0xa0 | 0xa1 => {
                    return self
                        .pic
                        .handle_write(X86Port::new(port), X86AccessWidth::Byte, value as usize)
                        .is_ok();
                }
                0x4d0 => {
                    self.elcr[0] = (value as u8) & 0xf8;
                    return true;
                }
                0x4d1 => {
                    self.elcr[1] = (value as u8) & 0xde;
                    return true;
                }
                _ => {}
            }
        }
        if matches!(port, 0x40..=0x43 | 0x61)
            && let Some(pit) = self.pit.as_ref()
        {
            return pit
                .handle_write(X86Port::new(port), X86AccessWidth::Byte, value as usize)
                .is_ok();
        }
        false
    }

    /// Intercepts IOAPIC MMIO reads (`0xfec0_0000..0xfec0_1000`).
    pub(crate) fn try_handle_ioapic_read(&self, gpa: u64, len: usize) -> Option<u64> {
        if !self.has_irqchip || !(0xfec0_0000..0xfec0_1000).contains(&gpa) {
            return None;
        }
        let width = match len {
            4 => X86AccessWidth::Dword,
            8 => X86AccessWidth::Qword,
            _ => return Some(0),
        };
        self.ioapic
            .handle_read(X86GuestPhysAddr::from_usize(gpa as usize), width)
            .ok()
            .map(|v| v as u64)
    }

    /// Intercepts IOAPIC MMIO writes (`0xfec0_0000..0xfec0_1000`).
    pub(crate) fn try_handle_ioapic_write(&self, gpa: u64, len: usize, val: u64) -> bool {
        if !self.has_irqchip || !(0xfec0_0000..0xfec0_1000).contains(&gpa) {
            return false;
        }
        let width = match len {
            4 => X86AccessWidth::Dword,
            8 => X86AccessWidth::Qword,
            _ => return true,
        };
        let _ = self.ioapic.handle_write(
            X86GuestPhysAddr::from_usize(gpa as usize),
            width,
            val as usize,
        );
        true
    }
}

impl Drop for KvmIrqSubsystem {
    fn drop(&mut self) {
        for entry in &self.irqfds {
            entry.deactivate();
        }
        if let Some(pit) = self.pit.as_ref() {
            let _ = pit.stop();
        }
    }
}

fn ioapic_dest_for_pin(ioapic: &EmulatedIoApic, pin: usize) -> u32 {
    let base = X86GuestPhysAddr::from_usize(0xfec0_0000);
    let iowin = X86GuestPhysAddr::from_usize(0xfec0_0010);
    let saved = ioapic.handle_read(base, X86AccessWidth::Dword).unwrap_or(0);
    let _ = ioapic.handle_write(base, X86AccessWidth::Dword, 0x10 + pin * 2 + 1);
    let hi = ioapic
        .handle_read(iowin, X86AccessWidth::Dword)
        .unwrap_or(0) as u32;
    let _ = ioapic.handle_write(base, X86AccessWidth::Dword, saved);
    hi >> 24
}

fn default_pc_gsi_routes() -> Vec<KvmIrqRoutingEntry> {
    let mut routes = Vec::with_capacity(40);
    for gsi in 0..16u32 {
        let (chip, pin) = if gsi < 8 {
            (KVM_IRQCHIP_PIC_MASTER, gsi)
        } else {
            (KVM_IRQCHIP_PIC_SLAVE, gsi - 8)
        };
        let mut entry = KvmIrqRoutingEntry {
            gsi,
            entry_type: KVM_IRQ_ROUTING_IRQCHIP,
            ..KvmIrqRoutingEntry::default()
        };
        entry.payload[0] = chip;
        entry.payload[1] = pin;
        routes.push(entry);
    }
    for gsi in 0..24u32 {
        // Standard PC ACPI MADT maps ISA IRQ0 (GSI 0) to IOAPIC pin 2 unless overridden.
        let mut entry = KvmIrqRoutingEntry {
            gsi,
            entry_type: KVM_IRQ_ROUTING_IRQCHIP,
            ..KvmIrqRoutingEntry::default()
        };
        entry.payload[0] = KVM_IRQCHIP_IOAPIC;
        entry.payload[1] = gsi;
        routes.push(entry);
    }
    routes
}
