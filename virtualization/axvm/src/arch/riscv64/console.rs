//! Task-side SBI console service over leased guest RAM.

use core::num::NonZeroUsize;
use std::sync::Mutex;

use ax_memory_addr::PAGE_SIZE_4K;
use axvm_types::{GuestRamAccess, MappingFlags};
use sbi_spec::{
    binary::{Physical, SbiRet},
    legacy,
};

use super::{
    RiscvCompletion, RiscvSbiCall,
    policy::sbi_console::{EID_DBCN, FID_CONSOLE_READ, FID_CONSOLE_WRITE, FID_CONSOLE_WRITE_BYTE},
};
use crate::{
    host::{
        HostMemory, default_host,
        traits::{HostRam, HostRamRequest},
    },
    services::RunServices,
};

const CONSOLE_TRANSFER_SIZE: usize = 512;

/// One lazily allocated host page per vCPU, released with the run's task services.
pub(crate) struct ConsoleBuffers(Box<[Mutex<Option<ConsoleBuffer>>]>);

impl ConsoleBuffers {
    pub(crate) fn new(vcpus: usize) -> Self {
        Self((0..vcpus).map(|_| Mutex::new(None)).collect())
    }
}

pub(super) fn is_console_call(call: RiscvSbiCall) -> bool {
    matches!(
        call.extension,
        EID_DBCN | legacy::LEGACY_CONSOLE_PUTCHAR | legacy::LEGACY_CONSOLE_GETCHAR
    )
}

pub(super) fn handle(
    call: RiscvSbiCall,
    vcpu_id: usize,
    services: &RunServices,
) -> RiscvCompletion {
    if call.extension == legacy::LEGACY_CONSOLE_PUTCHAR {
        legacy_console(call.extension, call.arguments[0]);
        return RiscvCompletion::None;
    }
    if call.extension == legacy::LEGACY_CONSOLE_GETCHAR {
        return RiscvCompletion::Gpr {
            register: super::RiscvGprIndex::A0 as usize,
            value: legacy_console(call.extension, 0),
        };
    }
    let result = match call.function {
        FID_CONSOLE_WRITE_BYTE => sbi_rt::console_write_byte(call.arguments[0] as u8),
        FID_CONSOLE_READ | FID_CONSOLE_WRITE => copy_console(call, vcpu_id, services),
        _ => SbiRet::not_supported(),
    };
    RiscvCompletion::SbiRet {
        error: result.error,
        value: result.value,
    }
}

fn copy_console(call: RiscvSbiCall, vcpu_id: usize, services: &RunServices) -> SbiRet {
    let [length, address, address_high, ..] = call.arguments;
    // DBCN address halves are XLEN-wide. This backend is RV64: a nonzero
    // upper half cannot name any address in the guest's GPA domain.
    if address_high != 0 || address.checked_add(length).is_none() {
        return SbiRet::invalid_param();
    }
    if length == 0 {
        return SbiRet::success(0);
    }
    let Some(slot) = services.console_buffers.0.get(vcpu_id) else {
        return SbiRet::invalid_param();
    };
    // The owning vCPU task is the sole caller. Never wait on a reentrant call.
    let Ok(mut cached) = slot.try_lock() else {
        return SbiRet::failed();
    };
    // DBCN permits partial transfers. Keep the buffer size independent of the
    // guest request and report the exact number consumed.
    let count = length.min(CONSOLE_TRANSFER_SIZE);
    let address = axvm_types::GuestPhysAddr::from_usize(address);
    let required = if call.function == FID_CONSOLE_WRITE {
        MappingFlags::READ
    } else {
        MappingFlags::WRITE
    };
    services
        .memory()
        .with_access_range(address, length, required, |memory| {
            if cached.is_none() {
                *cached = ConsoleBuffer::allocate();
            }
            let Some(allocation) = cached.as_mut() else {
                return SbiRet::failed();
            };
            if call.function == FID_CONSOLE_WRITE {
                if memory
                    .read(address, &mut allocation.bytes()[..count])
                    .is_err()
                {
                    return SbiRet::invalid_param();
                }
                let result = allocation.write(count);
                if result.is_ok() && result.value > count {
                    return SbiRet::failed();
                }
                result
            } else {
                let result = allocation.read(count);
                if result.is_err() {
                    return result;
                }
                if result.value > count {
                    return SbiRet::failed();
                }
                if memory
                    .write(address, &allocation.bytes()[..result.value])
                    .is_err()
                {
                    return SbiRet::invalid_param();
                }
                result
            }
        })
        .unwrap_or_else(|error| match error {
            axdevice_base::DeviceError::NotFound
            | axdevice_base::DeviceError::OutOfRange { .. }
            | axdevice_base::DeviceError::ReadOnly
            | axdevice_base::DeviceError::WriteOnly => SbiRet::invalid_param(),
            _ => SbiRet::failed(),
        })
}

