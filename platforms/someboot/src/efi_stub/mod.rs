use core::{
    arch::naked_asm,
    ffi::c_void,
    fmt::Write,
    mem::{MaybeUninit, align_of, size_of},
    ptr::{NonNull, addr_of_mut, null},
};

pub use uefi::Status;
use uefi::{
    Guid,
    boot::{AllocateType, MemoryDescriptor, MemoryType},
    guid,
    prelude::*,
    proto::{
        console::text::Output,
        device_path::build,
        loaded_image::LoadedImage,
        media::{
            file::{File, FileAttribute, FileInfo, FileMode, FileType, RegularFile},
            load_file::LoadFile2,
        },
        rng::Rng,
    },
    runtime,
    table::cfg::ConfigTableEntry,
};
use uefi_raw::table::{boot::BootServices, system::SystemTable};

use crate::{
    ArchTrait,
    acpi::set_rsdp,
    arch::{Arch, relocate},
    boot_cell::BootCell,
    entry::PrimaryCpuInitInfo,
    handoff::{received, source},
    mem::{__io, __va},
};
pub(crate) mod boot_services;
use boot_services::{FirmwareBootContext, FirmwareRuntimeContext};

cfg_select! {
    target_arch = "loongarch64" => {
        pub(crate) mod loongarch64;
        use loongarch64 as platform;
        pub use loongarch64::{ResetType, reset};
    }
    any(target_arch = "x86_64", target_arch = "aarch64") => {
        mod firmware;
        use firmware as platform;
    }
}

const EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE: usize = 128 * 1024;
const EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY: usize =
    EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE / size_of::<MemoryDescriptor>();
const EXIT_BOOT_MEMORY_MAP_RETRIES: usize = 3;
const FDT_TABLE_GUID: Guid = guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0");
const LINUX_EFI_INITRD_MEDIA_GUID: Guid = guid!("5568e427-68fc-4f3d-ac74-ca555231cc68");
const LINUX_INITRD_DEVICE_PATH_SIZE: usize = 24;
const MAX_UEFI_INITRAMFS_BYTES: usize = 1024 * 1024 * 1024;
use crate::handoff::{MAX_CMDLINE, cmdline::decode_efi_cmdline};

const _: () =
    assert!(size_of::<LoadFile2>() == size_of::<uefi_raw::protocol::media::LoadFile2Protocol>());
const _: () =
    assert!(align_of::<LoadFile2>() == align_of::<uefi_raw::protocol::media::LoadFile2Protocol>());

#[repr(align(8))]
struct AlignedBytes<const N: usize>([u8; N]);

static mut EXIT_BOOT_MEMORY_MAP_BUFFER: AlignedBytes<EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE> =
    AlignedBytes([0; EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE]);
static mut EXIT_BOOT_MEMORY_MAP_DESCRIPTORS: [MaybeUninit<MemoryDescriptor>;
    EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY] =
    [const { MaybeUninit::uninit() }; EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY];
static EFI_RUNTIME_TABLE: BootCell<usize> = BootCell::new(0);
#[cfg(target_arch = "aarch64")]
static COMPLETED_FIRMWARE_EL: BootCell<Option<u8>> = BootCell::new(None);

#[cfg(not(target_arch = "aarch64"))]
static EFI_ENTRY: BootCell<Option<(usize, usize)>> = BootCell::new(None);

#[cfg(target_arch = "loongarch64")]
unsafe extern "C" {
    fn __bss_start();
    fn __bss_stop();
}

pub(crate) fn system_table() -> Option<NonNull<SystemTable>> {
    NonNull::new(*EFI_RUNTIME_TABLE as *mut SystemTable)
}

#[cfg(all(efi, target_arch = "aarch64"))]
pub(crate) fn completed_firmware_el() -> Option<u8> {
    *COMPLETED_FIRMWARE_EL
}

