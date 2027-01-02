//! IOMMU controller and DMA translation domain driver interfaces.

#![no_std]

extern crate alloc;

use alloc::sync::Arc;
use core::{fmt, ops::BitOr};

use rdif_base::DriverGeneric;

/// Hardware stream identifier supplied by the PCI IOMMU map.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct StreamId(#[doc = "Raw PCI requester or stream identifier."] pub u32);

/// Unique identity of a translation domain, not a device address.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct DmaDomainId(#[doc = "Raw translation-domain identifier."] pub u64);

/// Half-open IOVA aperture. Address zero remains reserved for invalid DMA handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IovaWindow {
    /// First IOVA included in the half-open window.
    pub start: u64,
    /// First IOVA excluded from the half-open window.
    pub end: u64,
}

impl IovaWindow {
    /// Returns `true` when `[start, start + len)` lies entirely inside this
    /// window; returns `false` on arithmetic overflow.
    pub const fn contains(self, start: u64, len: usize) -> bool {
        match start.checked_add(len as u64) {
            Some(end) => start >= self.start && end <= self.end,
            None => false,
        }
    }
}

/// Access and memory type requested by a DMA mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapPermissions(u8);

impl MapPermissions {
    /// Permission to read target memory.
    pub const READ: Self = Self(1);
    /// Permission to write target memory.
    pub const WRITE: Self = Self(2);
    /// The physical target is an MMIO page, such as an MSI doorbell.
    pub const MMIO: Self = Self(4);
    /// The mapping needs Normal inner/outer non-cacheable attributes.
    ///
    /// This is not a hint: it states that the storage of the mapping is non-
    /// cacheable for the CPU, so a translation that installed cacheable attributes
    /// would make the two agents meet at different points of coherency. A domain
    /// must therefore accept the request only when it provably installs that
    /// memory type, and reject it with [`IommuError::UnsupportedHardware`]
    /// otherwise. [`Self::MMIO`] describes a device-targeted page instead of
    /// Normal memory, so the two cannot appear in one request.
    pub const NORMAL_NC: Self = Self(8);

    /// Returns whether read access is allowed.
    pub const fn can_read(self) -> bool {
        self.0 & Self::READ.0 != 0
    }

    /// Returns whether write access is allowed.
    pub const fn can_write(self) -> bool {
        self.0 & Self::WRITE.0 != 0
    }

    /// Returns whether the mapping targets MMIO rather than normal memory.
    pub const fn is_mmio(self) -> bool {
        self.0 & Self::MMIO.0 != 0
    }

    /// Whether the mapping asks for Normal non-cacheable memory.
    pub const fn requests_normal_nc(self) -> bool {
        self.0 & Self::NORMAL_NC.0 != 0
    }

    /// Whether the request describes exactly one usable memory type.
    ///
    /// [`Self::MMIO`] names a device page and [`Self::NORMAL_NC`] names Normal
    /// memory, so a request carrying both is a caller error rather than a hardware
    /// limitation. Access bits are validated separately, because a mapping may be
    /// legitimately read-only or write-only.
    pub const fn is_valid(self) -> bool {
        !(self.is_mmio() && self.requests_normal_nc())
    }

