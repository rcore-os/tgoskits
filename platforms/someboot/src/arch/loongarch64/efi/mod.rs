//! LoongArch EFI address aliases and inherited handoff.

use core::{arch::naked_asm, ffi::c_void, ptr::NonNull};

use efi_boot::{FirmwareTables, payload::boot_entropy};
pub use uefi::runtime::ResetType;
use uefi::{Handle, Status};
use uefi_raw::table::system::SystemTable;

use crate::{
    ArchTrait,
    arch::Arch,
    boot_cell::BootCell,
    boot_payload,
    entry::PrimaryCpuInitInfo,
    handoff::{
        protocol::HandoffRecord,
        received::{self, loongarch64 as payload},
        source::{self, HandoffRecordSource},
    },
    source::efi::{
        entry::{
            begin_firmware, discard_firmware_boot, finish_firmware_handoff, prepare_firmware_boot,
            save_entry, take_entry,
        },
        exit::exit_boot_services,
        runtime::publish_runtime_table,
        system_table,
        tables::{find_acpi_rsdp, find_fdt},
    },
};

#[cfg(feature = "efi-handoff")]
pub(crate) mod handoff;

// Before native takeover, the firmware owns the address space and exposes
// physical RAM addresses. Inherited and direct boot already have kernel DMWs.
static PREPARING_NATIVE: BootCell<bool> = BootCell::new(false);

pub(crate) fn preparing_native() -> bool {
    *PREPARING_NATIVE
}

fn prepare_inherited(_system: NonNull<SystemTable>, _image: Handle) {
    #[cfg(feature = "boot-resources")]
    {
        let record = payload::inherited_payload().expect("missing inherited resources");
        // SAFETY: boot CPU only, before any allocation or secondary CPU starts.
        unsafe {
            crate::boot_resources::prepare_inherited_plan(
                record.resource_slice().unwrap(),
                record.allocation_slice().unwrap(),
            )
            .expect("inherited resource plan is not satisfied");
        }
    }
    #[cfg(feature = "efi-handoff")]
    handoff::prepare_inherited(_system, _image);
}

fn inherited_entry_paddr(system_table: *const c_void, entry: usize) -> Option<u64> {
    let physical = physical_alias(system_table as usize)?;
    // The legacy sender invokes the EFI ABI with the already-active direct
    // map used by the caller. Its Boot Services pointer may still be nonnull.
    if !Arch::is_mmu_enabled() || Arch::_va(physical).cast_const().cast() != system_table {
        return None;
    }
    physical_alias(entry).map(|address| address as u64)
}

fn handoff_address(
    pointer: *const HandoffRecord,
    using_inherited_mapping: bool,
) -> Option<*const HandoffRecord> {
    if pointer.is_null() {
        return None;
    }
    let physical = physical_alias(pointer as usize)?;
    // Firmware can enable paging while retaining its own address space. Its
    // configuration entry is already usable in that space. Legacy handoff
    // retains the caller's direct-map windows and publishes a physical slot.
    Some(if using_inherited_mapping {
        Arch::_va(physical).cast_const().cast()
    } else {
        pointer
    })
}

pub(crate) fn restore_inherited_memory_map() {
    payload::restore_inherited_memory_map();
}

/// Normalizes the system table and its retained storage to the kernel DMW.
///
/// # Safety
/// Boot Services have exited, address conversion is finished, and the boot CPU
/// has exclusive access to the live system table through its direct-map alias.
pub(crate) unsafe fn normalize_runtime_system_table(
    system: NonNull<SystemTable>,
) -> NonNull<SystemTable> {
    let raw = normalize_mut_pointer(system.as_ptr());
    // SAFETY: the caller exclusively owns this mapped table. Only fields
    // retained by EFI after exit are accessed. EFI function addresses are
    // already selected by the firmware during SetVirtualAddressMap.
    unsafe {
        (*raw).firmware_vendor = normalize_const_pointer((*raw).firmware_vendor);
        (*raw).runtime_services = normalize_mut_pointer((*raw).runtime_services);
        (*raw).configuration_table = normalize_mut_pointer((*raw).configuration_table);
    }
    NonNull::new(raw).expect("missing EFI runtime table")
}

