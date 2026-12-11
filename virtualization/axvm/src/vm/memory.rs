//! VM memory region planning.

use std::{alloc::Layout, vec::Vec};

use axaddrspace::MappingFlags;
use axvm_types::{GuestPhysAddr, GuestRamRequest, RamSource, VmMemConfig, VmMemMappingType};
use axvmconfig::MemoryRegionConfig;

use super::{AxVM, VMMemoryRegion};
use crate::{AxVmResult, ax_err_type};

const VM_MEMORY_ALIGN: usize = 2 * 1024 * 1024;

/// Prepared memory regions for one VM.
#[derive(Debug, Clone)]
pub struct PreparedMemoryLayout {
    main_memory: VMMemoryRegion,
    regions: Vec<VMMemoryRegion>,
}

impl PreparedMemoryLayout {
    fn new(regions: Vec<VMMemoryRegion>) -> AxVmResult<Self> {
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

pub(crate) trait MemoryRegionMapper {
    fn prepared_memory_regions(&self) -> Vec<VMMemoryRegion>;
    fn allocate_memory_region(
        &mut self,
        layout: Layout,
        gpa: Option<GuestPhysAddr>,
    ) -> AxVmResult<()>;
    fn map_reserved_memory_region(
        &mut self,
        layout: Layout,
        gpa: Option<GuestPhysAddr>,
        flags: MappingFlags,
    ) -> AxVmResult;
    fn allocate_ram_request(&mut self, request: &GuestRamRequest) -> AxVmResult<()>;
}

impl MemoryRegionMapper for AxVM {
    fn prepared_memory_regions(&self) -> Vec<VMMemoryRegion> {
        self.memory_regions()
    }

    fn allocate_memory_region(
        &mut self,
        layout: Layout,
        gpa: Option<GuestPhysAddr>,
    ) -> AxVmResult<()> {
        self.alloc_memory_region(layout, gpa).map(|_| ())
    }

    fn map_reserved_memory_region(
        &mut self,
        layout: Layout,
        gpa: Option<GuestPhysAddr>,
        flags: MappingFlags,
    ) -> AxVmResult {
        self.map_reserved_memory_region(layout, gpa, flags)
    }

    fn allocate_ram_request(&mut self, request: &GuestRamRequest) -> AxVmResult<()> {
        self.allocate_ram_request(request)
    }
}

pub(crate) struct MemoryLayoutBuilder<'a, M: MemoryRegionMapper + ?Sized> {
    mapper: &'a mut M,
    configs: &'a [MemoryRegionConfig],
}

impl<'a, M: MemoryRegionMapper + ?Sized> MemoryLayoutBuilder<'a, M> {
    pub(crate) const fn new(mapper: &'a mut M, configs: &'a [MemoryRegionConfig]) -> Self {
        Self { mapper, configs }
    }

