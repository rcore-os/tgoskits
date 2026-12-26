use alloc::{borrow::Cow, sync::Arc, vec::Vec};
use core::{mem::size_of, sync::atomic::Ordering};

use ax_memory_addr::{PAGE_SIZE_4K, is_aligned_4k};
use ax_runtime::hal::time::monotonic_time_nanos;
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};

use super::{
    abi::{
        KVM_API_VERSION, KVM_CAP_ADJUST_CLOCK, KVM_CAP_DEBUGREGS,
        KVM_CAP_DESTROY_MEMORY_REGION_WORKS, KVM_CAP_EXT_CPUID, KVM_CAP_GET_MSR_FEATURES,
        KVM_CAP_GET_TSC_KHZ, KVM_CAP_HLT, KVM_CAP_IMMEDIATE_EXIT, KVM_CAP_INTERNAL_ERROR_DATA,
        KVM_CAP_IOEVENTFD, KVM_CAP_IOEVENTFD_ANY_LENGTH, KVM_CAP_IRQ_INJECT_STATUS,
        KVM_CAP_IRQ_ROUTING, KVM_CAP_IRQCHIP, KVM_CAP_IRQFD, KVM_CAP_IRQFD_RESAMPLE,
        KVM_CAP_JOIN_MEMORY_REGIONS_WORKS, KVM_CAP_MAX_VCPUS, KVM_CAP_MCE, KVM_CAP_MP_STATE,
        KVM_CAP_NR_MEMSLOTS, KVM_CAP_NR_VCPUS, KVM_CAP_PIT, KVM_CAP_PIT_STATE2, KVM_CAP_PIT2,
        KVM_CAP_READONLY_MEM, KVM_CAP_SET_IDENTITY_MAP_ADDR, KVM_CAP_SET_TSS_ADDR,
        KVM_CAP_SIGNAL_MSI, KVM_CAP_SYNC_MMU, KVM_CAP_TSC_DEADLINE_TIMER, KVM_CAP_USER_MEMORY,
        KVM_CAP_VCPU_EVENTS, KVM_CAP_X86_ROBUST_SINGLESTEP, KVM_CAP_XCRS, KVM_CAP_XSAVE,
        KVM_CHECK_EXTENSION, KVM_CREATE_IRQCHIP, KVM_CREATE_PIT2, KVM_CREATE_VCPU, KVM_CREATE_VM,
        KVM_ENABLE_CAP, KVM_GET_API_VERSION, KVM_GET_CLOCK, KVM_GET_CPUID2, KVM_GET_DEBUGREGS,
        KVM_GET_EMULATED_CPUID, KVM_GET_FPU, KVM_GET_IRQCHIP, KVM_GET_LAPIC, KVM_GET_MP_STATE,
        KVM_GET_MSR_FEATURE_INDEX_LIST, KVM_GET_MSR_INDEX_LIST, KVM_GET_MSRS, KVM_GET_PIT2,
        KVM_GET_REGS, KVM_GET_SREGS, KVM_GET_SUPPORTED_CPUID, KVM_GET_TSC_KHZ, KVM_GET_VCPU_EVENTS,
        KVM_GET_VCPU_MMAP_SIZE, KVM_GET_XCRS, KVM_GET_XSAVE, KVM_INTERRUPT, KVM_IOEVENTFD,
        KVM_IRQ_LINE, KVM_IRQ_LINE_STATUS, KVM_IRQFD, KVM_MEM_LOG_DIRTY_PAGES, KVM_MEM_READONLY,
        KVM_RUN, KVM_SET_CLOCK, KVM_SET_CPUID2, KVM_SET_DEBUGREGS, KVM_SET_FPU,
        KVM_SET_GSI_ROUTING, KVM_SET_IDENTITY_MAP_ADDR, KVM_SET_IRQCHIP, KVM_SET_LAPIC,
        KVM_SET_MP_STATE, KVM_SET_MSRS, KVM_SET_PIT2, KVM_SET_REGS, KVM_SET_SREGS, KVM_SET_TSC_KHZ,
        KVM_SET_TSS_ADDR, KVM_SET_USER_MEMORY_REGION, KVM_SET_VAPIC_ADDR, KVM_SET_VCPU_EVENTS,
        KVM_SET_XCRS, KVM_SET_XSAVE, KVM_SIGNAL_MSI, KVM_TPR_ACCESS_REPORTING,
        KVM_X86_GET_MCE_CAP_SUPPORTED, KVM_X86_SETUP_MCE, KvmClockData, KvmCpuid2, KvmCpuidEntry2,
        KvmDebugregs, KvmEnableCap, KvmFpu, KvmInterrupt, KvmIoEventfd, KvmIrqLevel, KvmIrqRouting,
        KvmIrqRoutingEntry, KvmIrqchip, KvmIrqfd, KvmLapicState, KvmMpState, KvmMsi, KvmMsrEntry,
        KvmMsrList, KvmMsrs, KvmPitConfig, KvmPitState2, KvmRegs, KvmSregs, KvmTprAccessReporting,
        KvmUserspaceMemoryRegion, KvmVapicAddr, KvmVcpuEvents, KvmXcrs, KvmXsave,
    },
    cpuid_msr::{
        SUPPORTED_MSR_INDICES, emulated_cpuid_entries, read_host_tsc, supported_cpuid_entries,
    },
    percpu::{init_vmx_percpu, is_vmx_supported},
    vcpu::{KvmVcpu, KvmVmShared},
};
use crate::{
    StarryError, StarryResult,
    device::{DeviceDriver, DeviceOpenAction},
    file::{FileLike, StatfsIdentity, add_file_like},
    mm::{OffsetMode, SharedMapping, UserConstPtr, UserPtr, pin_user_pages},
    sync::Mutex,
    task::UserTaskRef,
};

