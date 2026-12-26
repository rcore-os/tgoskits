//! Single-core ArceOS execution of trusted, build-time embedded modules only.

use core::{hint::black_box, mem::transmute, slice};

use ax_hal::{
    cpu::cache::{CacheRange, clean_dcache_range_to_pou, flush_icache_all},
    mem::{VirtAddr, VirtAddrRange},
    paging::MappingFlags as Flags,
};
use ax_mm::kernel_aspace;

use crate::{
    benchmark::Module,
    image::{Image, PAGE},
};

type Entry = unsafe extern "C" fn() -> *const u8;
type Initialize = unsafe extern "C" fn(u32, u32) -> u64;
type Shutdown = unsafe extern "C" fn();

/// Owns all module pages from initial RW/NX allocation through shutdown.
pub struct Loaded {
    start: VirtAddr,
    size: usize,
    entry: usize,
    relocations: usize,
    shutdown: Option<Shutdown>,
}

impl Loaded {
    fn allocate(image: &Image<'_>) -> Result<Self, &'static str> {
        let mut space = kernel_aspace().lock_irqsave();
        let size = image.size();
        let start = space
            .find_free_area(
                space.base(),
                size,
                VirtAddrRange::new(space.base(), space.end()),
            )
            .filter(|addr| addr.as_usize() != 0)
            .ok_or("no free kernel VA")?;
        space
            .map_alloc(start, size, Flags::READ | Flags::WRITE, true)
            .map_err(|_| "module page allocation failed")?;
        Ok(Self {
            start,
            size,
            entry: start.as_usize() + image.entry,
            relocations: image.relocations.len(),
            shutdown: None,
        })
    }

    fn publish(&self, image: &Image<'_>) -> Result<(), &'static str> {
        let pages = image.pages();
        let text = CacheRange::new(self.start + pages[1].start, pages[1].len())
            .map_err(|_| "invalid text range")?;
        // SAFETY: populated private pages, no more writers, no module calls yet.
        unsafe { clean_dcache_range_to_pou(text) };
        let read = Flags::READ;
        let flags = [read, read | Flags::EXECUTE, read, read | Flags::WRITE];
        {
            let mut space = kernel_aspace().lock_irqsave();
            for (range, flags) in pages.into_iter().zip(flags) {
                if !flags.contains(Flags::WRITE) {
                    // ax-mm invalidates stale TLB entries as part of protect.
                    space
                        .protect(self.start + range.start, range.len(), flags)
                        .map_err(|_| "cannot seal module pages")?;
                }
                for offset in range.step_by(PAGE) {
                    let actual = space
                        .mapping_flags(self.start + offset)
                        .map_err(|_| "missing module page")?;
                    if actual != flags {
                        return Err("incorrect module page permissions");
                    }
                }
            }
        }
        // AArch64: IC IALLUIS, DSB ISH, ISB after the D-cache clean to PoU.
        flush_icache_all();
        Ok(())
    }

    /// Mapping base, relocated entry, and number of applied relocations.
    pub fn details(&self) -> (usize, usize, usize) {
        (self.start.as_usize(), self.entry, self.relocations)
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            // SAFETY: only set after initialize, and all module pages are live.
            unsafe { shutdown() };
        }
        kernel_aspace()
            .lock_irqsave()
            .unmap(self.start, self.size)
            .expect("cannot unmap module");
    }
}

/// Only this uninitialized state exposes the single-use initialization operation.
pub struct Interface {
    mapping: Loaded,
    initialize: Initialize,
    shutdown: Shutdown,
}

impl Interface {
    pub fn initialize(mut self, first: u32, second: u32) -> Result<Loaded, &'static str> {
        // SAFETY: both slots match checked exports in a live RX mapping. Each
        // initializer constructs its state even when the subsequent probe fails.
        let observed = unsafe { (self.initialize)(first, second) };
        self.mapping.shutdown = Some(self.shutdown);
        // RR task IDs, timer callback IDs, interval tags, cursor bytes, and
        // cpumask bit indices.
        if first == 0 || first >= second || observed != (u64::from(first) << 32 | u64::from(second))
        {
            return Err("unexpected component probe result");
        }
        Ok(self.mapping)
    }
}

/// Stop at the validated, relocated but not yet initialized interface.
/// No caller-supplied bytes, paths or executable addresses are accepted.
pub fn load(module: Module) -> Result<Interface, &'static str> {
    let image = Image::parse(black_box(module.elf), module.abi)?;
    let loaded = Loaded::allocate(&image)?;
    let base = loaded.start.as_usize();
    // SAFETY: the entire newly populated mapping is exclusively RW here.
    let memory = unsafe { slice::from_raw_parts_mut(loaded.start.as_mut_ptr(), loaded.size) };
    image.materialize(memory, base)?;
    loaded.publish(&image)?;

    // SAFETY: the checked entry lies in RX text of our own freestanding ELF.
    // Its C ABI returns the address of the relocated, read-only interface.
    let table = unsafe { transmute::<usize, Entry>(loaded.entry)() };
    // SAFETY: all pages are readable; no module code is running concurrently.
    let memory = unsafe { slice::from_raw_parts(loaded.start.as_ptr(), loaded.size) };
    let [initialize, shutdown] = image.interface(memory, base, table as usize)?;
    // SAFETY: checked against both the module's ABI and its named RX exports.
    Ok(Interface {
        mapping: loaded,
        initialize: unsafe { transmute::<usize, Initialize>(initialize) },
        shutdown: unsafe { transmute::<usize, Shutdown>(shutdown) },
    })
}
