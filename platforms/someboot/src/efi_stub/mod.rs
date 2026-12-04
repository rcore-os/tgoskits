#[cfg(any(target_arch = "loongarch64", target_arch = "x86_64"))]
use core::arch::naked_asm;
use core::{
    ffi::c_void,
    fmt::Write,
    mem::{MaybeUninit, align_of, size_of},
    ptr::{addr_of_mut, null},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub use uefi::Status;
use uefi::{
    Guid, Result,
    boot::{self, AllocateType, MemoryAttribute, MemoryDescriptor, MemoryType},
    guid,
    prelude::*,
    proto::{
        device_path::build,
        loaded_image::LoadedImage,
        media::{
            file::{File, FileAttribute, FileInfo, FileMode, FileType, RegularFile},
            load_file::LoadFile2,
        },
        rng::Rng,
    },
    runtime,
    system::with_config_table,
    table::{self, cfg::ConfigTableEntry},
};

#[cfg(target_arch = "x86_64")]
use crate::arch::relocate::try_relocate as relocate;
#[cfg(target_arch = "loongarch64")]
use crate::arch::try_relocate as relocate;
#[cfg(not(target_arch = "riscv64"))]
use crate::{ArchTrait, arch::Arch};
use crate::{
    acpi::set_rsdp,
    efi_memory_map::{
        AlignedBytes, EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE, RawBootMemoryMap, read_exit_boot_memory_map,
    },
    mem::{__io, __va},
};

cfg_select! {
    target_arch = "loongarch64" => {
        pub(crate) mod loongarch64;
        use loongarch64 as platform;
        pub use loongarch64::{ResetType, reset};
    }
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    ) => {
        mod firmware;
        use firmware as platform;
    }
}

const EFI_IMAGE_HANDLE_UNSET: usize = usize::MAX;
const EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY: usize =
    EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE / size_of::<MemoryDescriptor>();
const EXIT_BOOT_MEMORY_MAP_RETRIES: usize = 3;
pub(crate) const FDT_TABLE_GUID: Guid = guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0");
const LINUX_EFI_INITRD_MEDIA_GUID: Guid = guid!("5568e427-68fc-4f3d-ac74-ca555231cc68");
const LINUX_INITRD_DEVICE_PATH_SIZE: usize = 24;
const MAX_UEFI_INITRAMFS_BYTES: usize = 1024 * 1024 * 1024;
use crate::handoff::{MAX_CMDLINE, cmdline::decode_efi_cmdline};

const _: () =
    assert!(size_of::<LoadFile2>() == size_of::<uefi_raw::protocol::media::LoadFile2Protocol>());
const _: () =
    assert!(align_of::<LoadFile2>() == align_of::<uefi_raw::protocol::media::LoadFile2Protocol>());

static mut EXIT_BOOT_MEMORY_MAP_BUFFER: AlignedBytes<EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE> =
    AlignedBytes([0; EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE]);
static mut EXIT_BOOT_MEMORY_MAP_DESCRIPTORS: [MaybeUninit<MemoryDescriptor>;
    EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY] =
    [const { MaybeUninit::uninit() }; EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY];
static EFI_IMAGE_HANDLE: AtomicUsize = AtomicUsize::new(EFI_IMAGE_HANDLE_UNSET);
#[cfg(target_arch = "loongarch64")]
unsafe extern "C" {
    fn __bss_start();
    fn __bss_stop();
}

pub(crate) fn setup_service(system_table: *const ::core::ffi::c_void) -> Result {
    let system_table = platform::normalize_system_table(system_table);
    unsafe { table::set_system_table(system_table.cast()) };
    let inherited_handoff = platform::prepare_service_context(system_table)?;
    if let Some(image_handle) = saved_image_handle() {
        unsafe { boot::set_image_handle(image_handle) };
    }
    if !inherited_handoff {
        setup_console();
        println!("UEFI console ok.");
    }
    find_fdt();
    find_acpi_rsdp();
    Ok(())
}

pub(crate) mod memmap;
pub mod pe;

/// Enters the System V kernel from x64 EFI, preserving the firmware return context.
///
/// # Safety
/// Firmware must supply its live image handle, system table and an EFI ABI stack.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text")]
pub unsafe extern "efiapi" fn __x86_64_efi_pe_entry(
    _image_handle: Handle,
    _system_table: *const c_void,
) -> Status {
    naked_asm!(
        include_str!("x86_64_entry.S"),
        relocate = sym relocate,
        load_error = const Status::LOAD_ERROR.0,
        entry = sym efi_pe_entry_main,
    )
}

#[cfg(not(target_arch = "riscv64"))]
unsafe extern "C" fn efi_pe_entry_main(
    image_handle: Handle,
    system_table: *const ::core::ffi::c_void,
) -> Status {
    unsafe {
        boot::set_image_handle(image_handle);
        table::set_system_table(system_table.cast());
        if let Err(error) = prepare_entry_payload(image_handle) {
            discard_staged_initramfs();
            return error.status();
        }
        // Safety: `system_table` comes from the EFI firmware entry path and
        // matches the contract documented on `ArchTrait::efi_enter_kernel`.
        if Arch::efi_enter_kernel(system_table) {
            Status::SUCCESS
        } else {
            unreachable!()
        }
    }
}

pub(crate) fn prepare_entry_payload(image_handle: Handle) -> Result {
    save_image_handle(image_handle);
    platform::prepare_entry_payload(image_handle)
}

