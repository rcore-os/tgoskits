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
pub struct IrqState {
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

#[cfg(feature = "lock-api-irqsave")]
pub(super) fn verify_irq_state_transitions() {
    use rsext4::sync::RawMutex;

    // Keep every supervisor interrupt source masked while toggling global SIE.
    // This exercises the real SIE token without allowing an IRQ to enter an
    // unconfigured trap vector.
    unsafe {
        core::arch::asm!("csrw sie, zero", options(nomem, nostack));
    }
    assert_eq!(
        read_interrupt_sources(),
        0,
        "S-mode interrupt sources must be masked"
    );
    assert!(
        !interrupts_enabled(),
        "startup must enter the fixture with global SIE disabled"
    );

    let initially_enabled = interrupts_enabled();
    set_interrupts_enabled(false);

    let mutex = FixtureRawMutex::INIT;
    let disabled_state = mutex.lock();
    assert!(!interrupts_enabled(), "lock must leave SIE disabled");
    assert!(mutex.try_lock().is_none(), "try-lock must fail while held");
    assert!(
        !interrupts_enabled(),
        "failed try-lock must preserve an initially disabled SIE"
    );
    unsafe { FixtureRawMutex::unlock(&mutex, disabled_state) };
    assert!(
        !interrupts_enabled(),
        "unlock must preserve an initially disabled SIE"
    );

    set_interrupts_enabled(true);
    let enabled_state = mutex.lock();
    assert!(
        !interrupts_enabled(),
        "lock must disable an initially enabled SIE"
    );
    unsafe { FixtureRawMutex::unlock(&mutex, enabled_state) };
    assert!(
        interrupts_enabled(),
        "unlock must restore an initially enabled SIE"
    );

    let held_state = mutex.lock();
    assert!(!interrupts_enabled(), "outer lock must disable SIE");
    set_interrupts_enabled(true);
    assert!(mutex.try_lock().is_none(), "try-lock must fail while held");
    assert!(
        interrupts_enabled(),
        "failed try-lock must restore the SIE state present at its entry"
    );
    unsafe { FixtureRawMutex::unlock(&mutex, held_state) };
    assert!(
        interrupts_enabled(),
        "outer unlock must restore its own saved SIE state"
    );

    assert_eq!(
        read_interrupt_sources(),
        0,
        "no S-mode interrupt source may be enabled during the fixture"
    );
    set_interrupts_enabled(initially_enabled);
}

#[cfg(feature = "lock-api-irqsave")]
fn interrupts_enabled() -> bool {
    let status: usize;
    unsafe {
        core::arch::asm!(
            "csrr {status}, sstatus",
            status = out(reg) status,
            options(nomem, nostack)
        );
    }
    status & 2 != 0
}

#[cfg(feature = "lock-api-irqsave")]
fn set_interrupts_enabled(enabled: bool) {
    if enabled {
        unsafe {
            core::arch::asm!("csrs sstatus, 2", options(nomem, nostack));
        }
    } else {
        unsafe {
            core::arch::asm!("csrc sstatus, 2", options(nomem, nostack));
        }
    }
}

#[cfg(feature = "lock-api-irqsave")]
fn read_interrupt_sources() -> usize {
    let enabled: usize;
    unsafe {
        core::arch::asm!(
            "csrr {enabled}, sie",
            enabled = out(reg) enabled,
            options(nomem, nostack)
        );
    }
    enabled
}
