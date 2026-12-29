//! Interrupt-safe 64-bit atomics for single-hart RISC-V 32 kernels.
//!
//! The ArceOS `riscv32gc-unknown-linux-musl` std target reports
//! `target_os = "linux"` so Rust's `std` shim can be used, but the binary runs
//! in S-mode on a single hart. `portable-atomic`'s hosted seqlock fallback is
//! not safe there: a timer or device IRQ can take the same seqlock while the
//! interrupted context holds it, deadlocking the hart.
//!
//! This module keeps the native 8/16/32/pointer-width atomics from `core` and
//! implements the missing 64-bit atomics by masking the current privilege
//! level's interrupt enable bit (`sstatus.SIE` or `mstatus.MIE`) around each
//! unsplit load/modify/store pair. This is sound only for single-hart kernels,
//! which is the contract of the RISC-V 32-bit ArceOS path.

use core::{
    cell::UnsafeCell,
    fmt, ptr,
    sync::atomic::{
        Ordering,
        Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
        fence,
    },
};

#[inline]
fn irq_save_disable() -> bool {
    let old: usize;
    #[cfg(ax_atomic_mode = "bare_m_single")]
    {
        // SAFETY: machine-mode code may mask its own MIE bit; the returned
        // value is restored by `irq_restore` after the atomic completes.
        unsafe {
            core::arch::asm!("csrrci {}, mstatus, 8", out(reg) old, options(nostack));
        }
        (old & 8) != 0
    }
    #[cfg(not(ax_atomic_mode = "bare_m_single"))]
    {
        // SAFETY: supervisor code may mask its own SIE bit; the returned value
        // is restored by `irq_restore` after the atomic completes.
        unsafe {
            core::arch::asm!("csrrci {}, sstatus, 2", out(reg) old, options(nostack));
        }
        (old & 2) != 0
    }
}

#[inline]
fn irq_restore(enabled: bool) {
    if enabled {
        #[cfg(ax_atomic_mode = "bare_m_single")]
        // SAFETY: restores the MIE state captured by `irq_save_disable`.
        unsafe {
            core::arch::asm!("csrsi mstatus, 8", options(nostack));
        }
        #[cfg(not(ax_atomic_mode = "bare_m_single"))]
        // SAFETY: restores the SIE state captured by `irq_save_disable`.
        unsafe {
            core::arch::asm!("csrsi sstatus, 2", options(nostack));
        }
    }
}

struct IrqGuard(bool);

impl IrqGuard {
    #[inline]
    fn new() -> Self {
        Self(irq_save_disable())
    }
}

impl Drop for IrqGuard {
    #[inline]
    fn drop(&mut self) {
        irq_restore(self.0);
    }
}

#[inline]
fn order_fence(order: Ordering) {
    match order {
        Relaxed => {}
        Acquire => fence(Acquire),
        Release => fence(Release),
        AcqRel => fence(AcqRel),
        SeqCst => fence(SeqCst),
        _ => fence(SeqCst),
    }
}

