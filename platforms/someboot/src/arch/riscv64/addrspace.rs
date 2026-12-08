include!(concat!(env!("OUT_DIR"), "/defines.rs"));

#[cfg(any(uspace, hv))]
pub const PAGE_OFFSET: usize = 0xffff_ffc0_0000_0000;
#[cfg(not(any(uspace, hv)))]
pub const PAGE_OFFSET: usize = 0;

#[cfg(any(uspace, hv))]
use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};

#[cfg(any(uspace, hv))]
static PERCPU_BASE: AtomicUsize = AtomicUsize::new(0);

/// Initializes the alias offset after CPU-area allocation, before building tables.
pub(super) fn init_percpu_base() {
    #[cfg(any(uspace, hv))]
    {
        let base = derive_percpu_base(crate::fdt::memories(), crate::smp::cpu_area_region())
            .expect("CPU-local alias does not fit below the kernel image");
        // The boot CPU publishes once before any secondary CPU can use the alias.
        percpu_base_storage().store(base, Ordering::Release);
    }
}

/// Returns the initialized offset, or the identity alias for non-offset kernels.
pub(super) fn percpu_base() -> usize {
    #[cfg(any(uspace, hv))]
    {
        let base = percpu_base_storage().load(Ordering::Acquire);
        assert_ne!(base, 0, "CPU-local alias read before MMU setup");
        base
    }
    #[cfg(not(any(uspace, hv)))]
    {
        PAGE_OFFSET
    }
}

#[cfg(any(uspace, hv))]
fn percpu_base_storage() -> &'static AtomicUsize {
    // SAFETY: lla addresses the same aligned, initialized static in the running
    // image before and after relocation. Its backing remains mapped for boot
    // and runtime; all accesses are atomic and no mutable references exist.
    unsafe { &*(sym_addr!(PERCPU_BASE) as *const AtomicUsize) }
}

#[cfg(any(uspace, hv))]
fn derive_percpu_base(
    memories: impl IntoIterator<Item = Range<usize>>,
    area: Range<usize>,
) -> Option<usize> {
    use crate::mem::GB;

    let preferred = PAGE_OFFSET.checked_add(128 * GB)?;
    let mut highest_alias_end = preferred;
    for memory in memories {
        if memory.is_empty() {
            continue;
        }
        let end = PAGE_OFFSET.checked_add(memory.end)?;
        // virt_to_phys treats addresses at or above VM_LOAD_ADDRESS as image
        // addresses. Neither RAM aliases nor CPU-local aliases may enter it.
        if end > VM_LOAD_ADDRESS {
            return None;
        }
        highest_alias_end = highest_alias_end.max(end);
    }
    let base = highest_alias_end.checked_add(GB - 1)? & !(GB - 1);
    // The mapping is base + physical address, not base + allocation length.
    // Check both endpoints of the actual half-open allocation, without rounding
    // its length beyond what setup_page_table maps.
    let start = base.checked_add(area.start)?;
    let end = base.checked_add(area.end)?;
    if area.is_empty() || start < highest_alias_end || end > VM_LOAD_ADDRESS {
        return None;
    }
    Some(base)
}
