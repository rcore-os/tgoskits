//! Physically contiguous 4 KiB-aligned page allocations backing hardware VMCB/VMCS
//! structures, `kvm_run` shared mmap arenas, and nested page tables.

use core::{num::NonZeroUsize, ptr::NonNull};

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind, global_allocator};
use ax_cpu::virtualization::{ControlMemory, StateMemory};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use ax_runtime::hal::mem::phys_to_virt;
use bytemuck::Zeroable;
use kvm_uapi::{KVM_PIO_PAGE_OFFSET, KVM_VCPU_MMAP_PAGES, KvmRun};
use page_table_generic::FrameAllocator;

use crate::{StarryError, StarryResult};

/// Exclusively owned, zero-initialized, physically contiguous 4 KiB pages from
/// the linear mapping region.
pub(crate) struct KvmControlPages {
    _pages: OwnedPages,
    vaddr: NonNull<u8>,
    paddr: PhysAddr,
    byte_len: usize,
}

// SAFETY: `KvmControlPages` exclusively owns its linear-map `OwnedPages` allocation;
// no CPU-local pointers are stored, so moving or sharing `&KvmControlPages` across
// kernel threads is sound.
unsafe impl Send for KvmControlPages {}
// SAFETY: Shared references only read immutable address/length metadata.
unsafe impl Sync for KvmControlPages {}

impl KvmControlPages {
    /// Allocates and zeroes `num_pages` physically contiguous 4 KiB frames.
    pub(crate) fn alloc(num_pages: usize) -> StarryResult<Self> {
        let count = NonZeroUsize::new(num_pages).ok_or(StarryError::InvalidInput)?;
        let byte_len = num_pages
            .checked_mul(PAGE_SIZE_4K)
            .ok_or(StarryError::InvalidInput)?;
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(count, UsageKind::VirtMem))
            .map_err(|_| StarryError::NoMemory)?;
        pages.zero();
        let segment = pages.contiguous_segment().ok_or(StarryError::NoMemory)?;
        let vaddr =
            NonNull::new(segment.virtual_start.as_mut_ptr()).ok_or(StarryError::NoMemory)?;
        let paddr = segment.physical_start;
        Ok(Self {
            _pages: pages,
            vaddr,
            paddr,
            byte_len,
        })
    }

    pub(crate) fn byte_size(&self) -> usize {
        self.byte_len
    }

    pub(crate) fn phys_range(&self) -> PhysAddrRange {
        PhysAddrRange::from_start_size(self.paddr, self.byte_len)
    }

    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.vaddr.as_ptr()
    }
}

// SAFETY: `vaddr` and `byte_size()` describe one exclusively owned, zero-initialized,
// linear-mapped allocation that remains stable and valid until `_pages` drops (and
// remains permanently valid if forgotten via `core::mem::forget`).
unsafe impl StateMemory for KvmControlPages {
    fn virtual_address(&self) -> NonNull<u8> {
        self.vaddr
    }

    fn byte_len(&self) -> usize {
        self.byte_size()
    }
}

// SAFETY: `PageRequest::contiguous` draws from the direct linear map, so `paddr`
// names the exact physically contiguous write-back RAM backing `[vaddr, vaddr + byte_len())`.
unsafe impl ControlMemory for KvmControlPages {
    fn physical_address(&self) -> PhysAddr {
        self.paddr
    }
}

/// Shared 3-page (`12 KiB`) `vcpu_fd` `mmap` arena holding `KvmRun` (page 0) and
/// the PIO transfer buffer (page 1).
///
/// Userspace maps these pages concurrently via `mmap(vcpu_fd)`. To uphold Rust's
/// aliasing rules (`rust-unsafe-safety`), kernel code never forms long-lived `&KvmRun`
/// or `&mut KvmRun` references across guest execution or blocking points; instead it
/// reads and writes snapshots through raw pointers while holding `KvmVcpu::exec_lock`.
pub(crate) struct KvmRunArena {
    pages: KvmControlPages,
}

impl KvmRunArena {
    pub(crate) fn new() -> StarryResult<Self> {
        Ok(Self {
            pages: KvmControlPages::alloc(KVM_VCPU_MMAP_PAGES)?,
        })
    }

    pub(crate) fn phys_range(&self) -> PhysAddrRange {
        self.pages.phys_range()
    }

    /// Reads a snapshot of the `KvmRun` header/control page.
    pub(crate) fn read_run(&self) -> KvmRun {
        let mut out = KvmRun::zeroed();
        // SAFETY: `pages` is `3 * 4096` bytes (`>= size_of::<KvmRun>() == 2352`).
        // Byte-wise volatile copy avoids creating a Rust reference to memory shared with userspace.
        unsafe {
            let src = self.pages.as_ptr();
            let dst = bytemuck::bytes_of_mut(&mut out).as_mut_ptr();
            for i in 0..core::mem::size_of::<KvmRun>() {
                dst.add(i).write(src.add(i).read_volatile());
            }
        }
        out
    }

