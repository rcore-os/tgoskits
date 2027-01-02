//! Linux `kexec_file_load(2)` and `kexec_load(2)` support.
//!
//! Only the calling init can commit. An unsuccessful load or handoff preparation
//! leaves the published image intact. A committed handoff never returns.

#[cfg(starry_kexec)]
use alloc::{boxed::Box, sync::Arc, vec::Vec};
#[cfg(starry_kexec)]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(starry_kexec)]
use ax_fs_ng::vfs::ExecutableFile;
#[cfg(starry_kexec)]
use ax_io::Read;
#[cfg(starry_kexec)]
use linux_raw_sys::general::{O_ACCMODE, O_PATH, O_WRONLY};
#[cfg(starry_kexec)]
use someboot::{
    kernel_image::{Architecture, ImageError, ImageReader, probe_layout},
    kexec::{self, KexecBootInfo},
};

#[cfg(starry_kexec)]
use self::{
    handoff::{KexecImage, KexecPages},
    load::{RawKexecImage, check_load_args, copy_segments_from_user},
};
#[cfg(starry_kexec)]
use crate::{
    Errno, StarryError, StarryResult,
    file::{File, get_file_like},
    mm::VmBytes,
    sync::Mutex,
    task::UserTaskRef,
};

#[cfg(starry_kexec)]
mod handoff;
#[cfg(starry_kexec)]
mod load;
mod plan;

#[cfg(starry_kexec)]
pub(crate) use self::plan::parse_load_disabled_write;

#[cfg(starry_kexec)]
const KEXEC_FILE_UNLOAD: u64 = 0x1;
#[cfg(starry_kexec)]
const KEXEC_FILE_ON_CRASH: u64 = 0x2;
#[cfg(starry_kexec)]
const KEXEC_FILE_NO_INITRAMFS: u64 = 0x4;
#[cfg(starry_kexec)]
const KEXEC_FILE_DEBUG: u64 = 0x8;
#[cfg(starry_kexec)]
const KEXEC_FILE_NO_CMA: u64 = 0x10;
#[cfg(starry_kexec)]
const KEXEC_FILE_FORCE_DTB: u64 = 0x20;
#[cfg(starry_kexec)]
const UNSUPPORTED_FLAGS: u64 =
    KEXEC_FILE_ON_CRASH | KEXEC_FILE_DEBUG | KEXEC_FILE_NO_CMA | KEXEC_FILE_FORCE_DTB;
#[cfg(starry_kexec)]
const KNOWN_FLAGS: u64 = KEXEC_FILE_UNLOAD | KEXEC_FILE_NO_INITRAMFS | UNSUPPORTED_FLAGS;
#[cfg(starry_kexec)]
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[cfg(all(starry_kexec, target_arch = "aarch64"))]
const ARCH: Architecture = Architecture::Aarch64;
#[cfg(all(starry_kexec, target_arch = "riscv64"))]
const ARCH: Architecture = Architecture::Riscv64;

#[cfg(starry_kexec)]
static LOADED: AtomicBool = AtomicBool::new(false);
#[cfg(starry_kexec)]
static LOAD_DISABLED: AtomicBool = AtomicBool::new(false);

// All users are in task context and use try_lock, never a waiting acquisition.
// An image transaction can sleep on VFS or user faults, but never with IRQs off.
#[cfg(starry_kexec)]
static SLOT: Mutex<ImageSlot> = Mutex::new(ImageSlot {
    ready: None,
    external_code: false,
});

#[cfg(starry_kexec)]
enum LoadedImage {
    HotEntry(Box<KexecImage>),
    RawSegments(Box<RawKexecImage>),
}

#[cfg(starry_kexec)]
impl LoadedImage {
    fn commit(&mut self) -> StarryResult<isize> {
        match self {
            Self::HotEntry(image) => image.commit(),
            Self::RawSegments(image) => image.commit(),
        }
    }
}

#[cfg(starry_kexec)]
struct ImageSlot {
    ready: Option<LoadedImage>,
    external_code: bool,
}

#[cfg(starry_kexec)]
impl ImageSlot {
    fn publish(&mut self, image: LoadedImage) {
        self.ready = Some(image);
        LOADED.store(true, Ordering::Release);
    }

    fn clear(&mut self) {
        self.ready = None;
        LOADED.store(false, Ordering::Release);
    }
}

/// Returns whether a kexec image is currently loaded in the default slot.
#[cfg(starry_kexec)]
pub(crate) fn is_loaded() -> bool {
    LOADED.load(Ordering::Acquire)
}

/// Returns whether `/proc/sys/kernel/kexec_load_disabled` has been latched.
#[cfg(starry_kexec)]
pub(crate) fn is_load_disabled() -> bool {
    LOAD_DISABLED.load(Ordering::Acquire)
}

