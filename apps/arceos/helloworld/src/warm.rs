//! Single-core warm-boot loader for the ArceOS QEMU test case.
//!
//! The target ELF is trusted test input built from `apps/arceos/warm_target`.
//! The loader formats a versioned record and jumps through an identity-mapped
//! trampoline only after the runtime has stopped device producers.

use core::num::NonZeroUsize;

use ax_alloc::{OwnedPages, PageRequest, PageSegment, UsageKind};
use ax_plat::boot::PhysicalRange as ExecutionRange;
use someboot::{
    boot_resources::PhysicalRange,
    kernel_image::{Architecture, probe_layout},
    kexec::{self, KexecBootInfo},
};

const PAGE_SIZE: usize = 4096;

struct TargetPages {
    pages: OwnedPages,
    segment: PageSegment,
}

impl AsMut<[u8]> for TargetPages {
    fn as_mut(&mut self) -> &mut [u8] {
        let bytes = self.segment.page_count.get() * PAGE_SIZE;
        // SAFETY: `OwnedPages::zero` initialized the complete requested extent,
        // and the owner gives this wrapper exclusive access until hand-off.
        unsafe { core::slice::from_raw_parts_mut(self.segment.virtual_start.as_mut_ptr(), bytes) }
    }
}

fn pages_mut(pages: &mut OwnedPages) -> &mut [u8] {
    let segment = segment(pages);
    let bytes = segment.page_count.get() * PAGE_SIZE;
    // SAFETY: the caller initialized the complete requested extent and the
    // owner gives this borrow exclusive access until hand-off.
    unsafe { core::slice::from_raw_parts_mut(segment.virtual_start.as_mut_ptr(), bytes) }
}

fn segment(pages: &OwnedPages) -> PageSegment {
    pages
        .contiguous_segment()
        .expect("warm boot allocations are physically contiguous")
}

fn range(pages: &OwnedPages) -> PhysicalRange {
    let segment = segment(pages);
    PhysicalRange::new(
        segment.physical_start.as_usize() as u64,
        (segment.page_count.get() * PAGE_SIZE) as u64,
    )
}

fn clean_cache(pages: &OwnedPages) {
    let segment = segment(pages);
    let bytes =
        ax_cpu::cache::CacheRange::new(segment.virtual_start, segment.page_count.get() * PAGE_SIZE)
            .unwrap();
    // SAFETY: the allocation is exclusively owned until the target takes over.
    unsafe { ax_cpu::cache::clean_dcache_range_to_pou(bytes) };
}

fn allocate(count: usize, alignment: usize) -> OwnedPages {
    let request = PageRequest::contiguous(
        NonZeroUsize::new(count).expect("warm boot requests a non-empty allocation"),
        UsageKind::Global,
    )
    .with_physical_alignment(alignment);
    ax_alloc::global_allocator()
        .allocate_pages(request)
        .expect("warm boot page allocation")
}

