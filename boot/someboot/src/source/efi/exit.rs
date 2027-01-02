//! ExitBootServices and storage backing the kernel's EFI descriptor snapshot.

use core::ptr::addr_of_mut;

use efi_boot::{
    ExitBootServicesError, FirmwareBootContext, FirmwareTables, MemoryMapBuffer, RawBootMemoryMap,
};
use uefi::Status;

use super::console::retire_firmware_output;

const EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE: usize = 128 * 1024;

pub(super) static mut EXIT_BOOT_MEMORY_MAP_BUFFER: MemoryMapBuffer<
    EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE,
> = MemoryMapBuffer::new();

// A retry may replace this inventory; the authoritative map remains
// untouched until the matching memory-map key has been accepted.
static mut EFI_CANDIDATE: crate::mem::MemoryMap = crate::mem::MemoryMap::new();

pub(crate) struct ExitBootMemoryMap {
    pub(super) len: usize,
    pub(super) desc_size: usize,
    pub(super) desc_version: u32,
}

pub(crate) struct FirmwareRuntimeContext {
    pub(crate) firmware: efi_boot::FirmwareRuntimeContext,
    pub(crate) memory_map: ExitBootMemoryMap,
}

pub(crate) struct ExitedBootServices {
    pub(super) runtime: FirmwareRuntimeContext,
    pub(crate) plan: crate::entry::PrimaryBootPlan,
    #[cfg(target_arch = "x86_64")]
    pub(crate) transition: crate::arch::efi::Transition,
    pub(super) addressing: super::runtime::RuntimeAddressing,
    pub(super) runtime_services_enabled: bool,
}

pub(crate) fn exit_boot_services(
    boot: FirmwareBootContext,
    #[cfg(target_arch = "riscv64")] hart_id: usize,
) -> Result<ExitedBootServices, (FirmwareBootContext, Status)> {
    use super::{memmap, runtime};

    let runtime_services_enabled = runtime::runtime_services_enabled();
    #[cfg(target_arch = "x86_64")]
    if !runtime_services_enabled {
        println!("UEFI runtime services disabled for this boot (efi=noruntime).");
    }

    let prepare = || {
        let conversion = if runtime_services_enabled {
            boot.supports_virtual_address_map()?
        } else {
            false
        };
        #[cfg(target_arch = "riscv64")]
        let cpus = crate::smp::early_cpu_area_layout(hart_id);
        #[cfg(not(target_arch = "riscv64"))]
        let cpus = crate::smp::boot_cpu_layout();
        let cpus = cpus.map_err(|_| Status::COMPROMISED_DATA)?;
        let platform = crate::mem::BootPlatform::capture(crate::source::BootSource::Efi, cpus)
            .map_err(memmap::boot_plan_status)?;
        Ok::<_, Status>((conversion, platform))
    };
    let (conversion, platform) = match prepare() {
        Ok(inputs) => inputs,
        Err(status) => return Err((boot, status)),
    };
    let fdt = crate::fdt::fdt_base();
    let (runtime, complete) = exit_validated(
        boot,
        |map, tables, inventory| {
            let archive = memmap::fdt_initramfs(fdt.as_ref(), map)?;
            let plan = crate::entry::plan_primary_memory(
                inventory,
                fdt.as_ref(),
                memmap::boot_data_reservations(),
                |pages| Some(memmap::console_memory(&tables, map.entries(), pages)),
                archive,
                &platform,
            )
            .map_err(memmap::boot_plan_status)?;
            #[cfg(target_arch = "riscv64")]
            let addressing = runtime::runtime_addressing(conversion, !cfg!(any(uspace, hv)))?;
            // Keep the normal virtual alias so retained runtime regions still
            // go through the full protection validation under efi=noruntime.
            #[cfg(not(target_arch = "riscv64"))]
            let addressing = if conversion || !runtime_services_enabled {
                runtime::RuntimeAddressing::Virtual
            } else {
                return Err(Status::UNSUPPORTED);
            };
            #[cfg(target_arch = "loongarch64")]
            let mapped = crate::arch::efi::dmw_maps_range;
            #[cfg(not(target_arch = "loongarch64"))]
            let mapped =
                |va, physical, policy| plan.memory.mappings.maps_range(va, physical, policy);
            runtime::validate_runtime_memory(
                inventory,
                map.entries(),
                tables.retained_storage()?,
                addressing,
                mapped,
            )?;
            #[cfg(target_arch = "x86_64")]
            let transition =
                crate::arch::efi::Transition::plan(map, inventory, &plan.memory.mappings)?;
            // A stale key drops the entire candidate, including its scratch range.
            Ok(move |runtime| ExitedBootServices {
                runtime,
                plan,
                addressing,
                runtime_services_enabled,
                #[cfg(target_arch = "x86_64")]
                transition,
            })
        },
        || {
            #[cfg(target_arch = "riscv64")]
            crate::arch::take_over_traps();
        },
    )?;
    Ok(complete(runtime))
}