fn normalize_mut_pointer<T>(pointer: *mut T) -> *mut T {
    if !pointer.is_null()
        && Arch::is_mmu_enabled()
        && let Some(physical) = physical_alias(pointer as usize)
    {
        Arch::_va(physical).cast()
    } else {
        pointer
    }
}

fn normalize_const_pointer<T>(pointer: *const T) -> *const T {
    normalize_mut_pointer(pointer.cast_mut()).cast_const()
}

/// Runtime data and device mappings use segment-wide DMWs without PTEs.
pub(crate) fn dmw_maps_range(
    va: usize,
    physical: core::ops::Range<usize>,
    policy: crate::mem::MemoryMapping,
) -> bool {
    use super::addrspace::{CSR_DMW0_INIT, CSR_DMW1_INIT, TO_PHYS_MASK, dmw_contains};
    use crate::mem::MemoryCache;
    // The entry code installs DMW0 for strongly ordered IO and DMW1 for
    // coherent RAM. Only these two windows are used by runtime_address.
    let (window, mat) = match policy.cache() {
        Some(MemoryCache::Device) => (CSR_DMW0_INIT, 0),
        Some(MemoryCache::Normal) => (CSR_DMW1_INIT, 1),
        Some(MemoryCache::Uncached) | None => return false,
    };
    window & 0xf == 1
        && (window >> 4) & 3 == mat
        && dmw_contains(&physical)
        && va == (window & !TO_PHYS_MASK) | physical.start
}

pub(crate) fn physical_alias(address: usize) -> Option<usize> {
    super::addrspace::physical_alias(address, 1)
}

pub(crate) fn inherited_handoff() -> bool {
    payload::inherited_payload().is_some()
}

/// # Safety
/// Call once on the boot CPU with a validated post-EBS record before SMP.
unsafe fn load_inherited_payload(payload: &HandoffRecord) {
    // SAFETY: the caller owns the boot state and supplied a validated record.
    unsafe {
        payload::remember_inherited_payload(payload);
    }
    if payload.cmdline_len != 0 && !crate::cmdline::has_handoff_cmdline() {
        crate::cmdline::set_cmdline(payload.cmdline().expect("validated cmdline"));
    }
    if payload.archive.len != 0 {
        let start = usize::try_from(payload.archive.start).expect("archive address overflows");
        let end = usize::try_from(
            payload
                .archive
                .start
                .checked_add(payload.archive.len)
                .expect("archive range overflows"),
        )
        .expect("archive end overflows");
        let allocation = payload
            .allocation_slice()
            .unwrap()
            .iter()
            .find(|a| a.range.contains(payload.archive))
            .expect("validated archive allocation")
            .range;
        boot_payload::stage_inherited(start, end, allocation);
    }
}

pub fn reset(reset_type: ResetType, status: Status, data: Option<&[u8]>) -> ! {
    log::info!("Resetting system via UEFI...");
    let system_table_address = system_table()
        .map(|table| table.as_ptr() as usize)
        .unwrap_or_else(|| panic!("UEFI system table is unavailable during reset"));
    let system_table_address = if Arch::is_mmu_enabled()
        && let Some(physical) = physical_alias(system_table_address)
    {
        Arch::_va(physical) as usize
    } else {
        system_table_address
    };
    // The firmware may leave the runtime-services table at a physical or
    // firmware alias address after `SetVirtualAddressMap`; normalize that
    // storage pointer before reading its function entries.
    let runtime_services_address = unsafe {
        (*(system_table_address as *const uefi_raw::table::system::SystemTable)).runtime_services
            as usize
    };
    let runtime_services_address = if Arch::is_mmu_enabled()
        && let Some(physical) = physical_alias(runtime_services_address)
    {
        Arch::_va(physical) as usize
    } else {
        runtime_services_address
    };
    // SAFETY: the normalized pointer comes from the EFI system table and the
    // runtime-services table remains live after ExitBootServices.
    let runtime_services = unsafe {
        (runtime_services_address as *const uefi_raw::table::runtime::RuntimeServices)
            .as_ref()
            .unwrap_or_else(|| panic!("UEFI runtime services are unavailable during reset"))
    };
    // LoongArch keeps EFI function pointers in the firmware's active address
    // space. The table pointer was normalized above, but the entry point is
    // deliberately called unchanged; converting it without a firmware ABI
    // guarantee can jump into a different alias.
    // SAFETY: the runtime-services table owns this entry point and the data
    // slice stays alive for the duration of this non-returning call.
    unsafe { efi_boot::runtime::reset(runtime_services, reset_type, status, data) }
}

