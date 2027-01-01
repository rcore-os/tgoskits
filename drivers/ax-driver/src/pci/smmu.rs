//! Arm SMMUv3 firmware discovery and ArceOS physical-memory adapter.

extern crate alloc;

use alloc::{format, sync::Arc};
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use arm_smmu_v3::{PhysicalMemory, PhysicalRegion, Smmu};
use ax_alloc::{PageRequest, PageSegment, UsageKind, global_allocator};
use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};
use ax_sync::RawSpinLock;
use log::info;
use rdif_iommu::{
    DmaDomainId, Iommu, IommuController, IommuDomain, IommuError, IovaWindow, MapPermissions,
    StreamId,
};
use rdrive::{
    probe::{
        OnProbeError,
        acpi::{AcpiResourceAddress, ProbeAcpi},
    },
    register::{ProbeFdt, ProbeKind, ProbeLevel, ProbePriority},
};

struct SmmuMemory;

static MEMORY: SmmuMemory = SmmuMemory;
static CONTROLLER: RawSpinLock<Option<Arc<SmmuController>>> = RawSpinLock::new(None);

/// ArceOS owns serialization; the portable SMMU only accepts mutable access.
/// Probe and DMA mapping run outside hard IRQs. SMMU transactions may allocate
/// physical pages while holding this lock; the page allocator does not call
/// back into the IOMMU.
struct SmmuController {
    hardware: Arc<RawSpinLock<Smmu>>,
}

impl IommuController for SmmuController {
    fn bind(&self, stream: StreamId) -> Result<Arc<dyn IommuDomain>, IommuError> {
        let id = self.hardware.lock().bind(stream)?;
        Ok(Arc::new(AttachedDomain {
            stream,
            id,
            hardware: self.hardware.clone(),
        }))
    }
}

struct AttachedDomain {
    stream: StreamId,
    id: DmaDomainId,
    hardware: Arc<RawSpinLock<Smmu>>,
}

impl IommuDomain for AttachedDomain {
    fn id(&self) -> DmaDomainId {
        self.id
    }

    fn window(&self) -> IovaWindow {
        Smmu::window()
    }

    fn physical_limit(&self) -> Option<u64> {
        Some(self.hardware.lock().physical_limit())
    }

    fn map_pages(
        &self,
        iova: u64,
        physical: u64,
        len: usize,
        permissions: MapPermissions,
    ) -> Result<(), IommuError> {
        self.hardware
            .lock()
            .map_pages(self.stream, iova, physical, len, permissions)
    }

    fn unmap_and_sync(&self, iova: u64, len: usize) -> Result<(), IommuError> {
        self.hardware.lock().unmap_and_sync(self.stream, iova, len)
    }

    fn supports_permissions(&self, permissions: MapPermissions) -> bool {
        // The descriptor this controller programs for every stream carries the
        // attribute slots the leaf encoder selects, so the answer is a property of
        // the controller mode rather than of this binding.
        Smmu::supports_permissions(permissions)
    }
}

// SAFETY: the ArceOS page allocator returns directly addressable, physically
// contiguous pages, and the probe below refuses a walker the firmware does not
// describe as coherent, so every region this provider hands out is coherent for
// SMMU table walks and queue accesses. Each region is one raw contiguous
// allocation whose physical start comes from the allocator, and `deallocate`
// rebuilds that same segment from the pointer and layout it retires.
unsafe impl PhysicalMemory for SmmuMemory {
    fn allocate(&'static self, layout: Layout) -> Result<PhysicalRegion, IommuError> {
        // Whole pages back every SMMU structure, so both alignments start at the
        // base page size the allocator can serve.
        let align = layout.align().max(PAGE_SIZE_4K);
        let count = NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K))
            .ok_or(IommuError::InvalidLength)?;
        // Translation storage is accounted separately from DMA transfers, so a
        // usage reader can still tell the controller's own tables from buffers.
        let request = PageRequest::contiguous(count, UsageKind::PageTable)
            .with_physical_alignment(align)
            .with_virtual_alignment(align);
        let pages = global_allocator()
            .allocate_pages(request)
            .map_err(|_| IommuError::OutOfMemory)?;
        // The raw hand-off keeps the release obligation explicit for an owner
        // that may only report a pointer, a physical start and a layout.
        let segment = pages
            .into_raw_contiguous()
            .map_err(|_| IommuError::OutOfMemory)?;
        let Some(ptr) = NonNull::new(segment.virtual_start.as_usize() as *mut u8) else {
            // SAFETY: `segment` is the live allocation that was just handed over.
            unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
            return Err(IommuError::InvalidAddress);
        };
        if !segment.physical_start.as_usize().is_multiple_of(align)
            || !segment.virtual_start.as_usize().is_multiple_of(align)
        {
            // The hardware contract needs both alignments; a run that does not
            // carry them is returned instead of being published.
            // SAFETY: `segment` is the live allocation that was just handed over.
            unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
            return Err(IommuError::InvalidAddress);
        }
        // The walker and the queues read whole pages, so the complete run is
        // cleared even when the caller's layout is shorter than its last page.
        // SAFETY: `segment` is the only live owner of this writable run.
        unsafe { ptr.as_ptr().write_bytes(0, count.get() * PAGE_SIZE_4K) };
        let physical = segment.physical_start.as_usize() as u64;
        // SAFETY: the pointer and the physical range are the ones the allocator
        // proved for this complete run, this region is their only owner, and the
        // run is cleared above before the controller can reach it.
        Ok(unsafe { PhysicalRegion::new(ptr, physical, layout, self) })
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, physical: u64, layout: Layout) {
        let Some(count) = NonZeroUsize::new(layout.size().div_ceil(PAGE_SIZE_4K)) else {
            // A zero-sized layout never produced an allocation to release.
            return;
        };
        // The region reports the proven start it was published with, and the raw
        // path only returns the original CPU start and page count, so the segment
        // is rebuilt from the retired region instead of a second owner map.
        let segment = PageSegment {
            physical_start: PhysAddr::from_usize(physical as usize),
            virtual_start: VirtAddr::from_usize(ptr.as_ptr() as usize),
            page_count: count,
        };
        // SAFETY: the caller passes the exact values of one live allocation of
        // this provider after SMMU access stopped, so `segment` is the one
        // `into_raw_contiguous` produced from a `UsageKind::PageTable` request.
        unsafe { global_allocator().release_raw_contiguous(segment, UsageKind::PageTable) };
    }
}