const KVM_MAX_VCPUS: usize = 16;
const KVM_MAX_MEMSLOTS: u32 = 32;
const KVM_MAX_USER_ARRAY: usize = 4096;

pub(crate) struct KvmDevice;

impl KvmDevice {
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl DeviceDriver for KvmDevice {
    fn open_file(
        &self,
        _current: &UserTaskRef,
        _file: ax_fs_ng::File,
        _flags: u32,
    ) -> StarryResult<DeviceOpenAction> {
        if !is_vmx_supported() {
            return Err(StarryError::NotFound);
        }
        Ok(DeviceOpenAction::Session(Arc::new(KvmDevSession)))
    }

    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        if !is_vmx_supported() {
            return Err(VfsError::NoSuchDevice);
        }
        Ok(())
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        KvmDevSession.ioctl(current, cmd, arg).map_err(Into::into)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}

struct KvmDevSession;

impl Pollable for KvmDevSession {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }

    unsafe fn register_exclusive(
        &self,
        _sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        _events: IoEvents,
    ) {
    }
}

impl FileLike for KvmDevSession {
    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "/dev/kvm".into()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        match cmd {
            KVM_GET_API_VERSION => Ok(KVM_API_VERSION as usize),
            KVM_CHECK_EXTENSION => Ok(check_extension(arg as u32)),
            KVM_GET_VCPU_MMAP_SIZE => Ok(PAGE_SIZE_4K),
            KVM_GET_MSR_INDEX_LIST | KVM_GET_MSR_FEATURE_INDEX_LIST => {
                handle_get_msr_index_list(current, arg)
            }
            KVM_GET_SUPPORTED_CPUID => {
                let entries = supported_cpuid_entries();
                handle_write_cpuid2(current, arg, &entries)
            }
            KVM_GET_EMULATED_CPUID => {
                let entries = emulated_cpuid_entries();
                handle_write_cpuid2(current, arg, &entries)
            }
            KVM_X86_GET_MCE_CAP_SUPPORTED => {
                UserPtr::<u64>::from(arg)
                    .write(current, 0x0100_0100)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_CREATE_VM => {
                if arg != 0 {
                    return Err(StarryError::InvalidInput);
                }
                init_vmx_percpu()?;
                let vm = Arc::new(KvmVmFile::new()?);
                let fd = add_file_like(vm, true)?;
                Ok(fd as usize)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

fn check_extension(cap: u32) -> usize {
    match cap {
        KVM_CAP_IRQCHIP
        | KVM_CAP_HLT
        | KVM_CAP_USER_MEMORY
        | KVM_CAP_SET_TSS_ADDR
        | KVM_CAP_EXT_CPUID
        | KVM_CAP_MP_STATE
        | KVM_CAP_SYNC_MMU
        | KVM_CAP_DESTROY_MEMORY_REGION_WORKS
        | KVM_CAP_IRQ_INJECT_STATUS
        | KVM_CAP_JOIN_MEMORY_REGIONS_WORKS
        | KVM_CAP_PIT
        | KVM_CAP_PIT2
        | KVM_CAP_PIT_STATE2
        | KVM_CAP_SET_IDENTITY_MAP_ADDR
        | KVM_CAP_ADJUST_CLOCK
        | KVM_CAP_INTERNAL_ERROR_DATA
        | KVM_CAP_VCPU_EVENTS
        | KVM_CAP_DEBUGREGS
        | KVM_CAP_X86_ROBUST_SINGLESTEP
        | KVM_CAP_XSAVE
        | KVM_CAP_XCRS
        | KVM_CAP_GET_TSC_KHZ
        | KVM_CAP_SIGNAL_MSI
        | KVM_CAP_READONLY_MEM
        | KVM_CAP_IMMEDIATE_EXIT
        | KVM_CAP_GET_MSR_FEATURES
        | KVM_CAP_IOEVENTFD
        | KVM_CAP_IOEVENTFD_ANY_LENGTH
        | KVM_CAP_IRQFD
        | KVM_CAP_IRQFD_RESAMPLE => 1,
        KVM_CAP_TSC_DEADLINE_TIMER => 0,
        KVM_CAP_MCE => 32,
        KVM_CAP_IRQ_ROUTING => 4096,
        KVM_CAP_NR_VCPUS | KVM_CAP_MAX_VCPUS => KVM_MAX_VCPUS,
        KVM_CAP_NR_MEMSLOTS => KVM_MAX_MEMSLOTS as usize,
        _ => 0,
    }
}

fn handle_get_msr_index_list(current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
    let mut hdr = UserConstPtr::<KvmMsrList>::from(arg)
        .read(current)
        .map_err(|_| StarryError::BadAddress)?;
    let cap = hdr.nmsrs as usize;
    let total = SUPPORTED_MSR_INDICES.len();
    hdr.nmsrs = total as u32;
    UserPtr::<KvmMsrList>::from(arg)
        .write(current, hdr)
        .map_err(|_| StarryError::BadAddress)?;
    if cap < total {
        return Err(StarryError::ArgumentListTooLong);
    }
    let arr_addr = arg + size_of::<KvmMsrList>();
    for (i, &idx) in SUPPORTED_MSR_INDICES.iter().enumerate() {
        UserPtr::<u32>::from(arr_addr + i * size_of::<u32>())
            .write(current, idx)
            .map_err(|_| StarryError::BadAddress)?;
    }
    Ok(0)
}

fn handle_write_cpuid2(
    current: &UserTaskRef,
    arg: usize,
    entries: &[KvmCpuidEntry2],
) -> StarryResult<usize> {
    let mut hdr = UserConstPtr::<KvmCpuid2>::from(arg)
        .read(current)
        .map_err(|_| StarryError::BadAddress)?;
    let cap = hdr.nent as usize;
    let total = entries.len();
    hdr.nent = total as u32;
    UserPtr::<KvmCpuid2>::from(arg)
        .write(current, hdr)
        .map_err(|_| StarryError::BadAddress)?;
    if cap < total {
        return Err(StarryError::ArgumentListTooLong);
    }
    let arr_addr = arg + size_of::<KvmCpuid2>();
    for (i, &entry) in entries.iter().enumerate() {
        UserPtr::<KvmCpuidEntry2>::from(arr_addr + i * size_of::<KvmCpuidEntry2>())
            .write(current, entry)
            .map_err(|_| StarryError::BadAddress)?;
    }
    Ok(0)
}

struct KvmVmFile {
    shared: Arc<KvmVmShared>,
    vcpus: Mutex<Vec<u32>>,
}

impl KvmVmFile {
    fn new() -> StarryResult<Self> {
        Ok(Self {
            shared: KvmVmShared::new()?,
            vcpus: Mutex::new(Vec::new()),
        })
    }

    fn set_user_memory_region(
        &self,
        current: &UserTaskRef,
        region: KvmUserspaceMemoryRegion,
    ) -> StarryResult<()> {
        if region.slot >= KVM_MAX_MEMSLOTS {
            return Err(StarryError::InvalidInput);
        }
        if region.flags & !(KVM_MEM_LOG_DIRTY_PAGES | KVM_MEM_READONLY) != 0 {
            return Err(StarryError::InvalidInput);
        }
        let gpa = usize::try_from(region.guest_phys_addr).map_err(|_| StarryError::InvalidInput)?;
        let size = usize::try_from(region.memory_size).map_err(|_| StarryError::InvalidInput)?;
        if !is_aligned_4k(gpa) || !is_aligned_4k(size) {
            return Err(StarryError::InvalidInput);
        }
        if gpa.checked_add(size).is_none() {
            return Err(StarryError::InvalidInput);
        }

        let pinned = if size == 0 {
            Vec::new()
        } else {
            let writable = region.flags & KVM_MEM_READONLY == 0;
            let uva =
                usize::try_from(region.userspace_addr).map_err(|_| StarryError::BadAddress)?;
            pin_user_pages(current, uva, size, writable)?
        };

        let mut memory = self.shared.memory.lock();
        memory.set_user_memory_region(
            region.slot,
            region.flags,
            region.guest_phys_addr,
            region.memory_size,
            region.userspace_addr,
            pinned,
        )?;
        self.shared
            .ept_root
            .store(memory.root_paddr().as_usize() as u64, Ordering::Release);
        Ok(())
    }
}

impl FileLike for KvmVmFile {
    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:kvm-vm".into()
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        match cmd {
            KVM_CHECK_EXTENSION => Ok(check_extension(arg as u32)),
            KVM_SET_USER_MEMORY_REGION => {
                let region = UserConstPtr::<KvmUserspaceMemoryRegion>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.set_user_memory_region(current, region)?;
                Ok(0)
            }
            KVM_SET_TSS_ADDR => {
                self.shared.tss_addr.store(arg as u64, Ordering::Release);
                Ok(0)
            }
            KVM_SET_IDENTITY_MAP_ADDR => {
                let addr = UserConstPtr::<u64>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.shared.identity_map_addr.store(addr, Ordering::Release);
                Ok(0)
            }
            KVM_CREATE_IRQCHIP => {
                self.shared.irqchip.create_irqchip()?;
                Ok(0)
            }
            KVM_CREATE_PIT2 => {
                let _cfg = UserConstPtr::<KvmPitConfig>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.shared.irqchip.create_pit2(self.shared.vm_id)?;
                Ok(0)
            }
            KVM_GET_PIT2 => {
                UserPtr::<KvmPitState2>::from(arg)
                    .write(current, KvmPitState2::default())
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_PIT2 => {
                let _state = UserConstPtr::<KvmPitState2>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_GET_IRQCHIP => {
                let mut chip = UserConstPtr::<KvmIrqchip>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                chip.chip.fill(0);
                UserPtr::<KvmIrqchip>::from(arg)
                    .write(current, chip)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_IRQCHIP => {
                let _chip = UserConstPtr::<KvmIrqchip>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_IRQ_LINE => {
                let lv = UserConstPtr::<KvmIrqLevel>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let _ = self.shared.irqchip.set_irq_line(lv.irq, lv.level);
                Ok(0)
            }
            KVM_IRQ_LINE_STATUS => {
                let mut lv = UserConstPtr::<KvmIrqLevel>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let status = self.shared.irqchip.set_irq_line(lv.irq, lv.level);
                lv.irq = status as u32;
                UserPtr::<KvmIrqLevel>::from(arg)
                    .write(current, lv)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_GSI_ROUTING => {
                let hdr = UserConstPtr::<KvmIrqRouting>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let count = hdr.nr as usize;
                if count > KVM_MAX_USER_ARRAY {
                    return Err(StarryError::InvalidInput);
                }
                let arr_addr = arg + size_of::<KvmIrqRouting>();
                let mut entries = Vec::with_capacity(count);
                for i in 0..count {
                    let e = UserConstPtr::<KvmIrqRoutingEntry>::from(
                        arr_addr + i * size_of::<KvmIrqRoutingEntry>(),
                    )
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                    entries.push(e);
                }
                self.shared.irqchip.set_gsi_routing(entries);
                Ok(0)
            }
            KVM_GET_CLOCK => {
                let now = monotonic_time_nanos() as i64;
                let off = self.shared.clock_offset_ns.load(Ordering::Acquire);
                let clock = now.saturating_add(off).max(0) as u64;
                let data = KvmClockData {
                    clock,
                    flags: 0,
                    pad0: 0,
                    realtime: clock,
                    host_tsc: read_host_tsc(),
                    pad: [0; 4],
                };
                UserPtr::<KvmClockData>::from(arg)
                    .write(current, data)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_CLOCK => {
                let data = UserConstPtr::<KvmClockData>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let now = monotonic_time_nanos() as i64;
                self.shared
                    .clock_offset_ns
                    .store((data.clock as i64).saturating_sub(now), Ordering::Release);
                Ok(0)
            }
            KVM_SIGNAL_MSI => {
                let msi = UserConstPtr::<KvmMsi>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.shared.irqchip.signal_msi(msi)?;
                Ok(1)
            }
            KVM_ENABLE_CAP => {
                let _cap = UserConstPtr::<KvmEnableCap>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_IOEVENTFD => {
                let _ev = UserConstPtr::<KvmIoEventfd>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_IRQFD => {
                let _irqfd = UserConstPtr::<KvmIrqfd>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_CREATE_VCPU => {
                let vcpu_id = u32::try_from(arg).map_err(|_| StarryError::InvalidInput)?;
                let mut vcpus = self.vcpus.lock();
                if vcpus.len() >= KVM_MAX_VCPUS {
                    return Err(StarryError::InvalidInput);
                }
                if vcpus.contains(&vcpu_id) {
                    return Err(StarryError::AlreadyExists);
                }
                let vcpu = KvmVcpu::new(self.shared.clone(), vcpu_id)?;
                let fd = add_file_like(Arc::new(KvmVcpuFile { vcpu }), true)?;
                vcpus.push(vcpu_id);
                Ok(fd as usize)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Pollable for KvmVmFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }

    unsafe fn register_exclusive(
        &self,
        _sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        _events: IoEvents,
    ) {
    }
}

struct KvmVcpuFile {
    vcpu: Arc<KvmVcpu>,
}

impl FileLike for KvmVcpuFile {
    fn open_flags(&self) -> u32 {
        linux_raw_sys::general::O_RDWR
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        alloc::format!("anon_inode:kvm-vcpu:{}", self.vcpu.vcpu_id).into()
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        if offset != 0 || length == 0 || length > PAGE_SIZE_4K as u64 {
            return Err(StarryError::InvalidInput);
        }
        let (owner, range) = self.vcpu.run_page_range();
        Ok(Some(SharedMapping::linear(
            range,
            Some(owner),
            OffsetMode::Resolved,
            true,
        )))
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        match cmd {
            KVM_RUN => self.vcpu.run(current),
            KVM_GET_REGS => {
                let regs = self.vcpu.get_regs();
                UserPtr::<KvmRegs>::from(arg)
                    .write(current, regs)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_REGS => {
                let regs = UserConstPtr::<KvmRegs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_regs(regs);
                Ok(0)
            }
            KVM_GET_SREGS => {
                let sregs = self.vcpu.get_sregs();
                UserPtr::<KvmSregs>::from(arg)
                    .write(current, sregs)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_SREGS => {
                let sregs = UserConstPtr::<KvmSregs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_sregs(sregs)?;
                Ok(0)
            }
            KVM_SET_CPUID2 => {
                let hdr = UserConstPtr::<KvmCpuid2>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let count = hdr.nent as usize;
                if count > KVM_MAX_USER_ARRAY {
                    return Err(StarryError::InvalidInput);
                }
                let arr_addr = arg + size_of::<KvmCpuid2>();
                let mut entries = Vec::with_capacity(count);
                for i in 0..count {
                    let e = UserConstPtr::<KvmCpuidEntry2>::from(
                        arr_addr + i * size_of::<KvmCpuidEntry2>(),
                    )
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                    entries.push(e);
                }
                self.vcpu.set_cpuid2(entries);
                Ok(0)
            }
            KVM_GET_CPUID2 => {
                let entries = self.vcpu.get_cpuid2();
                handle_write_cpuid2(current, arg, &entries)
            }
            KVM_GET_MSRS => {
                let hdr = UserConstPtr::<KvmMsrs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let count = hdr.nmsrs as usize;
                if count > KVM_MAX_USER_ARRAY {
                    return Err(StarryError::InvalidInput);
                }
                let arr_addr = arg + size_of::<KvmMsrs>();
                let mut entries = Vec::with_capacity(count);
                for i in 0..count {
                    let e =
                        UserConstPtr::<KvmMsrEntry>::from(arr_addr + i * size_of::<KvmMsrEntry>())
                            .read(current)
                            .map_err(|_| StarryError::BadAddress)?;
                    entries.push(e);
                }
                let done = self.vcpu.get_msrs(&mut entries);
                for (i, &e) in entries[..done].iter().enumerate() {
                    UserPtr::<KvmMsrEntry>::from(arr_addr + i * size_of::<KvmMsrEntry>())
                        .write(current, e)
                        .map_err(|_| StarryError::BadAddress)?;
                }
                Ok(done)
            }
            KVM_SET_MSRS => {
                let hdr = UserConstPtr::<KvmMsrs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                let count = hdr.nmsrs as usize;
                if count > KVM_MAX_USER_ARRAY {
                    return Err(StarryError::InvalidInput);
                }
                let arr_addr = arg + size_of::<KvmMsrs>();
                let mut entries = Vec::with_capacity(count);
                for i in 0..count {
                    let e =
                        UserConstPtr::<KvmMsrEntry>::from(arr_addr + i * size_of::<KvmMsrEntry>())
                            .read(current)
                            .map_err(|_| StarryError::BadAddress)?;
                    entries.push(e);
                }
                Ok(self.vcpu.set_msrs(&entries))
            }
            KVM_INTERRUPT => {
                let intr = UserConstPtr::<KvmInterrupt>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.queue_external_interrupt(intr.irq)?;
                Ok(0)
            }
            KVM_GET_LAPIC => {
                let lapic = self.vcpu.get_lapic();
                UserPtr::<KvmLapicState>::from(arg)
                    .write(current, lapic)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_LAPIC => {
                let lapic = UserConstPtr::<KvmLapicState>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_lapic(&lapic);
                Ok(0)
            }
            KVM_GET_FPU => {
                let fpu = self.vcpu.get_fpu();
                UserPtr::<KvmFpu>::from(arg)
                    .write(current, fpu)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_FPU => {
                let fpu = UserConstPtr::<KvmFpu>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_fpu(&fpu);
                Ok(0)
            }
            KVM_GET_XSAVE => {
                let xsave = self.vcpu.get_xsave();
                UserPtr::<KvmXsave>::from(arg)
                    .write(current, xsave)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_XSAVE => {
                let xsave = UserConstPtr::<KvmXsave>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_xsave(&xsave);
                Ok(0)
            }
            KVM_GET_XCRS => {
                let xcrs = self.vcpu.get_xcrs();
                UserPtr::<KvmXcrs>::from(arg)
                    .write(current, xcrs)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_XCRS => {
                let xcrs = UserConstPtr::<KvmXcrs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_xcrs(&xcrs)?;
                Ok(0)
            }
            KVM_GET_MP_STATE => {
                let state = self.vcpu.get_mp_state();
                UserPtr::<KvmMpState>::from(arg)
                    .write(current, state)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_MP_STATE => {
                let state = UserConstPtr::<KvmMpState>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_mp_state(state);
                Ok(0)
            }
            KVM_GET_VCPU_EVENTS => {
                let ev = self.vcpu.get_vcpu_events();
                UserPtr::<KvmVcpuEvents>::from(arg)
                    .write(current, ev)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_VCPU_EVENTS => {
                let ev = UserConstPtr::<KvmVcpuEvents>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_vcpu_events(ev);
                Ok(0)
            }
            KVM_GET_DEBUGREGS => {
                let dbg = self.vcpu.get_debugregs();
                UserPtr::<KvmDebugregs>::from(arg)
                    .write(current, dbg)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_SET_DEBUGREGS => {
                let dbg = UserConstPtr::<KvmDebugregs>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_debugregs(dbg);
                Ok(0)
            }
            KVM_GET_TSC_KHZ => Ok(self.vcpu.get_tsc_khz() as usize),
            KVM_SET_TSC_KHZ => {
                self.vcpu.set_tsc_khz(arg as u32);
                Ok(0)
            }
            KVM_X86_GET_MCE_CAP_SUPPORTED => {
                UserPtr::<u64>::from(arg)
                    .write(current, 0x0100_0100)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_X86_SETUP_MCE => Ok(0),
            KVM_SET_VAPIC_ADDR => {
                let vapic = UserConstPtr::<KvmVapicAddr>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                self.vcpu.set_vapic_addr(vapic.vapic_addr);
                Ok(0)
            }
            KVM_TPR_ACCESS_REPORTING => {
                let mut tpr = UserConstPtr::<KvmTprAccessReporting>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                tpr.enabled = 0;
                UserPtr::<KvmTprAccessReporting>::from(arg)
                    .write(current, tpr)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            KVM_ENABLE_CAP => {
                let _cap = UserConstPtr::<KvmEnableCap>::from(arg)
                    .read(current)
                    .map_err(|_| StarryError::BadAddress)?;
                Ok(0)
            }
            _ => Err(StarryError::NotATty),
        }
    }
}

impl Pollable for KvmVcpuFile {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
    }

    unsafe fn register_exclusive(
        &self,
        _sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        _events: IoEvents,
    ) {
    }
}