fn discard_staged_initramfs() {
    if let Some((start, end)) = crate::boot_payload::take_staged_uefi() {
        let address = core::ptr::NonNull::new(start as *mut u8)
            .expect("staged initramfs has an EFI allocation");
        let pages = (end - start).div_ceil(crate::consts::PAGE_SIZE);
        // SAFETY: the staged allocation has not been published and still
        // owns precisely these firmware pages. Boot Services remain active.
        unsafe { boot::free_pages(address, pages) }.expect("failed to release rejected initramfs");
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn discard_entry_payload() {
    discard_staged_initramfs();
    #[cfg(feature = "boot-resources")]
    // SAFETY: the EFI entry is rejecting the handoff before publishing the
    // boot CPU record, starting other CPUs or taking over Boot Services.
    unsafe {
        crate::boot_resources::discard_static_plan();
    }
}

#[cfg(target_arch = "aarch64")]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text")]
pub unsafe extern "efiapi" fn efi_pe_entry(
    image_handle: Handle,
    system_table: *const ::core::ffi::c_void,
) -> Status {
    unsafe {
        if !crate::arch::relocate::try_apply() {
            return Status::LOAD_ERROR;
        }
        efi_pe_entry_main(image_handle, system_table)
    }
}

#[cfg(target_arch = "loongarch64")]
#[unsafe(naked)]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text")]
pub unsafe extern "efiapi" fn efi_pe_entry(
    _image_handle: Handle,
    _system_table: *const ::core::ffi::c_void,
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
        bnez        $a0, 3f
        li.d        $a0, {load_error}
        b           4f
    3:
        ld.d        $a0, $sp, 8
        ld.d        $a1, $sp, 16
        bl          {entry}

    4:
        ld.d        $t0, $sp, 24
        ld.d        $ra, $sp, 0
        move        $sp, $t0
        ret
        ",
        bss_start = sym __bss_start,
        bss_stop = sym __bss_stop,
        relocate = sym relocate,
        load_error = const Status::LOAD_ERROR.0,
        entry = sym efi_pe_entry_main,
    )
}

pub(crate) fn exit_boot_services() {
    if platform::inherited_handoff() {
        return;
    }
    println!("Exiting UEFI boot services...");
    // SAFETY: the boot CPU exclusively owns the memory-map buffers.
    let (mem_map, ()) = unsafe { exit_boot_services_no_alloc(|_| Ok(())) }
        .unwrap_or_else(|status| reset_on_exit_boot_services_failure(status));
    assert!(staged_initramfs_is_backed(mem_map.entries().copied()));
    // Inspect firmware configuration tables before SetVirtualAddressMap
    // rewrites their pointers to aliases installed by the kernel.
    memmap::setup_memory_map(mem_map.entries());
    finish_boot_services_exit(mem_map, RuntimeAddressing::Virtual);
    platform::reserve_boot_memory();
    for descriptor in boot_data_reservations() {
        crate::mem::add_memory_descriptor(descriptor).expect("failed to reserve EFI boot data");
    }
    crate::boot_payload::publish_staged_uefi();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeAddressing {
    #[cfg(any(test, target_arch = "riscv64"))]
    Physical,
    Virtual,
}

#[cfg(any(test, target_arch = "riscv64"))]
fn runtime_addressing(
    supports_conversion: bool,
    identity_available: bool,
) -> core::result::Result<RuntimeAddressing, Status> {
    if identity_available {
        Ok(RuntimeAddressing::Physical)
    } else if supports_conversion {
        Ok(RuntimeAddressing::Virtual)
    } else {
        Err(Status::UNSUPPORTED)
    }
}

#[cfg(any(test, target_arch = "riscv64"))]
#[repr(C)]
struct RuntimeProperties {
    version: u16,
    length: u16,
    supported: u32,
}

#[cfg(any(test, target_arch = "riscv64"))]
/// # Safety
/// Each matching EFI table must point to a readable header and the bytes
/// described by its length field for the duration of this call.
unsafe fn supports_virtual_address_map(
    tables: &[ConfigTableEntry],
) -> core::result::Result<bool, Status> {
    const RT_PROPERTIES_GUID: Guid = guid!("eb66918a-7eef-402a-842e-931d21c38ae9");
    const SET_VIRTUAL_ADDRESS_MAP: u32 = 0x0080;
    let Some(table) = tables.iter().find(|table| table.guid == RT_PROPERTIES_GUID) else {
        return Ok(true);
    };
    let ptr = table.address.cast::<RuntimeProperties>();
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(Status::COMPROMISED_DATA);
    }
    // SAFETY: the caller provides the header. Read the mask only after verifying its length.
    let (version, length) = unsafe { ((*ptr).version, (*ptr).length) };
    if version != 1 || usize::from(length) != size_of::<RuntimeProperties>() {
        return Err(Status::COMPROMISED_DATA);
    }
    Ok(unsafe { (*ptr).supported } & SET_VIRTUAL_ADDRESS_MAP != 0)
}

fn finish_boot_services_exit(mem_map: ExitBootMemoryMap, addressing: RuntimeAddressing) {
    if addressing == RuntimeAddressing::Virtual {
        set_virtual_address_map(mem_map);
    }
    #[cfg(target_arch = "riscv64")]
    platform::retire_boot_page_tables();
}

fn set_virtual_address_map(mem_map: ExitBootMemoryMap) {
    // The firmware map has already been copied to separate static storage.
    // Reuse the original buffer for an in-place compacted virtual map, retaining
    // the firmware's descriptor stride, version, and trailing descriptor bytes.
    let map_ptr = unsafe { addr_of_mut!(EXIT_BOOT_MEMORY_MAP_BUFFER.0) }.cast::<u8>();
    let virtual_map_size = unsafe {
        build_virtual_address_map(
            mem_map.entries,
            map_ptr.cast_const(),
            map_ptr,
            mem_map.desc_size,
        )
    };

    unsafe {
        if let Some(st) = uefi::table::system_table_raw() {
            let virtual_system_table = platform::runtime_system_table(st.as_ptr());
            let runtime_services =
                st.as_ref().runtime_services.as_ref().unwrap_or_else(|| {
                    reset_on_exit_boot_services_failure(Status::INVALID_PARAMETER)
                });
            let status = (runtime_services.set_virtual_address_map)(
                virtual_map_size,
                mem_map.desc_size,
                mem_map.desc_version,
                map_ptr.cast::<MemoryDescriptor>(),
            );
            if status != Status::SUCCESS {
                reset_on_exit_boot_services_failure(status);
            }
            table::set_system_table(virtual_system_table);
        }
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn exit_riscv_boot_services(
    fdt: &fdt_raw::Fdt<'_>,
    kernel: core::ops::Range<usize>,
    dtb_bytes: usize,
    hart_id: usize,
) -> core::result::Result<(crate::mem::PreparedBootMemory, &'static [MemoryDescriptor]), Status> {
    use core::alloc::Layout;

    let dtb_layout = Layout::from_size_align(dtb_bytes, 8).map_err(|_| Status::COMPROMISED_DATA)?;
    let cpu_layout =
        crate::smp::early_cpu_area_layout(hart_id).map_err(|_| Status::COMPROMISED_DATA)?;
    // SAFETY: the EFI configuration tables are live until Boot Services exit.
    let supports_conversion =
        with_config_table(|tables| unsafe { supports_virtual_address_map(tables) })?;
    let system_table = table::system_table_raw().ok_or(Status::INVALID_PARAMETER)?;
    let system_start = system_table.as_ptr() as usize;
    let system_end = system_start
        .checked_add(size_of::<uefi_raw::table::system::SystemTable>())
        .ok_or(Status::COMPROMISED_DATA)?;
    let mut map = crate::mem::MemoryMap::new();
    println!("Exiting UEFI boot services...");
    // SAFETY: the boot CPU owns the memory-map buffers. The callback only
    // reads firmware-owned data and prepares the kernel's private map.
    let (mem_map, (prepared, addressing)) = unsafe {
        exit_boot_services_no_alloc(|raw| {
            if !staged_initramfs_is_backed(raw.entries()) {
                return Err(Status::COMPROMISED_DATA);
            }
            let prepared = memmap::prepare_fdt_memory_map(
                &mut map,
                fdt,
                kernel.clone(),
                raw,
                dtb_layout,
                cpu_layout,
            )?;
            let identity_available = identity_covers_runtime(
                &map,
                &prepared.excluded,
                raw.entries(),
                system_start..system_end,
            )?;
            let addressing = runtime_addressing(
                supports_conversion,
                !cfg!(any(uspace, hv)) && identity_available,
            )?;
            Ok((prepared, addressing))
        })
    }?;
    let descriptors = mem_map.entries;
    finish_boot_services_exit(mem_map, addressing);
    crate::mem::replace_boot_map(map);
    if let Some(archive) = prepared.archive {
        crate::boot_payload::publish(archive.start, archive.end, archive.reclaimable);
    } else {
        crate::boot_payload::publish_staged_uefi();
    }
    Ok((prepared, descriptors))
}

/// Checks the backing of runtime RAM and device mappings before choosing their addresses.
#[cfg(any(all(efi, target_arch = "riscv64"), test))]
fn identity_covers_runtime(
    map: &[crate::mem::MemoryDescriptor],
    excluded: &crate::mem::NoMapRegions,
    entries: impl Iterator<Item = MemoryDescriptor>,
    system_table: core::ops::Range<usize>,
) -> core::result::Result<bool, Status> {
    use crate::mem::MemoryType as Kind;

    let covered = |range: core::ops::Range<usize>, device: bool| {
        excluded
            .ensure_mappable(range.clone())
            .map_err(|_| Status::COMPROMISED_DATA)?;
        // The preflight map is sorted. Follow contiguous descriptors of the
        // required kind; converting addresses cannot repair a gap in backing.
        let mut cursor = range.start;
        for region in map {
            if (region.memory_type == Kind::Mmio) == device && region.physical_start <= cursor {
                cursor = cursor.max(region.physical_start + region.size_in_bytes);
            }
            if cursor >= range.end {
                return Ok(range.end <= 1usize << 38);
            }
        }
        Err(Status::COMPROMISED_DATA)
    };
    let mut identity_available = covered(system_table, false)?;
    for entry in entries.filter(|entry| entry.att.contains(MemoryAttribute::RUNTIME)) {
        let end = entry
            .page_count
            .checked_mul(4096)
            .and_then(|size| entry.phys_start.checked_add(size))
            .ok_or(Status::COMPROMISED_DATA)?;
        identity_available &= covered(
            entry.phys_start as usize..end as usize,
            crate::efi_memory_map::is_device_descriptor(&entry),
        )?;
    }
    Ok(identity_available)
}

fn staged_initramfs_is_backed(mut entries: impl Iterator<Item = MemoryDescriptor>) -> bool {
    let Some((start, end)) = crate::boot_payload::staged_uefi() else {
        return true;
    };
    let Some(allocation_end) = end.checked_next_multiple_of(crate::consts::PAGE_SIZE) else {
        return false;
    };
    entries.any(|entry| {
        entry.ty == MemoryType::LOADER_DATA
            && !entry.att.contains(MemoryAttribute::RUNTIME)
            && entry.phys_start <= start as u64
            && entry
                .page_count
                .checked_mul(4096)
                .and_then(|size| entry.phys_start.checked_add(size))
                .is_some_and(|limit| allocation_end as u64 <= limit)
    })
}

fn boot_data_reservations() -> impl Iterator<Item = crate::mem::MemoryDescriptor> {
    use crate::mem::{MemoryDescriptor, MemoryType};

    #[cfg(feature = "boot-resources")]
    let resources = crate::boot_resources::snapshots()
        .into_iter()
        .filter(|resource| resource.id != 0)
        .map(|resource| {
            MemoryDescriptor::new_aligned(
                resource.range.start as usize,
                resource.range.len as usize,
                MemoryType::BootData,
                4096,
            )
        });
    #[cfg(not(feature = "boot-resources"))]
    let resources = core::iter::empty();

    resources.chain(crate::boot_payload::staged_uefi().map(|(start, end)| {
        assert!(end.checked_add(crate::consts::PAGE_SIZE - 1).is_some());
        MemoryDescriptor::new_aligned(
            start,
            end - start,
            MemoryType::BootData,
            crate::consts::PAGE_SIZE,
        )
    }))
}

fn load_firmware_entry_payload(image_handle: Handle) -> Result {
    setup_console();
    println!("UEFI application started.");
    load_efi_cmdline(image_handle)?;
    load_efi_payload()
}

pub(crate) fn init_boot_memory_map() {
    platform::init_boot_memory_map();
}

fn optional_esp_file<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.status() == Status::NOT_FOUND => Ok(None),
        Err(error) => Err(error),
    }
}

fn load_efi_payload() -> Result {
    let archive_staged = load_linux_initrd()?;
    if crate::cmdline::has_handoff_cmdline() && archive_staged {
        return Ok(());
    }

    let mut fs = match boot::get_image_file_system(boot::image_handle()) {
        Ok(fs) => fs,
        // Network-loaded images may lack a device or a filesystem protocol.
        Err(error) if matches!(error.status(), Status::UNSUPPORTED | Status::NOT_FOUND) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut volume = fs.open_volume()?;
    if !crate::cmdline::has_handoff_cmdline()
        && let Some(file) = optional_esp_file(volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\cmdline.txt"),
            FileMode::Read,
            FileAttribute::empty(),
        ))?
    {
        let mut file = regular_file(file)?;
        let size = file_size(&mut file)?;
        if size > MAX_CMDLINE {
            return Err(Status::BAD_BUFFER_SIZE.into());
        }
        let mut bytes = [0u8; MAX_CMDLINE];
        read_exact_file(&mut file, &mut bytes[..size])?;
        let command = core::str::from_utf8(&bytes[..size]).map_err(|_| Status::COMPROMISED_DATA)?;
        if command.contains('\0') {
            return Err(Status::COMPROMISED_DATA.into());
        }
        crate::cmdline::set_cmdline(command.trim_end_matches(['\r', '\n']));
    }
    if !archive_staged
        && let Some(file) = optional_esp_file(volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\initramfs.cpio"),
            FileMode::Read,
            FileAttribute::empty(),
        ))?
    {
        let mut file = regular_file(file)?;
        let size = file_size(&mut file)?;
        if size == 0 || size > MAX_UEFI_INITRAMFS_BYTES {
            return Err(Status::BAD_BUFFER_SIZE.into());
        }
        let pages = size.div_ceil(crate::consts::PAGE_SIZE);
        let image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle())?;
        let (image_base, _) = image.info();
        let max_address = (image_base as usize)
            .checked_sub(1)
            .ok_or(Status::OUT_OF_RESOURCES)?;
        let address = boot::allocate_pages(
            AllocateType::MaxAddress(max_address as _),
            MemoryType::LOADER_DATA,
            pages,
        )?;
        // SAFETY: allocate_pages returned at least `size` writable bytes.
        let bytes = unsafe { core::slice::from_raw_parts_mut(address.as_ptr(), size) };
        if let Err(error) = read_exact_file(&mut file, bytes) {
            // SAFETY: the unpublished allocation is still owned by this call.
            unsafe { boot::free_pages(address, pages) }?;
            return Err(error);
        }
        let start = address.as_ptr() as usize;
        crate::boot_payload::stage_uefi(
            start,
            start
                .checked_add(size)
                .expect("host archive range overflows"),
        );
        println!("UEFI host initramfs loaded: {size} bytes");
    }
    Ok(())
}

