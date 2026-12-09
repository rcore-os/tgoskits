use core::{arch::asm, cell::UnsafeCell, ops::Deref};

/// Initialized boot data published through the primary-to-secondary CPU startup sequence.
pub(crate) struct BootCell<T>(UnsafeCell<T>);

// SAFETY: mutation requires exclusive access. After publication only shared
// borrows are permitted; T must support both transfer and shared access.
unsafe impl<T: Send + Sync> Sync for BootCell<T> {}

impl<T> BootCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// # Safety
    /// Only the primary CPU may update this cell, before publishing it to any
    /// concurrent readers. No reference into the cell may survive an update.
    pub(crate) unsafe fn update<R>(&self, update: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: the caller owns the value exclusively throughout the closure.
        update(unsafe { &mut *self.0.get() })
    }
}

impl<T> Deref for BootCell<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the cell is initialized statically. Updates require exclusive
        // access and synchronization precedes the first concurrent reader.
        unsafe { &*self.0.get() }
    }
}

/// A machine word written by the BSP and frozen before secondary CPU startup.
///
/// A native load or store is indivisible with respect to exceptions on the
/// BSP. The asm memory clobber constrains compiler reordering around those
/// accesses. Secondary CPUs rely on the existing boot publication sequence.
pub(crate) struct BootLocalWord(UnsafeCell<usize>);

// SAFETY: access to the word requires the caller to uphold the boot CPU
// ownership and publication rules documented on load and store.
unsafe impl Sync for BootLocalWord {}

impl BootLocalWord {
    pub(crate) const fn new(value: usize) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// # Safety
    /// Only the BSP may load the word until its final value has been published
    /// to secondary CPUs via the CPU startup sequence.
    #[inline]
    pub(crate) unsafe fn load(&self) -> usize {
        let slot = self.0.get();
        let value: usize;
        // SAFETY: UnsafeCell supplies an aligned, initialized machine word.
        // The caller excludes loads concurrent with stores on another CPU.
        unsafe {
            asm!(
                cfg_select! {
                    target_arch = "aarch64" => "ldr {value}, [{slot}]",
                    target_arch = "loongarch64" => "ld.d {value}, {slot}, 0",
                    target_arch = "riscv32" => "lw {value}, 0({slot})",
                    target_arch = "riscv64" => "ld {value}, 0({slot})",
                    target_arch = "x86_64" => "mov {value}, [{slot}]",
                },
                value = out(reg) value,
                slot = in(reg) slot,
                options(nostack, preserves_flags),
            );
        }
        value
    }

    /// # Safety
    /// Only the BSP may store to the word, before publication to secondary
    /// CPUs.
    #[inline]
    pub(crate) unsafe fn store(&self, value: usize) {
        let slot = self.0.get();
        // SAFETY: UnsafeCell supplies an aligned machine word. The caller owns
        // the word exclusively until publication, and every bit pattern is
        // valid for usize.
        unsafe {
            asm!(
                cfg_select! {
                    target_arch = "aarch64" => "str {value}, [{slot}]",
                    target_arch = "loongarch64" => "st.d {value}, {slot}, 0",
                    target_arch = "riscv32" => "sw {value}, 0({slot})",
                    target_arch = "riscv64" => "sd {value}, 0({slot})",
                    target_arch = "x86_64" => "mov [{slot}], {value}",
                },
                value = in(reg) value,
                slot = in(reg) slot,
                options(nostack, preserves_flags),
            );
        }
    }
}
