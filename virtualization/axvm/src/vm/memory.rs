//! VM memory region planning.

use std::vec::Vec;

#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
use axvm_types::GuestRamRequest;

use super::VMMemoryRegion;
use crate::{AxVmResult, ax_err_type};

/// Prepared memory regions for one VM.
#[derive(Debug, Clone)]
pub struct PreparedMemoryLayout {
    main_memory: VMMemoryRegion,
    regions: Vec<VMMemoryRegion>,
}

impl PreparedMemoryLayout {
    pub(super) fn new(regions: Vec<VMMemoryRegion>) -> AxVmResult<Self> {
        let main_memory = regions
            .first()
            .cloned()
            .ok_or_else(|| ax_err_type!(InvalidData, "VM must have at least one memory region"))?;
        Ok(Self {
            main_memory,
            regions,
        })
    }

    /// Returns the primary memory region used by image and boot planning.
    pub fn main_memory(&self) -> &VMMemoryRegion {
        &self.main_memory
    }

    /// Returns all prepared VM memory regions.
    pub fn regions(&self) -> &[VMMemoryRegion] {
        &self.regions
    }
}

/// Rejects named RAM placements a target cannot complete before any mapping or
/// firmware publication.
///
/// A target without an identity-capable guest layout cannot turn an identity
/// placement into a configured guest address, so accepting one would leave the
/// firmware, the device plan and the committed stage-two mappings describing
/// different memory. The configuration is rejected instead.
#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
pub(crate) fn validate_named_ram_support(
    regions: &[GuestRamRequest],
    allow_identity: bool,
    target: &'static str,
) -> AxVmResult<()> {
    use axvm_types::GuestPlacement;

    if allow_identity {
        return Ok(());
    }
    for region in regions {
        if region.placement() == GuestPlacement::Identity {
            return Err(ax_err_type!(
                Unsupported,
                std::format!(
                    "{target} cannot place named guest RAM at its served host physical address; \
                     the firmware and device layout need a configured GPA"
                )
            ));
        }
    }
    Ok(())
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "loongarch64")))]
mod tests {
    use axvm_types::{GuestPhysAddr, RamSource};

    use super::*;
    fn request_with(placement: axvm_types::GuestPlacement) -> GuestRamRequest {
        GuestRamRequest::try_new(
            core::num::NonZeroUsize::new(0x20_0000).unwrap(),
            RamSource::Allocate {
                constraints: axvm_types::PageConstraints::new(0x20_0000, None),
            },
            placement,
            axvm_types::GuestPermissions::read_write_execute(),
        )
        .unwrap()
    }

    #[test]
    fn named_identity_needs_a_target_that_can_serve_it() {
        use axvm_types::GuestPlacement;

        let fixed = request_with(GuestPlacement::Fixed(GuestPhysAddr::from(0x4000_0000)));
        assert!(validate_named_ram_support(&[fixed], false, "test-target").is_ok());

        let identity = request_with(GuestPlacement::Identity);
        assert!(
            validate_named_ram_support(std::slice::from_ref(&identity), false, "test-target")
                .is_err(),
            "a target without identity support must reject the named identity placement"
        );
        assert!(
            validate_named_ram_support(&[identity], true, "test-target").is_ok(),
            "a target with identity support accepts it"
        );
    }
}