    pub(crate) fn prepare(&mut self) -> AxVmResult<PreparedMemoryLayout> {
        let existing = self.mapper.prepared_memory_regions();
        if !existing.is_empty() {
            return PreparedMemoryLayout::new(existing);
        }

        for config in self.configs {
            match config {
                MemoryRegionConfig::Legacy(config) => {
                    let plan = MemoryRegionPlan::from_config(config)?;
                    if plan.maps_reserved_memory() {
                        self.mapper.map_reserved_memory_region(
                            plan.layout(),
                            plan.configured_gpa(),
                            plan.flags,
                        )?;
                    } else {
                        self.mapper
                            .allocate_memory_region(plan.layout(), plan.configured_gpa())?;
                    }
                }
                MemoryRegionConfig::Named(request) => {
                    if matches!(request.source(), RamSource::Assigned { .. }) {
                        return Err(ax_err_type!(
                            Unsupported,
                            "assigned guest RAM needs a platform owner that signs a lease"
                        ));
                    }
                    self.mapper.allocate_ram_request(request)?;
                }
            }
        }

        PreparedMemoryLayout::new(self.mapper.prepared_memory_regions())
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
    regions: &[MemoryRegionConfig],
    allow_identity: bool,
    target: &'static str,
) -> AxVmResult<()> {
    use axvm_types::GuestPlacement;

    if allow_identity {
        return Ok(());
    }
    for region in regions {
        if let Some(request) = region.named()
            && request.placement() == GuestPlacement::Identity
        {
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

/// One planned guest memory mapping operation.
#[derive(Debug, Clone)]
pub(crate) struct MemoryRegionPlan {
    configured_gpa: Option<GuestPhysAddr>,
    layout: Layout,
    map_type: VmMemMappingType,
    flags: MappingFlags,
}

impl MemoryRegionPlan {
    pub(crate) fn from_config(config: &VmMemConfig) -> AxVmResult<Self> {
        let layout = Layout::from_size_align(config.size, VM_MEMORY_ALIGN).map_err(|err| {
            ax_err_type!(
                InvalidInput,
                std::format!("invalid VM memory region {config:?}: {err:?}")
            )
        })?;
        let configured_gpa = match config.map_type {
            VmMemMappingType::MapIdentical => None,
            VmMemMappingType::MapAlloc | VmMemMappingType::MapReserved => {
                Some(GuestPhysAddr::from(config.gpa))
            }
        };
        Ok(Self {
            configured_gpa,
            layout,
            map_type: config.map_type.clone(),
            flags: MappingFlags::from_bits(config.flags)
                .ok_or_else(|| ax_err_type!(InvalidInput, "invalid VM memory permissions"))?,
        })
    }

    pub(crate) fn configured_gpa(&self) -> Option<GuestPhysAddr> {
        self.configured_gpa
    }

    pub(crate) const fn layout(&self) -> Layout {
        self.layout
    }

    pub(crate) const fn maps_reserved_memory(&self) -> bool {
        matches!(self.map_type, VmMemMappingType::MapReserved)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        vec,
    };

    use super::*;

    #[derive(Default)]
    struct FakeMemoryMapper {
        regions: RefCell<Vec<VMMemoryRegion>>,
        map_reserved_calls: Cell<usize>,
        reserved_flags: Cell<Option<MappingFlags>>,
    }

    impl MemoryRegionMapper for FakeMemoryMapper {
        fn prepared_memory_regions(&self) -> Vec<VMMemoryRegion> {
            self.regions.borrow().clone()
        }

        fn allocate_memory_region(
            &mut self,
            layout: Layout,
            gpa: Option<GuestPhysAddr>,
        ) -> AxVmResult<()> {
            let gpa = gpa.unwrap_or_else(|| GuestPhysAddr::from(0x5000_0000));
            self.regions.borrow_mut().push(VMMemoryRegion {
                gpa,
                hva: gpa.as_usize().into(),
                hpa: gpa.as_usize().into(),
                layout,
                needs_dealloc: true,
            });
            Ok(())
        }

        fn map_reserved_memory_region(
            &mut self,
            layout: Layout,
            gpa: Option<GuestPhysAddr>,
            flags: MappingFlags,
        ) -> AxVmResult {
            let gpa = gpa.ok_or_else(|| ax_err_type!(InvalidInput, "reserved GPA is required"))?;
            self.reserved_flags.set(Some(flags));
            self.map_reserved_calls
                .set(self.map_reserved_calls.get() + 1);
            self.regions.borrow_mut().push(VMMemoryRegion {
                gpa,
                hva: gpa.as_usize().into(),
                hpa: gpa.as_usize().into(),
                layout,
                needs_dealloc: false,
            });
            Ok(())
        }

        fn allocate_ram_request(&mut self, request: &GuestRamRequest) -> AxVmResult<()> {
            let size = request.size_bytes();
            let gpa = request
                .fixed_gpa()
                .unwrap_or_else(|| GuestPhysAddr::from(0x6000_0000));
            let layout = Layout::from_size_align(size, 0x20_0000).unwrap();
            self.regions.borrow_mut().push(VMMemoryRegion {
                gpa,
                hva: gpa.as_usize().into(),
                hpa: 0x1_0000_0000usize.into(),
                layout,
                needs_dealloc: true,
            });
            Ok(())
        }
    }

    #[test]
    fn memory_region_plan_preserves_mapping_intent_from_vm_config() {
        let alloc = VmMemConfig {
            gpa: 0x8000_0000,
            size: 0x20_0000,
            flags: 0,
            map_type: VmMemMappingType::MapAlloc,
        };
        let reserved = VmMemConfig {
            gpa: 0x9000_0000,
            size: 0x10_0000,
            flags: 0,
            map_type: VmMemMappingType::MapReserved,
        };
        let identical = VmMemConfig {
            gpa: 0,
            size: 0x10_0000,
            flags: 0,
            map_type: VmMemMappingType::MapIdentical,
        };

        assert_eq!(
            MemoryRegionPlan::from_config(&alloc)
                .unwrap()
                .configured_gpa(),
            Some(GuestPhysAddr::from(0x8000_0000))
        );
        assert!(
            !MemoryRegionPlan::from_config(&alloc)
                .unwrap()
                .maps_reserved_memory()
        );
        assert!(
            MemoryRegionPlan::from_config(&reserved)
                .unwrap()
                .maps_reserved_memory()
        );
        assert!(
            MemoryRegionPlan::from_config(&identical)
                .unwrap()
                .configured_gpa()
                .is_none()
        );
    }

    #[test]
    fn prepare_memory_layout_maps_configured_reserved_region_once() {
        let mut mapper = FakeMemoryMapper::default();
        let configs = vec![
            VmMemConfig {
                gpa: 0x4000_0000,
                size: 0x20_0000,
                flags: MappingFlags::READ.bits(),
                map_type: VmMemMappingType::MapReserved,
            }
            .into(),
        ];
        let mut builder = MemoryLayoutBuilder::new(&mut mapper, &configs);

        let layout = builder.prepare().unwrap();
        let again = builder.prepare().unwrap();

        assert_eq!(layout.main_memory().gpa, GuestPhysAddr::from(0x4000_0000));
        assert_eq!(layout.regions().len(), 1);
        assert_eq!(again.regions().len(), 1);
        assert_eq!(mapper.map_reserved_calls.get(), 1);
        assert_eq!(mapper.reserved_flags.get(), Some(MappingFlags::READ));
    }

    #[test]
    fn prepare_memory_layout_reaches_the_named_allocation_path() {
        let request = GuestRamRequest::try_new(
            core::num::NonZeroUsize::new(0x20_0000).unwrap(),
            RamSource::Allocate {
                constraints: axvm_types::PageConstraints::from_bounds(
                    0x20_0000,
                    Some((0x4000_0000, 0x4020_0000)),
                ),
            },
            axvm_types::GuestPlacement::Fixed(GuestPhysAddr::from(0x4000_0000)),
            axvm_types::GuestPermissions::read_write_execute(),
        )
        .unwrap();
        let configs = vec![MemoryRegionConfig::Named(request)];
        let mut mapper = FakeMemoryMapper::default();

        let layout = MemoryLayoutBuilder::new(&mut mapper, &configs)
            .prepare()
            .unwrap();

        assert_eq!(layout.main_memory().gpa, GuestPhysAddr::from(0x4000_0000));
        assert_eq!(layout.main_memory().host_paddr(), 0x1_0000_0000usize.into());
        assert!(!layout.main_memory().is_identical());
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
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

    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    #[test]
    fn named_identity_needs_a_target_that_can_serve_it() {
        use axvm_types::GuestPlacement;

        let fixed = MemoryRegionConfig::Named(request_with(GuestPlacement::Fixed(
            GuestPhysAddr::from(0x4000_0000),
        )));
        assert!(validate_named_ram_support(&[fixed], false, "test-target").is_ok());

        let identity = MemoryRegionConfig::Named(request_with(GuestPlacement::Identity));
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