fn load_linux_initrd() -> Result<bool> {
    let mut storage = [MaybeUninit::uninit(); LINUX_INITRD_DEVICE_PATH_SIZE];
    let mut device_path = build::DevicePathBuilder::with_buf(&mut storage)
        .push(&build::media::Vendor {
            vendor_guid: LINUX_EFI_INITRD_MEDIA_GUID,
            vendor_defined_data: &[],
        })
        .expect("failed to build Linux initrd device path")
        .finalize()
        .expect("failed to finalize Linux initrd device path");
    let handle = match boot::locate_device_path::<LoadFile2>(&mut device_path) {
        Ok(handle) => handle,
        Err(error) if error.status() == Status::NOT_FOUND => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut provider = boot::open_protocol_exclusive::<LoadFile2>(handle)?;
    // SAFETY: `open_protocol_exclusive` keeps this firmware protocol instance
    // valid and uniquely borrowed for the lifetime of `provider`. `LoadFile2`
    // is a `#[repr(transparent)]` wrapper around the raw UEFI protocol, and
    // the size and alignment assertions above pin that representation at
    // compile time.
    let raw_provider = unsafe {
        &mut *((&mut *provider) as *mut LoadFile2
            as *mut uefi_raw::protocol::media::LoadFile2Protocol)
    };
    let mut size = 0usize;
    // SAFETY: the firmware-installed callback belongs to `raw_provider`; the
    // finalized device path and `size` pointer are valid for this call, and a
    // null buffer with `BootPolicy = FALSE` is the UEFI LoadFile2 size-query
    // contract. The firmware does not retain any of these pointers.
    let status = unsafe {
        (raw_provider.load_file)(
            raw_provider,
            device_path.as_ffi_ptr().cast(),
            uefi_raw::Boolean::FALSE,
            &mut size,
            core::ptr::null_mut(),
        )
    };
    if status != Status::BUFFER_TOO_SMALL {
        return Err(if status.is_error() {
            status
        } else {
            Status::COMPROMISED_DATA
        }
        .into());
    }
    if size == 0 || size > MAX_UEFI_INITRAMFS_BYTES {
        return Err(Status::BAD_BUFFER_SIZE.into());
    }
    let pages = size.div_ceil(crate::consts::PAGE_SIZE);
    let address = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)?;
    let mut loaded = size;
    // SAFETY: this is the same exclusively opened provider and finalized
    // device path as the size query. `address` owns `pages` writable
    // `LOADER_DATA` pages, and the exact size reported by the query is passed
    // as the buffer capacity, so the firmware callback may write only within
    // that allocation through `address` and `loaded`.
    let status = unsafe {
        (raw_provider.load_file)(
            raw_provider,
            device_path.as_ffi_ptr().cast(),
            uefi_raw::Boolean::FALSE,
            &mut loaded,
            address.as_ptr().cast(),
        )
    };
    if status != Status::SUCCESS || loaded != size {
        // SAFETY: the allocation has not been handed to the kernel.
        unsafe { boot::free_pages(address, pages) }?;
        return Err(if status.is_error() {
            status
        } else {
            Status::COMPROMISED_DATA
        }
        .into());
    }
    let start = address.as_ptr() as usize;
    let end = start
        .checked_add(size)
        .expect("Linux initrd range overflows");
    crate::boot_payload::stage_uefi(start, end);
    println!("Linux EFI initrd loaded: {size} bytes");
    Ok(true)
}

