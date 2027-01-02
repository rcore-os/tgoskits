//! Direct DMA address windows.
//!
//! A direct (non-translated) DMA device consumes physical addresses, but the
//! platform bus can expose them through several windows that translate physical
//! ranges into device ranges. Windows may be non-identity and discontiguous, and
//! both sides keep their full length. A physical range is directly mappable only
//! when one single window contains it completely; disjoint windows are never
//! concatenated into one mapping.

use alloc::{boxed::Box, vec::Vec};
use core::num::NonZeroU64;

use derive_more::{Debug, Display};

use crate::{DmaAddr, DmaConstraints, DmaError, check_dma_align, dma_alignment};

/// Physical address inside a direct DMA window.
///
/// This type is deliberately distinct from [`DmaAddr`]: a direct window maps
/// physical addresses to device-visible addresses, and the two spaces must never
/// be converted into each other implicitly.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[debug("{}", format_args!("{_0:#X}"))]
#[display("{}", format_args!("{_0:#X}"))]
pub struct DmaPhysAddr(u64);

impl DmaPhysAddr {
    /// Creates a physical address from its raw 64-bit value.
    pub const fn new(addr: u64) -> Self {
        Self(addr)
    }

    /// Returns the raw 64-bit value.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Adds `rhs`, returning `None` on overflow.
    pub fn checked_add(self, rhs: u64) -> Option<Self> {
        self.0.checked_add(rhs).map(Self)
    }
}

impl From<u64> for DmaPhysAddr {
    fn from(addr: u64) -> Self {
        Self(addr)
    }
}

impl From<DmaPhysAddr> for u64 {
    fn from(addr: DmaPhysAddr) -> Self {
        addr.0
    }
}

/// One trusted translation window from physical addresses to device addresses.
///
/// Both sides cover `len` bytes, so the inclusive last addresses are
/// `phys_start + len - 1` and `dma_start + len - 1`. Construction rejects
/// windows whose inclusive end does not fit in `u64` instead of truncating them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectWindow {
    phys_start: DmaPhysAddr,
    dma_start: DmaAddr,
    len: NonZeroU64,
}

impl DirectWindow {
    /// Creates a window after checking that both inclusive ends fit in `u64`.
    pub fn new(
        phys_start: DmaPhysAddr,
        dma_start: DmaAddr,
        len: NonZeroU64,
    ) -> Result<Self, DmaError> {
        phys_start
            .checked_add(len.get() - 1)
            .ok_or(DmaError::DirectPhysWindowOverflow {
                start: phys_start,
                len: len.get(),
            })?;
        dma_start
            .checked_add(len.get() - 1)
            .ok_or(DmaError::DirectDmaWindowOverflow {
                start: dma_start,
                len: len.get(),
            })?;
        Ok(Self {
            phys_start,
            dma_start,
            len,
        })
    }

    /// First physical address of this window.
    pub fn phys_start(self) -> DmaPhysAddr {
        self.phys_start
    }

    /// Inclusive last physical address of this window.
    ///
    /// Construction verified that this address is representable.
    pub fn phys_last(self) -> DmaPhysAddr {
        DmaPhysAddr::new(self.phys_start.as_u64() + (self.len.get() - 1))
    }

    /// First device address of this window.
    pub fn dma_start(self) -> DmaAddr {
        self.dma_start
    }

    /// Inclusive last device address of this window.
    ///
    /// Construction verified that this address is representable.
    pub fn dma_last(self) -> DmaAddr {
        DmaAddr::from(self.dma_start.as_u64() + (self.len.get() - 1))
    }

    /// Byte length shared by the physical and the device side.
    pub fn len(self) -> NonZeroU64 {
        self.len
    }

    fn contains(self, phys_start: DmaPhysAddr, phys_last: DmaPhysAddr) -> bool {
        self.phys_start.as_u64() <= phys_start.as_u64()
            && phys_last.as_u64() <= self.phys_last().as_u64()
    }
}

/// One physical allocation candidate derived from a direct DMA window.
///
/// The range is already intersected with the device address limit, so it only
/// contains physical bytes the device can reach through this window. Device
/// address alignment is not physical alignment: when a device address is aligned
/// at a window offset that is not, the physical start must keep the residue
/// reported by [`DirectCandidate::align_offset`] instead of alignment zero.
///
/// Boundary, segment size and the translated range are revalidated by
/// [`DirectWindows::map_range`], so a candidate only bounds what the allocation
/// layer may hand out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectCandidate {
    phys_start: DmaPhysAddr,
    phys_last: DmaPhysAddr,
    dma_start: DmaAddr,
    align: usize,
    align_offset: usize,
}

