//! StarryOS kernel handoff (`kexec_file_load` and `reboot(KEXEC)`).
//!
//! The syscall ABI follows the Linux v6.18 argument, flag and error-order
//! subset documented in `openspec/changes/starry-kexec`. The image format is
//! Starry-private: a little-endian ELF64 `ET_DYN` carrying exactly one
//! `StarryOS` `PT_NOTE` hot-entry declaration. Linux bzImage/Image, PE and raw
//! payloads are rejected with `ENOEXEC`.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_alloc::GlobalPage;
use ax_fs_ng::vfs::ExecutableFile;
use ax_memory_addr::PAGE_SIZE_4K;
use linux_raw_sys::general::{O_ACCMODE, O_PATH, O_WRONLY};

use ax_io::Read;

use crate::{
    Errno, StarryError, StarryResult,
    file::{File, get_file_like},
    mm::VmBytes,
    sync::RawSpinLock,
};

mod handoff;
mod image;

use image::{Layout, parse_layout};

const KEXEC_FILE_UNLOAD: u64 = 0x1;
const KEXEC_FILE_ON_CRASH: u64 = 0x2;
const KEXEC_FILE_NO_INITRAMFS: u64 = 0x4;
const KEXEC_FILE_DEBUG: u64 = 0x8;
const KEXEC_FILE_NO_CMA: u64 = 0x10;
const KEXEC_FILE_FORCE_DTB: u64 = 0x20;

const KEXEC_FILE_KNOWN_FLAGS: u64 = KEXEC_FILE_UNLOAD
    | KEXEC_FILE_ON_CRASH
    | KEXEC_FILE_NO_INITRAMFS
    | KEXEC_FILE_DEBUG
    | KEXEC_FILE_NO_CMA
    | KEXEC_FILE_FORCE_DTB;
const KEXEC_FILE_UNSUPPORTED_FLAGS: u64 =
    KEXEC_FILE_ON_CRASH | KEXEC_FILE_DEBUG | KEXEC_FILE_NO_CMA | KEXEC_FILE_FORCE_DTB;

/// Linux caps file-backed kexec images at the smaller of `SSIZE_MAX` and 4 GiB.
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const IMAGE_ALIGNMENT: u64 = 2 * 1024 * 1024;

static TRANSACTION: AtomicBool = AtomicBool::new(false);
static LOAD_STAGE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static IMAGE: RawSpinLock<Option<Arc<KexecImage>>> = RawSpinLock::new(None);

/// Exclusive load/unload/commit transaction. This is a Linux-style trylock:
/// callers never wait and report `EBUSY` while another transaction runs.
struct Transaction;

impl Transaction {
    fn try_acquire() -> Option<Self> {
        TRANSACTION
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        TRANSACTION.store(false, Ordering::Release);
    }
}

struct KexecImage {
    /// Complete physical span, including BSS, gaps and the boot stack area.
    _image: GlobalPage,
    entry: u64,
    initrd: Option<GlobalPage>,
    boot_window: GlobalPage,
    trampoline: GlobalPage,
    trampoline_paddr: u64,
    #[cfg(target_arch = "aarch64")]
    identity: Option<ax_mm::KexecIdentityPage>,
    map: Vec<someboot::kexec::MapEntry>,
    boot_info: someboot::kexec::KexecBootInfo,
}

impl KexecImage {
    fn boot_window_paddr(&self) -> u64 {
        physical_address(&self.boot_window)
    }

    fn encode_boot_info(&mut self, reclaim: &[someboot::boot_resources::PhysicalRange]) -> u64 {
        let window = self.boot_window.as_slice_mut();
        self.boot_info.reclaim_len = 0;
        for range in reclaim {
            overlay_map(
                &mut self.map,
                range.start,
                range.len,
                someboot::kexec::map_kind::RECLAIMABLE,
            )
            .expect("kexec memory map capacity reserved at load");
            if self.boot_info.push_reclaim(*range).is_err() {
                // More snapshot ranges than the record budget: release the
                // range immediately instead of losing it. The receiver's
                // allocator may reuse it as soon as its own context is live.
                overlay_map(
                    &mut self.map,
                    range.start,
                    range.len,
                    someboot::kexec::map_kind::FREE,
                )
                .expect("kexec memory map capacity reserved at load");
            }
        }
        self.boot_info.map_len = 0;
        for entry in &self.map {
            self.boot_info
                .push_map(*entry)
                .expect("validated memory map fits the handoff record");
        }
        let size = self
            .boot_info
            .encode(window)
            .unwrap_or_else(|error| panic!("kexec handoff record: {error}"));
        debug_assert!(size <= someboot::kexec::WINDOW_SIZE);
        self.boot_window_paddr()
    }
}

