//! Architecture-neutral PCI topology and root state.
//!
//! This module owns Type-0 function identities, deterministic BDF and
//! 32-bit memory-BAR placement, the 4 KiB Type-0 config image, and mutable
//! root-owned config/BAR decode state. Conventional capabilities remain in
//! the first 256 bytes. Architecture frontends and runtime endpoint binding
//! are separate layers.

mod address;
mod bar;
mod capability;
mod config;
mod config_layout;
mod error;
mod frontend;
mod function;
mod graph;
mod msix;
mod placement;
mod root;
mod runtime;
mod topology;

#[cfg(target_arch = "x86_64")]
pub(crate) use config::read_bytes;
pub(crate) use root::all_ones;

pub(crate) const FOUR_GIB: u64 = 1 << 32;

pub use address::{ConfigOffset, PciBarIndex, PciBdf, PciSegment};
pub use bar::{PciBarDecodePolicy, PciMemoryBar};
pub use capability::{
    PciCapabilityByteMode, PciCapabilityEffectAccess, PciCapabilityEffectRegion, PciCapabilityId,
    PciCapabilityLayout, PciCapabilitySnapshot, PciCapabilitySpec, PciConfigEffectId,
};
pub use error::{PciError, PciResult};
pub use frontend::{PciEcamConfigFrontend, PciMemoryApertureDevice, PciRootLifecycle};
pub use function::{PciClass, PciEndpointIdentity, PciFunctionSpec};
pub use graph::{
    PciFunctionRequirement, PciHostKey, PciHostProvider, PciIntxPin, PciIntxRequirement,
    PciIntxRouter, ResolvedPciIntx,
};
pub use msix::{
    MSIX_BAR_INDEX, MSIX_BAR_SIZE, MSIX_CAPABILITY_ID, MSIX_MESSAGE_CONTROL_ENABLE,
    MSIX_MESSAGE_CONTROL_FUNCTION_MASK, MSIX_PBA_OFFSET, MSIX_TABLE_ENTRY_SIZE, MSIX_TABLE_OFFSET,
    MsixState, MsixTableEntry, msix_capability_spec,
};
pub use root::{PciBarRoute, PciConfigWriteChange, PciRootState};
pub(crate) use runtime::PciBindingLease;
pub use runtime::{
    BarAssignment, EndpointIrqTransitionPermit, EndpointRouteToken, PausedPciWrite, PciBarAccess,
    PciBarRevision, PciCommandRevision, PciCommandState, PciConfigReadEffect, PciConfigWriteEffect,
    PciDirectChange, PciEndpointContext, PciFunction, PciOwnedConfigWrite, PciRootBinding,
    PciRootBindingKey,
};
pub(crate) use topology::PciTopologyBuilder;
pub use topology::{ResolvedPciBar, ResolvedPciFunction, ResolvedPciTopology};