/// A host-only page. Only the vCPU holding its slot can access its contents.
struct ConsoleBuffer(HostRam);

impl ConsoleBuffer {
    fn allocate() -> Option<Self> {
        let request =
            HostRamRequest::new(NonZeroUsize::MIN, PAGE_SIZE_4K, PAGE_SIZE_4K, None).ok()?;
        default_host()
            .allocate_ram(request, GuestRamAccess::HostShared)
            .map(Self)
    }

    fn bytes(&mut self) -> &mut [u8] {
        const { assert!(CONSOLE_TRANSFER_SIZE <= PAGE_SIZE_4K) };
        // SAFETY: HostRam owns one zeroed, host-accessible page. No guest mapping
        // is installed. The exclusive borrow ends before synchronous SBI access.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.0.virtual_start().as_mut_ptr(),
                CONSOLE_TRANSFER_SIZE,
            )
        }
    }

    // Use the allocator's physical address directly. No slice into the page
    // is live while firmware accesses it, and DBCN finishes before returning.
    fn write(&mut self, count: usize) -> SbiRet {
        assert!(count <= CONSOLE_TRANSFER_SIZE);
        sbi_rt::console_write(Physical::new(count, self.0.physical_start().as_usize(), 0))
    }

    fn read(&mut self, count: usize) -> SbiRet {
        assert!(count <= CONSOLE_TRANSFER_SIZE);
        sbi_rt::console_read(Physical::new(count, self.0.physical_start().as_usize(), 0))
    }
}

fn legacy_console(extension: usize, argument: usize) -> usize {
    let result;
    // SAFETY: this is the SBI legacy register ABI. It receives only an owned
    // integer console argument and runs after guest binding and CPU pin retire.
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") extension,
            inlateout("a0") argument => result,
        );
    }
    result
}

#[cfg(all(feature = "fault-injection", not(feature = "host-test")))]
#[axtest::axtest]
fn dbcn_frame_is_released_with_the_run_buffers() {
    use ax_std::os::arceos::modules::ax_alloc::{UsageKind, global_allocator};

    // This kernel suite runs serially without other guest RAM allocations.
    let ram_bytes = || global_allocator().usages().get(UsageKind::VirtMem);
    let before = ram_bytes();
    let buffers = ConsoleBuffers::new(2);
    assert_eq!(ram_bytes(), before);
    {
        let mut slot = buffers.0[0].lock().unwrap();
        let frame = slot.insert(ConsoleBuffer::allocate().unwrap());
        assert_eq!(ram_bytes(), before + ax_memory_addr::PAGE_SIZE_4K);
        let bytes = frame.bytes();
        assert_eq!(bytes.len(), CONSOLE_TRANSFER_SIZE);
        bytes[0] = b'\n';
        let written = frame.write(1);
        assert!(written.is_ok());
        assert_eq!(written.value, 1);
    }
    drop(buffers);
    assert_eq!(ram_bytes(), before);
}
