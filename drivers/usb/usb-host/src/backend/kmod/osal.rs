use core::{ops::Deref, time::Duration};

use dma_api::{DeviceDma, DmaConstraints};

/// DMA context and OS hooks shared by a controller backend.
#[derive(Clone)]
pub(crate) struct Kernel {
    dma: DeviceDma,
    osal: &'static dyn KernelOp,
}

impl Kernel {
    /// Creates a kernel context from a DMA device and operating-system hooks.
    pub fn new(dma: DeviceDma, osal: &'static dyn KernelOp) -> Self {
        Self { dma, osal }
    }

    /// Waits for at least `duration` through the configured operating-system hook.
    pub fn delay(&self, duration: Duration) {
        self.osal.delay(duration)
    }
}

impl Deref for Kernel {
    type Target = DeviceDma;

    fn deref(&self) -> &Self::Target {
        &self.dma
    }
}

/// Restricts a DMA device's address mask to the controller's hardware capability.
pub(crate) fn narrow_dma_capability(dma: &DeviceDma, hardware_mask: u64) -> DeviceDma {
    let current = dma.info().constraints();
    dma.with_constraints(DmaConstraints {
        addr_mask: current.addr_mask.min(hardware_mask),
        ..current
    })
}

/// Operating-system services required by kernel-mode USB host controllers.
pub trait KernelOp: Send + Sync {
    /// Waits for at least `duration` when controller reset or PHY setup requires a delay.
    fn delay(&self, duration: Duration);
}

/// Future that remains pending while its closure returns `true`.
pub(crate) struct SpinWhile<F>
where
    F: Fn() -> bool,
{
    /// Predicate polled to determine whether waiting should continue.
    pub condition: F,
}

impl<F> SpinWhile<F>
where
    F: Fn() -> bool,
{
    /// Creates a polling future driven by `condition`.
    #[must_use]
    pub fn new(condition: F) -> Self {
        Self { condition }
    }
}

impl<F> core::future::Future for SpinWhile<F>
where
    F: Fn() -> bool,
{
    type Output = ();

    fn poll(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        if (self.condition)() {
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        } else {
            core::task::Poll::Ready(())
        }
    }
}