fn load_efi_cmdline(image_handle: Handle) -> Result {
    let image = boot::open_protocol_exclusive::<LoadedImage>(image_handle)?;
    let options = match image.load_options_as_cstr16() {
        Ok(options) => options,
        Err(uefi::proto::loaded_image::LoadOptionsError::NotSet) => return Ok(()),
        Err(_) => return Err(Status::COMPROMISED_DATA.into()),
    };
    let mut bytes = [0_u8; MAX_CMDLINE];
    match decode_efi_cmdline(options.to_u16_slice(), &mut bytes) {
        Ok("") => {}
        Ok(cmdline) => crate::cmdline::set_cmdline(cmdline),
        Err(_) => return Err(Status::COMPROMISED_DATA.into()),
    }
    Ok(())
}

fn regular_file(file: uefi::proto::media::file::FileHandle) -> Result<RegularFile> {
    match file.into_type()? {
        FileType::Regular(file) => Ok(file),
        FileType::Dir(_) => Err(Status::INVALID_PARAMETER.into()),
    }
}

fn file_size(file: &mut RegularFile) -> Result<usize> {
    #[repr(align(8))]
    struct InfoBuffer([u8; 512]);
    let mut buffer = InfoBuffer([0; 512]);
    let size = file
        .get_info::<FileInfo>(&mut buffer.0)
        .map_err(|e| e.to_err_without_payload())?
        .file_size();
    usize::try_from(size).map_err(|_| Status::BAD_BUFFER_SIZE.into())
}

