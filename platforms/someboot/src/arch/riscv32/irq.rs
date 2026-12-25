//! RV32 M-mode local interrupt identity.

use crate::irq::IrqId;

/// Architectural machine timer interrupt cause number.
pub fn systimer_irq() -> IrqId {
    IrqId::new(7)
}