unsafe extern "C" {
    fn __bss_start();
    fn __bss_stop();
}

/// # Safety
/// Firmware must provide a live image handle, system table and EFI stack.
#[unsafe(naked)]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text")]
pub unsafe extern "efiapi" fn efi_pe_entry(
    _image_handle: Handle,
    _system_table: *const c_void,
) -> Status {
    naked_asm!(
        "
        move        $t0, $sp
        bstrins.d   $sp, $zero, 3, 0
        addi.d      $sp, $sp, -32
        st.d        $ra, $sp, 0
        st.d        $a0, $sp, 8
        st.d        $a1, $sp, 16
        st.d        $t0, $sp, 24

        la.pcrel    $t0, {bss_start}
        la.pcrel    $t1, {bss_stop}
    1:
        bgeu        $t0, $t1, 2f
        st.d        $zero, $t0, 0
        addi.d      $t0, $t0, 8
        b           1b
    2:
        dbar        0

        ld.d        $a0, $sp, 8
        ld.d        $a1, $sp, 16
        bl          {relocate}
        beqz        $a0, 3f
        ld.d        $a0, $sp, 8
        ld.d        $a1, $sp, 16
        bl          {entry}
        b           4f
    3:
        li.d        $a0, {load_error}
    4:
        ld.d        $t0, $sp, 24
        ld.d        $ra, $sp, 0
        move        $sp, $t0
        ret
        ",
        bss_start = sym __bss_start,
        bss_stop = sym __bss_stop,
        relocate = sym super::relocate::try_relocate,
        load_error = const Status::LOAD_ERROR.0,
        entry = sym efi_pe_entry_main,
    )
}

/// # Safety
/// The relocated entry must supply valid EFI arguments, with the native firmware
/// mappings or those retained by the validated inherited handoff.
unsafe extern "C" fn efi_pe_entry_main(image: Handle, system_table: *const c_void) -> Status {
    let Some(system) = NonNull::new(system_table.cast_mut().cast::<SystemTable>()) else {
        return Status::INVALID_PARAMETER;
    };
    // SAFETY: the EFI entry guarantees the system table and configuration
    // entries remain mapped in the current firmware or inherited address space.
    let firmware = unsafe { FirmwareTables::from_raw(system) };
    let services_present = firmware.has_boot_services();
    let inherited_entry =
        inherited_entry_paddr(system_table, efi_pe_entry_main as *const () as usize);
    let classified = firmware.with_config_table(|tables| {
        // SAFETY: a handoff record uses a readable address for this entry's mapping.
        let source = unsafe {
            source::read(tables, services_present, inherited_entry, |pointer| {
                handoff_address(pointer, inherited_entry.is_some())
            })
        }
        .map_err(|error| match error {
            crate::handoff::HandoffError::Unavailable
            | crate::handoff::HandoffError::UnsupportedVersion => Status::UNSUPPORTED,
            _ => Status::COMPROMISED_DATA,
        })?;
        match source {
            HandoffRecordSource::Firmware(record) => {
                // SAFETY: only the boot CPU publishes metadata from the validated record.
                unsafe { received::remember(record.and_then(|record| record.metadata())) };
            }
            HandoffRecordSource::Inherited { record } => {
                // SAFETY: source::read validated the inherited record and this is the boot CPU.
                unsafe { load_inherited_payload(record) };
            }
        }
        Ok(())
    });
    if let Err(status) = classified {
        return status;
    }
    if inherited_handoff() {
        // SAFETY: the validated inherited entry retains both live arguments.
        unsafe { save_entry(system, image) };
        // SAFETY: the validated inherited caller keeps its direct mappings live.
        if unsafe { Arch::efi_enter_kernel(system_table) } {
            return Status::SUCCESS;
        }
        unreachable!();
    }

    // SAFETY: only the native boot CPU can enter or leave this preparation phase.
    unsafe { PREPARING_NATIVE.update(|phase| *phase = true) };
    // SAFETY: this boot CPU owns the native firmware context and its stack.
    let boot = unsafe { begin_firmware(system, image) };
    let result = prepare_native(boot);
    // SAFETY: all reads of the firmware's physical mapping have ended.
    unsafe { PREPARING_NATIVE.update(|phase| *phase = false) };
    let mut runtime = match result {
        Ok(runtime) => Some(runtime),
        Err(status) => return status,
    };

    // SAFETY: the EFI stack is still mapped until the kernel consumes the
    // runtime context. No boot allocation is used before that one-time read.
    unsafe {
        super::entry::kernel_entry(
            1,
            core::ptr::null(),
            system_table,
            &raw mut runtime as usize,
        )
    }
}

