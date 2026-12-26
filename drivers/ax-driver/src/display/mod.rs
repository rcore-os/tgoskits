mod binding;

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
