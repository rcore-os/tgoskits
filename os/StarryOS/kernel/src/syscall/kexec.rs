//! Opt-in AArch64 `kexec_file_load(2)` and `reboot(LINUX_REBOOT_CMD_KEXEC)`.
//!
//! The handoff accepts raw Linux arm64 `Image` payloads and is restricted to a
//! single-CPU EL1 QEMU `virt` machine without active DMA devices. Userspace
//! enables it with the `starry.kexec=1` boot argument. Images, optional
//! initramfs data and an updated FDT are staged in kernel-owned contiguous
//! pages; executing the handoff keeps those pages alive and enters the next
//! image from an identity-mapped trampoline with the MMU disabled.
use alloc::{sync::Arc, vec, vec::Vec};
use core::{arch::asm, num::NonZeroUsize, slice};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_fs_ng::vfs::FileFlags;
use axfs_ng_vfs::NodeType;
use ax_hal::{
    mem::{DCacheOp, PAGE_SIZE_4K, dcache_range},
    paging::{MapConfig, MappingFlags, PageTable, PagingAllocator},
};
use fdt_edit::{Fdt, Node, Property};

use crate::{
    Errno, StarryError, StarryResult,
    file::{File, get_file_like},
    mm::vm_load,
    namespace::ROOT_PID_NS,
    sync::Mutex,
    task::UserTaskRef,
};

const UNLOAD: usize = 1;
const NO_INITRAMFS: usize = 2;
const IMAGE_ALIGNMENT: usize = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;
const MAX_COMMAND_LINE: usize = 2048;
const ADDRESS_WINDOW: usize = 1024 * 1024 * 1024;

static LOADED: Mutex<Option<LoadedImage>> = Mutex::new(None);

struct LoadedImage {
    image: BootPages,
    fdt: BootPages,
    trampoline: BootPages,
    identity: PageTable,
}

/// Contiguous, initialized pages kept exclusively by the handoff code.
struct BootPages {
    _owner: OwnedPages,
    segment: PageSegment,
}

impl BootPages {
    fn new(size: usize, alignment: usize) -> StarryResult<Self> {
        let count = NonZeroUsize::new(size.div_ceil(PAGE_SIZE_4K))
            .ok_or(StarryError::InvalidInput)?;
        let request = PageRequest::contiguous(count, UsageKind::Global)
            .with_physical_alignment(alignment);
        let mut owner = global_allocator()
            .allocate_pages(request)
            .map_err(|_| StarryError::NoMemory)?;
        owner.zero();
        let segment = owner.contiguous_segment().ok_or(StarryError::BadState)?;
        Ok(Self {
            _owner: owner,
            segment,
        })
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: The owner holds one contiguous, zero-initialized segment.
        // The mutable borrow keeps the initialized range exclusive until it is
        // subsequently published to the handoff code.
        unsafe {
            slice::from_raw_parts_mut(self.segment.virtual_start.as_mut_ptr(), self.len())
        }
    }

    fn len(&self) -> usize {
        self.segment.page_count.get() * PAGE_SIZE_4K
    }
}

fn check_supported(current: &UserTaskRef) -> StarryResult<()> {
    let thread = current.as_thread();
    let cred = thread.cred();
    if !cred.has_cap_sys_boot()
        || !cred.in_initial_user_namespace()
        || !Arc::ptr_eq(&thread.active_pid_namespace(), &ROOT_PID_NS)
    {
        return Err(Errno::EPERM.into());
    }
    // The opt-in is for an initramfs-only VM with no active DMA devices.
    if ax_hal::cpu_num() != 1
        || ax_cpu::registers::current_exception_level() != 1
        || !ax_hal::boot::bootargs().is_some_and(|arguments| {
            arguments.split_ascii_whitespace().any(|argument| argument == "starry.kexec=1")
        })
    {
        return Err(Errno::EOPNOTSUPP.into());
    }
    Ok(())
}

fn regular_file(fd: i32) -> StarryResult<(Arc<File>, usize)> {
    let file = File::from_file_like(&get_file_like(fd)?)?;
    let inner = file.inner();
    if inner.location().node_type() != NodeType::RegularFile {
        return Err(StarryError::InvalidInput);
    }
    let size = inner.access(FileFlags::READ)?.len()?;
    if size == 0 || size > MAX_IMAGE_BYTES as u64 {
        return Err(Errno::EFBIG.into());
    }
    Ok((file, size as usize))
}