#[cfg(not(target_arch = "aarch64"))]
pub(crate) fn prepare_efi_primary(info: PrimaryCpuInitInfo) {
    // SAFETY: the EFI entry handed these raw ABI values to this boot CPU.
    let (system, image) =
        unsafe { EFI_ENTRY.update(Option::take) }.expect("missing EFI entry parameters");
    let system = platform::normalize_system_table(system as *const c_void);
    let system = NonNull::new(system.cast_mut().cast()).expect("missing EFI system table");
    // SAFETY: the one-time EFI entry handle was received from firmware or
    // from the caller of the validated inherited EFI handoff.
    let image =
        unsafe { Handle::from_ptr(image as *mut c_void) }.expect("missing EFI image handle");
    #[cfg(target_arch = "loongarch64")]
    if platform::inherited_handoff() {
        platform::prepare_inherited(system, image);
        find_fdt(system);
        find_acpi_rsdp(system);
        crate::entry::prepare_primary(info, None);
        publish_runtime_table(system);
        return;
    }
    // SAFETY: the native entry supplies a live firmware table and image;
    // this boot CPU alone owns the firmware preparation scope.
    unsafe { prepare_firmware_primary(system, image, info) };
}

fn publish_runtime_table(system: NonNull<SystemTable>) {
    // SAFETY: the boot CPU publishes the retained mapping once, before SMP.
    unsafe { EFI_RUNTIME_TABLE.update(|slot| *slot = system.as_ptr() as usize) };
}

fn with_config_table<R>(
    table: NonNull<SystemTable>,
    read: impl FnOnce(&[ConfigTableEntry]) -> R,
) -> R {
    // SAFETY: the boot CPU owns the current firmware mapping. The raw entries
    // and ConfigTableEntry both have the UEFI GUID-plus-pointer layout.
    let (count, entries) = unsafe {
        let table = table.as_ref();
        (
            table.number_of_configuration_table_entries,
            table.configuration_table,
        )
    };
    if count == 0 {
        return read(&[]);
    }
    assert!(!entries.is_null(), "missing EFI configuration entries");
    // SAFETY: firmware supplied count live entries. The callback only reads
    // them and cannot retain a borrow or change the table through this slice.
    read(unsafe { core::slice::from_raw_parts(entries.cast(), count) })
}

pub(crate) mod memmap;
pub mod pe;

/// EFI PE 入口点 - 符合 EFI ABI 的汇编包装
/// 参数: a0 = image_handle, a1 = system_table
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".text")]
pub unsafe extern "C" fn __x86_64_efi_pe_entry() -> Status {
    naked_asm!(
        "sub rsp, 8",
        "mov r12, rcx",
        "mov r13, rdx",
        "call {relocate}",
        "mov rdi, r12",
        "mov rsi, r13",
        "add rsp, 8",
        "jmp {entry}",
        relocate = sym relocate,
        entry = sym efi_pe_entry_main,
    )
}

