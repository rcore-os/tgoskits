mod binding;
#[cfg(feature = "se3588-hdmi")]
mod se3588;

/// Configure an explicitly requested output or identify an inherited connector.
///
/// # Safety
/// Call once at bootstrap with exclusive control of the display and clocks.
/// The sealed aperture must be initialized and remain reserved for scanout.
pub unsafe fn configure_firmware_output(
    target: simple_display::SimpleDisplay,
    clean: Option<fn(usize, usize)>,
) -> Option<simple_display::FixedOutput> {
    #[cfg(feature = "se3588-hdmi")]
    // SAFETY: The caller transfers the sealed display. The board adapter
    // checks its address and layout before touching the hardware.
    let kind = unsafe { se3588::configure() }?;
    #[cfg(not(feature = "se3588-hdmi"))]
    let kind = rdif_display::OutputKind::Unknown;
    #[cfg(all(feature = "se3588-mali", feature = "se3588-hdmi"))]
    let layout = target.layout();
    let owner = simple_display::FixedOutput::with_kind(target, clean, kind);
    #[cfg(all(feature = "se3588-mali", feature = "se3588-hdmi"))]
    // SAFETY: This is the same exclusive owner and permanent aperture. No
    // other writer has started, and the GPU is initialized later.
    if let Some(presenter) = unsafe { crate::mali::primary::attach(layout) } {
        return Some(owner.with_presenter(presenter));
    }
    Some(owner)
}

use core::ops::Range;

use ax_sync::RawSpinLock;
pub use binding::*;

/// The one inherited scanout, never a lock on the native device registry.
enum Aperture {
    Absent,
    Quiescent(Range<usize>),
    Firmware(Range<usize>),
    Revoked,
}

impl Aperture {
    fn native(&mut self, aperture: Option<Range<usize>>) -> bool {
        let sealed = matches!(self, Self::Firmware(_));
        let (Self::Quiescent(range) | Self::Firmware(range)) = self else {
            // A probe before boot registration also prevents late inheritance.
            *self = Self::Revoked;
            return true;
        };
        if aperture.is_some_and(|other| {
            !other.is_empty() && (range.end <= other.start || other.end <= range.start)
        }) {
            return true;
        }
        if sealed {
            return false;
        }
        *self = Self::Revoked;
        true
    }
    fn claim(&mut self) -> bool {
        let Self::Quiescent(range) = self else {
            return false;
        };
        *self = Self::Firmware(range.clone());
        true
    }
}

static BOOT: RawSpinLock<Aperture> = RawSpinLock::new(Aperture::Absent);

#[cfg(feature = "se3588-hdmi")]
pub(super) fn sealed_aperture(expected: Range<usize>) -> bool {
    matches!(&*BOOT.lock_irqsave(), Aperture::Firmware(range) if *range == expected)
}

/// Record the physical interval after the last early writer has returned.
pub fn inherit_display(aperture: Range<usize>) {
    let mut state = BOOT.lock_irqsave();
    if matches!(*state, Aperture::Absent) && !aperture.is_empty() {
        *state = Aperture::Quiescent(aperture)
    }
}

/// Revoke the conflicting inherited image before destructive transport access.
/// A transport with no proven physical scanout range must pass None.
pub fn claim_native_display(aperture: Option<Range<usize>>) -> bool {
    BOOT.lock_irqsave().native(aperture)
}

/// Seal the surviving aperture against all further conflicting resets.
pub fn claim_firmware_display() -> bool {
    BOOT.lock_irqsave().claim()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reset_revokes_only_conflicting_or_unknown_scanout() {
        let mut owner = Aperture::Quiescent(0x1000..0x3000);
        assert!(owner.native(Some(0x3000..0x5000)));
        assert!(owner.claim());
        assert!(!owner.claim());
        assert!(!owner.native(Some(0x2000..0x4000)));
        assert!(!owner.native(None));
        assert!(owner.native(Some(0..0x1000)));
        for range in [None, Some(0x800..0x1800)] {
            let mut owner = Aperture::Quiescent(0x1000..0x3000);
            assert!(owner.native(range));
            assert!(!owner.claim());
        }
    }
}
