//! Periodic start window of a physical block.

use core::num::NonZeroUsize;

/// Periodic start window of a block in the address space a device sees.
///
/// A device may require that a transfer of `length` bytes beginning at a block's
/// physical start never crosses a boundary of its own address space. Translated
/// addresses are the physical address moved by `offset`, so a start is accepted
/// when [`contains_start`](Self::contains_start) holds:
///
/// ```text
/// (physical_start.wrapping_add(offset) & (period - 1)) <= period - length
/// ```
///
/// Each period therefore accepts a window of legal starts at its beginning and
/// refuses the `length - 1` bytes in front of the next period. `length` is the
/// transfer size, not the block size: only the block's start is translated, and
/// the transfer may be smaller than a base page and smaller than the block that
/// carries it. `offset` is not an alignment remainder — it describes the
/// translation between the two address spaces, so it is independent of any block
/// alignment and may carry a sub-page value.
///
/// # Example
///
/// ```
/// use core::num::NonZeroUsize;
///
/// use ax_memory_addr::PhysicalBoundary;
///
/// // A four-page period that refuses the two pages in front of the next period,
/// // with addresses that are one page above the physical ones.
/// let boundary = PhysicalBoundary {
///     period: NonZeroUsize::new(4 * 0x1000).unwrap(),
///     offset: 0x1000,
///     length: NonZeroUsize::new(2 * 0x1000).unwrap(),
/// };
/// assert!(boundary.is_valid_for(2 * 0x1000));
/// assert!(boundary.contains_start(0x1000));
/// assert!(!boundary.contains_start(0x2000));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalBoundary {
    /// Power-of-two period of the translated address space.
    pub period: NonZeroUsize,
    /// Distance from a physical address to the address the device sees.
    ///
    /// Must stay below `period`; a larger offset would only name the same window
    /// shifted by whole periods.
    pub offset: usize,
    /// Number of bytes that must stay inside one period, starting at the block's
    /// physical start.
    ///
    /// This is the transfer size, not the block size.
    pub length: NonZeroUsize,
}

impl PhysicalBoundary {
    /// Offset of `physical_start` inside its period, in bytes.
    ///
    /// The translation is a modular address change, so a physical address near
    /// the top of the address space is meant to wrap here.
    #[inline]
    pub const fn phase(&self, physical_start: usize) -> usize {
        physical_start.wrapping_add(self.offset) & (self.period.get() - 1)
    }

    /// Whether a transfer of [`length`](Self::length) bytes starting at
    /// `physical_start` stays inside one period.
    ///
    /// A window longer than its own period is refused instead of being measured
    /// against a bound it can never satisfy, so an unrepresentable boundary
    /// answers `false` rather than panicking.
    #[inline]
    pub const fn contains_start(&self, physical_start: usize) -> bool {
        let period = self.period.get();
        let length = self.length.get();
        length <= period && self.phase(physical_start) <= period - length
    }

    /// Whether `carrier_bytes` bytes can express this boundary.
    ///
    /// The period must be a power of two so its mask is exact, the offset must
    /// stay below one period, and the transfer may not be longer than the period
    /// it has to fit in or than the bytes that carry it.
    #[inline]
    pub const fn is_valid_for(&self, carrier_bytes: usize) -> bool {
        let period = self.period.get();
        let length = self.length.get();
        period.is_power_of_two()
            && self.offset < period
            && length <= period
            && length <= carrier_bytes
    }
}
