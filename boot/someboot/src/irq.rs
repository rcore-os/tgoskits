//! Boot-level interrupt controller and IRQ routing interfaces.

#[allow(unused_imports)]
pub use crate::arch::irq::*;

/// Globally unique software interrupt identifier that the platform maps to a
/// local hardware IRQ or an external interrupt line.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IrqId(usize);

impl IrqId {
    /// Creates an IRQ identifier from its platform-local numeric value.
    pub const fn new(id: usize) -> Self {
        IrqId(id)
    }

    /// Returns the platform-local numeric value of this IRQ identifier.
    pub const fn raw(&self) -> usize {
        self.0
    }
}

impl From<usize> for IrqId {
    fn from(value: usize) -> Self {
        IrqId(value)
    }
}

impl From<u32> for IrqId {
    fn from(value: u32) -> Self {
        IrqId(value as usize)
    }
}