    /// Publishes an updated `KvmRun` snapshot to page 0 without clobbering
    /// userspace-owned input fields at bytes `0..8` (`request_interrupt_window`
    /// at offset `0` and `immediate_exit` at offset `1`, which sibling QEMU
    /// threads or `SIG_IPI` handlers may set asynchronously while `KVM_RUN`
    /// executes).
    pub(crate) fn write_run(&self, run: &KvmRun) {
        // SAFETY: `pages` is `3 * 4096` bytes; volatile byte writes from offset 8
        // safely publish kernel output fields and `kvm_dirty_regs` to userspace mmap.
        unsafe {
            let src = bytemuck::bytes_of(run).as_ptr();
            let dst = self.pages.as_ptr();
            for i in 8..core::mem::size_of::<KvmRun>() {
                dst.add(i).write_volatile(src.add(i).read());
            }
        }
    }

    /// Reads `immediate_exit` (`offset 1`) without copying the full 2352-byte `KvmRun`.
    pub(crate) fn immediate_exit(&self) -> bool {
        // SAFETY: offset 1 lies within page 0 of `pages`.
        unsafe { self.pages.as_ptr().add(1).read_volatile() != 0 }
    }

    /// Reads `len` bytes from the PIO data page (page 1, `offset 4096 + rel_off`).
    pub(crate) fn read_pio_data(&self, rel_off: usize, dst: &mut [u8]) -> StarryResult {
        let base = KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K;
        let start = base.checked_add(rel_off).ok_or(StarryError::InvalidInput)?;
        let end = start
            .checked_add(dst.len())
            .ok_or(StarryError::InvalidInput)?;
        if end > self.pages.byte_size() {
            return Err(StarryError::InvalidInput);
        }
        // SAFETY: `[start, end)` is verified in-bounds of `pages`.
        unsafe {
            let ptr = self.pages.as_ptr().add(start);
            for (i, slot) in dst.iter_mut().enumerate() {
                *slot = ptr.add(i).read_volatile();
            }
        }
        Ok(())
    }

    /// Writes `src` into the PIO data page (page 1, `offset 4096 + rel_off`).
    pub(crate) fn write_pio_data(&self, rel_off: usize, src: &[u8]) -> StarryResult {
        let base = KVM_PIO_PAGE_OFFSET * PAGE_SIZE_4K;
        let start = base.checked_add(rel_off).ok_or(StarryError::InvalidInput)?;
        let end = start
            .checked_add(src.len())
            .ok_or(StarryError::InvalidInput)?;
        if end > self.pages.byte_size() {
            return Err(StarryError::InvalidInput);
        }
        // SAFETY: `[start, end)` is verified in-bounds of `pages`.
        unsafe {
            let ptr = self.pages.as_ptr().add(start);
            for (i, &byte) in src.iter().enumerate() {
                ptr.add(i).write_volatile(byte);
            }
        }
        Ok(())
    }
}

/// Frame allocator used by `page_table_generic::PageTable` to allocate intermediate
/// AMD NPT and Intel EPT directory frames.
#[derive(Clone, Copy, Default)]
pub(crate) struct KvmNestedFrameAllocator;

impl FrameAllocator for KvmNestedFrameAllocator {
    fn alloc_frame(&self) -> Option<PhysAddr> {
        let mut pages = global_allocator()
            .allocate_pages(PageRequest::contiguous(
                NonZeroUsize::MIN,
                UsageKind::PageTable,
            ))
            .ok()?;
        pages.zero();
        let segment = pages.into_raw_contiguous().ok()?;
        Some(segment.physical_start)
    }

    fn dealloc_frame(&self, frame: PhysAddr) {
        let segment = PageSegment {
            physical_start: frame,
            virtual_start: phys_to_virt(frame),
            page_count: NonZeroUsize::MIN,
        };
        // SAFETY: `frame` is the physical start of a one-page contiguous block
        // transferred by `alloc_frame` on `global_allocator()` with `UsageKind::PageTable`,
        // `phys_to_virt(frame)` restores its direct-map virtual start, and
        // `page_table_generic::PageTable` only calls `dealloc_frame` after unlinking
        // or tearing down the intermediate directory frame so no active translation
        // still references it.
        unsafe {
            global_allocator().release_raw_contiguous(segment, UsageKind::PageTable);
        }
    }

    fn phys_to_virt(&self, paddr: PhysAddr) -> *mut u8 {
        phys_to_virt(paddr).as_mut_ptr()
    }
}
