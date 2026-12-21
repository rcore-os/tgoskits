use alloc::{boxed::Box, format, string::String};

use fdt_raw::FdtError;

use crate::DeviceId;

#[derive(thiserror::Error, Debug)]
/// Errors reported while initializing driver discovery from a platform source.
pub enum DriverError {
    #[error("FDT error: {0}")]
    /// The flattened device tree or firmware table could not be parsed or
    /// validated.
    Fdt(
        /// Diagnostic description of the firmware parsing failure.
        String,
    ),
    #[error("unsupported driver source: {0}")]
    /// The requested platform source or driver backend is not supported.
    Unsupported(
        /// Static description of the unsupported source or feature.
        &'static str,
    ),
    #[error("Unknown driver error: {0}")]
    /// A driver initialization failed for an unexpected reason.
    Unknown(
        /// Diagnostic description of the underlying failure.
        String,
    ),
}

/// Failure to prepare or publish an FDT child provider.
#[derive(thiserror::Error, Debug)]
pub enum FdtChildProviderError {
    #[error("FDT node {path} does not belong to the active device tree")]
    /// The prepared child node does not belong to the active device tree.
    ForeignNode {
        /// Path reported for the foreign FDT node.
        path: String,
    },
    #[error("FDT node {child_path} is not a direct child of {parent_path}")]
    /// The node is not an immediate child of the platform device's node.
    NotDirectChild {
        /// Path of the parent device whose child was requested.
        parent_path: String,
        /// Path of the node that failed the direct-child check.
        child_path: String,
    },
    #[error("FDT child provider {path} is disabled")]
    /// The FDT child is marked disabled and cannot publish a provider.
    Disabled {
        /// Path of the disabled FDT node.
        path: String,
    },
    #[error("device {device_id:?} has no FDT parent identity")]
    /// The parent platform device has no FDT identity to validate against.
    ParentHasNoFdtIdentity {
        /// Device ID of the parent without an FDT identity.
        device_id: DeviceId,
    },
    #[error(
        "FDT child provider {path} belongs to parent {expected_parent:?}, not {actual_parent:?}"
    )]
    /// The prepared child belongs to a different parent than the provider.
    ParentMismatch {
        /// Path of the child capability being published.
        path: String,
        /// Parent device ID expected by the prepared child handle.
        expected_parent: DeviceId,
        /// Parent device ID that attempted to publish the child.
        actual_parent: DeviceId,
    },
    #[error("FDT child provider {path} is already populated outside a child-provider owner")]
    /// The child node is already populated by a provider not represented as a
    /// parent-owned child capability.
    AlreadyPopulated {
        /// Path of the already populated FDT node.
        path: String,
    },
    #[error("FDT child provider {path} is owned by {owner:?}, not requesting parent {requester:?}")]
    /// Another platform device already owns the child capability.
    OwnershipConflict {
        /// Path of the contested FDT child node.
        path: String,
        /// Device ID of the existing owner.
        owner: DeviceId,
        /// Device ID of the parent that attempted the publication.
        requester: DeviceId,
    },
    #[error("device {path} already exposes capability {interface}")]
    /// The child device already exposes a capability with the same interface.
    DuplicateCapability {
        /// Path of the device that already has the capability.
        path: String,
        /// Rust interface or capability name that was duplicated.
        interface: &'static str,
    },
}

impl From<FdtError> for DriverError {
    fn from(value: FdtError) -> Self {
        Self::Fdt(format!("{value:?}"))
    }
}

impl From<Box<dyn core::error::Error>> for DriverError {
    fn from(value: Box<dyn core::error::Error>) -> Self {
        Self::Unknown(format!("{value:?}"))
    }
}