impl DirectCandidate {
    /// First physical address the allocation layer may use.
    pub fn phys_start(self) -> DmaPhysAddr {
        self.phys_start
    }

    /// Inclusive last physical address the allocation layer may use.
    pub fn phys_last(self) -> DmaPhysAddr {
        self.phys_last
    }

    /// Device address of [`Self::phys_start`].
    ///
    /// The device address limit only trims the end of a candidate, so the first
    /// physical address keeps the device address its window translates it to. A
    /// range therefore starts here, and the translation of the following bytes
    /// follows from this pair instead of assuming an identity window.
    pub fn dma_start(self) -> DmaAddr {
        self.dma_start
    }

    /// Device-address alignment the physical start must satisfy.
    pub fn align(self) -> usize {
        self.align
    }

    /// Required residue of the physical start modulo [`Self::align`].
    pub fn align_offset(self) -> usize {
        self.align_offset
    }
}

/// A validated, uniquely owned set of direct DMA windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectWindows {
    windows: Box<[DirectWindow]>,
}

impl DirectWindows {
    /// Creates a window set from non-empty, non-overlapping windows.
    ///
    /// Physical and device-address windows must each be disjoint; adjacent
    /// windows are allowed. The set is sorted by physical start, so lookups and
    /// candidate iteration stay deterministic, and disjoint windows are kept
    /// separate instead of being merged.
    pub fn new(mut windows: Vec<DirectWindow>) -> Result<Self, DmaError> {
        if windows.is_empty() {
            return Err(DmaError::NoDirectWindows);
        }
        windows.sort_by_key(|window| window.phys_start().as_u64());
        for pair in windows.windows(2) {
            if pair[0].phys_last().as_u64() >= pair[1].phys_start().as_u64() {
                return Err(DmaError::DirectWindowOverlap {
                    first: pair[0],
                    second: pair[1],
                });
            }
        }
        let mut by_dma = (0..windows.len()).collect::<Vec<_>>();
        by_dma.sort_by_key(|index| windows[*index].dma_start().as_u64());
        for pair in by_dma.windows(2) {
            let (first, second) = (windows[pair[0]], windows[pair[1]]);
            if first.dma_last().as_u64() >= second.dma_start().as_u64() {
                return Err(DmaError::DirectWindowOverlap { first, second });
            }
        }
        Ok(Self {
            windows: windows.into_boxed_slice(),
        })
    }

    /// Creates a single window whose device addresses equal physical addresses.
    ///
    /// Identity is explicit: a direct device is not assumed to be identity
    /// mapped. A full `0..=u64::MAX` identity range cannot be one window because
    /// its length is `2^64`; build it from two adjacent windows with [`Self::new`]
    /// instead of truncating the range.
    pub fn identity(phys_start: DmaPhysAddr, len: NonZeroU64) -> Result<Self, DmaError> {
        let window = DirectWindow::new(phys_start, DmaAddr::from(phys_start.as_u64()), len)?;
        Self::new(Vec::from([window]))
    }

    /// Returns the validated windows ordered by physical start.
    pub fn windows(&self) -> &[DirectWindow] {
        &self.windows
    }

    /// Translates one trusted physical range into a device address.
    ///
    /// The whole range must be contained in a single window; ranges inside a hole
    /// or spanning two windows are rejected instead of being concatenated. The
    /// translated range is then revalidated against the device address limit,
    /// alignment, boundary and segment size from `constraints`.
    pub fn map_range(
        &self,
        phys_start: DmaPhysAddr,
        len: NonZeroU64,
        constraints: DmaConstraints,
    ) -> Result<DmaAddr, DmaError> {
        let length = len.get();
        let phys_last =
            phys_start
                .checked_add(length - 1)
                .ok_or(DmaError::DirectPhysWindowOverflow {
                    start: phys_start,
                    len: length,
                })?;
        let window = self
            .windows
            .iter()
            .find(|window| window.contains(phys_start, phys_last))
            .ok_or(DmaError::DirectWindowNotCovered {
                phys_start,
                len: length,
            })?;
        // Containment keeps the offset non-negative, and the window invariant keeps
        // `dma_start + offset` representable; the checked add only documents that.
        let offset = phys_start.as_u64() - window.phys_start().as_u64();
        let dma_start = window.dma_start().as_u64().checked_add(offset).ok_or(
            DmaError::DirectDmaWindowOverflow {
                start: window.dma_start(),
                len: length,
            },
        )?;
        let size =
            usize::try_from(length).map_err(|_| DmaError::DirectLengthTooLarge { len: length })?;
        let dma_addr = DmaAddr::from(dma_start);
        let align = dma_alignment(constraints.align, 1)?;
        constraints.validate_range(dma_addr, size)?;
        check_dma_align(dma_addr, align)?;
        Ok(dma_addr)
    }

