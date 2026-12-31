//! Linux `kexec_load(2)` segment staging and MMU-off relocation handoff.

use alloc::vec::Vec;
use core::{mem::size_of, num::NonZeroUsize};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_io::Read;
use ax_memory_addr::PAGE_SIZE_4K;
use someboot::kexec::RelocateTrampoline;

use super::plan::{
    KexecSegment, LoadArgError, SegmentError, StageError, StagedPlan, StagingPage,
    StagingPageAllocator, stage_segments, validate_load_args, validate_segments,
    writable_ram_ranges,
};
use crate::{Errno, StarryError, StarryResult, mm::VmBytes, task::UserTaskRef};

#[cfg(target_arch = "aarch64")]
const NATIVE_KEXEC_ARCH: u64 = super::plan::KEXEC_ARCH_AARCH64;
#[cfg(target_arch = "riscv64")]
const NATIVE_KEXEC_ARCH: u64 = super::plan::KEXEC_ARCH_RISCV;

struct AllocatedPage {
    _owner: OwnedPages,
    segment: PageSegment,
}

impl AllocatedPage {
    fn allocate_zeroed() -> Option<Self> {
        let request = PageRequest::contiguous(NonZeroUsize::MIN, UsageKind::Global);
        let mut pages = global_allocator().allocate_pages(request).ok()?;
        let segment = pages.contiguous_segment()?;
        pages.zero();
        Some(Self {
            _owner: pages,
            segment,
        })
    }

    fn publish_to_poc(&self) {
        #[cfg(target_arch = "aarch64")]
        {
            let range = ax_cpu::cache::CacheRange::new(self.segment.virtual_start, PAGE_SIZE_4K)
                .expect("a live 4 KiB kexec page has a nonempty cache range");
            // SAFETY: `RawKexecImage` exclusively owns this mapped page and no
            // other writer remains during the terminal handoff callback.
            unsafe {
                ax_cpu::cache::maintain_dcache_to_poc(
                    ax_cpu::cache::DataCacheOperation::CleanInvalidate,
                    range,
                );
            }
        }
    }
}

impl StagingPage for AllocatedPage {
    fn paddr(&self) -> u64 {
        self.segment.physical_start.as_usize() as u64
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: one live, zero-initialized 4 KiB page owned exclusively by `self`.
        unsafe { core::slice::from_raw_parts(self.segment.virtual_start.as_ptr(), PAGE_SIZE_4K) }
    }

    fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: one live, zero-initialized 4 KiB page owned exclusively by `self`.
        unsafe {
            core::slice::from_raw_parts_mut(self.segment.virtual_start.as_mut_ptr(), PAGE_SIZE_4K)
        }
    }
}

struct KernelPageAllocator;

impl StagingPageAllocator for KernelPageAllocator {
    type Page = AllocatedPage;

    fn alloc_zeroed_page(&mut self) -> Option<Self::Page> {
        AllocatedPage::allocate_zeroed()
    }
}

pub(super) struct RawKexecImage {
    plan: StagedPlan<AllocatedPage>,
    trampoline: RelocateTrampoline,
    #[cfg(target_arch = "aarch64")]
    identity: ax_mm::KexecIdentityPage,
    entry: u64,
    fdt_addr: u64,
}

impl RawKexecImage {
    pub(super) fn prepare(
        current: &UserTaskRef,
        entry: u64,
        segments: &[KexecSegment],
    ) -> StarryResult<Self> {
        let ram_ranges = writable_ram_ranges(ax_plat::mem::phys_memory_regions());
        let total_ram_pages = (ax_plat::mem::total_ram_size() / PAGE_SIZE_4K) as u64;
        validate_segments(segments, &ram_ranges, total_ram_pages).map_err(|error| match error {
            SegmentError::AddrNotAvailable => Errno::EADDRNOTAVAIL.into(),
            SegmentError::InvalidInput => StarryError::InvalidInput,
        })?;

        let fdt_addr = find_arch_fdt_segment(current, segments)?;

        let mut allocator = KernelPageAllocator;
        let mut plan = stage_segments(&mut allocator, segments, |seg_idx, page_offset, dst| {
            let seg = segments[seg_idx];
            if page_offset < seg.bufsz {
                let uchunk = (seg.bufsz - page_offset).min(PAGE_SIZE_4K);
                let src_addr = seg
                    .buf
                    .checked_add(page_offset)
                    .ok_or(StarryError::BadAddress)?;
                VmBytes::new(current, src_addr as *const u8, uchunk)
                    .read_exact(&mut dst[..uchunk])?;
            }
            Ok(())
        })
        .map_err(|error| match error {
            StageError::NoMemory => StarryError::NoMemory,
            StageError::Fill(err) => err,
        })?;

        let trampoline_paddr = plan.control_page.segment.physical_start;
        let trampoline = RelocateTrampoline::prepare(
            plan.control_page.as_bytes_mut(),
            trampoline_paddr.as_usize(),
        )
        .map_err(|_| StarryError::OperationNotSupported)?;
        #[cfg(target_arch = "aarch64")]
        let identity = ax_mm::prepare_kexec_identity_page(trampoline_paddr)?;

        Ok(Self {
            plan,
            trampoline,
            #[cfg(target_arch = "aarch64")]
            identity,
            entry,
            fdt_addr,
        })
    }

