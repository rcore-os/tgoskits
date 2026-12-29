/// Fixed-width queue set published from hard IRQ context without allocation.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrqQueueMask(u64);

impl IrqQueueMask {
    /// Creates an empty queue mask.
    pub const fn none() -> Self {
        Self(0)
    }

    /// Creates a mask from raw bits, where bit `n` selects queue `n`.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Creates a mask containing only `queue_id`, or an empty mask when the ID
    /// is 64 or larger.
    pub const fn from_queue(queue_id: usize) -> Self {
        if queue_id < u64::BITS as usize {
            Self(1_u64 << queue_id)
        } else {
            Self::none()
        }
    }

    /// Returns the raw bitmask.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Returns `true` when `queue_id` is within the 64-bit mask and its bit is
    /// set.
    pub const fn contains(self, queue_id: usize) -> bool {
        queue_id < u64::BITS as usize && self.0 & (1_u64 << queue_id) != 0
    }

    /// Returns `true` when no queue bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Result of acknowledging one IRQ source or independently masked rearm domain.
pub enum IrqDisposition {
    /// The inspected source did not assert an interrupt.
    Spurious,
    /// The source was acknowledged and remains able to deliver interrupts.
    Cleared,
    /// The source was acknowledged but remains masked until deferred work
    /// explicitly rearms it.
    MaskedNeedsRearm,
}

/// Acknowledgment result from one hard-IRQ source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrqAck {
    disposition: IrqDisposition,
    queues: IrqQueueMask,
    control_event: crate::ControlEvent,
}

impl IrqAck {
    /// Creates a spurious acknowledgment for `source_id` with no active queues.
    pub const fn spurious(source_id: usize) -> Self {
        Self {
            disposition: IrqDisposition::Spurious,
            queues: IrqQueueMask::none(),
            control_event: crate::ControlEvent::new(source_id, 0),
        }
    }

    /// Creates an acknowledgment for cleared `queues` and `control_event`.
    pub const fn cleared(queues: IrqQueueMask, control_event: crate::ControlEvent) -> Self {
        Self {
            disposition: IrqDisposition::Cleared,
            queues,
            control_event,
        }
    }

    /// Creates a masked acknowledgment for `queues` that require an explicit
    /// rearm before further interrupts can be delivered.
    pub const fn masked_needs_rearm(
        queues: IrqQueueMask,
        control_event: crate::ControlEvent,
    ) -> Self {
        Self {
            disposition: IrqDisposition::MaskedNeedsRearm,
            queues,
            control_event,
        }
    }

    /// Returns how the source was handled.
    pub const fn disposition(self) -> IrqDisposition {
        self.disposition
    }

    /// Returns the member-local queue mask activated by this acknowledgment.
    pub const fn queues(self) -> IrqQueueMask {
        self.queues
    }

    /// Returns the driver-private control event associated with the
    /// acknowledgment.
    pub const fn control_event(self) -> crate::ControlEvent {
        self.control_event
    }

    /// Returns `true` when the inspected source did not assert an interrupt.
    pub const fn is_spurious(self) -> bool {
        matches!(self.disposition, IrqDisposition::Spurious)
    }
}

/// Minimal device-local hard IRQ top half.
pub trait HardIrqHandler: Send + 'static {
    /// Identifies and acknowledges one fixed source without allocation,
    /// completion draining, DMA copies, registry access, or task scheduling.
    fn ack(&mut self) -> IrqAck;
}