    /// Produces physical allocation candidates for `constraints`.
    ///
    /// Each window is intersected with the device address limit and reported in
    /// physical addresses together with the alignment the allocation layer must
    /// satisfy. A non power-of-two alignment cannot be expressed as an allocation
    /// constraint and is rejected instead of being approximated.
    pub fn physical_candidates(
        &self,
        constraints: DmaConstraints,
    ) -> Result<impl Iterator<Item = DirectCandidate> + '_, DmaError> {
        let align = constraints.align.max(1);
        if !align.is_power_of_two() {
            return Err(DmaError::DirectAlignUnsupported { align });
        }
        let device_limit = constraints.max_dma_addr;
        Ok(self.windows.iter().filter_map(move |window| {
            let dma_start = window.dma_start().as_u64();
            if dma_start > device_limit {
                return None;
            }
            let reachable = window.dma_last().as_u64().min(device_limit) - dma_start;
            let phys_start = window.phys_start();
            // (dma_start + i) % align == 0 with i = phys - phys_start means
            // phys % align == (phys_start - dma_start) % align.
            let align_u64 = align as u64;
            let phys_mod = phys_start.as_u64() % align_u64;
            let dma_mod = dma_start % align_u64;
            let align_offset = if phys_mod >= dma_mod {
                phys_mod - dma_mod
            } else {
                align_u64 - (dma_mod - phys_mod)
            } as usize;
            // The device address limit trims only the end of the candidate, so
            // the first device address is still the window's translation of
            // `phys_start`; the window invariant keeps it representable.
            let dma_start = window
                .dma_start()
                .checked_add(phys_start.as_u64() - window.phys_start().as_u64())?;
            Some(DirectCandidate {
                phys_start,
                phys_last: DmaPhysAddr::new(phys_start.as_u64() + reachable),
                dma_start,
                align,
                align_offset,
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pa(addr: u64) -> DmaPhysAddr {
        DmaPhysAddr::new(addr)
    }

    fn da(addr: u64) -> DmaAddr {
        DmaAddr::from(addr)
    }

    fn nz(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).expect("test length must be non-zero")
    }

    fn window(phys_start: u64, dma_start: u64, len: u64) -> DirectWindow {
        DirectWindow::new(pa(phys_start), da(dma_start), nz(len))
            .expect("test window must be valid")
    }

    fn set(windows: Vec<DirectWindow>) -> DirectWindows {
        DirectWindows::new(windows).expect("test windows must form a valid set")
    }

    #[test]
    fn direct_windows_translate_non_identity_windows_and_reject_gaps() {
        let windows = set(Vec::from([
            window(0x10_0000, 0x8000_0000, 0x1_0000),
            window(0x20_0000, 0x9000_0000, 0x1_0000),
        ]));
        let unrestricted = DmaConstraints::new(u64::MAX);

        assert_eq!(
            windows.map_range(pa(0x10_0000), nz(0x1000), unrestricted),
            Ok(da(0x8000_0000))
        );
        assert_eq!(
            windows.map_range(pa(0x10_5000), nz(0x10), unrestricted),
            Ok(da(0x8000_5000))
        );
        assert_eq!(
            windows.map_range(pa(0x10_FFFF), nz(1), unrestricted),
            Ok(da(0x8000_FFFF))
        );
        assert_eq!(
            windows.map_range(pa(0x20_0000), nz(0x1000), unrestricted),
            Ok(da(0x9000_0000))
        );

        // A hole is not covered, and one range may not span it.
        assert!(matches!(
            windows.map_range(pa(0x18_0000), nz(0x10), unrestricted),
            Err(DmaError::DirectWindowNotCovered { .. })
        ));
        assert!(matches!(
            windows.map_range(pa(0x10_FFF0), nz(0x20), unrestricted),
            Err(DmaError::DirectWindowNotCovered { .. })
        ));

        // Adjacent physical windows with different device bases are not joined.
        let adjacent = set(Vec::from([
            window(0x30_0000, 0x0, 0x1000),
            window(0x30_1000, 0x1_0000_0000, 0x1000),
        ]));
        assert_eq!(
            adjacent.map_range(pa(0x30_0F00), nz(0x100), unrestricted),
            Ok(da(0xF00))
        );
        assert!(matches!(
            adjacent.map_range(pa(0x30_0F00), nz(0x200), unrestricted),
            Err(DmaError::DirectWindowNotCovered { .. })
        ));
    }

    #[test]
    fn direct_windows_reject_empty_overlapping_and_overflowing_windows() {
        assert!(matches!(
            DirectWindows::new(Vec::new()),
            Err(DmaError::NoDirectWindows)
        ));

        assert!(matches!(
            DirectWindows::new(Vec::from([
                window(0x1000, 0x0, 0x1000),
                window(0x1800, 0x8000, 0x1000),
            ])),
            Err(DmaError::DirectWindowOverlap { .. })
        ));
        assert!(matches!(
            DirectWindows::new(Vec::from([
                window(0x1000, 0x0, 0x1000),
                window(0x2000, 0x800, 0x1000),
            ])),
            Err(DmaError::DirectWindowOverlap { .. })
        ));
        assert!(
            DirectWindows::new(Vec::from([
                window(0x1000, 0x0, 0x1000),
                window(0x2000, 0x1000, 0x1000),
            ]))
            .is_ok(),
            "adjacent windows are valid on both sides"
        );

        assert!(matches!(
            DirectWindow::new(pa(u64::MAX), da(0), nz(2)),
            Err(DmaError::DirectPhysWindowOverflow { .. })
        ));
        assert!(matches!(
            DirectWindow::new(pa(0), da(u64::MAX), nz(2)),
            Err(DmaError::DirectDmaWindowOverflow { .. })
        ));
        assert!(
            DirectWindow::new(pa(u64::MAX - 0xFFF), da(0), nz(0x1000)).is_ok(),
            "a window ending exactly at u64::MAX is representable"
        );
    }

    #[test]
    fn direct_windows_enforce_device_address_constraints() {
        let high = DirectWindows::identity(pa(0x1_0000_0000), nz(0x1000))
            .expect("identity window is valid");
        let start = pa(0x1_0000_0000);

        assert!(matches!(
            high.map_range(start, nz(0x10), DmaConstraints::new(u32::MAX as u64)),
            Err(DmaError::AddressOutOfRange { .. })
        ));
        assert_eq!(
            high.map_range(start, nz(0x10), DmaConstraints::new(0xFF_FFFF_FFFF)),
            Ok(da(0x1_0000_0000))
        );
        assert!(
            high.map_range(start, nz(0x10), DmaConstraints::new(u64::MAX))
                .is_ok()
        );

        // The device limit bounds the last device byte, not only the first one.
        let low = set(Vec::from([window(0, 0xFFFF_FFF0, 0x1000)]));
        let low_start = pa(0);
        assert!(
            low.map_range(low_start, nz(0x10), DmaConstraints::new(u32::MAX as u64))
                .is_ok(),
            "the last accepted byte is exactly the device limit"
        );
        assert!(matches!(
            low.map_range(low_start, nz(0x11), DmaConstraints::new(u32::MAX as u64)),
            Err(DmaError::AddressOutOfRange { .. })
        ));
        assert!(
            low.map_range(low_start, nz(0x1000), DmaConstraints::new(u64::MAX))
                .is_ok()
        );

        let plain = set(Vec::from([window(0, 0, 0x2000)]));
        assert!(matches!(
            plain.map_range(
                pa(0x800),
                nz(0x1000),
                DmaConstraints::new(u64::MAX).with_boundary(0x1000)
            ),
            Err(DmaError::BoundaryCross { .. })
        ));
        assert!(matches!(
            plain.map_range(
                pa(0),
                nz(0x2000),
                DmaConstraints::new(u64::MAX).with_max_segment_size(0x1000)
            ),
            Err(DmaError::SegmentTooLarge { .. })
        ));

        // Device alignment follows the window offset, not the physical address.
        let shifted = set(Vec::from([window(0x1000, 0x10, 0x1000)]));
        let aligned = DmaConstraints::new(u64::MAX).with_align(0x1000);
        assert!(matches!(
            shifted.map_range(pa(0x1000), nz(0x10), aligned),
            Err(DmaError::AlignMismatch { .. })
        ));
        assert_eq!(
            shifted.map_range(pa(0x1FF0), nz(0x10), aligned),
            Ok(da(0x1000))
        );
    }

    #[test]
    fn direct_candidates_intersect_device_limit_and_keep_physical_residue() {
        let shifted = set(Vec::from([window(0x1000, 0x10, 0x1000)]));
        let aligned = DmaConstraints::new(u64::MAX).with_align(0x1000);
        let candidates = shifted
            .physical_candidates(aligned)
            .expect("power-of-two alignment is supported")
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 1);
        let candidate = candidates[0];
        assert_eq!(candidate.phys_start(), pa(0x1000));
        assert_eq!(candidate.phys_last(), pa(0x1FFF));
        assert_eq!(candidate.align(), 0x1000);
        assert_eq!(
            candidate.align_offset(),
            0xFF0,
            "physical residue must not be flattened to alignment zero"
        );
        // The reported residue is the physical start the device side accepts.
        assert_eq!(
            shifted.map_range(
                pa(0x1000 + candidate.align_offset() as u64),
                nz(0x10),
                aligned
            ),
            Ok(da(0x1000))
        );

        // The device limit truncates the candidate range before it is reported.
        let wide = set(Vec::from([window(0x8000_0000, 0xFFFF_F000, 0x2000)]));
        let candidates = wide
            .physical_candidates(DmaConstraints::new(u32::MAX as u64))
            .expect("default alignment is supported")
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].phys_start(), pa(0x8000_0000));
        assert_eq!(candidates[0].phys_last(), pa(0x8000_0FFF));
        assert_eq!(candidates[0].align(), 1);
        assert_eq!(candidates[0].align_offset(), 0);

        // Windows entirely above the device limit produce no candidate.
        let above = set(Vec::from([window(0, 0x1_0000_0000, 0x1000)]));
        assert_eq!(
            above
                .physical_candidates(DmaConstraints::new(u32::MAX as u64))
                .expect("default alignment is supported")
                .count(),
            0
        );

        // Non power-of-two alignment cannot be expressed as an allocation constraint.
        assert!(matches!(
            wide.physical_candidates(DmaConstraints::new(u64::MAX).with_align(3)),
            Err(DmaError::DirectAlignUnsupported { align: 3 })
        ));
    }

    #[test]
    fn direct_window_last_byte_is_inclusive_and_checked() {
        let unrestricted = DmaConstraints::new(u64::MAX);
        let identity =
            DirectWindows::identity(pa(0x2000), nz(0x1000)).expect("identity window is valid");
        assert_eq!(
            identity.map_range(pa(0x2000), nz(0x10), unrestricted),
            Ok(da(0x2000))
        );
        assert_eq!(
            identity.map_range(pa(0x2FFF), nz(1), unrestricted),
            Ok(da(0x2FFF))
        );

        let top = set(Vec::from([window(u64::MAX - 0xFFF, 0, 0x1000)]));
        assert_eq!(
            top.map_range(pa(u64::MAX - 0xF), nz(0x10), unrestricted),
            Ok(da(0xFF0))
        );
        // Extending past the inclusive top has no representable last address, so it
        // is rejected instead of wrapping around.
        assert!(matches!(
            top.map_range(pa(u64::MAX - 0xF), nz(0x11), unrestricted),
            Err(DmaError::DirectPhysWindowOverflow { .. })
        ));
        assert!(matches!(
            top.map_range(pa(u64::MAX), nz(2), unrestricted),
            Err(DmaError::DirectPhysWindowOverflow { .. })
        ));

        // The full 64-bit range needs two adjacent windows because `2^64` does not
        // fit in a non-zero length.
        let whole = set(Vec::from([
            window(0, 0, 1 << 63),
            window(1 << 63, 1 << 63, 1 << 63),
        ]));
        assert_eq!(whole.map_range(pa(0), nz(1), unrestricted), Ok(da(0)));
        assert_eq!(
            whole.map_range(pa(1 << 63), nz(1), unrestricted),
            Ok(da(1 << 63))
        );
        assert_eq!(
            whole.map_range(pa(u64::MAX), nz(1), unrestricted),
            Ok(da(u64::MAX))
        );
    }
}