    /// Commits filesystem shutdown, quiesces devices, publishes all staged
    /// pages, and enters the MMU-off relocation trampoline. Never returns on
    /// success.
    pub(super) fn commit(&mut self) -> StarryResult<isize> {
        let filesystems = ax_fs_ng::prepare_filesystem_shutdown()?;
        let table =
            ax_mm::HandoffPageTable::prepare(self.plan.control_page.segment.physical_start)?;

        // SAFETY: the sole init holds the exclusive image transaction, including
        // module exclusion. All staged pages, descriptor pages, and the
        // trampoline page remain live until transfer, and the conflict-free
        // staging invariant guarantees none of the copy-source, descriptor, or
        // trampoline frames overlap any copy destination.
        unsafe {
            ax_runtime::handoff::enter_uspace(table, filesystems, || {
                for page in &self.plan.segment_pages {
                    page.publish_to_poc();
                }
                for page in &self.plan.indirection_pages {
                    page.publish_to_poc();
                }
                self.plan.control_page.publish_to_poc();
                ax_cpu::cache::flush_icache_all();
                #[cfg(target_arch = "aarch64")]
                {
                    ax_cpu::mmu::write_user_page_table(self.identity.root());
                    ax_cpu::mmu::flush_tlb(None);
                }
                self.trampoline
                    .enter(self.plan.indirection_head, self.entry, self.fdt_addr);
            })
        }
    }
}

pub(super) fn check_load_args(nr_segments: usize, flags: u64) -> StarryResult<()> {
    validate_load_args(nr_segments, flags, NATIVE_KEXEC_ARCH).map_err(|error| match error {
        LoadArgError::InvalidInput => StarryError::InvalidInput,
        LoadArgError::Unsupported => StarryError::OperationNotSupported,
    })
}

pub(super) fn copy_segments_from_user(
    current: &UserTaskRef,
    nr_segments: usize,
    segments_ptr: *const u8,
) -> StarryResult<Vec<KexecSegment>> {
    if nr_segments == 0 {
        return Ok(Vec::new());
    }
    let byte_len = nr_segments
        .checked_mul(size_of::<KexecSegment>())
        .ok_or(StarryError::InvalidInput)?;
    let mut raw = Vec::new();
    raw.try_reserve_exact(byte_len)
        .map_err(|_| StarryError::NoMemory)?;
    raw.resize(byte_len, 0);
    VmBytes::new(current, segments_ptr, byte_len).read_exact(&mut raw)?;

    let mut segments = Vec::new();
    segments
        .try_reserve_exact(nr_segments)
        .map_err(|_| StarryError::NoMemory)?;
    for chunk in raw.as_chunks::<{ size_of::<KexecSegment>() }>().0 {
        let field = |offset: usize| {
            usize::from_ne_bytes(
                chunk[offset..offset + size_of::<usize>()]
                    .try_into()
                    .unwrap(),
            )
        };
        segments.push(KexecSegment {
            buf: field(0),
            bufsz: field(size_of::<usize>()),
            mem: field(2 * size_of::<usize>()),
            memsz: field(3 * size_of::<usize>()),
        });
    }
    Ok(segments)
}

#[cfg(target_arch = "riscv64")]
fn find_arch_fdt_segment(current: &UserTaskRef, segments: &[KexecSegment]) -> StarryResult<u64> {
    use super::plan::{FDT_HEADER_SIZE, is_valid_fdt_header};

    // Mirrors Linux 7.2.10 arch/riscv/kernel/machine_kexec.c machine_kexec_prepare():
    // scan segments in order for a valid FDT header and fail with EINVAL if absent.
    for seg in segments {
        if seg.memsz <= FDT_HEADER_SIZE || seg.buf == 0 || seg.bufsz < FDT_HEADER_SIZE {
            continue;
        }
        let mut header = [0u8; FDT_HEADER_SIZE];
        if VmBytes::new(current, seg.buf as *const u8, FDT_HEADER_SIZE)
            .read_exact(&mut header)
            .is_err()
        {
            continue;
        }
        if is_valid_fdt_header(&header) {
            return Ok(seg.mem as u64);
        }
    }
    Err(StarryError::InvalidInput)
}

#[cfg(target_arch = "aarch64")]
fn find_arch_fdt_segment(_current: &UserTaskRef, _segments: &[KexecSegment]) -> StarryResult<u64> {
    // Linux AArch64 kexec_load leaves `dtb_mem = 0`; userspace (e.g. kexec-tools
    // purgatory) supplies the DTB address to the target kernel.
    Ok(0)
}