crate::model_register!(
    name: "Arm SMMUv3",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::MSI,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["arm,smmu-v3"],
            on_probe: probe_smmu
        },
        ProbeKind::Acpi {
            ids: &[],
            on_probe: probe_acpi_smmu
        },
    ],
);

fn probe_smmu(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, platform) = probe.into_parts();
    probe_smmu_node(info, platform)
}

fn probe_smmu_node(
    info: rdrive::register::FdtInfo<'_>,
    platform: rdrive::PlatformDevice,
) -> Result<(), OnProbeError> {
    let node = info.node.as_node();
    if node.get_property("dma-coherent").is_none() {
        return Err(OnProbeError::Unsupported(
            "Arm SMMUv3 non-coherent table walker is not supported",
        ));
    }
    if node
        .get_property("#iommu-cells")
        .and_then(|prop| prop.get_u32())
        != Some(1)
    {
        return Err(OnProbeError::other("Arm SMMUv3 requires #iommu-cells = 1"));
    }
    if info.interrupts().len() < 4 {
        return Err(OnProbeError::other(
            "Arm SMMUv3 is missing firmware interrupts",
        ));
    }
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other("Arm SMMUv3 has no register range"))?;
    if reg.size.unwrap_or(0) < 0x2_0000 {
        return Err(OnProbeError::other(
            "Arm SMMUv3 register range is too small",
        ));
    }
    platform.register(init_controller(reg.address as u64)?);
    Ok(())
}

fn probe_acpi_smmu(probe: ProbeAcpi<'_>) -> Result<(), OnProbeError> {
    let system = probe.info().root;
    let base = system
        .pci_smmuv3_controller()?
        .ok_or(OnProbeError::NotMatch)?;
    let resource = AcpiResourceAddress::memory(base);
    if system.resource_address_to_device_id(resource).is_some() {
        return Err(OnProbeError::other(
            "IORT SMMUv3 register range is already claimed",
        ));
    }
    probe.register_root_resource_device(resource, init_controller(base)?);
    Ok(())
}

fn init_controller(base: u64) -> Result<Iommu, OnProbeError> {
    if CONTROLLER.lock().is_some() {
        return Err(OnProbeError::Unsupported(
            "only one Arm SMMUv3 controller is supported",
        ));
    }

    let start = usize::try_from(base)
        .ok()
        .filter(|start| start.is_multiple_of(PAGE_SIZE_4K) && start.checked_add(0x2_0000).is_some())
        .ok_or_else(|| OnProbeError::other("invalid SMMUv3 MMIO range"))?;
    let mmio = crate::mmio::iomap(start, 0x2_0000)?;
    // SAFETY: serial boot probing owns the firmware-described register range
    // (FDT reg or the generic IORT SMMUv3 window). iomap retains this Device
    // mapping for the kernel lifetime. Smmu::new refuses live firmware queues
    // or a non-coherent walker before programming any translation structures.
    let smmu = unsafe { Smmu::new(mmio, &MEMORY) }
        .map_err(|err| OnProbeError::other(format!("Arm SMMUv3 initialization failed: {err:?}")))?;
    let controller = Arc::new(SmmuController {
        hardware: Arc::new(RawSpinLock::new_initialized(smmu)),
    });
    *CONTROLLER.lock() = Some(controller.clone());
    info!("Arm SMMUv3 initialized");
    Ok(Iommu::new("arm-smmu-v3", controller))
}

pub(super) fn fault_count() -> Result<u64, OnProbeError> {
    let smmu = CONTROLLER
        .lock()
        .as_ref()
        .cloned()
        .ok_or_else(|| OnProbeError::other("Arm SMMUv3 controller is unavailable"))?;
    let mut hardware = smmu.hardware.try_lock().ok_or_else(|| {
        OnProbeError::other("Arm SMMUv3 controller is busy while draining faults")
    })?;
    hardware
        .fault_count()
        .map_err(|err| OnProbeError::other(format!("failed to drain SMMU faults: {err}")))
}

pub(super) fn drain_faults() -> Result<alloc::vec::Vec<arm_smmu_v3::SmmuFault>, OnProbeError> {
    let smmu = CONTROLLER
        .lock()
        .as_ref()
        .cloned()
        .ok_or_else(|| OnProbeError::other("Arm SMMUv3 controller is unavailable"))?;
    let mut hardware = smmu.hardware.try_lock().ok_or_else(|| {
        OnProbeError::other("Arm SMMUv3 controller is busy while draining faults")
    })?;
    hardware
        .drain_faults()
        .map_err(|err| OnProbeError::other(format!("failed to drain SMMU faults: {err}")))
}