unsafe extern "C" fn efi_pe_entry_main(
    image_handle: Handle,
    system_table: *const ::core::ffi::c_void,
) -> Status {
    unsafe {
        let system = NonNull::new(system_table.cast_mut().cast::<SystemTable>())
            .expect("missing EFI system table");
        let services_present = !system.as_ref().boot_services.is_null();
        let inherited_entry =
            platform::inherited_entry_paddr(system_table, efi_pe_entry_main as *const () as usize);
        with_config_table(system, |tables| {
            // SAFETY: the firmware configuration table and handoff records
            // are live during this synchronous source classification.
            match source::read(tables, services_present, inherited_entry, |pointer| {
                platform::handoff_address(pointer, inherited_entry.is_some())
            })
            .expect("invalid EFI boot source")
            {
                source::BootSource::Firmware(record) => {
                    received::remember(record.and_then(|record| record.metadata()));
                }
                source::BootSource::Inherited(record) => {
                    #[cfg(target_arch = "loongarch64")]
                    platform::load_inherited_payload(record);
                    #[cfg(not(target_arch = "loongarch64"))]
                    {
                        let _ = record;
                        unreachable!("post-EBS handoff is unsupported on this architecture");
                    }
                }
            }
        });
        #[cfg(target_arch = "aarch64")]
        prepare_firmware_primary(system, image_handle, crate::arch::primary_info());
        #[cfg(not(target_arch = "aarch64"))]
        EFI_ENTRY
            .update(|slot| *slot = Some((system_table as usize, image_handle.as_ptr() as usize)));
        // Safety: `system_table` comes from the EFI firmware entry path and
        // matches the contract documented on `ArchTrait::efi_enter_kernel`.
        if Arch::efi_enter_kernel(system_table) {
            Status::SUCCESS
        } else {
            unreachable!()
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
#[unsafe(export_name = "efi_pe_entry")]
#[unsafe(link_section = ".text")]
/// # Safety
/// Firmware must provide the EFI arguments and a live, aligned EFI stack.
pub unsafe extern "efiapi" fn efi_pe_entry(
    _image_handle: Handle,
    _system_table: *const ::core::ffi::c_void,
) -> Status {
    // The Rust entry may read its stack guard through the GOT in its prologue.
    // Relocate before that prologue, while keeping the firmware stack and ABI.
    naked_asm!(
        "stp x0, x1, [sp, #-32]!",
        "str x30, [sp, #16]",
        "bl {relocate}",
        "ldr x30, [sp, #16]",
        "ldp x0, x1, [sp], #32",
        "b {entry}",
        relocate = sym relocate,
        entry = sym efi_pe_entry_main,
    );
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
        ld.d        $a0, $sp, 8
        ld.d        $a1, $sp, 16
        bl          {entry}

        ld.d        $t0, $sp, 24
        ld.d        $ra, $sp, 0
        move        $sp, $t0
        ret
        ",
        bss_start = sym __bss_start,
        bss_stop = sym __bss_stop,
        relocate = sym relocate,
        entry = sym efi_pe_entry_main,
    )
}

/// # Safety
/// The EFI entry must retain the live firmware stack, execution context and
/// mappings. Only the boot CPU owns the table and can exit services.
unsafe fn prepare_firmware_primary(
    system: NonNull<SystemTable>,
    image: Handle,
    info: PrimaryCpuInitInfo,
) {
    // SAFETY: the entry owns the only active EFI context on this boot CPU.
    let boot = unsafe { FirmwareBootContext::new(system, image) };
    // SAFETY: the firmware table's output protocol remains live until EBS.
    unsafe { setup_console(system) };
    #[cfg(target_arch = "aarch64")]
    let firmware_el = {
        let level = ax_cpu::registers::current_exception_level();
        println!("UEFI firmware entry at EL{level}");
        level
    };
    println!("UEFI application started.");
    load_firmware_entry_payload(&boot);
    find_fdt(system);
    find_acpi_rsdp(system);
    #[cfg(feature = "boot-resources")]
    crate::boot_resources::prepare_static_plan(&boot).expect("invalid EFI boot resource plan");
    #[cfg(all(target_arch = "loongarch64", feature = "efi-handoff"))]
    platform::handoff::prepare_firmware(system, &boot);
    crate::entry::prepare_primary(info, boot_entropy(&boot));

    #[cfg(target_arch = "aarch64")]
    {
        let level = ax_cpu::registers::current_exception_level();
        assert_eq!(
            level, firmware_el,
            "firmware exception level changed before EBS"
        );
        println!("UEFI ExitBootServices at EL{level}");
    }
    println!("Exiting UEFI boot services...");
    let runtime = boot.exit_boot_services();
    #[cfg(target_arch = "aarch64")]
    {
        let level = ax_cpu::registers::current_exception_level();
        assert_eq!(
            level, firmware_el,
            "firmware exception level changed during EBS"
        );
        // SAFETY: only the boot CPU records completion before its EL transition.
        unsafe { COMPLETED_FIRMWARE_EL.update(|saved| *saved = Some(level as u8)) };
    }
    finish_firmware_handoff(runtime);
}

fn finish_firmware_handoff(runtime: FirmwareRuntimeContext) {
    let FirmwareRuntimeContext {
        system: table,
        memory_map: mem_map,
    } = runtime;
    if let Some((start, end)) = crate::boot_payload::staged_uefi() {
        let allocation_end = end
            .checked_next_multiple_of(crate::consts::PAGE_SIZE)
            .expect("host archive page range overflows");
        assert!(
            mem_map.entries().any(|entry| {
                entry.ty == MemoryType::LOADER_DATA
                    && entry.phys_start <= start as u64
                    && entry
                        .page_count
                        .checked_mul(4096)
                        .and_then(|size| entry.phys_start.checked_add(size))
                        .is_some_and(|limit| allocation_end as u64 <= limit)
            }),
            "host initramfs is not backed by UEFI loader pages"
        );
    }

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

    // Reserve the firmware table storage while its pointers are still in
    // the firmware mapping, before installing the kernel's runtime aliases.
    memmap::setup_memory_map(table, mem_map.entries);
    // SAFETY: the firmware table is still mapped for this transition, and the
    // compacted map describes its retained Runtime Services ranges.
    unsafe {
        let virtual_system_table = platform::runtime_system_table(table.as_ptr());
        let runtime_services = table.as_ref().runtime_services.as_ref().unwrap_or_else(|| {
            reset_on_exit_boot_services_failure(table, Status::INVALID_PARAMETER)
        });
        let status = (runtime_services.set_virtual_address_map)(
            virtual_map_size,
            mem_map.desc_size,
            mem_map.desc_version,
            map_ptr.cast::<MemoryDescriptor>(),
        );
        if status != Status::SUCCESS {
            reset_on_exit_boot_services_failure(table, status);
        }
        publish_runtime_table(
            NonNull::new(virtual_system_table).expect("missing EFI runtime table"),
        );
    }
    platform::reserve_boot_memory();
    #[cfg(feature = "boot-resources")]
    for resource in unsafe { crate::boot_resources::boot_snapshots() }
        .iter()
        .filter(|r| r.id != 0)
    {
        crate::mem::add_memory_descriptor(crate::mem::MemoryDescriptor::new_aligned(
            resource.range.start as usize,
            resource.range.len as usize,
            crate::mem::MemoryType::BootData,
            4096,
        ))
        .expect("failed to reserve boot resource");
    }
    crate::boot_payload::reserve_staged_uefi().expect("failed to reserve host archive");
}

fn load_firmware_entry_payload(boot: &FirmwareBootContext) {
    load_efi_cmdline(boot);
    load_efi_payload(boot);
}

pub(crate) fn init_boot_memory_map() {
    platform::init_boot_memory_map();
}

fn load_efi_payload(boot: &FirmwareBootContext) {
    let archive_staged = load_linux_initrd(boot);
    if crate::cmdline::has_handoff_cmdline() && archive_staged {
        return;
    }

    let Ok(mut fs) = boot.get_image_file_system(boot.image_handle()) else {
        return;
    };
    let mut volume = fs.open_volume().expect("failed to open UEFI boot volume");
    if !crate::cmdline::has_handoff_cmdline()
        && let Ok(file) = volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\cmdline.txt"),
            FileMode::Read,
            FileAttribute::empty(),
        )
    {
        let mut file = regular_file(file);
        let size = file_size(&mut file);
        assert!(size <= MAX_CMDLINE, "host command line is too long");
        let mut bytes = [0u8; MAX_CMDLINE];
        read_exact_file(&mut file, &mut bytes[..size]);
        let command = core::str::from_utf8(&bytes[..size]).expect("invalid host command line");
        assert!(!command.contains('\0'), "host command line contains NUL");
        crate::cmdline::set_cmdline(command.trim_end_matches(['\r', '\n']));
    }
    if !archive_staged
        && let Ok(file) = volume.open(
            uefi::cstr16!("\\EFI\\BOOT\\initramfs.cpio"),
            FileMode::Read,
            FileAttribute::empty(),
        )
    {
        let mut file = regular_file(file);
        let size = file_size(&mut file);
        assert!(
            size > 0 && size <= MAX_UEFI_INITRAMFS_BYTES,
            "invalid UEFI host archive size"
        );
        let pages = size.div_ceil(crate::consts::PAGE_SIZE);
        let image = boot
            .open_protocol_exclusive::<LoadedImage>(boot.image_handle())
            .expect("failed to inspect the loaded UEFI image");
        let (image_base, _) = image.info();
        let max_address = (image_base as usize)
            .checked_sub(1)
            .expect("loaded UEFI image has no lower address for host archive");
        let address = boot
            .allocate_pages(
                AllocateType::MaxAddress(max_address as _),
                MemoryType::LOADER_DATA,
                pages,
            )
            .expect("failed to allocate UEFI host archive below the loaded image");
        // SAFETY: allocate_pages returned at least `size` writable bytes.
        let bytes = unsafe { core::slice::from_raw_parts_mut(address.as_ptr(), size) };
        read_exact_file(&mut file, bytes);
        let start = address.as_ptr() as usize;
        crate::boot_payload::stage_uefi(
            start,
            start
                .checked_add(size)
                .expect("host archive range overflows"),
        );
        println!("UEFI host initramfs loaded: {size} bytes");
    }
}

fn load_linux_initrd(boot: &FirmwareBootContext) -> bool {
    let mut storage = [MaybeUninit::uninit(); LINUX_INITRD_DEVICE_PATH_SIZE];
    let mut device_path = build::DevicePathBuilder::with_buf(&mut storage)
        .push(&build::media::Vendor {
            vendor_guid: LINUX_EFI_INITRD_MEDIA_GUID,
            vendor_defined_data: &[],
        })
        .expect("failed to build Linux initrd device path")
        .finalize()
        .expect("failed to finalize Linux initrd device path");
    let handle = match boot.locate_device_path::<LoadFile2>(&mut device_path) {
        Ok(handle) => handle,
        Err(error) if error.status() == Status::NOT_FOUND => return false,
        Err(error) => panic!("failed to locate Linux initrd provider: {error:?}"),
    };
    let mut provider = boot
        .open_protocol_exclusive::<LoadFile2>(handle)
        .expect("failed to open Linux initrd provider");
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
    assert_eq!(
        status,
        uefi::Status::BUFFER_TOO_SMALL,
        "Linux initrd provider did not report its size"
    );
    assert!(
        size > 0 && size <= MAX_UEFI_INITRAMFS_BYTES,
        "invalid Linux initrd size: {size}"
    );
    let pages = size.div_ceil(crate::consts::PAGE_SIZE);
    let address = boot
        .allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
        .expect("failed to allocate Linux initrd");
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
        unsafe { boot.free_pages(address, pages) }
            .expect("failed to free invalid Linux initrd allocation");
        panic!("Linux initrd provider read failed: {status:?}, bytes={loaded}");
    }
    let start = address.as_ptr() as usize;
    let end = start
        .checked_add(size)
        .expect("Linux initrd range overflows");
    crate::boot_payload::stage_uefi(start, end);
    println!("Linux EFI initrd loaded: {size} bytes");
    true
}