macro_rules! impl_atomic_64 {
    ($name:ident, $value:ty) => {
        #[repr(C, align(8))]
        pub struct $name {
            v: UnsafeCell<$value>,
        }

        // SAFETY: every read and write of `v` occurs with the current
        // privilege level's interrupts masked, so an interrupt cannot observe
        // a torn 64-bit value on the single-hart kernel this backend serves.
        unsafe impl Sync for $name {}
        unsafe impl Send for $name {}

        impl $name {
            pub const fn new(v: $value) -> Self {
                Self {
                    v: UnsafeCell::new(v),
                }
            }

            #[inline]
            pub fn is_lock_free() -> bool {
                false
            }

            #[inline]
            pub fn get_mut(&mut self) -> &mut $value {
                self.v.get_mut()
            }

            #[inline]
            pub fn into_inner(self) -> $value {
                self.v.into_inner()
            }

            #[inline]
            pub fn as_ptr(&self) -> *mut $value {
                self.v.get()
            }

            #[inline]
            pub fn load(&self, order: Ordering) -> $value {
                let _guard = IrqGuard::new();
                // SAFETY: the IRQ guard prevents concurrent interrupted access.
                let value = unsafe { ptr::read_volatile(self.v.get()) };
                order_fence(order);
                value
            }

            #[inline]
            pub fn store(&self, value: $value, order: Ordering) {
                let _guard = IrqGuard::new();
                order_fence(order);
                // SAFETY: the IRQ guard prevents concurrent interrupted access.
                unsafe { ptr::write_volatile(self.v.get(), value) };
                order_fence(order);
            }

            #[inline]
            pub fn swap(&self, value: $value, order: Ordering) -> $value {
                let _guard = IrqGuard::new();
                order_fence(order);
                // SAFETY: the IRQ guard prevents concurrent interrupted access.
                let previous = unsafe { ptr::read_volatile(self.v.get()) };
                unsafe { ptr::write_volatile(self.v.get(), value) };
                order_fence(order);
                previous
            }

            #[inline]
            pub fn compare_exchange(
                &self,
                current: $value,
                new: $value,
                success: Ordering,
                failure: Ordering,
            ) -> Result<$value, $value> {
                let _guard = IrqGuard::new();
                // SAFETY: the IRQ guard prevents concurrent interrupted access.
                let observed = unsafe { ptr::read_volatile(self.v.get()) };
                let result = if observed == current {
                    order_fence(success);
                    unsafe { ptr::write_volatile(self.v.get(), new) };
                    order_fence(success);
                    Ok(observed)
                } else {
                    order_fence(failure);
                    Err(observed)
                };
                result
            }

            #[inline]
            pub fn compare_exchange_weak(
                &self,
                current: $value,
                new: $value,
                success: Ordering,
                failure: Ordering,
            ) -> Result<$value, $value> {
                self.compare_exchange(current, new, success, failure)
            }

            #[inline]
            fn update<R>(
                &self,
                order: Ordering,
                f: impl FnOnce($value) -> (Option<$value>, R),
            ) -> R {
                let _guard = IrqGuard::new();
                // SAFETY: the IRQ guard prevents concurrent interrupted access.
                let observed = unsafe { ptr::read_volatile(self.v.get()) };
                let (next, result) = f(observed);
                if let Some(next) = next {
                    order_fence(order);
                    unsafe { ptr::write_volatile(self.v.get(), next) };
                    order_fence(order);
                }
                result
            }

            #[inline]
            pub fn fetch_add(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old.wrapping_add(val)), old))
            }

            #[inline]
            pub fn fetch_sub(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old.wrapping_sub(val)), old))
            }

            #[inline]
            pub fn fetch_and(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old & val), old))
            }

            #[inline]
            pub fn fetch_or(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old | val), old))
            }

            #[inline]
            pub fn fetch_xor(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old ^ val), old))
            }

            #[inline]
            pub fn fetch_nand(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(!(old & val)), old))
            }

            #[inline]
            pub fn fetch_max(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old.max(val)), old))
            }

            #[inline]
            pub fn fetch_min(&self, val: $value, order: Ordering) -> $value {
                self.update(order, |old| (Some(old.min(val)), old))
            }

            #[inline]
            pub fn fetch_update<F>(
                &self,
                set_order: Ordering,
                fetch_order: Ordering,
                mut f: F,
            ) -> Result<$value, $value>
            where
                F: FnMut($value) -> Option<$value>,
            {
                loop {
                    let old = self.load(Acquire);
                    let Some(new) = f(old) else {
                        return Err(old);
                    };
                    match self.compare_exchange(old, new, set_order, fetch_order) {
                        Ok(_) => return Ok(old),
                        Err(_) => core::hint::spin_loop(),
                    }
                }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new(0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&self.load(SeqCst))
                    .finish()
            }
        }
    };
}

impl_atomic_64!(AtomicU64, u64);
impl_atomic_64!(AtomicI64, i64);