/// Permanently disables subsequent `kexec_load(2)` and `kexec_file_load(2)` calls.
#[cfg(starry_kexec)]
pub(crate) fn disable_load() {
    LOAD_DISABLED.store(true, Ordering::Release);
}

#[cfg(starry_kexec)]
fn load_permitted(current: &UserTaskRef) -> bool {
    // Credential::has_cap requires membership in the initial user namespace.
    current.as_thread().cred().has_cap_sys_boot() && !is_load_disabled()
}

#[cfg(starry_kexec)]
fn check_admission(external_code: bool) -> StarryResult<()> {
    // A hot boot already carries proof of opt-in, even with an empty cmdline.
    let enabled = kexec::active()
        || ax_plat::boot::bootargs()
            .is_some_and(|args| args.split_ascii_whitespace().any(|arg| arg == "kexec"));
    if external_code || !enabled || !ax_runtime::handoff::supported() {
        return Err(StarryError::OperationNotSupported);
    }
    Ok(())
}

/// Module init can install untracked producers even when it returns an error.
/// Serialize its first activation with image transactions, before running code.
#[cfg(starry_kexec)]
pub(crate) fn admit_module_activation() -> StarryResult<()> {
    SLOT.try_lock()
        .ok_or(StarryError::ResourceBusy)?
        .external_code = true;
    Ok(())
}

#[cfg(starry_kexec)]
pub(crate) fn sys_kexec_load(
    current: &UserTaskRef,
    entry: u64,
    nr_segments: usize,
    segments_ptr: *const u8,
    flags: u64,
) -> StarryResult<isize> {
    if !load_permitted(current) {
        return Err(StarryError::OperationNotPermitted);
    }
    check_load_args(nr_segments, flags)?;
    let segments = copy_segments_from_user(current, nr_segments, segments_ptr)?;
    let mut slot = SLOT.try_lock().ok_or(StarryError::ResourceBusy)?;
    if segments.is_empty() {
        slot.clear();
        return Ok(0);
    }
    check_admission(slot.external_code)?;
    let candidate = RawKexecImage::prepare(current, entry, &segments)?;
    let boxed = Box::try_new(candidate).map_err(|_| StarryError::NoMemory)?;
    slot.publish(LoadedImage::RawSegments(boxed));
    Ok(0)
}

#[cfg(starry_kexec)]
pub(crate) fn sys_kexec_file_load(
    current: &UserTaskRef,
    kernel_fd: i32,
    initrd_fd: i32,
    cmdline_len: usize,
    cmdline_ptr: *const u8,
    flags: u64,
) -> StarryResult<isize> {
    if !load_permitted(current) {
        return Err(StarryError::OperationNotPermitted);
    }
    if flags & !KNOWN_FLAGS != 0 {
        return Err(StarryError::InvalidInput);
    }
    if flags & UNSUPPORTED_FLAGS != 0 {
        return Err(StarryError::OperationNotSupported);
    }
    let mut slot = SLOT.try_lock().ok_or(StarryError::ResourceBusy)?;
    if flags & KEXEC_FILE_UNLOAD != 0 {
        slot.clear();
        return Ok(0);
    }
    check_admission(slot.external_code)?;
    let kernel = VfsReader::open(kernel_fd)?;
    let probe = probe_layout(&kernel, ARCH).map_err(image_error)?;

    // Linux probes the kernel before opening initrd, but defers layout and
    // relocation validation until after the initrd and command line checks.
    let mut record = KexecBootInfo::empty();
    let initrd = if flags & KEXEC_FILE_NO_INITRAMFS == 0 {
        let reader = VfsReader::open(initrd_fd)?;
        let mut pages = KexecPages::allocate(reader.size, ax_memory_addr::PAGE_SIZE_4K)?;
        read_initrd(&reader, pages.as_mut()).map_err(image_error)?;
        record.initrd = pages.range();
        record.initrd.len = reader.size;
        Some(pages)
    } else {
        None
    };
    read_cmdline(current, cmdline_len, cmdline_ptr, &mut record)?;
    let (pages, placement) = probe
        .prepare(|span, alignment| {
            // Preserve the boot mapping granule as well as every ELF alignment.
            let pages = KexecPages::allocate(span, alignment.max(2 << 20) as usize)
                .map_err(|_| ImageError::NoMemory)?;
            Ok((pages.range().start, pages))
        })
        .map_err(image_error)?;
    record.image = pages.range();
    record.entry = placement.entry;
    record.rela =
        someboot::boot_resources::PhysicalRange::new(placement.rela_start, placement.rela_len);
    let candidate = KexecImage::prepare(record, pages, initrd)?;
    let boxed = Box::try_new(candidate).map_err(|_| StarryError::NoMemory)?;
    slot.publish(LoadedImage::HotEntry(boxed));
    Ok(0)
}