fn load_efi_cmdline(boot: &FirmwareBootContext) {
    let image = boot
        .open_protocol_exclusive::<LoadedImage>(boot.image_handle())
        .expect("failed to open LoadedImage for EFI command line");
    let options = match image.load_options_as_cstr16() {
        Ok(options) => options,
        Err(uefi::proto::loaded_image::LoadOptionsError::NotSet) => return,
        Err(error) => panic!("invalid EFI command line: {error:?}"),
    };
    let mut bytes = [0_u8; MAX_CMDLINE];
    match decode_efi_cmdline(options.to_u16_slice(), &mut bytes) {
        Ok("") => {}
        Ok(cmdline) => crate::cmdline::set_cmdline(cmdline),
        Err(error) => panic!("unsupported EFI command line: {error:?}"),
    }
}

fn regular_file(file: uefi::proto::media::file::FileHandle) -> RegularFile {
    match file.into_type().expect("failed to inspect UEFI boot file") {
        FileType::Regular(file) => file,
        FileType::Dir(_) => panic!("UEFI boot payload path is a directory"),
    }
}

fn file_size(file: &mut RegularFile) -> usize {
    #[repr(align(8))]
    struct InfoBuffer([u8; 512]);
    let mut buffer = InfoBuffer([0; 512]);
    let size = file
        .get_info::<FileInfo>(&mut buffer.0)
        .expect("failed to read UEFI boot file info")
        .file_size();
    usize::try_from(size).expect("UEFI boot file size overflows")
}

