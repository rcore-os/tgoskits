use crate::BindingInfo;

/// Owned lease for a device's interrupt binding.
///
/// The lease reports the resolved binding information and controls when the
/// underlying interrupt source is enabled or disabled. Implementations must be
/// transferable across threads and may outlive the probe that created them.
pub trait IrqBindingLease: Send + 'static {
    /// Returns the interrupt binding information owned by this lease.
    fn binding_info(&self) -> BindingInfo;

    /// Enables all interrupts referenced by this lease.
    fn enable_binding_irq(&self);

    /// Enables one interrupt source identified by `source_id`.
    ///
    /// The default implementation enables the whole binding for single-source
    /// devices.
    fn enable_binding_source(&self, _source_id: usize) {
        self.enable_binding_irq();
    }

    /// Disables all interrupts referenced by this lease.
    fn disable_binding_irq(&self);
}