// Exercised by the AArch64 firmware-context lifetime contract.
#[cfg(all(
    target_arch = "aarch64",
    any(
        someboot_boot_context_contract = "valid",
        someboot_boot_context_contract = "invalid"
    )
))]
const _: () = {
    fn check(boot: FirmwareBootContext, handle: uefi::Handle) {
        let protocol = boot
            .open_protocol_exclusive::<uefi::proto::rng::Rng>(handle)
            .unwrap();
        #[cfg(someboot_boot_context_contract = "valid")]
        drop(protocol);
        let _ = exit_boot_services(boot);
        #[cfg(someboot_boot_context_contract = "invalid")]
        drop(protocol);
    }

    let _ = check;
};

pub(crate) fn exit_validated<T>(
    boot: FirmwareBootContext,
    mut validate: impl FnMut(
        &RawBootMemoryMap<'_>,
        FirmwareTables<'_>,
        &mut crate::mem::MemoryMap,
    ) -> core::result::Result<T, Status>,
    on_exit: impl FnOnce(),
) -> core::result::Result<(FirmwareRuntimeContext, T), (FirmwareBootContext, Status)> {
    retire_firmware_output();
    // SAFETY: only the boot CPU can own this borrow. Candidate validation
    // accesses the inventory through the callback and does not re-enter it.
    let inventory = unsafe { &mut *addr_of_mut!(EFI_CANDIDATE) };
    // SAFETY: the boot CPU owns the raw map buffer and has retired its
    // firmware protocol users. The callback only reads firmware data.
    let result = unsafe {
        boot.exit_validated(
            &mut *addr_of_mut!(EXIT_BOOT_MEMORY_MAP_BUFFER),
            |map, tables| {
                super::memmap::prepare_inventory(inventory, &tables, map)?;
                validate(map, tables, inventory)
            },
            on_exit,
        )
    };
    let (firmware, map, prepared) = match result {
        Ok(result) => {
            // SAFETY: the boot CPU is the first reader of the finalized map
            // and no other access exists during publication.
            unsafe {
                crate::mem::update_boot_memory_map(|published| {
                    core::mem::swap(published, inventory);
                });
            }
            inventory.clear();
            result
        }
        Err(ExitBootServicesError::BeforeExit { boot, status }) => {
            inventory.clear();
            return Err((boot, status));
        }
        Err(ExitBootServicesError::AfterExitAttempt { runtime, status }) => runtime.reset(status),
    };
    let memory_map = ExitBootMemoryMap {
        len: map.entries().len() * map.descriptor_size(),
        desc_size: map.descriptor_size(),
        desc_version: map.descriptor_version(),
    };
    Ok((
        FirmwareRuntimeContext {
            firmware,
            memory_map,
        },
        prepared,
    ))
}