fn read_exact_file(file: &mut RegularFile, bytes: &mut [u8]) {
    let mut done = 0;
    while done < bytes.len() {
        let read = file
            .read(&mut bytes[done..])
            .expect("failed to read UEFI boot file");
        assert!(read != 0, "truncated UEFI boot file");
        done += read;
    }
}

fn boot_entropy(boot: &FirmwareBootContext) -> Option<[u8; 32]> {
    let handle = boot.get_handle_for_protocol::<Rng>().ok()?;
    let mut rng = boot.open_protocol_exclusive::<Rng>(handle).ok()?;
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

unsafe fn exit_boot_services_no_alloc(
    table: NonNull<SystemTable>,
    boot_services: NonNull<BootServices>,
    image_handle: Handle,
) -> ExitBootMemoryMap {
    let mut status = Status::SUCCESS;

    for _ in 0..EXIT_BOOT_MEMORY_MAP_RETRIES {
        // SAFETY: GetMemoryMap and ExitBootServices remain callable on a retry.
        // Copy their entry points without borrowing the firmware table, which
        // firmware may invalidate during ExitBootServices.
        let (get_memory_map, exit_boot_services) = unsafe {
            let services = boot_services.as_ptr();
            ((*services).get_memory_map, (*services).exit_boot_services)
        };
        let mut map_size = EXIT_BOOT_MEMORY_MAP_BUFFER_SIZE;
        let mut map_key = 0;
        let mut desc_size = 0;
        let mut desc_version = 0;
        let map_ptr =
            unsafe { addr_of_mut!(EXIT_BOOT_MEMORY_MAP_BUFFER.0).cast::<MemoryDescriptor>() };

        status = unsafe {
            get_memory_map(
                &mut map_size,
                map_ptr,
                &mut map_key,
                &mut desc_size,
                &mut desc_version,
            )
        };
        if status == Status::BUFFER_TOO_SMALL {
            continue;
        }
        if status != Status::SUCCESS {
            reset_on_exit_boot_services_failure(table, status);
        }

        // LoongArch firmware publishes callable service entry points in its
        // current EFI address space. Translate only the service-table storage
        // above; rewriting these function pointers to a guessed direct-map
        // alias breaks firmware-owned tables.
        status = unsafe { exit_boot_services(image_handle.as_ptr(), map_key) };
        if status == Status::SUCCESS {
            let entries =
                unsafe { copy_exit_boot_memory_map(map_ptr.cast_const(), map_size, desc_size) };
            return ExitBootMemoryMap {
                entries,
                desc_size,
                desc_version,
            };
        }
    }

    reset_on_exit_boot_services_failure(table, status);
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
        let virt_start = match entry.ty {
            MemoryType::RUNTIME_SERVICES_CODE | MemoryType::RUNTIME_SERVICES_DATA => {
                __va(entry.phys_start as _) as usize as u64
            }
            MemoryType::MMIO => __io(entry.phys_start as _) as usize as u64,
            _ => continue,
        };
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
    src: *const MemoryDescriptor,
    map_size: usize,
    desc_size: usize,
) -> &'static [MemoryDescriptor] {
    assert!(
        desc_size >= size_of::<MemoryDescriptor>(),
        "UEFI memory descriptor size is too small"
    );

    let entry_count = map_size / desc_size;
    assert!(
        entry_count <= EXIT_BOOT_MEMORY_MAP_DESCRIPTOR_CAPACITY,
        "UEFI memory map has too many entries"
    );

    let dst =
        addr_of_mut!(EXIT_BOOT_MEMORY_MAP_DESCRIPTORS).cast::<MaybeUninit<MemoryDescriptor>>();
    for index in 0..entry_count {
        let entry = unsafe {
            src.cast::<u8>()
                .add(index * desc_size)
                .cast::<MemoryDescriptor>()
        };
        unsafe { dst.add(index).write(MaybeUninit::new(entry.read())) };
    }

    unsafe { core::slice::from_raw_parts(dst.cast::<MemoryDescriptor>(), entry_count) }
}

