use core::time::Duration;

use dma_api::DeviceDma;

use crate::legacy::{block::BlockRequestId, error::Error};
/// Host IRQ event category returned by portable controller cores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostEventKind {
    /// No event requiring runtime action is pending.
    #[default]
    None,
    /// A command response completed.
    CommandComplete,
    /// A data transfer completed.
    TransferComplete,
    /// Receive-side FIFO data is ready to drain.
    ReceiveReady,
    /// Transmit-side FIFO space is ready to fill.
    TransmitReady,
    /// An SDIO card-interrupt source is asserted.
    CardInterrupt,
    /// One or more controller error bits are pending.
    Error,
    /// Status is pending but does not map to a high-level event.
    Other,
}

/// Hardware engine affected by a host IRQ event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostEventSource {
    /// Controller-global status not owned by command or data engines.
    #[default]
    Controller,
    /// Command-engine completion or status.
    Command,
    /// Data-engine completion or FIFO status.
    Data,
}

/// Stable event summary extracted by a host-controller IRQ handler.
pub trait HostEvent {
    /// Returns the high-level event category.
    fn kind(&self) -> HostEventKind;

    /// Returns the controller engine associated with this event.
    fn source(&self) -> HostEventSource {
        HostEventSource::Controller
    }

    /// Returns the queue or block-request identifier for data events, if any.
    fn queue_id(&self) -> Option<BlockRequestId> {
        None
    }

    /// Return whether the snapshot contains an SDIO `CARD_INT` source.
    ///
    /// A controller may report this together with command/data completion;
    /// implementations must preserve both facts in that case.
    fn card_interrupt(&self) -> bool {
        matches!(self.kind(), HostEventKind::CardInterrupt)
    }
}

impl HostEvent for () {
    fn kind(&self) -> HostEventKind {
        HostEventKind::None
    }
}

/// Move-only hard-IRQ acknowledgement endpoint owned by OS IRQ registration.
///
/// `handle_irq` may only read/ack status and cache a compact event. It must not
/// touch DMA ownership, advance protocol state, complete requests, or call task
/// APIs.
pub trait SdMmcIrqHandle: Send + 'static {
    /// Compact event snapshot returned by [`SdMmcIrqHandle::handle_irq`].
    type Event: HostEvent + Default;

    /// Acknowledges hardware IRQs and returns the latched event snapshot.
    fn handle_irq(&mut self) -> Self::Event;
}

/// Task-context mask/rearm endpoint for the SDIO card interrupt source.
pub trait CardIrqControl: Send + 'static {
    /// Mask the level-sensitive card-interrupt source in both controller
    /// ownership and parent-IRQ delivery masks.
    ///
    /// SDHCI exposes these as separate `INT_ENABLE` and `SIGNAL_ENABLE`
    /// registers, but Linux keeps one `ier` mirror and clears the bit in both
    /// registers when the top half observes `CARD_INT`.  Keeping the two
    /// masks in lockstep prevents a level source from re-entering the owner
    /// while its drain operation is still in progress.
    fn mask(&mut self);

    /// Disable the card-interrupt signal for shutdown.
    fn disable(&mut self);

    /// Unmask the signal and close the drain/rearm race with a status
    /// readback. Returns `true` when the source was already asserted and has
    /// therefore been masked again.
    fn rearm_and_check(&mut self) -> bool;
}

impl CardIrqControl for () {
    fn mask(&mut self) {}

    fn disable(&mut self) {}

    fn rearm_and_check(&mut self) -> bool {
        false
    }
}

/// Source required before the next protocol progress step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostProgressWait {
    /// Wait for an acknowledged IRQ before attempting the next step.
    Irq,
    /// Retry a register-only transition after the supplied delay.
    Register {
        /// Delay before the next register poll.
        retry_after: Duration,
    },
}

/// Result of closing the completion-IRQ drain/rearm window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionIrqRearm {
    /// No completion status was latched when delivery was restored.
    Idle,
    /// A completion was already latched and was published to the host's
    /// task-context completion mailbox.
    Pending,
}

/// IRQ and DMA capabilities required by the SD/MMC protocol runtime.
///
/// Command, data, and bus transactions are provided directly by
/// [`crate::SdMmcHost`]; this trait intentionally does not duplicate them.
pub trait SdMmcIrqHost: crate::SdMmcHost {
    /// Host-specific event representation shared with the IRQ endpoint.
    type Event: HostEvent + Default;
    /// Move-only hard-IRQ acknowledgement endpoint type.
    type IrqHandle: SdMmcIrqHandle<Event = Self::Event>;
    /// Task-context SDIO card-interrupt control type; `()` when unsupported.
    type CardIrq: CardIrqControl;

    /// Consume the host into independently owned bus, hard-IRQ, and card-IRQ
    /// endpoints.
    fn into_parts(self) -> crate::HostParts<Self, Self::IrqHandle, Self::CardIrq>
    where
        Self: Sized;

    /// Returns whether completion IRQ delivery is currently enabled.
    fn completion_irq_enabled(&self) -> bool {
        false
    }

    /// Enables completion and error IRQ delivery on the controller.
    fn enable_completion_irq(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// Disables completion IRQ delivery on the controller.
    fn disable_completion_irq(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// Returns the DMA capability owned by this physical host.
    ///
    /// Protocol initialization uses it for CPU-owned scratch DMA. Production
    /// block I/O already arrives as `PreparedDma`.
    fn device_dma(&self) -> Result<&DeviceDma, Error>;

    /// Returns the wait source required before the next progress step.
    fn progress_wait_kind(&self) -> HostProgressWait {
        HostProgressWait::Irq
    }
}

/// Task-context completion-IRQ rearm required by SDIO devices whose owner
/// closes the masked-delivery race before restoring card-interrupt delivery.
pub trait CompletionIrqRearmHost: SdMmcIrqHost {
    /// Restore completion-IRQ delivery and synchronously capture status that
    /// became pending while delivery was masked.
    ///
    /// A host returning [`CompletionIrqRearm::Pending`] must publish the
    /// captured status through the same mailbox consumed by an
    /// `AcknowledgedIrq` progress step. This closes the edge-triggered parent
    /// IRQ race without moving protocol progress into the IRQ top half.
    fn rearm_completion_irq_and_check(&mut self) -> Result<CompletionIrqRearm, Error>;
}
