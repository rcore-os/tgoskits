//! Freestanding ABI and private arena, compiled separately into each binary.
use core::{
    alloc::{GlobalAlloc, Layout},
    hint::black_box,
    mem::MaybeUninit,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{ABI, State, probe};

const CAPACITY: usize = 4096;
#[repr(align(16))]
struct Heap([u8; CAPACITY]);
static mut HEAP: Heap = Heap([0; CAPACITY]);

#[global_allocator]
static ARENA: Arena = Arena(AtomicUsize::new(0));
struct Arena(AtomicUsize);

// SAFETY: each successful reservation gets a disjoint 16-byte-aligned slot.
// No storage is reused; the entire arena is unmapped after shutdown.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > 16 || layout.size() > CAPACITY {
            return ptr::null_mut();
        }
        let size = layout.size().next_multiple_of(16);
        match self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used + size <= CAPACITY).then_some(used + size)
            }) {
            Ok(offset) => unsafe { (&raw mut HEAP.0).cast::<u8>().add(offset) },
            Err(_) => ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
}

static mut STATE: MaybeUninit<State> = MaybeUninit::uninit();

// Single owner: exactly one initialize and one shutdown per fresh mapping.
#[unsafe(no_mangle)]
extern "C" fn component_initialize(first: u32, second: u32) -> u64 {
    let slot = &raw mut STATE;
    // SAFETY: this fresh mapping has one owner and no references to STATE.
    let state = unsafe { (*slot).write(State::new()) };
    probe(black_box(state), black_box(first), black_box(second)).unwrap_or(0)
}

#[unsafe(no_mangle)]
extern "C" fn component_shutdown() {
    let slot = &raw mut STATE;
    // SAFETY: initialize wrote STATE before probing, even if the probe failed.
    unsafe { (*slot).assume_init_drop() };
}

#[repr(C)]
struct Interface {
    abi: [u8; 8],
    initialize: extern "C" fn(u32, u32) -> u64,
    shutdown: extern "C" fn(),
}

// Both pointers must be relocated before the host can use this table.
static INTERFACE: Interface = Interface {
    abi: ABI,
    initialize: component_initialize,
    shutdown: component_shutdown,
};

#[unsafe(no_mangle)]
extern "C" fn component_entry() -> *const u8 {
    (&raw const INTERFACE).cast()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    // A module bug is fatal, never return a successful probe.
    unsafe { core::arch::asm!("brk #0", options(noreturn)) }
}