    /// Returns the union of two requests.
    ///
    /// This is the const form of `|`, so a caller can name one complete request as
    /// a constant instead of repeating its parts at every use.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Raw permission bits, for reporting and fixture comparison.
    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl BitOr for MapPermissions {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Errors reported by IOMMU controllers and DMA domains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IommuError {
    /// The hardware does not support the requested IOMMU operation.
    UnsupportedHardware,
    /// The IOVA or physical address is invalid or misaligned.
    InvalidAddress,
    /// The mapping length is zero, unaligned, or otherwise invalid.
    InvalidLength,
    /// The requested mapping permissions are invalid.
    InvalidPermissions,
    /// Memory needed to complete the operation could not be allocated.
    OutOfMemory,
    /// The hardware stream identifier is already bound to a domain.
    AlreadyBound,
    /// The requested IOVA range is already mapped.
    AlreadyMapped,
    /// The requested IOVA range is not mapped.
    NotMapped,
    /// The device has no usable stream identifiers for IOMMU binding.
    NoIdentifiers,
    /// The IOMMU controller is busy.
    Busy,
    /// A command submitted to the IOMMU timed out.
    CommandTimeout,
    /// The IOMMU rejected a command with the given hardware status code.
    CommandError(#[doc = "Hardware command status code reported by the IOMMU."] u32),
    /// The IOMMU command queue is full.
    QueueOverflow,
}

impl fmt::Display for IommuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IOMMU error: {self:?}")
    }
}

impl core::error::Error for IommuError {}

/// A bound device owns this domain for the lifetime of its DMA resources.
pub trait IommuDomain: Send + Sync {
    /// Returns the unique identifier of this DMA translation domain.
    fn id(&self) -> DmaDomainId;
    /// Returns the IOVA window available to mappings in this domain.
    fn window(&self) -> IovaWindow;

    /// Inclusive physical output limit for RAM in this domain, independent
    /// of the IOVA window. A provider without a proven limit must return
    /// `None`: shared-page placement cannot assume that every PA is encodable.
    fn physical_limit(&self) -> Option<u64> {
        None
    }

    /// Whether ordinary RAM mappings preserve the incoming bus attributes
    /// without selecting a cache policy in their page tables. This is not
    /// support for installing an explicit `NORMAL_NC` descriptor. Only a
    /// route proven compatible with the original non-cacheable CPU aliases
    /// may opt in.
    fn preserves_ram_attributes(&self) -> bool {
        false
    }

    /// Map a physically contiguous, page-aligned range of 4 KiB pages.
    ///
    /// A single-page call must leave that page unmapped on error. Callers
    /// using larger ranges must account for partial publication if rollback
    /// or its invalidation fails.
    fn map_pages(
        &self,
        iova: u64,
        physical: u64,
        len: usize,
        permissions: MapPermissions,
    ) -> Result<(), IommuError>;

    /// Reports whether this domain can install `permissions` for a RAM page.
    ///
    /// The answer is about the memory type the request names, not about access
    /// bits: a domain that cannot prove the effective attributes of
    /// [`MapPermissions::NORMAL_NC`] must answer `false` here and reject the same
    /// request in [`Self::map_pages`] with [`IommuError::UnsupportedHardware`],
    /// never install cacheable attributes instead. The default refuses a
    /// non-cacheable request, so a backend opts in only by proving its encoding.
    fn supports_permissions(&self, permissions: MapPermissions) -> bool {
        permissions.is_valid() && !permissions.requests_normal_nc()
    }

    /// Unmap and complete the IOTLB invalidation before returning success.
    /// A failed call requires the caller to quarantine the IOVA and backing pages.
    fn unmap_and_sync(&self, iova: u64, len: usize) -> Result<(), IommuError>;
}

/// Binds hardware streams to IOMMU translation domains.
pub trait IommuController: Send + Sync {
    /// Duplicate StreamIds are rejected; domains are not hot-swappable.
    fn bind(&self, stream: StreamId) -> Result<Arc<dyn IommuDomain>, IommuError>;
}

/// Registry-facing provider. The registry owns the controller while domains
/// retain their own reference to the hardware state.
pub struct Iommu {
    name: &'static str,
    inner: Arc<dyn IommuController>,
}

impl Iommu {
    /// Creates a registry-facing provider named `name` over `controller`.
    pub fn new(name: &'static str, controller: Arc<dyn IommuController>) -> Self {
        Self {
            name,
            inner: controller,
        }
    }

    /// Binds `stream` through the wrapped controller and returns its translation
    /// domain.
    pub fn bind(&self, stream: StreamId) -> Result<Arc<dyn IommuDomain>, IommuError> {
        self.inner.bind(stream)
    }
}

impl DriverGeneric for Iommu {
    fn name(&self) -> &str {
        self.name
    }
}