/// # Safety
/// Only the primary CPU may consume the validated inherited EFI arguments.
pub(super) unsafe fn prepare_inherited_primary(info: PrimaryCpuInitInfo) {
    // SAFETY: the EFI entry stored these arguments for this primary CPU.
    let (system, image) = unsafe { take_entry() };
    // SAFETY: the sender already exited Boot Services and handed over the
    // retained table before this image can start runtime consumers.
    let system = unsafe { normalize_runtime_system_table(system) };
    prepare_inherited(system, image);
    // SAFETY: the validated inherited map retains this system table.
    let firmware = unsafe { FirmwareTables::from_raw(system) };
    find_fdt(&firmware);
    find_acpi_rsdp(&firmware);
    crate::entry::prepare_primary(info, None);
    publish_runtime_table(system);
}

fn prepare_native(
    boot: efi_boot::FirmwareBootContext,
) -> Result<crate::source::efi::exit::ExitedBootServices, Status> {
    if let Err(status) = prepare_firmware_boot(&boot) {
        discard_firmware_boot(&boot);
        return Err(status);
    }
    #[cfg(feature = "efi-handoff")]
    let record = match handoff::prepare_firmware(&boot) {
        Ok(record) => record,
        Err(status) => {
            discard_firmware_boot(&boot);
            return Err(status);
        }
    };
    crate::entry::prepare_primary(super::entry::primary_info(), boot_entropy(&boot));
    println!("Exiting UEFI boot services...");
    match exit_boot_services(boot) {
        Ok(runtime) => {
            #[cfg(feature = "efi-handoff")]
            record.commit();
            Ok(runtime)
        }
        Err((boot, status)) => {
            #[cfg(feature = "efi-handoff")]
            if let Err(error) = record.revoke(&boot) {
                boot.reset(error);
            }
            discard_firmware_boot(&boot);
            Err(status)
        }
    }
}

/// # Safety
/// The native continuation owns the retained EFI stack and runtime token.
pub(super) unsafe fn finish_native(runtime: usize) -> crate::entry::PrimaryBootPlan {
    let runtime = runtime as *mut Option<crate::source::efi::exit::ExitedBootServices>;
    // SAFETY: the native entry passed this live, exclusive slot on its EFI stack.
    let runtime = unsafe { &mut *runtime }
        .take()
        .expect("missing native EFI runtime context");
    finish_firmware_handoff(runtime)
}

#[cfg(test)]
mod tests {
    use super::{Arch, ArchTrait, dmw_maps_range, physical_alias};
    use crate::mem::MemoryType;

    #[test]
    fn dmw_runtime_requires_a_matching_window_for_the_whole_range() {
        let palen = loongArch64::cpu::get_palen();
        let limit = 1usize << palen.min(48);
        let last = limit - 1;
        let ram = MemoryType::FirmwareRuntime.default_mapping();
        let device = MemoryType::Mmio.default_mapping();
        let cached = Arch::_va(last) as usize;
        let io = Arch::_io(last) as usize;
        assert_eq!(physical_alias(cached), Some(last));
        let outside = Arch::_va(limit) as usize;
        assert_eq!(physical_alias(outside), None, "PALEN={palen}");
        assert!(dmw_maps_range(cached, last..limit, ram));
        assert!(dmw_maps_range(io, last..limit, device));
        assert!(!dmw_maps_range(cached, last..limit, device));
        assert!(!dmw_maps_range(io, last..limit + 1, device));
        assert!(!dmw_maps_range(cached, last..last, ram));
    }
}