fn reset_on_exit_boot_services_failure(table: NonNull<SystemTable>, status: Status) -> ! {
    // SAFETY: the caller supplies the still-mapped firmware system table.
    unsafe {
        if let Some(runtime_services) = table.as_ref().runtime_services.as_ref() {
            (runtime_services.reset_system)(runtime::ResetType::COLD, status, 0, null());
        }
    }

    loop {
        core::hint::spin_loop();
    }
}

struct UefiPrinter {
    output: BootCell<usize>,
}

static UEFI_PRINTER: UefiPrinter = UefiPrinter {
    output: BootCell::new(0),
};

unsafe fn setup_console(table: NonNull<SystemTable>) {
    // SAFETY: before publishing the endpoint, the EFI entry exclusively owns
    // the live firmware table and console state on this CPU.
    unsafe {
        UEFI_PRINTER
            .output
            .update(|slot| *slot = table.as_ref().stdout as usize);
        crate::console::set_efi_output(Some(&UEFI_PRINTER));
    }
    println!("UEFI console ok.");
}

fn retire_firmware_output() {
    // SAFETY: the context's boot CPU exclusively owns the console. Reentrant
    // output can no longer reach the pointer after the endpoint is removed.
    unsafe {
        crate::console::set_efi_output(None);
        UEFI_PRINTER.output.update(|slot| *slot = 0);
    }
}