pub(super) fn run() {
    assert_eq!(ax_plat::power::cpu_num(), 1, "warm loader requires one CPU");
    let elf: &[u8] = include_bytes!(env!("WARM_ELF"));
    #[cfg(target_arch = "aarch64")]
    let arch = Architecture::Aarch64;
    #[cfg(target_arch = "riscv64")]
    let arch = Architecture::Riscv64;
    let (image, placement) = probe_layout(&elf, arch)
        .unwrap()
        .prepare(|span, align| {
            let mut pages = allocate(
                span.div_ceil(PAGE_SIZE as u64) as usize,
                align.max(2 << 20) as usize,
            );
            pages.zero();
            let segment = segment(&pages);
            Ok((
                segment.physical_start.as_usize() as u64,
                TargetPages { pages, segment },
            ))
        })
        .unwrap();

    let mut record = KexecBootInfo::empty();
    record.image = range(&image.pages);
    record.entry = placement.entry;
    record.rela = PhysicalRange::new(placement.rela_start, placement.rela_len);
    record.set_cmdline(b"warm=arceos").unwrap();
    record.fdt = kexec::current_fdt_range().expect("boot FDT range");

    let mut window = allocate(kexec::WINDOW_SIZE / PAGE_SIZE, kexec::WINDOW_ALIGN);
    window.zero();
    let jump = allocate(1, PAGE_SIZE);
    let start = kexec_trampoline as *const () as usize;
    let len = (__kexec_trampoline_end as *const () as usize)
        .checked_sub(start)
        .unwrap();
    assert!((1..=PAGE_SIZE).contains(&len));
    // SAFETY: the assembly places the end marker immediately after the code.
    let code = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
    let jump_segment = segment(&jump);
    // SAFETY: the allocation is exclusively owned and page-aligned; the copy
    // stays within the single requested page.
    unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), jump_segment.virtual_start.as_mut_ptr(), len);
    }
    let stub = range(&jump);
    let slot = range(&window);
    let stub_paddr = jump_segment.physical_start;
    record.prepare_memory_map(slot, stub, None).unwrap();

    let table = ax_mm::HandoffPageTable::prepare(stub_paddr).unwrap();
    #[cfg(target_arch = "aarch64")]
    let identity = ax_mm::prepare_kexec_identity_page(stub_paddr).unwrap();

    println!("WARM_LOADER_READY");
    // SAFETY: the single test task owns the image, window and trampoline; the
    // runtime has no other producer or DMA-capable device on this machine.
    unsafe {
        ax_runtime::handoff::enter(move |mut snapshot| {
            let old = kexec::current_image_range();
            snapshot
                .protect(ExecutionRange::new(old.start as u64, old.len() as u64))
                .expect("snapshot image");
            snapshot
                .protect(ExecutionRange::new(stub.start, stub.len))
                .expect("snapshot trampoline");
            snapshot
                .protect(ExecutionRange::new(slot.start, slot.len))
                .expect("snapshot window");
            table
                .visit_table_frames(|addr, len| {
                    snapshot
                        .protect(ExecutionRange::new(addr.as_usize() as u64, len as u64))
                        .map_err(|_| ())
                })
                .expect("snapshot private page table");
            #[cfg(target_arch = "aarch64")]
            identity
                .visit_table_frames(|addr, len| {
                    snapshot
                        .protect(ExecutionRange::new(addr.as_usize() as u64, len as u64))
                        .map_err(|_| ())
                })
                .expect("snapshot identity page table");

            let mut ranges = [PhysicalRange::new(0, 0); kexec::MAX_RECLAIM_RANGES];
            let retired = ranges
                .get_mut(..snapshot.ranges().len())
                .expect("too many retired ranges");
            for (dest, source) in retired.iter_mut().zip(snapshot.ranges()) {
                *dest = PhysicalRange::new(source.start, source.len);
            }
            record.seal_memory_map(retired).expect("seal memory map");
            record
                .encode(pages_mut(&mut window))
                .expect("encode record");

            clean_cache(&image.pages);
            clean_cache(&window);
            clean_cache(&jump);
            ax_cpu::cache::flush_icache_all();

            // SAFETY: the terminal root retains this task and all code until
            // the copied trampoline disables translation and enters the target.
            table.install();
            #[cfg(target_arch = "aarch64")]
            {
                ax_cpu::mmu::write_user_page_table(identity.root());
                ax_cpu::mmu::flush_tlb(None);
                let branch: extern "C" fn(usize, usize) -> ! =
                    core::mem::transmute(stub_paddr.as_usize());
                branch(record.entry as usize, slot.start as usize);
            }
            #[cfg(target_arch = "riscv64")]
            {
                let branch: extern "C" fn(usize, usize, usize) -> ! =
                    core::mem::transmute(stub_paddr.as_usize());
                branch(
                    record.entry as usize,
                    slot.start as usize,
                    someboot::smp::cpu_idx_to_id(0).unwrap(),
                );
            }
        })
    }
}

unsafe extern "C" {
    fn __kexec_trampoline_end();
}

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
unsafe extern "C" fn kexec_trampoline(_entry: usize, _boot_info: usize, _hart: usize) -> ! {
    core::arch::naked_asm!(
        // Runs at its identity address with the old kernel page table still
        // active, then drops translation in place and enters the physical
        // target. a0 = entry, a1 = boot info, a2 = hart ID.
        "csrci sstatus, 2",
        "csrw sie, zero",
        "mv t0, a0",
        "mv a0, a2",
        "csrw satp, zero",
        "sfence.vma zero, zero",
        "jr t0",
        ".global __kexec_trampoline_end",
        "__kexec_trampoline_end:",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn kexec_trampoline(_entry: usize, _boot_info: usize) -> ! {
    core::arch::naked_asm!(
        // x0 = entry, x1 = boot info. Disable translation in place at the
        // identity address, then branch to the physical target.
        "msr daifset, #0xf",
        "mov x9, x0",
        "mov x0, x1",
        "mrs x10, sctlr_el1",
        "bic x10, x10, #(1 << 0)",
        "bic x10, x10, #(1 << 2)",
        "bic x10, x10, #(1 << 12)",
        "msr sctlr_el1, x10",
        "isb",
        "ic iallu",
        "dsb sy",
        "br x9",
        ".global __kexec_trampoline_end",
        "__kexec_trampoline_end:",
    )
}
