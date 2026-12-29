use crate::{GpioBankId, GpioIrqSourceId, GpioLineId};

/// Maximum number of line events a single GPIO IRQ callback can report.
pub const MAX_GPIO_IRQ_EVENTS: usize = 16;

/// Trigger mode reported for a GPIO interrupt line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioIrqTrigger {
    /// Interrupt on a rising edge.
    EdgeRising,
    /// Interrupt on a falling edge.
    EdgeFalling,
    /// Interrupt on either edge.
    EdgeBoth,
    /// Interrupt while the line is high.
    LevelHigh,
    /// Interrupt while the line is low.
    LevelLow,
    /// Trigger mode could not be determined or was not reported.
    Unknown,
}

/// Error captured in a GPIO interrupt event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioIrqError {
    /// More than [`MAX_GPIO_IRQ_EVENTS`] line events occurred in one callback.
    Overflow,
    /// The callback observed an interrupt with no matching active line.
    Spurious,
    /// The GPIO interrupt controller failed to report line status.
    Controller,
}

/// One GPIO line transition reported by an interrupt handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpioLineEvent {
    /// GPIO line whose state changed.
    pub line: GpioLineId,
    /// Trigger mode observed for the line.
    pub trigger: GpioIrqTrigger,
}

impl GpioLineEvent {
    /// Creates a line event for `line` with trigger mode `trigger`.
    pub const fn new(line: GpioLineId, trigger: GpioIrqTrigger) -> Self {
        Self { line, trigger }
    }

    const fn empty() -> Self {
        Self {
            line: GpioLineId::new(GpioBankId::new(0), 0),
            trigger: GpioIrqTrigger::Unknown,
        }
    }
}

/// Bounded collection of GPIO line events plus optional source and error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpioIrqEvent {
    source: Option<GpioIrqSourceId>,
    lines: [GpioLineEvent; MAX_GPIO_IRQ_EVENTS],
    len: usize,
    error: Option<GpioIrqError>,
}

impl GpioIrqEvent {
    /// Creates an empty event with no source or error.
    pub const fn none() -> Self {
        Self {
            source: None,
            lines: [GpioLineEvent::empty(); MAX_GPIO_IRQ_EVENTS],
            len: 0,
            error: None,
        }
    }

    /// Creates an event containing `line`.
    pub fn from_line(line: GpioLineEvent) -> Self {
        let mut event = Self::none();
        let _ = event.push_line(line);
        event
    }

    /// Creates an error-only event with no source or line events.
    pub const fn with_error(error: GpioIrqError) -> Self {
        Self {
            source: None,
            lines: [GpioLineEvent::empty(); MAX_GPIO_IRQ_EVENTS],
            len: 0,
            error: Some(error),
        }
    }

    /// Returns the IRQ source that produced this event, if known.
    pub const fn source(&self) -> Option<GpioIrqSourceId> {
        self.source
    }

    /// Records the IRQ source that produced this event.
    pub fn set_source(&mut self, source: GpioIrqSourceId) {
        self.source = Some(source);
    }

    /// Appends `line` if capacity remains.
    ///
    /// Returns `false` and records [`GpioIrqError::Overflow`] when the event
    /// already contains [`MAX_GPIO_IRQ_EVENTS`] lines.
    pub fn push_line(&mut self, line: GpioLineEvent) -> bool {
        if self.len == self.lines.len() {
            self.error = Some(GpioIrqError::Overflow);
            return false;
        }
        self.lines[self.len] = line;
        self.len += 1;
        true
    }

    /// Returns collected line events in insertion order.
    pub fn lines(&self) -> &[GpioLineEvent] {
        &self.lines[..self.len]
    }

    /// Returns the error recorded for this event, if any.
    pub const fn error(&self) -> Option<GpioIrqError> {
        self.error
    }

    /// Returns `true` when no line events and no error have been recorded.
    pub const fn is_empty(&self) -> bool {
        self.len == 0 && self.error.is_none()
    }
}

/// Descriptor of one GPIO interrupt source and the lines it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpioIrqSourceInfo {
    /// Identifier of the interrupt source.
    pub id: GpioIrqSourceId,
    /// GPIO lines routed through this interrupt source.
    pub lines: alloc::vec::Vec<GpioLineId>,
}

impl GpioIrqSourceInfo {
    /// Creates a source descriptor for `id` and `lines`.
    pub fn new(id: GpioIrqSourceId, lines: alloc::vec::Vec<GpioLineId>) -> Self {
        Self { id, lines }
    }
}

/// Hardware-IRQ callback for one GPIO interrupt source.
pub trait GpioIrqHandler: Send + 'static {
    /// Returns the bounded line events reported by the source, or an error
    /// result.
    fn handle_irq(&mut self) -> GpioIrqEvent;
}
