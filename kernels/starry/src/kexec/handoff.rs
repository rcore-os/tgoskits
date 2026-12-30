//! Starry's page owners and the reversible preparation for a terminal handoff.

use core::num::NonZeroUsize;

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::PAGE_SIZE_4K;
use ax_plat::boot::{ExecutionSnapshot, PhysicalRange as ExecutionRange};
use someboot::{
    boot_resources::PhysicalRange,
    kexec::{self, KexecBootInfo, KexecError, Trampoline},
};

use crate::{StarryError, StarryResult};

pub(super) struct KexecImage {
    image: KexecPages,
    initrd: Option<KexecPages>,
    window: KexecPages,
    stub: KexecPages,
    trampoline: Trampoline,
    #[cfg(target_arch = "aarch64")]
    identity: ax_mm::KexecIdentityPage,
    record: KexecBootInfo,
}

impl KexecImage {
    pub(super) fn prepare(
        mut record: KexecBootInfo,
        image: KexecPages,
        initrd: Option<KexecPages>,
    ) -> StarryResult<Self> {
        let window = KexecPages::allocate(kexec::WINDOW_SIZE as u64, kexec::WINDOW_ALIGN)?;
        let mut stub = KexecPages::allocate(PAGE_SIZE_4K as u64, PAGE_SIZE_4K)?;
        let address = stub.segment.physical_start;
        let trampoline = Trampoline::prepare(stub.as_mut(), address.as_usize())
            .map_err(|_| StarryError::OperationNotSupported)?;
        #[cfg(target_arch = "aarch64")]
        let identity = ax_mm::prepare_kexec_identity_page(address)?;

        record.fdt = kexec::current_fdt_range().ok_or(StarryError::OperationNotSupported)?;
        let receipt = ax_plat::boot::reclaimed_initramfs()
            .map(|range| PhysicalRange::new(range.start, range.len));
        record
            .prepare_memory_map(window.range(), stub.range(), receipt)
            .map_err(record_error)?;
        Ok(Self {
            image,
            initrd,
            window,
            stub,
            trampoline,
            #[cfg(target_arch = "aarch64")]
            identity,
            record,
        })
    }

    /// The caller retains the exclusive image transaction and has excluded all
    /// other user tasks. Dropping the mount reservation reopens it on failure.
    pub(super) fn commit(&mut self) -> StarryResult<isize> {
        let filesystems = ax_fs_ng::prepare_filesystem_shutdown()?;
        let table = ax_mm::HandoffPageTable::prepare(self.stub.segment.physical_start)?;
        let mut snapshot =
            ax_runtime::handoff::prepare_uspace(&table).map_err(|_| StarryError::NoMemory)?;
        let mut protect = |range| snapshot.protect(range).map_err(|_| StarryError::NoMemory);
        let old = kexec::current_image_range();
        protect(ExecutionRange::new(old.start as u64, old.len() as u64))?;
        for page in [&self.stub, &self.window] {
            let range = page.range();
            protect(ExecutionRange::new(range.start, range.len))?;
        }
        #[cfg(target_arch = "aarch64")]
        self.identity.visit_table_frames(|frame, len| {
            protect(ExecutionRange::new(frame.as_usize() as u64, len as u64))
        })?;
        encode_snapshot(&self.record, &snapshot, self.window.as_mut()).map_err(record_error)?;

        // SAFETY: the sole init holds the image transaction, including module
        // exclusion. The same task, table and all page owners remain live until
        // transfer. Device shutdown runs after filesystem commit and before the
        // callback, with IRQs and preemption disabled at the terminal boundary.
        unsafe {
            ax_runtime::handoff::enter_uspace(table, filesystems, || {
                self.image.publish();
                if let Some(initrd) = &self.initrd {
                    initrd.publish();
                }
                self.window.publish();
                self.stub.publish();
                ax_cpu::cache::flush_icache_all();
                // AArch64 needs the private low-half identity translation in
                // TTBR0. RISC-V has already installed the unified terminal root.
                #[cfg(target_arch = "aarch64")]
                {
                    ax_cpu::mmu::write_user_page_table(self.identity.root());
                    ax_cpu::mmu::flush_tlb(None);
                }
                self.trampoline
                    .enter(self.record.entry, self.window.range().start);
            })
        }
    }
}

fn record_error(error: KexecError) -> StarryError {
    match error {
        KexecError::Capacity => StarryError::NoMemory,
        _ => StarryError::InvalidInput,
    }
}

