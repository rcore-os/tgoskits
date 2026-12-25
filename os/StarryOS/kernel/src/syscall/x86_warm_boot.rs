//! Opt-in single-CPU x86 Q35 warm boot with an isolated memory bank.
use alloc::vec::Vec;
use core::{
    arch::asm,
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_alloc::{OwnedPages, PageRequest, UsageKind, global_allocator};
use ax_fs_ng::vfs::ExecutableFile;
use ax_hal::mem::{PhysAddr, phys_to_virt};
use ax_io::Read;
use linux_raw_sys::general::{O_ACCMODE, O_PATH, O_WRONLY};
use someboot::{
    boot_resources::PhysicalRange,
    handoff::{X86WarmHandoff, protocol::HandoffRecord},
    kernel_image::{InvalidImage, probe_x86_acpi},
};

use crate::{
    Errno, StarryError, StarryResult,
    file::{File, get_file_like},
    mm::VmBytes,
    sync::RawSpinLock,
    task::UserTaskRef,
};

const UNLOAD: u64 = 1;
const NO_INITRAMFS: u64 = 4;
const LARGE: usize = 256 << 20;
const SMALL: usize = 64 << 20;
const TARGET: usize = 2 << 20;

static BUSY: AtomicBool = AtomicBool::new(false);
static READY: RawSpinLock<Option<Prepared>> = RawSpinLock::new(None);

struct Transaction;
impl Transaction {
    fn begin(current: &UserTaskRef) -> StarryResult<Self> {
        let t = current.as_thread();
        if !t.cred().has_cap_sys_boot() || t.active_pid_namespace().parent().is_some() {
            return Err(StarryError::from(Errno::EPERM));
        }
        BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| StarryError::from(Errno::EBUSY))?;
        Ok(Self)
    }
}
impl Drop for Transaction {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

struct Prepared {
    pages: OwnedPages,
    plan: X86WarmHandoff,
    pa: usize,
    va: usize,
}

// In this experiment the file and the optional archive are both copied at load time.
// Read at explicit offsets so the caller retains its original file position.
fn copy_file(fd: i32, dest: &mut [u8]) -> StarryResult<usize> {
    let handle = get_file_like(fd)?;
    let flags = handle.open_flags();
    if flags & O_PATH != 0 || flags & O_ACCMODE == O_WRONLY {
        return Err(StarryError::from(Errno::EBADF));
    }
    let file = File::from_file_like(&handle).map_err(|_| StarryError::InvalidInput)?;
    let node = file.inner().location();
    if node.node_type() != axfs_ng_vfs::NodeType::RegularFile {
        return Err(StarryError::InvalidInput);
    }
    let _lease = ExecutableFile::acquire(node.clone())?;
    let size = usize::try_from(node.len()?).map_err(|_| StarryError::from(Errno::EFBIG))?;
    if size == 0 {
        return Err(StarryError::InvalidInput);
    }
    if size > dest.len() {
        return Err(StarryError::from(Errno::EFBIG));
    }
    let mut off = 0;
    while off < size {
        let end = size.min(off + 65536);
        let n = file.inner().read_at(&mut dest[off..end], off as u64)?;
        if n == 0 {
            return Err(StarryError::UnexpectedEof);
        }
        off += n;
    }
    Ok(size)
}

fn load(
    current: &UserTaskRef,
    kfd: i32,
    ifd: i32,
    len: usize,
    ptr: *const u8,
    flags: u64,
) -> StarryResult<Prepared> {
    if len > 4096 {
        return Err(StarryError::InvalidInput);
    }
    // Reserve the entire destination independently of the current image.
    let mut pages = [LARGE, SMALL]
        .into_iter()
        .find_map(|bytes| {
            global_allocator()
                .allocate_pages(
                    PageRequest::contiguous(NonZeroUsize::new(bytes / 4096)?, UsageKind::VirtMem)
                        .with_physical_alignment(TARGET)
                        .within(ax_memory_addr::PhysAddrRange::new(
                            PhysAddr::from_usize(TARGET),
                            PhysAddr::from_usize(0x8000_0000),
                        )),
                )
                .ok()
        })
        .ok_or(StarryError::NoMemory)?;
    let capacity = pages.requested_pages() * 4096;
    let (archive, source) = if capacity == LARGE {
        (64 << 20, 96 << 20)
    } else {
        (24 << 20, 32 << 20)
    };
    pages.zero();
    let seg = pages.contiguous_segment().ok_or(StarryError::BadState)?;
    let pa = seg.physical_start.as_usize();
    let va = seg.virtual_start.as_usize();
    if !pa.is_multiple_of(TARGET) || pa < TARGET || pa > 0x8000_0000 - capacity {
        return Err(StarryError::NoMemory);
    }
    // SAFETY: the bank was exclusively acquired and zeroed. Its three extents do not overlap.
    let snapshot =
        unsafe { core::slice::from_raw_parts_mut((va + source) as *mut u8, capacity - source) };
    let size = copy_file(kfd, snapshot)?;
    let init_len = if flags & NO_INITRAMFS != 0 {
        0
    } else {
        // SAFETY: this range ends exactly where the snapshot begins.
        let dst =
            unsafe { core::slice::from_raw_parts_mut((va + archive) as *mut u8, source - archive) };
        copy_file(ifd, dst)?
    };
    let mut args = Vec::<u8>::new();
    if len != 0 {
        args.try_reserve_exact(len)
            .map_err(|_| StarryError::NoMemory)?;
        args.resize(len, 0);
        let got = VmBytes::new(current, ptr, len).read(&mut args)?;
        if got != len {
            return Err(StarryError::from(Errno::EFAULT));
        }
        if args.pop() != Some(0) || !args.iter().all(|c| (0x20..=0x7e).contains(c)) {
            return Err(StarryError::InvalidInput);
        }
    }
    let invalid = || StarryError::from(Errno::ENOEXEC);
    let input = &snapshot[..size];
    let probe = probe_x86_acpi(&input).map_err(|_| invalid())?;
    let (image, placement) = probe
        .prepare(|span, align| {
            let start = (pa + TARGET) as u64;
            if span == 0 || span > (archive - TARGET) as u64 || !start.is_multiple_of(align) {
                return Err(InvalidImage::Placement.into());
            }
            // SAFETY: the ELF destination is disjoint from snapshot, initrd,
            // transition pages and record, and lies inside the owned bank.
            Ok((start, unsafe {
                core::slice::from_raw_parts_mut((va + TARGET) as *mut u8, span as usize)
            }))
        })
        .map_err(|_| invalid())?;
    let kernel = PhysicalRange::new((pa + TARGET) as u64, image.len() as u64);
    let archive = PhysicalRange::new((pa + archive) as u64, init_len as u64);
    let cmdline = core::str::from_utf8(&args).map_err(|_| StarryError::InvalidInput)?;
    const {
        assert!(size_of::<HandoffRecord>() <= 65536);
    }
    // SAFETY: zeroed, aligned record storage at 64 KiB is outside all payloads
    // and the first six table pages. Every field admits an all-zero bit pattern.
    let record = unsafe { &mut *((va + 65536) as *mut HandoffRecord) };
    // SAFETY: this opt-in configuration targets Q35/OVMF. The contiguous
    // lease covers the entire record, stack and image until final transfer.
    let plan = unsafe {
        X86WarmHandoff::prepare_q35(
            record,
            PhysicalRange::new(pa as u64, capacity as u64),
            kernel,
            archive,
            cmdline,
            placement.entry,
        )
    }
    .map_err(|_| invalid())?;
    Ok(Prepared {
        pages,
        plan,
        pa,
        va,
    })
}

pub(super) fn file_load(
    current: &UserTaskRef,
    kfd: i32,
    ifd: i32,
    len: usize,
    ptr: *const u8,
    flags: u64,
) -> StarryResult<isize> {
    let _transaction = Transaction::begin(current)?;
    if flags & !0x3f != 0 {
        return Err(StarryError::InvalidInput);
    }
    if flags & !(UNLOAD | NO_INITRAMFS) != 0 {
        return Err(StarryError::from(Errno::EOPNOTSUPP));
    }
    let next = if flags & UNLOAD != 0 {
        None
    } else {
        Some(load(current, kfd, ifd, len, ptr, flags)?)
    };
    // Swap only a fully checked image. Drop retired pages outside the IRQ guard.
    let prior = core::mem::replace(&mut *READY.lock_irqsave(), next);
    drop(prior);
    Ok(0)
}

pub(super) fn execute(current: &UserTaskRef) -> StarryResult<isize> {
    let _transaction = Transaction::begin(current)?;
    if READY.lock_irqsave().is_none() {
        return Err(StarryError::InvalidInput);
    }
    if !current.as_thread().active_pid_namespace().only_kexec_init() {
        return Err(StarryError::from(Errno::EBUSY));
    }
    if !ax_runtime::handoff::userspace_handoff_supported() {
        return Err(StarryError::from(Errno::EOPNOTSUPP));
    }
    let mut slot = READY.lock_irqsave();
    let candidate = slot.as_ref().ok_or(StarryError::InvalidInput)?;
    let root = candidate.pa;
    let va = candidate.va;
    let cr4: usize;
    // SAFETY: read only the current CPU's control state for the four-level check.
    unsafe {
        asm!("mov {}, cr4",out(reg)cr4,options(nostack,nomem));
    }
    if cr4 & ((1 << 12) | (1 << 17)) != 0 {
        return Err(StarryError::from(Errno::EOPNOTSUPP));
    }
    // SAFETY: the first four pages of the pinned, aligned bank are dedicated
    // to a four-level identity map of the low 2 GiB. No other view survives.
    let pt = unsafe { core::slice::from_raw_parts_mut(va as *mut usize, 4 * 512) };
    pt.fill(0);
    pt[0] = (root + 4096) | 3;
    for g in 0..2 {
        pt[512 + g] = (root + 8192 + 4096 * g) | 3;
        for i in 0..512 {
            pt[1024 + 512 * g + i] = (g << 30) | (i << 21) | 0x83;
        }
    }
    let Prepared { pages, plan, .. } = slot.take().ok_or(StarryError::InvalidInput)?;
    drop(slot);
    // SAFETY: only the initial user task remains and the device profile was
    // checked before removing the fully validated candidate from the slot.
    unsafe {
        ax_runtime::handoff::enter_userspace(move || {
            let old: usize;
            asm!("mov {}, cr3",out(reg)old,options(nostack,nomem));
            let current = phys_to_virt(PhysAddr::from(old & 0x000f_ffff_ffff_f000)).as_usize();
            // The runtime has stopped IRQs and scheduling. Keep the live upper
            // half (including this stack) until the receiver takes over.
            core::ptr::copy_nonoverlapping(
                (current as *const usize).add(256),
                (va as *mut usize).add(256),
                256,
            );
            core::mem::forget(pages);
            asm!("mov rax, cr4","and rax, -129","mov cr4, rax","mov cr3, {}",in(reg)root,out("rax") _,options(nostack));
            plan.enter()
        })
    }
}
