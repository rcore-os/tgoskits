//! Ownership and initialization of the linked kernel TLS image.

use alloc::alloc::{alloc_zeroed, dealloc};
use core::{alloc::Layout, ptr::NonNull};

use ax_plat::arch::local::kernel_tls_block;

unsafe extern "C" {
    static _stdata: u8;
    static _etdata: u8;
    static _etbss: u8;
}

/// One owned allocation holding a task's kernel TLS and thread control block.
pub struct TlsArea {
    base: NonNull<u8>,
    layout: Layout,
    thread_pointer_offset: usize,
}

impl Drop for TlsArea {
    fn drop(&mut self) {
        // SAFETY: this owner releases the unique allocation with its original layout.
        unsafe { dealloc(self.base.as_ptr(), self.layout) };
    }
}

impl TlsArea {
    /// Returns the complete allocation backing this live TLS area.
    pub fn backing_range(&self) -> core::ops::Range<usize> {
        let start = self.base.as_ptr() as usize;
        start..start + self.layout.size()
    }

    /// Returns the pointer to install in the hardware thread register.
    pub fn tls_ptr(&self) -> *mut u8 {
        // SAFETY: construction validates the thread-pointer offset.
        unsafe { self.base.as_ptr().add(self.thread_pointer_offset) }
    }

    /// Allocates and initializes TLS, returning `None` if storage is unavailable.
    pub fn try_alloc() -> Option<Self> {
        let image_start = &raw const _stdata;
        let image_end = &raw const _etbss;
        let load_end = &raw const _etdata;
        let image_size = image_end.addr().checked_sub(image_start.addr())?;
        let load_size = load_end.addr().checked_sub(image_start.addr())?;
        let block = kernel_tls_block::layout(image_size)?;
        let layout = block.allocation;
        if layout.size() == 0
            || load_size > image_size
            || block.image_offset.checked_add(image_size)? > layout.size()
            || block.thread_pointer_offset > layout.size()
        {
            return None;
        }
        // SAFETY: the validated allocation layout is nonempty and remains
        // uniquely owned by the TLS area until task teardown.
        let base = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        unsafe {
            // SAFETY: the linker retains the initialized image range and the
            // validated layout leaves room for it in the new allocation.
            core::ptr::copy_nonoverlapping(
                image_start,
                base.as_ptr().add(block.image_offset),
                load_size,
            );
            // SAFETY: the allocation uses the exact layout from this backend.
            kernel_tls_block::initialize_thread_control_block(base, block);
        }
        Some(Self {
            base,
            layout,
            thread_pointer_offset: block.thread_pointer_offset,
        })
    }
}