fn read_exact_file(file: &mut RegularFile, bytes: &mut [u8]) -> Result {
    let mut done = 0;
    while done < bytes.len() {
        let read = file.read(&mut bytes[done..])?;
        if read == 0 {
            return Err(Status::END_OF_FILE.into());
        }
        done += read;
    }
    Ok(())
}

pub(crate) fn boot_entropy() -> Option<[u8; 32]> {
    // An inherited LoongArch target is entered after the first loader has
    // exited boot services. Firmware protocol calls (including RNG discovery)
    // are no longer valid on that path; the target may still use a trusted FDT
    // seed or explicitly report that no firmware entropy is available.
    if platform::inherited_handoff() || !is_uefi_available() {
        return None;
    }

    let handle = boot::get_handle_for_protocol::<Rng>().ok()?;
    let mut rng = boot::open_protocol_exclusive::<Rng>(handle).ok()?;
    let mut seed = [0; 32];
    rng.get_rng(None, &mut seed).ok()?;
    Some(seed)
}

struct ExitBootMemoryMap {
    entries: &'static [MemoryDescriptor],
    desc_size: usize,
    desc_version: u32,
}

impl ExitBootMemoryMap {
    fn entries(&self) -> core::slice::Iter<'static, MemoryDescriptor> {
        self.entries.iter()
    }
}

