//! System-level `/dev/kvm` character device (`KVM_GET_API_VERSION`,
//! `KVM_CHECK_EXTENSION`, `KVM_GET_SUPPORTED_CPUID`, `KVM_GET_MSR_INDEX_LIST`,
//! and `KVM_CREATE_VM`).

use alloc::{borrow::Cow, sync::Arc, vec::Vec};
use core::mem::size_of;

use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{VfsError, VfsResult};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use kvm_uapi::*;
use linux_raw_sys::general::S_IFCHR;

use super::{
    KVM_DEVICE_ID,
    cpuid::{SUPPORTED_FEATURE_MSRS, SUPPORTED_MSRS, build_emulated_cpuid, build_supported_cpuid},
    memory::MAX_MEMSLOTS,
    vm::{KvmVm, KvmVmFile, MAX_GSI_ROUTES, MAX_VCPUS},
};
use crate::{
    Errno, StarryError, StarryResult,
    device::{DeviceDriver, DeviceOpenAction},
    file::{FileLike, Kstat, add_file_like},
    mm::{VmMutPtr, VmPtr, vm_load, vm_write_slice},
    task::UserTaskRef,
};

/// Character device node registered at `/dev/kvm` (`10:232`).
pub(crate) struct KvmSystemDevice;

struct KvmSystemFile {
    flags: u32,
    ino: u64,
}

/// Evaluates `KVM_CHECK_EXTENSION` for both `/dev/kvm` and `vm_fd`.
pub(crate) fn check_extension_value(cap: u32) -> usize {
    match cap {
        KVM_CAP_IRQCHIP
        | KVM_CAP_HLT
        | KVM_CAP_MMU_SHADOW_CACHE_CONTROL
        | KVM_CAP_USER_MEMORY
        | KVM_CAP_SET_TSS_ADDR
        | KVM_CAP_VAPIC
        | KVM_CAP_EXT_CPUID
        | KVM_CAP_CLOCKSOURCE
        | KVM_CAP_PIT
        | KVM_CAP_NOP_IO_DELAY
        | KVM_CAP_MP_STATE
        | KVM_CAP_SYNC_MMU
        | KVM_CAP_DESTROY_MEMORY_REGION_WORKS
        | KVM_CAP_USER_NMI
        | KVM_CAP_SET_GUEST_DEBUG
        | KVM_CAP_REINJECT_CONTROL
        | KVM_CAP_IRQ_INJECT_STATUS
        | KVM_CAP_JOIN_MEMORY_REGIONS_WORKS
        | KVM_CAP_IRQFD
        | KVM_CAP_PIT2
        | KVM_CAP_SET_BOOT_CPU_ID
        | KVM_CAP_PIT_STATE2
        | KVM_CAP_IOEVENTFD
        | KVM_CAP_SET_IDENTITY_MAP_ADDR
        | KVM_CAP_INTERNAL_ERROR_DATA
        | KVM_CAP_VCPU_EVENTS
        | KVM_CAP_INTR_SHADOW
        | KVM_CAP_DEBUGREGS
        | KVM_CAP_X86_ROBUST_SINGLESTEP
        | KVM_CAP_ENABLE_CAP
        | KVM_CAP_XSAVE
        | KVM_CAP_XCRS
        | KVM_CAP_TSC_CONTROL
        | KVM_CAP_GET_TSC_KHZ
        | KVM_CAP_PCI_2_3
        | KVM_CAP_KVMCLOCK_CTRL
        | KVM_CAP_SIGNAL_MSI
        | KVM_CAP_READONLY_MEM
        | KVM_CAP_EXT_EMUL_CPUID
        | KVM_CAP_IOAPIC_POLARITY_IGNORED
        | KVM_CAP_ENABLE_CAP_VM
        | KVM_CAP_IOEVENTFD_NO_LENGTH
        | KVM_CAP_CHECK_EXTENSION_VM
        | KVM_CAP_IOEVENTFD_ANY_LENGTH
        | KVM_CAP_IMMEDIATE_EXIT
        | KVM_CAP_GET_MSR_FEATURES
        | KVM_CAP_EXCEPTION_PAYLOAD => 1,
        KVM_CAP_COALESCED_MMIO => KVM_COALESCED_MMIO_PAGE_OFFSET,
        KVM_CAP_IRQ_ROUTING => MAX_GSI_ROUTES as usize,
        KVM_CAP_SYNC_REGS => (KVM_SYNC_X86_REGS | KVM_SYNC_X86_SREGS) as usize,
        KVM_CAP_ADJUST_CLOCK => KVM_CLOCK_TSC_STABLE as usize,
        KVM_CAP_MCE => 32,
        KVM_CAP_NR_VCPUS | KVM_CAP_MAX_VCPUS => MAX_VCPUS,
        KVM_CAP_MAX_VCPU_ID => 64,
        KVM_CAP_NR_MEMSLOTS => MAX_MEMSLOTS as usize,
        _ => 0,
    }
}

impl DeviceDriver for KvmSystemDevice {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn open_file(
        &self,
        _current: &UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> StarryResult<DeviceOpenAction> {
        let ino = file.location().entry().inode();
        Ok(DeviceOpenAction::Session(Arc::new(KvmSystemFile {
            flags,
            ino,
        })))
    }
}

impl Pollable for KvmSystemFile {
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

impl FileLike for KvmSystemFile {
    fn validate_write_access(&self) -> StarryResult {
        Ok(())
    }

    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("/dev/kvm")
    }

