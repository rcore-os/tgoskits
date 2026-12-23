//! Virtual machine container (`KvmVm` and `KvmVmFile`) owning pinned memory slots,
//! nested page tables, in-kernel `irqchip`, `ioeventfd`/`irqfd` bindings, and vCPUs.

use alloc::{borrow::Cow, sync::Arc, vec, vec::Vec};
use core::{
    mem::size_of,
    sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use ax_cpu::virtualization::Backend;
use ax_runtime::hal::time::monotonic_time;
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use kvm_uapi::*;
use linux_raw_sys::general::{ANON_INODE_FS_MAGIC, O_RDWR};

use super::{
    irqchip::KvmIrqSubsystem,
    memory::KvmMemorySlots,
    system::check_extension_value,
    vcpu::{KvmVcpu, KvmVcpuFile},
};
use crate::{
    AddressSpaceId, StarryError, StarryResult,
    file::{FileLike, StatfsIdentity, add_file_like},
    mm::{VmMutPtr, VmPtr, vm_load, vm_write_slice},
    sync::Mutex,
    task::UserTaskRef,
};

/// Maximum vCPUs supported per VM (`KVM_CAP_MAX_VCPUS`).
pub(crate) const MAX_VCPUS: usize = 16;
/// Maximum GSI routing table entries per VM (`KVM_CAP_IRQ_ROUTING`).
pub(crate) const MAX_GSI_ROUTES: u32 = 1024;
const DEFAULT_TSC_KHZ: u32 = 2_500_000;

/// Shared virtual machine instance retained by `KvmVmFile` and all `KvmVcpuFile`s.
pub(crate) struct KvmVm {
    pub(crate) id: usize,
    owner_aspace: AddressSpaceId,
    pub(crate) backend: Backend,
    pub(crate) memory: Mutex<KvmMemorySlots>,
    pub(crate) irq: Mutex<KvmIrqSubsystem>,
    pub(crate) vcpus: Mutex<Vec<Arc<KvmVcpu>>>,
    pub(crate) tlb_generation: AtomicU64,
    pub(crate) boot_cpu_id: AtomicU32,
    pub(crate) tss_addr: AtomicU64,
    pub(crate) identity_map_addr: AtomicU64,
    pub(crate) clock_offset_ns: AtomicI64,
    pub(crate) tsc_khz: AtomicU32,
    /// Live `KvmVmFile` and `KvmVcpuFile` descriptions (Linux `users_count`).
    open_files: AtomicUsize,
}

impl KvmVm {
    pub(crate) fn new(owner_aspace: AddressSpaceId) -> StarryResult<Arc<Self>> {
        static NEXT_VM_ID: AtomicU64 = AtomicU64::new(1);
        let backend = match Backend::detect() {
            Some(Backend::Svm) => Backend::Svm,
            Some(Backend::Vmx) => return Err(StarryError::OperationNotSupported),
            None => return Err(StarryError::NoSuchDevice),
        };
        let tsc_khz = detect_host_tsc_khz().unwrap_or(DEFAULT_TSC_KHZ);
        let id = NEXT_VM_ID.fetch_add(1, Ordering::Relaxed) as usize;
        Ok(Arc::new(Self {
            id,
            owner_aspace,
            backend,
            memory: Mutex::new(KvmMemorySlots::new(backend)?),
            irq: Mutex::new(KvmIrqSubsystem::new()),
            vcpus: Mutex::new(Vec::new()),
            tlb_generation: AtomicU64::new(1),
            boot_cpu_id: AtomicU32::new(0),
            tss_addr: AtomicU64::new(0xfffb_d000),
            identity_map_addr: AtomicU64::new(0xfffb_c000),
            clock_offset_ns: AtomicI64::new(0),
            tsc_khz: AtomicU32::new(tsc_khz),
            open_files: AtomicUsize::new(0),
        }))
    }

    /// Rejects VM and vCPU `ioctl`s issued from a process that does not share
    /// the creator's `mm` (`AddressSpaceId`), matching Linux `kvm_vm_ioctl`
    /// and `kvm_vcpu_ioctl` (`if (kvm->mm != current->mm) return -EIO;`).
    pub(crate) fn check_owner(&self, current: &UserTaskRef) -> StarryResult {
        let caller_aspace = current.as_thread().proc_data.pin_aspace()?.id();
        if caller_aspace != self.owner_aspace {
            return Err(StarryError::Io);
        }
        Ok(())
    }

    /// Records one more live VM or vCPU file description.
    pub(crate) fn retain_file(&self) {
        self.open_files.fetch_add(1, Ordering::AcqRel);
    }

    /// Releases one VM or vCPU file description. When the last one closes,
    /// detaches every vCPU so the `KvmVm` <-> `KvmVcpu` `Arc` cycle breaks and
    /// pinned guest memory, nested page tables and control pages are freed,
    /// matching Linux `kvm_put_kvm` -> `kvm_destroy_vm`.
    pub(crate) fn release_file(&self) {
        if self.open_files.fetch_sub(1, Ordering::AcqRel) == 1 {
            let detached = core::mem::take(&mut *self.vcpus.lock());
            drop(detached);
        }
    }

    /// Current guest `kvm-clock` nanoseconds (`monotonic_now + clock_offset_ns`).
    pub(crate) fn guest_clock_ns(&self) -> u64 {
        let now = monotonic_time().as_nanos().min(i64::MAX as u128) as i64;
        let offset = self.clock_offset_ns.load(Ordering::Acquire);
        now.saturating_add(offset).max(0) as u64
    }

    /// Looks up a registered vCPU by its `vcpu_id`.
    pub(crate) fn get_vcpu(&self, vcpu_id: u32) -> Option<Arc<KvmVcpu>> {
        self.vcpus
            .lock()
            .iter()
            .find(|v| v.vcpu_id == vcpu_id)
            .cloned()
    }

    /// Snapshots all registered vCPUs for interrupt routing without holding `vcpus` lock.
    pub(crate) fn snapshot_vcpus(&self) -> Vec<Arc<KvmVcpu>> {
        self.vcpus.lock().clone()
    }
}

/// Anonymous file description returned by `KVM_CREATE_VM`.
pub(crate) struct KvmVmFile {
    vm: Arc<KvmVm>,
}

impl Drop for KvmVm {
    fn drop(&mut self) {
        super::stats::report_global(self.id);
    }
}

impl KvmVmFile {
    pub(crate) fn new(vm: Arc<KvmVm>) -> Self {
        vm.retain_file();
        Self { vm }
    }
}

impl Drop for KvmVmFile {
    fn drop(&mut self) {
        self.vm.release_file();
    }
}

impl Pollable for KvmVmFile {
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

impl FileLike for KvmVmFile {
    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("anon_inode:kvm-vm")
    }

    fn open_flags(&self) -> u32 {
        O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(ANON_INODE_FS_MAGIC))
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        self.vm.check_owner(current)?;
        match cmd {
            KVM_CHECK_EXTENSION => Ok(check_extension_value(arg as u32)),
            KVM_SET_USER_MEMORY_REGION => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let region = (arg as *const KvmUserspaceMemoryRegion).vm_read(current)?;
                let prepared = KvmMemorySlots::prepare_region(current, &region)?;
                {
                    let mut mem = self.vm.memory.lock();
                    mem.commit_region(&region, prepared)?;
                }
                self.vm.tlb_generation.fetch_add(1, Ordering::Release);
                Ok(0)
            }
            KVM_GET_DIRTY_LOG => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let req = (arg as *const KvmDirtyLog).vm_read(current)?;
                let page_count = self
                    .vm
                    .memory
                    .lock()
                    .slot_page_count(req.slot)
                    .ok_or(StarryError::InvalidInput)?;
                if req.dirty_bitmap == 0 {
                    return Err(StarryError::BadAddress);
                }
                // Report all pages in the queried slot dirty so framebuffer / pflash
                // synchronization stays coherent without a separate write-protect trap.
                let byte_len = page_count.div_ceil(8);
                let ones = vec![0xffu8; byte_len];
                vm_write_slice(current, req.dirty_bitmap as *mut u8, &ones)?;
                Ok(0)
            }
            KVM_SET_NR_MMU_PAGES => Ok(0),
            KVM_SET_TSS_ADDR => {
                self.vm.tss_addr.store(arg as u64, Ordering::Release);
                Ok(0)
            }
            KVM_SET_IDENTITY_MAP_ADDR => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let addr = (arg as *const u64).vm_read(current)?;
                self.vm.identity_map_addr.store(addr, Ordering::Release);
                Ok(0)
            }
            KVM_SET_BOOT_CPU_ID => {
                if !self.vm.vcpus.lock().is_empty() {
                    return Err(StarryError::ResourceBusy);
                }
                if arg > 64 {
                    return Err(StarryError::InvalidInput);
                }
                self.vm.boot_cpu_id.store(arg as u32, Ordering::Release);
                Ok(0)
            }
            KVM_CREATE_VCPU => {
                let vcpu_id = u32::try_from(arg).map_err(|_| StarryError::InvalidInput)?;
                if vcpu_id >= 64 {
                    return Err(StarryError::InvalidInput);
                }
                let mut vcpus = self.vm.vcpus.lock();
                if vcpus.len() >= MAX_VCPUS {
                    return Err(StarryError::InvalidInput);
                }
                if vcpus.iter().any(|v| v.vcpu_id == vcpu_id) {
                    return Err(StarryError::AlreadyExists);
                }
                let is_bsp = vcpu_id == self.vm.boot_cpu_id.load(Ordering::Acquire);
                let vcpu = KvmVcpu::new(self.vm.clone(), vcpu_id, is_bsp)?;
                vcpus.push(vcpu.clone());
                drop(vcpus);
                let fd = add_file_like(Arc::new(KvmVcpuFile::new(vcpu)), true)?;
                Ok(fd as usize)
            }
            KVM_CREATE_IRQCHIP => {
                if !self.vm.vcpus.lock().is_empty() {
                    return Err(StarryError::InvalidInput);
                }
                self.vm.irq.lock().create_irqchip(&self.vm)?;
                Ok(0)
            }
            KVM_CREATE_PIT => {
                self.vm.irq.lock().create_pit(&self.vm, 0)?;
                Ok(0)
            }
            KVM_CREATE_PIT2 => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let cfg = (arg as *const KvmPitConfig).vm_read(current)?;
                self.vm.irq.lock().create_pit(&self.vm, cfg.flags)?;
                Ok(0)
            }
            KVM_REINJECT_CONTROL => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let _ctrl = (arg as *const KvmReinjectControl).vm_read(current)?;
                Ok(0)
            }
            KVM_GET_IRQCHIP => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let ptr = arg as *mut KvmIrqchip;
                let mut chip = (ptr as *const KvmIrqchip).vm_read(current)?;
                self.vm.irq.lock().get_irqchip(&mut chip)?;
                ptr.vm_write(current, chip)?;
                Ok(0)
            }
            KVM_SET_IRQCHIP => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let chip = (arg as *const KvmIrqchip).vm_read(current)?;
                self.vm.irq.lock().set_irqchip(&chip)?;
                Ok(0)
            }
            KVM_GET_PIT2 => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = self.vm.irq.lock().get_pit2()?;
                (arg as *mut KvmPitState2).vm_write(current, state)?;
                Ok(0)
            }
            KVM_SET_PIT2 => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let state = (arg as *const KvmPitState2).vm_read(current)?;
                self.vm.irq.lock().set_pit2(&state)?;
                Ok(0)
            }
            KVM_IRQ_LINE | KVM_IRQ_LINE_STATUS => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let ptr = arg as *mut KvmIrqLevel;
                let mut level = (ptr as *const KvmIrqLevel).vm_read(current)?;
                let delivered =
                    KvmIrqSubsystem::set_irq_line(&self.vm, level.irq_or_status, level.level != 0)?;
                if cmd == KVM_IRQ_LINE_STATUS {
                    level.irq_or_status = delivered as u32;
                    ptr.vm_write(current, level)?;
                }
                Ok(0)
            }
            KVM_SET_GSI_ROUTING => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let hdr = (arg as *const KvmIrqRoutingHeader).vm_read(current)?;
                if hdr.flags != 0 || hdr.nr > MAX_GSI_ROUTES {
                    return Err(StarryError::InvalidInput);
                }
                let entries = if hdr.nr > 0 {
                    let entries_addr = arg
                        .checked_add(size_of::<KvmIrqRoutingHeader>())
                        .ok_or(StarryError::BadAddress)?;
                    vm_load::<KvmIrqRoutingEntry>(
                        current,
                        entries_addr as *const KvmIrqRoutingEntry,
                        hdr.nr as usize,
                    )?
                } else {
                    Vec::new()
                };
                self.vm.irq.lock().set_gsi_routing(entries)?;
                Ok(0)
            }
            KVM_SIGNAL_MSI => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let msi = (arg as *const KvmMsi).vm_read(current)?;
                if msi.flags & !KVM_MSI_VALID_DEVID != 0 {
                    return Err(StarryError::InvalidInput);
                }
                let delivered = KvmIrqSubsystem::deliver_msi(
                    &self.vm,
                    msi.address_lo,
                    msi.address_hi,
                    msi.data,
                )?;
                Ok(usize::from(delivered))
            }
            KVM_IOEVENTFD => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let req = (arg as *const KvmIoeventfd).vm_read(current)?;
                self.vm.irq.lock().configure_ioeventfd(&req)?;
                Ok(0)
            }
            KVM_IRQFD => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let req = (arg as *const KvmIrqfd).vm_read(current)?;
                KvmIrqSubsystem::configure_irqfd(&self.vm, &req)?;
                Ok(0)
            }
            KVM_REGISTER_COALESCED_MMIO | KVM_UNREGISTER_COALESCED_MMIO => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let _zone = (arg as *const KvmCoalescedMmioZone).vm_read(current)?;
                Ok(0)
            }
            KVM_SET_CLOCK => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let data = (arg as *const KvmClockData).vm_read(current)?;
                let now = monotonic_time().as_nanos().min(i64::MAX as u128) as i64;
                let target = (data.clock.min(i64::MAX as u64)) as i64;
                self.vm
                    .clock_offset_ns
                    .store(target.saturating_sub(now), Ordering::Release);
                Ok(0)
            }
            KVM_GET_CLOCK => {
                if arg == 0 {
                    return Err(StarryError::BadAddress);
                }
                let data = KvmClockData {
                    clock: self.vm.guest_clock_ns(),
                    flags: KVM_CLOCK_TSC_STABLE,
                    ..KvmClockData::default()
                };
                (arg as *mut KvmClockData).vm_write(current, data)?;
                Ok(0)
            }
            KVM_SET_TSC_KHZ => {
                let khz = if arg == 0 {
                    detect_host_tsc_khz().unwrap_or(DEFAULT_TSC_KHZ)
                } else {
                    u32::try_from(arg).map_err(|_| StarryError::InvalidInput)?
                };
                self.vm.tsc_khz.store(khz, Ordering::Release);
                Ok(0)
            }
            KVM_GET_TSC_KHZ => Ok(self.vm.tsc_khz.load(Ordering::Acquire) as usize),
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

/// Estimates or queries the host TSC frequency in kHz (`CPUID 0x15` / `0x16` or
/// KVM paravirt `0x4000_0010` exposed by L0 KVM!).
pub(crate) fn detect_host_tsc_khz() -> Option<u32> {
    use core::arch::x86_64::__cpuid;
    // Under L0 Linux KVM, CPUID leaf 0x4000_0010 EAX directly reports virtual TSC kHz!
    let hv_max = __cpuid(0x4000_0000).eax;
    if hv_max >= 0x4000_0010 {
        let khz = __cpuid(0x4000_0010).eax;
        if khz > 100_000 {
            return Some(khz);
        }
    }
    let std_max = __cpuid(0).eax;
    if std_max >= 0x16 {
        let mhz = __cpuid(0x16).eax & 0xffff;
        if mhz > 100 {
            return Some(mhz * 1000);
        }
    }
    None
}