fn read_exact(file: &File, bytes: &mut [u8]) -> StarryResult<()> {
    if file.inner().read_at(&mut *bytes, 0)? != bytes.len() {
        return Err(Errno::EIO.into());
    }
    Ok(())
}

fn image_memory_size(header: &[u8; 64], file_size: usize) -> StarryResult<usize> {
    let field = |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
    let memory_size = field(16);
    if &header[56..60] != b"ARM\x64"
        || field(8) != 0
        || field(24) != 0xa
        || memory_size < file_size as u64
        || memory_size > MAX_IMAGE_BYTES as u64
    {
        return Err(Errno::ENOEXEC.into());
    }
    Ok(memory_size as usize)
}

fn boot_fdt(command_line: Vec<u8>, initrd: Option<(usize, usize)>) -> StarryResult<BootPages> {
    let original = ax_hal::dtb::get_fdt().ok_or(Errno::EOPNOTSUPP)?;
    let mut tree = Fdt::from_bytes(original.as_slice()).map_err(|_| StarryError::InvalidInput)?;
    let root = tree.root_id();
    let compatible = tree.node(root).and_then(|node| node.get_property("compatible"));
    if !compatible.is_some_and(|property| {
        property.data.split(|byte| *byte == 0).any(|value| value == b"linux,dummy-virt")
    }) {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let chosen = match tree.get_by_path_id("/chosen") {
        Some(id) => id,
        None => tree.add_node(root, Node::new("chosen")),
    };
    let chosen = tree.node_mut(chosen).ok_or(StarryError::InvalidInput)?;
    chosen.set_property(Property::new("bootargs", command_line));
    for name in ["linux,initrd-start", "linux,initrd-end", "rng-seed", "kaslr-seed"] {
        chosen.remove_property(name);
    }
    if let Some((start, end)) = initrd {
        chosen.set_property(Property::new("linux,initrd-start", (start as u64).to_be_bytes().to_vec()));
        chosen.set_property(Property::new("linux,initrd-end", (end as u64).to_be_bytes().to_vec()));
    }
    let encoded = tree.encode();
    if encoded.len() > IMAGE_ALIGNMENT {
        return Err(Errno::E2BIG.into());
    }
    let mut pages = BootPages::new(encoded.len(), PAGE_SIZE_4K)?;
    pages.bytes_mut()[..encoded.len()].copy_from_slice(encoded.as_ref());
    Ok(pages)
}

/// Prepare or unload a raw AArch64 Image for an opt-in single-CPU EL1 boot.
///
/// The previous image remains available if staging fails.
pub(super) fn load(
    current: &UserTaskRef,
    image_fd: i32,
    initrd_fd: i32,
    command_line_len: usize,
    command_line: *const u8,
    flags: usize,
) -> StarryResult<isize> {
    check_supported(current)?;
    if flags & !(UNLOAD | NO_INITRAMFS) != 0 {
        return Err(StarryError::InvalidInput);
    }
    if flags & UNLOAD != 0 {
        let old = LOADED.lock().take();
        drop(old);
        return Ok(0);
    }

    if command_line_len > MAX_COMMAND_LINE {
        return Err(Errno::E2BIG.into());
    }
    let command_line = if command_line_len == 0 {
        vec![0]
    } else {
        vm_load(current, command_line, command_line_len)?
    };
    if command_line.last() != Some(&0) || command_line[..command_line.len() - 1].contains(&0) {
        return Err(StarryError::InvalidInput);
    }

    let (file, file_size) = regular_file(image_fd)?;
    if file_size < 64 {
        return Err(Errno::ENOEXEC.into());
    }
    let mut header = [0; 64];
    read_exact(&file, &mut header)?;
    let kernel_size = image_memory_size(&header, file_size)?;
    let initrd = if flags & NO_INITRAMFS == 0 { Some(regular_file(initrd_fd)?) } else { None };
    let initrd_offset = kernel_size.next_multiple_of(PAGE_SIZE_4K);
    let payload_size = initrd_offset + initrd.as_ref().map_or(0, |(_, size)| *size);
    let mut image = BootPages::new(payload_size, IMAGE_ALIGNMENT)?;
    let image_phys = image.segment.physical_start.as_usize();
    if !image_phys.is_multiple_of(IMAGE_ALIGNMENT) {
        return Err(Errno::EOPNOTSUPP.into());
    }
    let bytes = image.bytes_mut();
    read_exact(&file, &mut bytes[..file_size])?;
    // Check the loaded copy, since a writer could have changed the file header
    // between sizing the reservation and reading the image.
    if bytes[..header.len()] != header {
        return Err(Errno::ENOEXEC.into());
    }

    let initrd_range = if let Some((file, size)) = initrd {
        let start = image_phys + initrd_offset;
        let end = start + size;
        if (end - 1) / ADDRESS_WINDOW - image_phys / ADDRESS_WINDOW >= 32 {
            return Err(StarryError::InvalidInput);
        }
        read_exact(&file, &mut image.bytes_mut()[initrd_offset..initrd_offset + size])?;
        Some((start, end))
    } else {
        None
    };
    let fdt = boot_fdt(command_line, initrd_range)?;
    let (trampoline, identity) = prepare_trampoline()?;

    // Publish only after the full replacement is ready. A failed load leaves
    // the previous image available for the reboot syscall.
    let old = LOADED.lock().replace(LoadedImage { image, fdt, trampoline, identity });
    drop(old);
    Ok(0)
}

/// Enter the staged Image using the Linux AArch64 register and FDT contract.
///
/// Returns an error before handoff if the caller or boot state is unsupported.
pub(super) fn execute(current: &UserTaskRef) -> StarryResult<isize> {
    check_supported(current)?;
    // Keep the image and its page table exclusively owned through the jump.
    let loaded = LOADED.lock();
    let image = loaded.as_ref().ok_or(StarryError::InvalidInput)?;
    for pages in [&image.image, &image.fdt, &image.trampoline] {
        dcache_range(DCacheOp::Clean, pages.segment.virtual_start, pages.len());
    }
    let entry = image.image.segment.physical_start.as_usize();
    let fdt = image.fdt.segment.physical_start.as_usize();
    let trampoline = image.trampoline.segment.physical_start.as_usize();
    let root = image.identity.root_paddr().as_usize();

    // SAFETY: the VM has one running CPU. The dedicated TTBR0 maps the
    // copied trampoline at its physical address. All referenced pages remain
    // owned through the non-returning jump. No stack or Rust code is accessed
    // after translation is disabled.
    unsafe {
        asm!(
            "msr daifset, #15",
            "dsb sy",
            "msr ttbr0_el1, {root}",
            "isb",
            "tlbi vmalle1",
            "dsb sy",
            "ic iallu",
            "dsb sy",
            "isb",
            "br {trampoline}",
            root = in(reg) root,
            trampoline = in(reg) trampoline,
            in("x0") fdt,
            in("x4") entry,
            options(noreturn, nostack),
        )
    }
}

fn prepare_trampoline() -> StarryResult<(BootPages, PageTable)> {
    unsafe extern "C" {
        static __starry_kexec_trampoline: u8;
        static __starry_kexec_trampoline_end: u8;
    }
    let start = &raw const __starry_kexec_trampoline;
    let end = &raw const __starry_kexec_trampoline_end;
    let size = end.addr() - start.addr();
    if size == 0 || size > PAGE_SIZE_4K {
        return Err(StarryError::InvalidInput);
    }
    let mut page = BootPages::new(PAGE_SIZE_4K, PAGE_SIZE_4K)?;
    // SAFETY: the assembler labels bound the initialized instruction bytes.
    let code = unsafe { slice::from_raw_parts(start, size) };
    page.bytes_mut()[..size].copy_from_slice(code);
    let phys = page.segment.physical_start;
    let mut table = PageTable::new(PagingAllocator).map_err(|_| StarryError::NoMemory)?;
    table.map(&MapConfig {
        vaddr: phys.as_usize().into(),
        paddr: phys,
        size: PAGE_SIZE_4K,
        pte: MappingFlags::READ | MappingFlags::EXECUTE,
        allow_huge: false,
        flush: false,
    }).map_err(|_| StarryError::InvalidInput)?;
    Ok((page, table))
}

// The trampoline runs from an identity alias, then from that physical page.
// Keep it position-independent and free of calls, literal pools and stack use.
core::arch::global_asm!(
    ".pushsection .text.starry_kexec, \"ax\"",
    ".balign 4",
    ".global __starry_kexec_trampoline",
    ".global __starry_kexec_trampoline_end",
    "__starry_kexec_trampoline:",
    "msr cntv_ctl_el0, xzr",
    "mrs x5, sctlr_el1",
    "bic x5, x5, #1",
    "bic x5, x5, #4",
    "bic x5, x5, #0x1000",
    "dsb sy",
    "msr sctlr_el1, x5",
    "isb",
    "mov x1, xzr",
    "mov x2, xzr",
    "mov x3, xzr",
    "br x4",
    "__starry_kexec_trampoline_end:",
    ".popsection",
);