/// # Safety
/// The boot CPU exclusively owns the map buffers and may call GetMemoryMap and
/// ExitBootServices. The validator may read the candidate map, but may not
/// call firmware or otherwise invalidate the map key.
unsafe fn exit_boot_services_no_alloc<T>(
    mut validate: impl FnMut(&RawBootMemoryMap<'_>) -> core::result::Result<T, Status>,
) -> core::result::Result<(ExitBootMemoryMap, T), Status> {
    let system_table = uefi::table::system_table_raw().ok_or(Status::INVALID_PARAMETER)?;
    let boot_services = unsafe {
        system_table
            .as_ref()
            .boot_services
            .as_ref()
            .ok_or(Status::INVALID_PARAMETER)?
    };
    let image_handle = saved_image_handle().ok_or(Status::INVALID_PARAMETER)?;

    for attempt in 0..EXIT_BOOT_MEMORY_MAP_RETRIES {
        // SAFETY: the boot CPU is the sole writer and a previous attempt
        // cannot retain its borrow of this fixed buffer.
        let buffer = unsafe { &mut *addr_of_mut!(EXIT_BOOT_MEMORY_MAP_BUFFER) };
        // SAFETY: the live EFI table contains the GetMemoryMap service.
        let map = unsafe { read_exit_boot_memory_map(boot_services.get_memory_map, buffer) };
        let map = map.and_then(|map| validate(&map).map(|prepared| (map, prepared)));
        let (map, prepared) = match map {
            Ok(map) => map,
            Err(error) if attempt == 0 => return Err(error),
            // Firmware may have partially stopped services on the first call.
            // Do not return to the loader or try to free its boot payload.
            Err(error) => reset_on_exit_boot_services_failure(error),
        };

        let status = unsafe { (boot_services.exit_boot_services)(image_handle.as_ptr(), map.key) };
        if status == Status::SUCCESS {
            #[cfg(target_arch = "riscv64")]
            crate::arch::disable_local_irqs();
            UEFI_SERVICE_EXIT.store(true, core::sync::atomic::Ordering::Relaxed);
            let entries = unsafe { copy_exit_boot_memory_map(map.entries()) };
            return Ok((
                ExitBootMemoryMap {
                    entries,
                    desc_size: map.desc_size,
                    desc_version: map.desc_version,
                },
                prepared,
            ));
        }
        if status != Status::INVALID_PARAMETER {
            reset_on_exit_boot_services_failure(status);
        }
    }

    reset_on_exit_boot_services_failure(Status::INVALID_PARAMETER);
}

unsafe fn build_virtual_address_map(
    entries: &[MemoryDescriptor],
    source: *const u8,
    output: *mut u8,
    descriptor_size: usize,
) -> usize {
    assert!(
        descriptor_size >= size_of::<MemoryDescriptor>(),
        "UEFI memory descriptor size is too small"
    );
    assert!(
        entries
            .len()
            .checked_mul(descriptor_size)
            .is_some_and(|size| size <= EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE),
        "UEFI virtual address map exceeds the exit-map buffer"
    );
    let mut count = 0;
    for (index, entry) in entries.iter().enumerate() {
        if !entry.att.contains(MemoryAttribute::RUNTIME) {
            continue;
        }
        let virt_start = if crate::efi_memory_map::is_device_descriptor(entry) {
            __io(entry.phys_start as usize)
        } else {
            __va(entry.phys_start as usize)
        } as usize as u64;
        let source_entry = unsafe { source.add(index * descriptor_size) };
        let output_entry = unsafe { output.add(count * descriptor_size) };
        // SAFETY: `source_entry` covers one firmware descriptor and
        // `output_entry` stays within the same original map buffer. `copy`
        // permits the in-place, forward compaction used by the caller.
        unsafe { core::ptr::copy(source_entry, output_entry, descriptor_size) };
        unsafe {
            addr_of_mut!((*output_entry.cast::<MemoryDescriptor>()).virt_start)
                .write_unaligned(virt_start as _);
        }
        count += 1;
    }

    count * descriptor_size
}

unsafe fn copy_exit_boot_memory_map(
    entries: impl ExactSizeIterator<Item = MemoryDescriptor>,
) -> &'static [MemoryDescriptor] {
    let entry_count = entries.len();
    assert!(entry_count <= EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY);
    let dst =
        addr_of_mut!(EXIT_BOOT_MEMORY_MAP_DESCRIPTORS).cast::<MaybeUninit<MemoryDescriptor>>();
    for (index, entry) in entries.enumerate() {
        // SAFETY: entry_count fits the destination, which this call exclusively
        // initializes after ExitBootServices succeeds.
        unsafe { dst.add(index).write(MaybeUninit::new(entry)) };
    }

    // SAFETY: the initialized copy is retained for the lifetime of the boot.
    unsafe { core::slice::from_raw_parts(dst.cast::<MemoryDescriptor>(), entry_count) }
}

fn save_image_handle(image_handle: Handle) {
    EFI_IMAGE_HANDLE.store(image_handle.as_ptr() as usize, Ordering::Relaxed);
}

fn saved_image_handle() -> Option<Handle> {
    let raw = EFI_IMAGE_HANDLE.load(Ordering::Relaxed);
    if raw == EFI_IMAGE_HANDLE_UNSET {
        return None;
    }

    unsafe { Handle::from_ptr(raw as *mut c_void) }
}

fn reset_on_exit_boot_services_failure(status: Status) -> ! {
    unsafe {
        if let Some(system_table) = uefi::table::system_table_raw()
            && let Some(runtime_services) = system_table.as_ref().runtime_services.as_ref()
        {
            (runtime_services.reset_system)(runtime::ResetType::COLD, status, 0, null());
        }
    }

    loop {
        core::hint::spin_loop();
    }
}

pub(crate) fn setup_console() {
    unsafe { crate::console::set_out(&UefiPrinter) };
}

#[allow(dead_code)]
fn efi_main() -> Result {
    find_fdt();
    find_acpi_rsdp();

    println!("Page size: {:#x} bytes", crate::mem::page_size());

    let h = boot::get_handle_for_protocol::<LoadedImage>()?;

    let img = boot::open_protocol_exclusive::<LoadedImage>(h)?;

    match img.load_options_as_cstr16() {
        Ok(cmdline) => {
            println!("Kernel command line: {}", cmdline);
        }
        Err(e) => {
            println!("Failed to get load options as CStr16: {:?}", e);
        }
    }

    Ok(())
}

static UEFI_SERVICE_EXIT: AtomicBool = AtomicBool::new(false);

struct UefiPrinter;
impl crate::console::Con for UefiPrinter {
    fn write_str(&self, s: &str) {
        if UEFI_SERVICE_EXIT.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
        uefi::system::with_stdout(|stdout| {
            let _ = stdout.write_str(s);
        });
    }
}