fn physical_address(page: &GlobalPage) -> u64 {
    ax_runtime::hal::mem::virt_to_phys(page.start_vaddr()).as_usize() as u64
}

fn unsupported() -> StarryError {
    StarryError::OperationNotSupported
}

fn enoexec() -> StarryError {
    StarryError::MalformedExecutable
}

fn ebadf() -> StarryError {
    StarryError::BadFileDescriptor
}

fn efbig() -> StarryError {
    StarryError::from(Errno::EFBIG)
}

fn ebusy() -> StarryError {
    StarryError::ResourceBusy
}

/// Validates the observable runtime admission conditions for the first
/// delivery. The host configuration is still responsible for freezing the
/// topology; this gate only rejects conditions the guest can observe.
fn runtime_supported() -> bool {
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    {
        if ax_runtime::hal::cpu_num() != 1 || someboot::fdt_addr_phys().is_none() {
            return false;
        }
        // A cold boot only opens the ABI when the host configuration asks for
        // it. A hot boot proves the same admission through its record, which
        // also covers a second switch with an explicitly empty command line.
        let cold_admitted = ax_runtime::hal::boot::bootargs().is_some_and(|bootargs| {
            bootargs.split_whitespace().any(|token| token == "kexec")
        });
        if !cold_admitted && !someboot::kexec::active() {
            return false;
        }
        if !matches!(
            ax_fs_ng::root::root_kind(),
            Some(ax_fs_ng::root::RootKind::Block)
        ) {
            return false;
        }
        let Some(devices) = ax_block::block::runtime::BlockRuntime::installed_devices() else {
            return false;
        };
        !devices.is_empty()
            && devices.iter().all(|device| device.name().starts_with("nvme"))
            && observable_devices_supported()
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    {
        false
    }
}

/// Rejects observable device configurations outside the first delivery.
///
/// The host freezes the machine; this check only refuses what the guest can
/// observe. FDT virtio-mmio transports without a backend are fixed machine
/// facilities and are not endpoint devices. PCIe is scanned through ECAM so an
/// unbound endpoint is still visible.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn observable_devices_supported() -> bool {
    if someboot::has_compatible("arm,gic-v3-its") {
        return false;
    }
    let Some((ecam, size)) = someboot::pci_ecam() else {
        return false;
    };
    let scan_size = size.min(0x20_0000);
    if scan_size < 0x20_0000 {
        return false;
    }
    let Some(mmio) = axklib::mmio::ioremap(
        mmio_api::MmioAddr::from(ecam as u64),
        scan_size,
    )
    .ok() else {
        return false;
    };
    let base = mmio.as_ptr() as *const u8;
    let mut nvme = 0;
    let mut endpoints = 0;
    // The first bus holds the fixed host bridge; a root port may place the
    // only NVMe endpoint on secondary bus 1. No hotplug or deeper bridges are
    // permitted by the host configuration.
    for bus in 0..2u8 {
        for dev in 0..32u8 {
            for function in 0..8u8 {
                let offset = ((bus as usize) << 20)
                    | ((dev as usize) << 15)
                    | ((function as usize) << 12);
                // SAFETY: the ECAM mapping covers two buses and each access is
                // a naturally aligned 32-bit read.
                let vendor = unsafe { core::ptr::read_volatile(base.add(offset) as *const u32) };
                if vendor == u32::MAX {
                    continue;
                }
                // SAFETY: same mapped configuration space and aligned access.
                let class = unsafe {
                    core::ptr::read_volatile(base.add(offset + 0x08) as *const u32)
                } >> 8;
                // Host bridges and root ports are fixed machine facilities.
                if class == 0x06_00_00 || class == 0x06_04_00 {
                    continue;
                }
                endpoints += 1;
                if class == 0x01_08_02 {
                    nvme += 1;
                }
            }
        }
    }
    endpoints == 1 && nvme == 1
}

