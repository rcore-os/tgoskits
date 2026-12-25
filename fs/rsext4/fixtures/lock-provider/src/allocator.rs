use core::{
    alloc::{GlobalAlloc, Layout},
    sync::atomic::{AtomicUsize, Ordering},
};

const HEAP_SIZE: usize = 128 * 1024 * 1024;

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator::new();

struct BumpAllocator {
    cursor: AtomicUsize,
}

impl BumpAllocator {
    const fn new() -> Self {
        Self {
            cursor: AtomicUsize::new(0),
        }
    }
}

#[repr(align(4096))]
struct Heap([u8; HEAP_SIZE]);

static mut HEAP: Heap = Heap([0; HEAP_SIZE]);

// SAFETY: Every allocation reserves a unique, aligned range with an atomic
// cursor. This single-process fixture never reclaims individual allocations.
unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Taking this raw address does not read or create a reference
        // to the mutable static; allocations are handed out by the atomic bump
        // cursor and remain within the single backing allocation.
        let base = unsafe { core::ptr::addr_of_mut!(HEAP.0).cast::<u8>() as usize };
        let size = layout.size().max(1);
        let align = layout.align();
        let mut cursor = self.cursor.load(Ordering::Relaxed);
        loop {
            let Some(address) = base.checked_add(cursor) else {
                return core::ptr::null_mut();
            };
            let Some(aligned) = address
                .checked_add(align - 1)
                .map(|value| value & !(align - 1))
            else {
                return core::ptr::null_mut();
            };
            let Some(end) = aligned.checked_add(size) else {
                return core::ptr::null_mut();
            };
            let next = end - base;
            if next > HEAP_SIZE {
                return core::ptr::null_mut();
            }
            match self.cursor.compare_exchange_weak(
                cursor,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return aligned as *mut u8,
                Err(observed) => cursor = observed,
            }
        }
    }

    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}
