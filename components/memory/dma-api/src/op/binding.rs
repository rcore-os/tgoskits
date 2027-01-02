use alloc::sync::Arc;
use core::num::NonZeroUsize;

use crate::{
    DirectWindows, DmaAccessError, DmaConstraints, DmaDirection, DmaDomainId, DmaError,
    SharedBinding, SharedPages,
};

/// Address-domain identity, verified placement and optional persistent bindings.
/// The default direct domain authorizes neither placement nor shared translation.
pub trait DmaBinding {
    /// Identity of the device address space implemented by this backend.
    ///
    /// Translated backends must override this method. It is checked when a
    /// device capability is constructed, so metadata alone cannot claim an
    /// IOMMU domain while its backend still returns physical addresses.
    fn domain_id(&self) -> DmaDomainId {
        DmaDomainId::Direct
    }

    /// Returns the bound direct windows and constraints for physical placement.
    ///
    /// The effective constraints may only be narrower than the supplied
    /// constraints. Absence of verified windows is an error, not identity.
    /// This method does not retain backing memory or grant DMA access.
    fn direct_placement(
        &self,
        _size: NonZeroUsize,
        _constraints: DmaConstraints,
    ) -> Result<(&DirectWindows, DmaConstraints), DmaError> {
        Err(DmaError::Unsupported("direct placement"))
    }

    /// Installs a persistent translation for pinned pages and `direction`.
    ///
    /// Install only the requested device permissions and honor `constraints`.
    /// Implementations must keep the pages in the backend's release record.
    /// Failed installation must undo the installed prefix and synchronize its
    /// invalidation before releasing the pages or IOVA. On failure to undo
    /// installation or invalidate, the record must remain in quarantine.
    /// Device address mask, segment boundary, and segment-size constraints
    /// apply to the device-visible logical length (`pages.len()`). IOVA
    /// reservation rounds up to whole pages covering `pages.len()`, trailing
    /// padding pages beyond that coverage must not be mapped or exposed to the
    /// device, and the published segment length must equal `pages.len()`.
    /// Physical-limit checks must cover every physical page actually mapped.
    /// Direct capabilities use verified windows instead of this hook.
    fn map_shared(
        self: Arc<Self>,
        _pages: SharedPages,
        _direction: DmaDirection,
        _constraints: DmaConstraints,
    ) -> Result<SharedBinding, DmaAccessError> {
        Err(DmaAccessError::Unsupported("shared translation"))
    }

    /// Reports the inclusive physical-address limit for shared translation.
    ///
    /// `None` means the backend supplies no proven physical-address limit, so
    /// callers planning shared allocation or strict shared binding must reject
    /// the request instead of choosing an arbitrary address.
    fn shared_phys_limit(&self) -> Option<u64> {
        None
    }
}