/// Returns `(file, size, lease)` for a kernel or initrd argument.
fn open_regular_file(fd: i32) -> StarryResult<(Arc<File>, u64, ExecutableFile)> {
    let file_like = get_file_like(fd)?;
    // Linux reports an unusable access mode before looking at the inode type.
    let open_flags = file_like.open_flags();
    if open_flags & O_PATH != 0 || open_flags & O_ACCMODE == O_WRONLY {
        return Err(ebadf());
    }
    // `File::from_file_like` also unwraps memfd and mount-table wrappers that
    // behave as ordinary files for read-data syscalls. Any other object kind is
    // not a regular file.
    let file = File::from_file_like(&file_like).map_err(|_| StarryError::InvalidInput)?;
    if file.inner().location().node_type() != axfs_ng_vfs::NodeType::RegularFile {
        return Err(StarryError::InvalidInput);
    }
    let lease = ExecutableFile::acquire(file.inner().location().clone())?;
    let size = file.inner().location().len()?;
    if size == 0 {
        return Err(StarryError::InvalidInput);
    }
    if size > MAX_IMAGE_BYTES || size > isize::MAX as u64 {
        return Err(efbig());
    }
    Ok((file, size, lease))
}

struct VfsReader {
    file: Arc<File>,
    size: u64,
}

