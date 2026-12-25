use core::sync::atomic::{AtomicBool, Ordering};

pub(super) struct FixtureRawMutex(AtomicBool);

// SAFETY: The spin mode uses one atomic word with Acquire/Release and only
// serves the fixture's single hart. IRQ-save mode captures the incoming SIE
// bit, rolls it back on failed try, and restores it after releasing the word.
unsafe impl rsext4::sync::RawMutex for FixtureRawMutex {
    const INIT: Self = Self(AtomicBool::new(false));

    #[cfg(feature = "lock-api-irqsave")]
    type Guard = IrqState;
    #[cfg(not(feature = "lock-api-irqsave"))]
    type Guard = ();

    fn lock(&self) -> Self::Guard {
        #[cfg(feature = "lock-api-irqsave")]
        let irq_state = disable_irqs();

        loop {
            if self
                .0
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                #[cfg(feature = "lock-api-irqsave")]
                return irq_state;
                #[cfg(not(feature = "lock-api-irqsave"))]
                return ();
            }
            core::hint::spin_loop();
        }
    }

    fn try_lock(&self) -> Option<Self::Guard> {
        #[cfg(feature = "lock-api-irqsave")]
        let irq_state = disable_irqs();

        if self
            .0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            #[cfg(feature = "lock-api-irqsave")]
            return Some(irq_state);
            #[cfg(not(feature = "lock-api-irqsave"))]
            return Some(());
        }

        #[cfg(feature = "lock-api-irqsave")]
        restore_irqs(irq_state);
        None
    }

    unsafe fn unlock(&self, guard: Self::Guard) {
        self.0.store(false, Ordering::Release);
        #[cfg(feature = "lock-api-irqsave")]
        restore_irqs(guard);
        #[cfg(not(feature = "lock-api-irqsave"))]
        let _ = guard;
    }

    fn is_locked(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(feature = "lock-api-irqsave")]
#[derive(Clone, Copy)]
struct IrqState {
    was_enabled: bool,
    _not_send: core::marker::PhantomData<*mut ()>,
}

#[cfg(feature = "lock-api-irqsave")]
fn disable_irqs() -> IrqState {
    let old: usize;
    // SAFETY: The bare-metal fixture runs in supervisor mode on QEMU virt;
    // SIE is the local supervisor interrupt-enable bit and is restored from
    // this exact acquisition token after the lock is released.
    unsafe {
        core::arch::asm!(
            "csrrci {old}, sstatus, 2",
            old = out(reg) old,
            options(nomem, nostack)
        )
    };
    IrqState {
        was_enabled: old & 2 != 0,
        _not_send: core::marker::PhantomData,
    }
}

#[cfg(feature = "lock-api-irqsave")]
fn restore_irqs(state: IrqState) {
    if state.was_enabled {
        // SAFETY: This token records that SIE was enabled before acquisition.
        // Nested acquisitions save false and cannot enable IRQs prematurely.
        unsafe {
            core::arch::asm!("csrs sstatus, 2", options(nomem, nostack));
        }
    }
}