/// Called after `reboot` has checked namespace authority and both magic values.
#[cfg(starry_kexec)]
pub(crate) fn sys_reboot_kexec(current: &UserTaskRef) -> StarryResult<isize> {
    let namespace = current.as_thread().active_pid_namespace();
    if !namespace.is_initial() {
        return Err(StarryError::InvalidInput);
    }
    let mut slot = SLOT.try_lock().ok_or(StarryError::ResourceBusy)?;
    let ImageSlot {
        ready,
        external_code,
    } = &mut *slot;
    let image = ready.as_mut().ok_or(StarryError::InvalidInput)?;
    check_admission(*external_code)?;
    // With only init in the syscall, no user task can create another task or
    // dirty a shared mapping during writeback. Kernel workers can still drain.
    if !namespace.has_only_init_task() {
        return Err(StarryError::ResourceBusy);
    }
    image.commit()
}

/// The executable lease stabilizes the source through the last segment read.
#[cfg(starry_kexec)]
struct VfsReader {
    file: Arc<File>,
    size: u64,
    _lease: ExecutableFile,
}

#[cfg(starry_kexec)]
impl VfsReader {
    fn open(fd: i32) -> StarryResult<Self> {
        let handle = get_file_like(fd)?;
        let flags = handle.open_flags();
        if flags & O_PATH != 0 || flags & O_ACCMODE == O_WRONLY {
            return Err(StarryError::BadFileDescriptor);
        }
        let file = File::from_file_like(&handle).map_err(|_| StarryError::InvalidInput)?;
        let location = file.inner().location();
        if location.node_type() != axfs_ng_vfs::NodeType::RegularFile {
            return Err(StarryError::InvalidInput);
        }
        let lease = ExecutableFile::acquire(location.clone())?;
        let size = location.len()?;
        if size == 0 {
            return Err(StarryError::InvalidInput);
        }
        if size > MAX_IMAGE_BYTES {
            return Err(Errno::EFBIG.into());
        }
        Ok(Self {
            file,
            size,
            _lease: lease,
        })
    }
}

#[cfg(starry_kexec)]
impl ImageReader for VfsReader {
    type Error = StarryError;

    fn file_size(&self) -> u64 {
        self.size
    }

    fn read_exact_at(&self, mut offset: u64, mut dst: &mut [u8]) -> StarryResult<()> {
        while !dst.is_empty() {
            let n = self.file.inner().read_at(&mut *dst, offset)?;
            if n == 0 {
                return Err(StarryError::MalformedExecutable);
            }
            offset += n as u64;
            dst = &mut dst[n..];
        }
        Ok(())
    }
}

#[cfg(starry_kexec)]
fn image_error(error: ImageError<StarryError>) -> StarryError {
    match error {
        ImageError::Read(error) => error,
        ImageError::NoMemory => StarryError::NoMemory,
        ImageError::Invalid(_) => StarryError::MalformedExecutable,
    }
}

#[cfg(starry_kexec)]
fn read_initrd<R: ImageReader>(reader: &R, pages: &mut [u8]) -> Result<(), ImageError<R::Error>> {
    let (payload, tail) = pages
        .split_at_mut_checked(reader.file_size() as usize)
        .ok_or(ImageError::NoMemory)?;
    reader.read_exact_at(0, payload).map_err(ImageError::Read)?;
    tail.fill(0);
    Ok(())
}

#[cfg(starry_kexec)]
fn read_cmdline(
    current: &UserTaskRef,
    len: usize,
    pointer: *const u8,
    record: &mut KexecBootInfo,
) -> StarryResult<()> {
    if len == 0 {
        return Ok(());
    }
    if len > kexec::MAX_CMDLINE + 1 {
        return Err(StarryError::InvalidInput);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| StarryError::NoMemory)?;
    bytes.resize(len, 0);
    VmBytes::new(current, pointer, len).read_exact(&mut bytes)?;
    if bytes.pop() != Some(0) {
        return Err(StarryError::InvalidInput);
    }
    record
        .set_cmdline(&bytes)
        .map_err(|_| StarryError::InvalidInput)
}

#[cfg(all(starry_kexec, test, axtest))]
mod tests {
    use super::*;

    #[axtest::axtest]
    fn module_activation_cannot_race_an_image_transaction() {
        let transaction = SLOT.try_lock().unwrap();
        assert!(matches!(
            admit_module_activation(),
            Err(StarryError::ResourceBusy)
        ));
        drop(transaction);
        assert!(SLOT.try_lock().is_some());
    }

    #[axtest::axtest]
    fn reads_exact_initrd_and_zeroes_only_the_tail() {
        let data = [0x5au8; 37];
        let mut page = [0xffu8; 4096];
        read_initrd(&data.as_slice(), &mut page).unwrap();
        assert_eq!(&page[..data.len()], &data);
        assert!(page[data.len()..].iter().all(|byte| *byte == 0));
        assert!(read_initrd(&data.as_slice(), &mut page[..data.len() - 1]).is_err());
    }
}