impl image::ImageReader for VfsReader {
    fn file_size(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> StarryResult<()> {
        let mut done = 0;
        while done < dst.len() {
            let current = offset
                .checked_add(done as u64)
                .ok_or_else(image::enoexec)?;
            let read = self
                .file
                .inner()
                .read_at(&mut dst[done..], current)
                .map_err(StarryError::from)?;
            if read == 0 {
                return Err(enoexec());
            }
            done += read;
        }
        Ok(())
    }
}

fn allocate_pages(bytes: u64, alignment: u64) -> StarryResult<GlobalPage> {
    let pages = bytes
        .checked_next_multiple_of(PAGE_SIZE_4K as u64)
        .and_then(|bytes| usize::try_from(bytes / PAGE_SIZE_4K as u64).ok())
        .ok_or(StarryError::NoMemory)?;
    let alignment = usize::try_from(alignment).map_err(|_| StarryError::NoMemory)?;
    GlobalPage::alloc_contiguous(pages, alignment).map_err(|_| StarryError::NoMemory)
}

/// Fills a page-rounded initrd allocation from exactly the file's byte
/// length. The rounded tail must stay zero and must not be read as file data.
fn read_initrd(
    reader: &impl image::ImageReader,
    size: u64,
    page: &mut [u8],
) -> StarryResult<()> {
    let len = usize::try_from(size).map_err(|_| enoexec())?;
    page.fill(0);
    let dst = page.get_mut(..len).ok_or_else(enoexec)?;
    reader.read_exact_at(0, dst)
}

fn copy_file_range(
    reader: &impl image::ImageReader,
    file_offset: u64,
    dst: &mut [u8],
) -> StarryResult<()> {
    reader.read_exact_at(file_offset, dst)
}

fn build_image(
    layout: &Layout,
    spec: image::ArchSpec,
    reader: &impl image::ImageReader,
    initrd: Option<GlobalPage>,
    initrd_range: someboot::boot_resources::PhysicalRange,
    cmdline: Vec<u8>,
    fdt: someboot::boot_resources::PhysicalRange,
) -> StarryResult<KexecImage> {
    let mut page = allocate_pages(layout.span, IMAGE_ALIGNMENT)?;
    page.zero();
    let base = physical_address(&page);
    if !base.is_multiple_of(IMAGE_ALIGNMENT) {
        return Err(StarryError::NoMemory);
    }

    {
        let image = page.as_slice_mut();
        for segment in &layout.segments {
            if segment.filesz == 0 {
                continue;
            }
            let offset = usize::try_from(
                segment
                    .vaddr
                    .checked_sub(layout.min_vaddr)
                    .ok_or_else(image::enoexec)?,
            )
            .map_err(|_| image::enoexec())?;
            let filesz = usize::try_from(segment.filesz).map_err(|_| image::enoexec())?;
            let end = offset.checked_add(filesz).ok_or_else(image::enoexec)?;
            let dst = image.get_mut(offset..end).ok_or_else(image::enoexec)?;
            copy_file_range(reader, segment.file_offset, dst)?;
        }
    }

    let entry = layout.final_entry(base, spec.entry_alignment)?;
    layout.validate_image_bytes(page.as_slice(), base, spec)?;

    let rela_start = base
        .checked_add(layout.rela_offset)
        .ok_or_else(image::enoexec)?;
    let rela = someboot::boot_resources::PhysicalRange::new(rela_start, layout.rela_len);

    let boot_window = allocate_pages(someboot::kexec::WINDOW_SIZE as u64, 4096)?;
    let window_paddr = physical_address(&boot_window);
    if !window_paddr.is_multiple_of(someboot::kexec::WINDOW_ALIGN as u64) {
        return Err(StarryError::NoMemory);
    }

    let (trampoline_bytes, trampoline_len) = handoff::trampoline_bytes();
    if trampoline_len as usize > PAGE_SIZE_4K {
        return Err(StarryError::NoMemory);
    }
    let mut trampoline = allocate_pages(PAGE_SIZE_4K as u64, PAGE_SIZE_4K as u64)?;
    if trampoline_len != 0 {
        trampoline.as_slice_mut()[..trampoline_len as usize]
            .copy_from_slice(trampoline_bytes);
    }
    let trampoline_paddr = physical_address(&trampoline);
    #[cfg(all(not(test), target_arch = "aarch64"))]
    let identity = Some(ax_mm::prepare_kexec_identity_page(
        ax_memory_addr::PhysAddr::from(trampoline_paddr as usize),
    )?);
    #[cfg(all(not(test), not(target_arch = "aarch64")))]
    ax_mm::map_kernel_identity_page(ax_memory_addr::PhysAddr::from(
        trampoline_paddr as usize,
    ))?;
    #[cfg(all(test, target_arch = "aarch64"))]
    let identity = None;

    // Reserve every allocated page: the loader zeroed the page-rounded tail
    // and the receiver must not hand it to another owner.
    let image_range =
        someboot::boot_resources::PhysicalRange::new(base, page.size() as u64);
    let trampoline_range = someboot::boot_resources::PhysicalRange::new(
        trampoline_paddr,
        PAGE_SIZE_4K as u64,
    );
    let map = build_record_map(
        image_range,
        window_paddr,
        initrd_range,
        fdt,
        trampoline_range,
    )?;
    let mut boot_info = someboot::kexec::KexecBootInfo::empty();
    boot_info.image = image_range;
    boot_info.entry = entry;
    boot_info.rela = rela;
    boot_info.fdt = fdt;
    boot_info.initrd = initrd_range;
    boot_info
        .set_cmdline(&cmdline)
        .expect("validated command line fits the handoff record");

    Ok(KexecImage {
        _image: page,
        entry,
        initrd,
        boot_window,
        trampoline,
        trampoline_paddr,
        #[cfg(target_arch = "aarch64")]
        identity,
        map,
        boot_info,
    })
}

fn memory_kind(memory_type: kernutil::memory::MemoryType) -> u32 {
    use kernutil::memory::MemoryType;
    match memory_type {
        MemoryType::Free => someboot::kexec::map_kind::FREE,
        MemoryType::Ram => someboot::kexec::map_kind::RAM,
        MemoryType::KImage => someboot::kexec::map_kind::KIMAGE,
        MemoryType::Reserved => someboot::kexec::map_kind::RESERVED,
        MemoryType::Mmio => someboot::kexec::map_kind::MMIO,
        MemoryType::PerCpuData => someboot::kexec::map_kind::PER_CPU,
        MemoryType::BootData => someboot::kexec::map_kind::BOOT_DATA,
        MemoryType::BootReclaimable => someboot::kexec::map_kind::RECLAIMABLE,
    }
}

fn build_record_map(
    image: someboot::boot_resources::PhysicalRange,
    window: u64,
    initrd: someboot::boot_resources::PhysicalRange,
    fdt: someboot::boot_resources::PhysicalRange,
    trampoline: someboot::boot_resources::PhysicalRange,
) -> StarryResult<Vec<someboot::kexec::MapEntry>> {
    let mut map: Vec<someboot::kexec::MapEntry> = someboot::mem::memory_map()
        .iter()
        .map(|descriptor| someboot::kexec::MapEntry {
            start: descriptor.physical_start as u64,
            len: descriptor.size_in_bytes as u64,
            kind: memory_kind(descriptor.memory_type),
            reserved: 0,
        })
        .collect();
    overlay_map(&mut map, image.start, image.len, someboot::kexec::map_kind::KIMAGE)
        .map_err(|_| StarryError::NoMemory)?;
    overlay_map(
        &mut map,
        window,
        someboot::kexec::WINDOW_SIZE as u64,
        someboot::kexec::map_kind::BOOT_DATA,
    )
    .map_err(|_| StarryError::NoMemory)?;
    if initrd.len != 0 {
        overlay_map(
            &mut map,
            initrd.start,
            initrd.len,
            someboot::kexec::map_kind::BOOT_DATA,
        )
        .map_err(|_| StarryError::NoMemory)?;
    }
    overlay_map(
        &mut map,
        fdt.start,
        fdt.len,
        someboot::kexec::map_kind::RESERVED,
    )
    .map_err(|_| StarryError::NoMemory)?;
    overlay_map(
        &mut map,
        trampoline.start,
        trampoline.len,
        someboot::kexec::map_kind::RECLAIMABLE,
    )
    .map_err(|_| StarryError::NoMemory)?;
    // Each commit-time reclaim overlay can split one descriptor into three.
    // Keep enough headroom that overlaying the complete snapshot budget still
    // fits the record and never reallocates after the point of no return.
    if map.len() + 2 * someboot::kexec::MAX_RECLAIM_RANGES > someboot::kexec::MAX_MAP_ENTRIES {
        return Err(StarryError::NoMemory);
    }
    map.reserve(someboot::kexec::MAX_MAP_ENTRIES - map.len());
    Ok(map)
}

/// Reclassifies one range inside a sorted, non-overlapping map.
///
/// The vector is pre-reserved to the record capacity, so this in-place split
/// never allocates and can run after the commit point.
fn overlay_map(map: &mut Vec<someboot::kexec::MapEntry>, start: u64, len: u64, kind: u32) -> Result<(), ()> {
    let end = start.checked_add(len).ok_or(())?;
    if len == 0 {
        return Ok(());
    }
    let mut index = 0;
    let mut inserted = false;
    while index < map.len() {
        let entry = map[index];
        let entry_end = entry.start.checked_add(entry.len).ok_or(())?;
        if entry_end <= start || entry.start >= end {
            index += 1;
            continue;
        }
        if entry.start < start {
            map[index].len = start - entry.start;
            index += 1;
        } else {
            map.remove(index);
        }
        if !inserted {
            map.insert(
                index,
                someboot::kexec::MapEntry {
                    start,
                    len,
                    kind,
                    reserved: 0,
                },
            );
            index += 1;
            inserted = true;
        }
        if entry_end > end {
            map.insert(
                index,
                someboot::kexec::MapEntry {
                    start: end,
                    len: entry_end - end,
                    ..entry
                },
            );
            index += 1;
        }
    }
    if !inserted {
        map.push(someboot::kexec::MapEntry {
            start,
            len,
            kind,
            reserved: 0,
        });
    }
    map.sort_unstable_by_key(|entry| entry.start);
    // Coalesce adjacent entries of the same kind in place.
    let mut out = 0;
    for index in 0..map.len() {
        let entry = map[index];
        if out != 0
            && map[out - 1].kind == entry.kind
            && map[out - 1].start + map[out - 1].len == entry.start
        {
            map[out - 1].len += entry.len;
        } else {
            map[out] = entry;
            out += 1;
        }
    }
    map.truncate(out);
    if map.len() > someboot::kexec::MAX_MAP_ENTRIES {
        return Err(());
    }
    Ok(())
}

fn fdt_range() -> StarryResult<someboot::boot_resources::PhysicalRange> {
    let paddr = someboot::fdt_addr_phys().ok_or_else(unsupported)?;
    let virt = ax_runtime::hal::mem::phys_to_virt(ax_memory_addr::PhysAddr::from(paddr));
    // SAFETY: the boot FDT address remains reserved for this kernel's lifetime.
    let total = unsafe {
        let magic = u32::from_be_bytes(core::ptr::read_unaligned(virt.as_ptr().cast::<[u8; 4]>()));
        if magic != 0xd00d_feed {
            return Err(unsupported());
        }
        u32::from_be_bytes(core::ptr::read_unaligned(
            virt.as_ptr().add(4).cast::<[u8; 4]>(),
        ))
    };
    if total == 0 || total > 16 * 1024 * 1024 {
        return Err(unsupported());
    }
    Ok(someboot::boot_resources::PhysicalRange::new(
        paddr as u64,
        total as u64,
    ))
}

fn read_cmdline(
    current: &crate::task::UserTaskRef,
    cmdline_len: usize,
    cmdline_ptr: *const u8,
) -> StarryResult<Vec<u8>> {
    if cmdline_len == 0 {
        return Ok(Vec::new());
    }
    if cmdline_len > someboot::kexec::MAX_CMDLINE + 1 {
        return Err(StarryError::InvalidInput);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(cmdline_len)
        .map_err(|_| StarryError::NoMemory)?;
    bytes.resize(cmdline_len, 0);
    let mut source = VmBytes::new(current, cmdline_ptr as *mut u8, cmdline_len);
    source.read(&mut bytes)?;
    let Some((terminator, content)) = bytes.split_last() else {
        return Ok(Vec::new());
    };
    if *terminator != 0
        || content
            .iter()
            .any(|byte| *byte != b' ' && !(0x21..=0x7e).contains(byte))
    {
        return Err(StarryError::InvalidInput);
    }
    bytes.pop();
    Ok(bytes)
}

/// Validates and replaces the image slot. Loading never waits for a competing
/// transaction and never publishes a partially built candidate.
fn load_image(
    current: &crate::task::UserTaskRef,
    kernel_fd: i32,
    initrd_fd: i32,
    cmdline_len: usize,
    cmdline_ptr: *const u8,
    flags: u64,
) -> StarryResult<()> {
    if !runtime_supported() {
        return Err(unsupported());
    }

    LOAD_STAGE.store(1, Ordering::Relaxed);
    let (kernel, kernel_size, kernel_lease) = open_regular_file(kernel_fd)?;
    let reader = VfsReader {
        file: kernel,
        size: kernel_size,
    };
    let spec = image::native_spec();
    LOAD_STAGE.store(2, Ordering::Relaxed);
    let layout = parse_layout(&reader, spec)?;

    let no_initramfs = flags & KEXEC_FILE_NO_INITRAMFS != 0;
    let (initrd, initrd_range) = if no_initramfs {
        (None, someboot::boot_resources::PhysicalRange::new(0, 0))
    } else {
        let (file, size, lease) = open_regular_file(initrd_fd)?;
        let reader = VfsReader { file, size };
        let mut page = allocate_pages(size, PAGE_SIZE_4K as u64)?;
        read_initrd(&reader, size, page.as_slice_mut())?;
        let paddr = physical_address(&page);
        let range = someboot::boot_resources::PhysicalRange::new(paddr, size);
        drop(lease);
        (Some(page), range)
    };

    LOAD_STAGE.store(3, Ordering::Relaxed);
    let cmdline = read_cmdline(current, cmdline_len, cmdline_ptr)?;
    LOAD_STAGE.store(4, Ordering::Relaxed);
    let fdt = fdt_range()?;
    LOAD_STAGE.store(5, Ordering::Relaxed);
    let candidate = build_image(&layout, spec, &reader, initrd, initrd_range, cmdline, fdt)?;
    drop(kernel_lease);

    let retired = {
        let mut slot = IMAGE.lock_irqsave();
        (*slot).replace(Arc::new(candidate))
    };
    drop(retired);
    Ok(())
}

fn unload_image() -> StarryResult<()> {
    let retired = IMAGE.lock_irqsave().take();
    drop(retired);
    Ok(())
}

fn check_file_flags(flags: u64) -> StarryResult<()> {
    if flags & !KEXEC_FILE_KNOWN_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }
    if flags == KEXEC_FILE_UNLOAD {
        return Ok(());
    }
    if flags & KEXEC_FILE_UNSUPPORTED_FLAGS != 0 {
        return Err(unsupported());
    }
    Ok(())
}

/// `kexec_file_load(2)`.
///
/// `current` is the calling task; the transaction covers validation, resource
/// allocation and publication. No cancelable VFS lock is held while allocating.
pub fn sys_kexec_file_load(
    current: &crate::task::UserTaskRef,
    kernel_fd: i32,
    initrd_fd: i32,
    cmdline_len: usize,
    cmdline_ptr: *const u8,
    flags: u64,
) -> StarryResult<isize> {
    if !cfg!(feature = "kexec") {
        return Err(StarryError::from(Errno::ENOSYS));
    }
    // Linux `capable(CAP_SYS_BOOT)` is `ns_capable(&init_user_ns, ...)`:
    // effective capability bits are global here, so a capability acquired in a
    // child user namespace must not authorize the machine-wide image slot.
    if !current.as_thread().cred().has_cap_sys_boot()
        || !current
            .as_thread()
            .proc_data
            .namespace_snapshot()
            .in_initial_user_ns()
    {
        return Err(StarryError::OperationNotPermitted);
    }
    check_file_flags(flags)?;
    let _transaction = Transaction::try_acquire().ok_or_else(ebusy)?;
    if flags & KEXEC_FILE_UNLOAD != 0 {
        // Unsupported combinations (ON_CRASH and friends) were rejected before
        // the transaction was acquired; supported companions such as
        // NO_INITRAMFS do not change the unload request.
        unload_image()?;
        return Ok(0);
    }
    if let Err(error) = load_image(current, kernel_fd, initrd_fd, cmdline_len, cmdline_ptr, flags) {
        warn!(
            "kexec_file_load failed at load stage {}: {error:?}",
            LOAD_STAGE.load(Ordering::Relaxed)
        );
        return Err(error);
    }
    Ok(0)
}

/// `kexec_load(2)` is never implemented: StarryOS cannot allocate caller-chosen
/// physical destinations without violating the old kernel's page ownership.
pub fn sys_kexec_load() -> StarryResult<isize> {
    Err(StarryError::from(Errno::ENOSYS))
}

/// Reports the final commit stage without allocating.
pub(crate) fn announce_commit(entry: u64, boot_info: u64) {
    let mut message = [0u8; 96];
    let prefix = b"kexec: entering new kernel at ";
    message[..prefix.len()].copy_from_slice(prefix);
    let mut offset = prefix.len();
    offset += write_hex(&mut message[offset..], entry);
    let tail = b"; boot info ";
    message[offset..offset + tail.len()].copy_from_slice(tail);
    offset += tail.len();
    offset += write_hex(&mut message[offset..], boot_info);
    message[offset] = b'\n';
    ax_runtime::hal::console::write_text_bytes(&message[..=offset]);
}

fn write_hex(dst: &mut [u8], value: u64) -> usize {
    dst[..2].copy_from_slice(b"0x");
    let mut written = 2;
    for shift in (0..16).rev() {
        let digit = ((value >> (shift * 4)) & 0xf) as u8;
        if written == 2 && digit == 0 && shift != 0 {
            continue;
        }
        dst[written] = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
        written += 1;
    }
    written
}

/// Handles `reboot(LINUX_REBOOT_CMD_KEXEC)` after the caller's capability and
/// magic checks. Returns the errno before the point of no return; a successful
/// commit does not return.
pub fn sys_reboot_kexec(current: &crate::task::UserTaskRef) -> StarryResult<isize> {
    if !cfg!(feature = "kexec") {
        return Err(StarryError::InvalidInput);
    }
    if !current.as_thread().active_pid_namespace().is_initial() {
        return Err(StarryError::InvalidInput);
    }
    let _transaction = Transaction::try_acquire().ok_or_else(ebusy)?;
    if IMAGE.lock_irqsave().is_none() {
        return Err(StarryError::InvalidInput);
    }
    if !runtime_supported() {
        return Err(unsupported());
    }
    let image = IMAGE
        .lock_irqsave()
        .take()
        .expect("kexec image slot checked under the transaction");
    handoff::commit(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_is_a_trylock() {
        let first = Transaction::try_acquire().expect("initial transaction");
        assert!(Transaction::try_acquire().is_none());
        drop(first);
        let second = Transaction::try_acquire().expect("released transaction");
        drop(second);
    }

    #[test]
    fn reads_unaligned_initrd_and_zeroes_page_tail() {
        let data = [0x5au8; 37];
        let mut page = [0xffu8; 4096];
        let reader = &data[..];
        read_initrd(&reader, data.len() as u64, &mut page).unwrap();
        assert_eq!(&page[..data.len()], &data);
        assert!(page[data.len()..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn rejects_initrd_larger_than_the_allocation() {
        let data = [0u8; 8];
        let reader = &data[..];
        let mut page = [0u8; 8];
        assert!(read_initrd(&reader, 9, &mut page).is_err());
    }
}