impl crate::console::Con for UefiPrinter {
    fn write_bytes(&self, bytes: &[u8]) -> usize {
        if let Ok(text) = core::str::from_utf8(bytes) {
            self.write_str(text);
        }
        bytes.len()
    }

    fn write_str(&self, s: &str) {
        // SAFETY: the boot console guard excludes reentrant accesses and
        // retires this endpoint before the context exits Boot Services.
        if let Some(stdout) = unsafe { (*self.output as *mut Output).as_mut() } {
            let _ = stdout.write_str(s);
        }
    }
}

fn find_fdt(system: NonNull<SystemTable>) {
    with_config_table(system, |config_table| {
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

fn find_acpi_rsdp(system: NonNull<SystemTable>) {
    with_config_table(system, |config_table| {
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
    fn virtual_address_map_accepts_more_than_32_filtered_descriptors() {
        const DESCRIPTOR_SIZE: usize = size_of::<MemoryDescriptor>() + 8;
        let mut entries = [MemoryDescriptor::default(); 45];
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.phys_start = 0x1000 * (index as u64 + 1);
            entry.page_count = index as u64 + 1;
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
            if matches!(
                entry.ty,
                MemoryType::RUNTIME_SERVICES_CODE
                    | MemoryType::RUNTIME_SERVICES_DATA
                    | MemoryType::MMIO
            ) {
                selected_indices[selected_count] = index;
                selected_count += 1;
            }
        }
        assert_eq!(selected_count, 40);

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
            assert_eq!(mapped.phys_start, source.phys_start);
            assert_eq!(mapped.page_count, source.page_count);
            let expected: u64 = match source.ty {
                MemoryType::MMIO => __io(source.phys_start as _) as usize as u64,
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
    system_table().is_some()
}