/// A rejected snapshot must not modify the load-time map used by the next try.
fn encode_snapshot(
    original: &KexecBootInfo,
    snapshot: &ExecutionSnapshot,
    window: &mut [u8],
) -> Result<(), KexecError> {
    let mut ranges = [PhysicalRange::new(0, 0); kexec::MAX_RECLAIM_RANGES];
    let retired = ranges
        .get_mut(..snapshot.ranges().len())
        .ok_or(KexecError::Capacity)?;
    for (dst, src) in retired.iter_mut().zip(snapshot.ranges()) {
        *dst = PhysicalRange::new(src.start, src.len);
    }
    let mut record = original.clone();
    record.seal_memory_map(retired)?;
    record.encode(window)?;
    Ok(())
}

/// Contiguous, initialized pages kept private until the final transfer.
pub(super) struct KexecPages {
    _owner: OwnedPages,
    segment: PageSegment,
}

impl KexecPages {
    pub(super) fn allocate(bytes: u64, alignment: usize) -> StarryResult<Self> {
        let count = NonZeroUsize::new((bytes as usize).div_ceil(PAGE_SIZE_4K))
            .ok_or(StarryError::NoMemory)?;
        let request =
            PageRequest::contiguous(count, UsageKind::Global).with_physical_alignment(alignment);
        let mut pages = global_allocator()
            .allocate_pages(request)
            .map_err(|_| StarryError::NoMemory)?;
        let segment = pages.contiguous_segment().ok_or(StarryError::NoMemory)?;
        pages.zero();
        Ok(Self {
            _owner: pages,
            segment,
        })
    }

    pub(super) fn range(&self) -> PhysicalRange {
        PhysicalRange::new(
            self.segment.physical_start.as_usize() as u64,
            (self.segment.page_count.get() * PAGE_SIZE_4K) as u64,
        )
    }

    fn publish(&self) {
        let range =
            ax_cpu::cache::CacheRange::new(self.segment.virtual_start, self.range().len as usize)
                .expect("a live contiguous allocation has a nonempty cache range");
        // SAFETY: the image slot owns all these pages; no external writer or
        // overlapping mutable borrow remains when we publish the payload.
        unsafe { ax_cpu::cache::clean_dcache_range_to_pou(range) };
    }
}

impl AsMut<[u8]> for KexecPages {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: one live, zero-initialized allocation covers the entire
        // requested segment. Only its exclusive owner can obtain a slice.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.segment.virtual_start.as_mut_ptr(),
                self.range().len as usize,
            )
        }
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use someboot::kexec::{MAX_RECLAIM_RANGES, MapEntry, WINDOW_SIZE, map_kind};

    use super::*;

    #[axtest::axtest]
    fn fragmented_snapshot_can_retry_the_same_image() {
        let mut record = KexecBootInfo::empty();
        record.image = PhysicalRange::new(0x1000, 0x1000);
        record.entry = record.image.start;
        record.fdt = PhysicalRange::new(0x2000, 0x1000);
        // Fragment the lower extent, keeping the receiver's >8 MiB boot area intact.
        for (start, len, kind) in [
            (0x1000, 0x1000, map_kind::KIMAGE),
            (0x2000, 0x1000, map_kind::RESERVED),
            (0x3000, 0x100000, map_kind::FREE),
            (0x200000, 0x1000000, map_kind::FREE),
        ] {
            record
                .push_map(MapEntry {
                    start,
                    len,
                    kind,
                    reserved: 0,
                })
                .unwrap();
        }
        let snapshot = |count| {
            let mut snapshot = ExecutionSnapshot::new();
            for index in 0..count {
                snapshot
                    .protect(ExecutionRange::new(0x3000 + index as u64 * 0x2000, 0x1000))
                    .unwrap();
            }
            snapshot
        };
        let mut window = [0xa5; WINDOW_SIZE];
        assert_eq!(
            encode_snapshot(&record, &snapshot(MAX_RECLAIM_RANGES + 1), &mut window),
            Err(KexecError::Capacity)
        );
        assert!(window.iter().all(|&byte| byte == 0xa5));
        encode_snapshot(&record, &snapshot(MAX_RECLAIM_RANGES), &mut window).unwrap();
        let decoded = KexecBootInfo::decode(&window).unwrap();
        assert_eq!(decoded.reclaim_ranges().len(), MAX_RECLAIM_RANGES);
        assert!(record.reclaim_ranges().is_empty());
    }
}