    fn open_flags(&self) -> u32 {
        self.flags
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            ino: self.ino,
            mode: S_IFCHR | 0o666,
            rdev: KVM_DEVICE_ID,
            ..Kstat::default()
        })
    }

    fn ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        system_ioctl(current, cmd, arg)
    }
}

fn system_ioctl(current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
    match cmd {
        KVM_GET_API_VERSION => {
            if arg != 0 {
                return Err(StarryError::InvalidInput);
            }
            Ok(KVM_API_VERSION as usize)
        }
        KVM_CHECK_EXTENSION => Ok(check_extension_value(arg as u32)),
        KVM_GET_VCPU_MMAP_SIZE => {
            if arg != 0 {
                return Err(StarryError::InvalidInput);
            }
            Ok(KVM_VCPU_MMAP_PAGES * PAGE_SIZE_4K)
        }
        KVM_CREATE_VM => {
            if arg != 0 {
                return Err(StarryError::InvalidInput);
            }
            // `/dev/kvm` is registered with `0o666` in `devtmpfs`, and capabilities are not
            // yet scoped per user namespace; require `CAP_SYS_ADMIN` in the initial user
            // namespace before allocating host nested page tables and VM control pages.
            let thread = current.as_thread();
            if !thread.cred().has_cap_sys_admin()
                || !thread.proc_data.namespace_snapshot().in_initial_user_ns()
            {
                return Err(StarryError::from(Errno::EPERM));
            }
            let owner_aspace = thread.proc_data.pin_aspace()?.id();
            let vm = KvmVm::new(owner_aspace)?;
            let fd = add_file_like(Arc::new(KvmVmFile::new(vm)), true)?;
            Ok(fd as usize)
        }
        KVM_GET_SUPPORTED_CPUID => copy_out_cpuid_list(current, arg, &build_supported_cpuid()),
        KVM_GET_EMULATED_CPUID => copy_out_cpuid_list(current, arg, &build_emulated_cpuid()),
        KVM_GET_MSR_INDEX_LIST => copy_out_msr_list(current, arg, SUPPORTED_MSRS),
        KVM_GET_MSR_FEATURE_INDEX_LIST => copy_out_msr_list(current, arg, SUPPORTED_FEATURE_MSRS),
        KVM_GET_MSRS => read_system_feature_msrs(current, arg),
        KVM_X86_GET_MCE_CAP_SUPPORTED => {
            if arg == 0 {
                return Err(StarryError::BadAddress);
            }
            // MCG_SER_P (1 << 24) | MCG_CTL_P (1 << 8) | 32 MCE banks (KVM_MAX_MCE_BANKS).
            let cap: u64 = 0x0100_0120;
            (arg as *mut u64).vm_write(current, cap)?;
            Ok(0)
        }
        _ => Err(StarryError::NotATty),
    }
}

fn read_system_feature_msrs(current: &UserTaskRef, arg: usize) -> StarryResult<usize> {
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
    let mut processed = 0usize;
    for item in &mut entries {
        item.data = match item.index {
            // Microcode revision (`IA32_BIOS_SIGN_ID`), architectural / core capabilities,
            // and VMX capability MSRs queried by QEMU `kvm_arch_get_default_msr_features`.
            0x0000_008b => 0x0100_0000_0000_0000,
            0x0000_00ce | 0x0000_010a | 0x0000_0480..=0x0000_0493 => 0,
            _ => 0,
        };
        processed += 1;
    }
    if !entries.is_empty() {
        vm_write_slice(current, entries_addr as *mut KvmMsrEntry, &entries)?;
    }
    Ok(processed)
}

fn copy_out_cpuid_list(
    current: &UserTaskRef,
    arg: usize,
    entries: &[KvmCpuidEntry2],
) -> StarryResult<usize> {
    if arg == 0 {
        return Err(StarryError::BadAddress);
    }
    let header_ptr = arg as *mut KvmCpuid2Header;
    let mut header = (header_ptr as *const KvmCpuid2Header).vm_read(current)?;
    let needed = entries.len() as u32;
    if header.nent < needed {
        header.nent = needed;
        header_ptr.vm_write(current, header)?;
        return Err(StarryError::from(Errno::E2BIG));
    }
    let entries_addr = arg
        .checked_add(size_of::<KvmCpuid2Header>())
        .ok_or(StarryError::BadAddress)?;
    vm_write_slice(current, entries_addr as *mut KvmCpuidEntry2, entries)?;
    header.nent = needed;
    header_ptr.vm_write(current, header)?;
    Ok(0)
}

fn copy_out_msr_list(current: &UserTaskRef, arg: usize, msrs: &[u32]) -> StarryResult<usize> {
    if arg == 0 {
        return Err(StarryError::BadAddress);
    }
    let header_ptr = arg as *mut KvmMsrListHeader;
    let mut header = (header_ptr as *const KvmMsrListHeader).vm_read(current)?;
    let needed = msrs.len() as u32;
    if header.nmsrs < needed {
        header.nmsrs = needed;
        header_ptr.vm_write(current, header)?;
        return Err(StarryError::from(Errno::E2BIG));
    }
    let list_addr = arg
        .checked_add(size_of::<KvmMsrListHeader>())
        .ok_or(StarryError::BadAddress)?;
    vm_write_slice(current, list_addr as *mut u32, msrs)?;
    header.nmsrs = needed;
    header_ptr.vm_write(current, header)?;
    Ok(0)
}