fn find_fdt() {
    with_config_table(|config_table| {
        if let Some(addr) = find_fdt_address(config_table) {
            let fdt_addr =
                <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(addr as usize);
            if crate::fdt::set_fdt_addr_phys_if_valid(fdt_addr) {
                println!("Found FDT at address: {:p}", addr);
            } else {
                println!("Ignoring invalid FDT at address: {:p}", addr);
            }
        } else {
            println!("No FDT found in UEFI config tables.");
        }
    })
}

fn find_fdt_address(config_table: &[ConfigTableEntry]) -> Option<*const c_void> {
    config_table
        .iter()
        .find(|entry| entry.guid == FDT_TABLE_GUID)
        .map(|entry| entry.address)
}

fn find_acpi_rsdp() {
    with_config_table(|config_table| {
        let mut version = 0;
        let mut addr = null();

        for entry in config_table {
            if entry.guid == ConfigTableEntry::ACPI2_GUID {
                // ACPI 2.0 RSDP (推荐)
                println!("Found ACPI 2.0 RSDP at address: {:p}", entry.address);
                version = 2;
                addr = entry.address;
                break;
            }

            if entry.guid == ConfigTableEntry::ACPI_GUID {
                // ACPI 1.0 RSDP (备选)
                println!("Found ACPI 1.0 RSDP at address: {:p}", entry.address);
                if version == 0 {
                    version = 1;
                    addr = entry.address;
                }
            }
        }

        if !addr.is_null() {
            println!("Using ACPI {} RSDP at address: {:p}", version, addr);
            let rsdp = <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(addr as usize)
                as *const c_void;
            set_rsdp(rsdp);
        } else {
            println!("No ACPI RSDP found in UEFI config tables.");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_fdt_table_address_by_uefi_guid() {
        let fdt_addr = 0x1234_0000usize as *const c_void;
        let acpi_addr = 0x5678_0000usize as *const c_void;
        let tables = [
            ConfigTableEntry {
                guid: ConfigTableEntry::ACPI2_GUID,
                address: acpi_addr,
            },
            ConfigTableEntry {
                guid: FDT_TABLE_GUID,
                address: fdt_addr,
            },
        ];

        assert_eq!(find_fdt_address(&tables), Some(fdt_addr));
    }

    #[test]
    fn boot_entropy_is_unavailable_without_uefi_system_table() {
        assert_eq!(boot_entropy(), None);
    }

    #[test]
    fn optional_esp_file_propagates_media_errors() {
        assert_eq!(optional_esp_file(Ok(42)).unwrap(), Some(42));
        assert_eq!(
            optional_esp_file::<()>(Err(Status::NOT_FOUND.into())).unwrap(),
            None
        );
        for status in [Status::DEVICE_ERROR, Status::VOLUME_CORRUPTED] {
            assert_eq!(
                optional_esp_file::<()>(Err(status.into()))
                    .unwrap_err()
                    .status(),
                status
            );
        }
    }

    #[test]
    fn runtime_addressing_preserves_identity_or_rejects_missing_conversion() {
        let mut properties = RuntimeProperties {
            version: 1,
            length: 8,
            supported: 0,
        };
        let table = ConfigTableEntry {
            guid: guid!("eb66918a-7eef-402a-842e-931d21c38ae9"),
            address: (&raw mut properties).cast(),
        };
        // SAFETY: the configuration table points into the live test fixture.
        let supported = || unsafe { supports_virtual_address_map(core::slice::from_ref(&table)) };
        assert_eq!(supported(), Ok(false));
        let map = [crate::mem::MemoryDescriptor::new_with_range(
            0x1000..0x4000,
            crate::mem::MemoryType::Reserved,
        )];
        let entry = MemoryDescriptor {
            phys_start: 0x2000,
            page_count: 1,
            att: MemoryAttribute::RUNTIME,
            ..Default::default()
        };
        let covers = |excluded: &crate::mem::NoMapRegions| {
            identity_covers_runtime(&map, excluded, core::iter::once(entry), 0x1000..0x1080)
        };
        let mut excluded = crate::mem::NoMapRegions::default();
        assert_eq!(covers(&excluded), Ok(true));
        let device = MemoryDescriptor {
            ty: MemoryType::MMIO,
            phys_start: 0x8000,
            ..entry
        };
        let device_map = [
            map[0].clone(),
            crate::mem::MemoryDescriptor::new_with_range(
                0x8000..0x9000,
                crate::mem::MemoryType::Mmio,
            ),
        ];
        assert_eq!(
            identity_covers_runtime(
                &device_map,
                &excluded,
                core::iter::once(device),
                0x1000..0x1080
            ),
            Ok(true)
        );
        assert_eq!(
            identity_covers_runtime(&map, &excluded, core::iter::once(device), 0x1000..0x1080),
            Err(Status::COMPROMISED_DATA)
        );
        excluded.insert(0x8000..0x9000).unwrap();
        assert_eq!(
            identity_covers_runtime(
                &device_map,
                &excluded,
                core::iter::once(device),
                0x1000..0x1080
            ),
            Err(Status::COMPROMISED_DATA)
        );
        excluded.insert(0x2000..0x3000).unwrap();
        assert_eq!(covers(&excluded), Err(Status::COMPROMISED_DATA));
        assert_eq!(
            runtime_addressing(false, true),
            Ok(RuntimeAddressing::Physical)
        );
        assert_eq!(runtime_addressing(false, false), Err(Status::UNSUPPORTED));
        assert_eq!(
            runtime_addressing(true, false),
            Ok(RuntimeAddressing::Virtual)
        );
    }

    #[test]
    fn virtual_address_map_accepts_more_than_32_filtered_descriptors() {
        const DESCRIPTOR_SIZE: usize = size_of::<MemoryDescriptor>() + 8;
        let mut entries = [MemoryDescriptor::default(); 45];
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.phys_start = 0x40000 * (index as u64 + 1);
            entry.page_count = index as u64 + 1;
            if !matches!(index, 11 | 31..=34) {
                entry.att |= MemoryAttribute::RUNTIME;
            }
            entry.ty = match index {
                3 => MemoryType::LOADER_DATA,
                11 => MemoryType::CONVENTIONAL,
                23 => MemoryType::MMIO_PORT_SPACE,
                31 => MemoryType::ACPI_RECLAIM,
                39 => MemoryType::RESERVED,
                0..=15 => MemoryType::RUNTIME_SERVICES_CODE,
                16..=31 => MemoryType::RUNTIME_SERVICES_DATA,
                32..=38 => MemoryType::MMIO,
                40..=42 => MemoryType::RUNTIME_SERVICES_CODE,
                43..=44 => MemoryType::RUNTIME_SERVICES_DATA,
                _ => unreachable!(),
            };
        }
        let mut raw_map = [0u8; 45 * DESCRIPTOR_SIZE];
        let mut selected_indices = [0usize; 40];
        let mut selected_count = 0;
        let mut source_markers = [0u8; 45];
        for (index, entry) in entries.iter().enumerate() {
            let offset = index * DESCRIPTOR_SIZE;
            let destination =
                unsafe { raw_map.as_mut_ptr().add(offset).cast::<MemoryDescriptor>() };
            unsafe { destination.write_unaligned(*entry) };
            let marker = 0x40u8.wrapping_add(index as u8);
            raw_map[offset + DESCRIPTOR_SIZE - 1] = marker;
            source_markers[index] = marker;
            if entry.att.contains(MemoryAttribute::RUNTIME) {
                selected_indices[selected_count] = index;
                selected_count += 1;
            }
        }
        assert_eq!(selected_count, 40);
        let runtime_devices = crate::efi_memory_map::runtime_mmio_ranges(entries.iter().copied())
            .collect::<alloc::vec::Vec<_>>();
        let expected = [23, 35, 36, 37, 38].map(|index| {
            let entry: MemoryDescriptor = entries[index];
            entry.phys_start as usize..(entry.phys_start + entry.page_count * 4096) as usize
        });
        assert_eq!(runtime_devices, expected);

        let mapped_size = unsafe {
            let map = raw_map.as_mut_ptr();
            build_virtual_address_map(&entries, map, map, DESCRIPTOR_SIZE)
        };

        assert_eq!(mapped_size, 40 * DESCRIPTOR_SIZE);
        for (output_index, source_index) in selected_indices.into_iter().enumerate() {
            let source = &entries[source_index];
            let offset = output_index * DESCRIPTOR_SIZE;
            let mapped = unsafe {
                raw_map
                    .as_ptr()
                    .add(offset)
                    .cast::<MemoryDescriptor>()
                    .read_unaligned()
            };
            assert_eq!(mapped.ty, source.ty);
            assert_eq!(mapped.att, source.att);
            assert_eq!(mapped.phys_start, source.phys_start);
            assert_eq!(mapped.page_count, source.page_count);
            let expected: u64 = match source.ty {
                MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => {
                    __io(source.phys_start as _) as usize as u64
                }
                _ => __va(source.phys_start as _) as usize as u64,
            };
            assert_eq!(mapped.virt_start, expected);
            assert_eq!(
                raw_map[offset + DESCRIPTOR_SIZE - 1],
                source_markers[source_index]
            );
        }
    }
}

pub fn is_uefi_available() -> bool {
    uefi::table::system_table_raw().is_some()
}

#[cfg(all(test, target_arch = "x86_64"))]
mod x86_entry_tests {
    use core::arch::{asm, naked_asm};

    #[unsafe(naked)]
    unsafe extern "sysv64" fn relocate<const OK: bool>() -> bool {
        naked_asm!("xor edi, edi", "xor esi, esi", "pxor xmm6, xmm6", "mov eax, {ok}", "ret", ok = const OK as u32);
    }

    #[unsafe(naked)]
    unsafe extern "sysv64" fn reject(_handle: usize, _table: usize) -> usize {
        // Both callbacks may use registers volatile under System V.
        naked_asm!(
            "pxor xmm15, xmm15",
            "lea rax, [rdi + 2 * rsi]",
            "bts rax, 63",
            "ret"
        );
    }

    #[unsafe(naked)]
    unsafe extern "efiapi" fn fixture<const OK: bool>(_handle: usize, _table: usize) -> usize {
        naked_asm!(include_str!("x86_64_entry.S"), relocate = sym relocate::<OK>, entry = sym reject, load_error = const super::Status::LOAD_ERROR.0);
    }

    fn check_error_return<const RELOCATED: bool>(expected: usize) {
        let (status, di, si, r12, r13, xmm6, xmm15): (usize, usize, usize, usize, usize, u64, u64);
        // SAFETY: call the real entry instructions with test callbacks, providing
        // EFI home space and explicitly tracking the registers under test.
        unsafe {
            asm!(
                "sub rsp, 32", "call {fixture}", "add rsp, 32",
                fixture = sym fixture::<RELOCATED>, in("rcx") 11usize, in("rdx") 17usize,
                inlateout("rdi") 1usize => di, inlateout("rsi") 2usize => si,
                inlateout("r12") 3usize => r12, inlateout("r13") 4usize => r13,
                inlateout("xmm6") 5u64 => xmm6, inlateout("xmm15") 6u64 => xmm15,
                lateout("rax") status, clobber_abi("win64"),
            );
        }
        assert_eq!(status, expected);
        assert_eq!((di, si, r12, r13, xmm6, xmm15), (1, 2, 3, 4, 5, 6));
    }

    #[test]
    fn efi_error_return_preserves_firmware_registers() {
        check_error_return::<true>((1usize << 63) | 45);
        check_error_return::<false>(super::Status::LOAD_ERROR.0);
    }
}
