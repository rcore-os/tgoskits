//! Resource construction owned exclusively by the VM control task.

use std::{alloc::Layout, boxed::Box, num::NonZeroUsize, string::String, sync::Arc, vec::Vec};

use ax_memory_addr::PAGE_SIZE_4K;
use ax_std::os::arceos::sync::RawSpinLock;
use axaddrspace::AddrSpace;
use axdevice::{
    DeviceRuntime, FwCfgKernelPayload, FwCfgPayloadSlot, FwCfgPlatformConfig, RuntimeAccessPorts,
};
use axvm_types::*;

use crate::{
    AxVmError, AxVmResult,
    arch::current::{ArchNestedPageTable, ArchVCpu},
    ax_err_type,
    boot::GuestBootDescription,
    config::{AxVMConfig, PhysCpuList},
    guest_memory::{GuestRange, MappingLease, RamBacking},
    host::{HostMemory, default_host, traits::HostRamRequest},
    layout::VmAddressLayout,
    vcpu::AxVCpu,
};

pub(crate) mod boot;
pub(crate) mod memory;
pub(crate) mod prepare;
pub(crate) mod stage2;
#[cfg(any(test, target_arch = "aarch64"))]
mod timer_wait;
pub use memory::PreparedMemoryLayout;
#[cfg(target_arch = "aarch64")]
pub(crate) use timer_wait::{VcpuTimerWaitGeneration, VcpuTimerWaitToken};

const VM_ASPACE_BASE: usize = 0;
const VM_ASPACE_SIZE: usize = 0x7fff_ffff_f000;
pub(crate) type VCpu = AxVCpu<ArchVCpu>;

/// Architecture-independent observation copied from the owning vCPU task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VcpuSnapshot {
    pub id: usize,
    pub state: VmVcpuState,
    pub phys_cpu_set: Option<usize>,
    /// Base policy sampled from the active host task; `None` without an owner task.
    pub host_base_policy: Option<crate::SchedulePolicy>,
}

pub(crate) fn width_mask(width: AccessWidth) -> usize {
    match width {
        AccessWidth::Byte => 0xff,
        AccessWidth::Word => 0xffff,
        AccessWidth::Dword => 0xffff_ffff,
        AccessWidth::Qword => usize::MAX,
    }
}
pub(crate) fn sign_extend_value(value: usize, width: AccessWidth) -> usize {
    match width {
        AccessWidth::Byte => (value as i8) as isize as usize,
        AccessWidth::Word => (value as i16) as isize as usize,
        AccessWidth::Dword => (value as i32) as isize as usize,
        AccessWidth::Qword => value,
    }
}

/// Stage-2 write provenance of the device assembly a run was prepared with.
///
/// The lifecycle owner reads this at the only translation-root decision: a
/// [`Self::Withheld`] run has no device able to install a stage-2 mapping, so its
/// live translations must still be exactly the RAM its own lease ledger owns.
#[derive(Clone, Copy)]
pub(crate) enum Stage2WriterProvenance {
    /// The assembly granted the VM-wide update port to direct-mapping devices.
    Issued,
    /// The assembly built the devices without the port and observed that no
    /// build asked for it, so this run has no device able to install a mapping.
    Withheld,
}

pub(crate) struct AxVMResources {
    /// Stage-2 mappings are shared with the direct-mapping device service.
    pub(crate) address_space: Arc<RawSpinLock<AddrSpace<ArchNestedPageTable>>>,
    /// Device-facing stage-2 update port for directly mapped BAR ranges.
    pub(crate) stage2_remap: Arc<stage2::AxStage2Remap>,
    /// Provenance of the port for the device assembly prepared for the next run.
    pub(crate) stage2_writer: Stage2WriterProvenance,
    pub(crate) nested_paging: NestedPagingConfig,
    pub(crate) memory_regions: Vec<VMMemoryRegion>,
    pub(crate) phys_cpu_ls: PhysCpuList,
    pub(crate) vcpu_list: Option<Box<[Option<VCpu>]>>,
    pub(crate) devices: Option<Arc<DeviceRuntime>>,
    pub(crate) interrupt_controller: Option<Arc<dyn axdevice_base::VirtualInterruptController>>,
    pub(crate) address_layout: Option<VmAddressLayout>,
    pub(crate) boot_description: GuestBootDescription,
    pub(crate) device_plan: Arc<crate::arch::current::ArchVmPlan>,
    pub(crate) memory_leases: Vec<MappingLease>,
}

impl AxVMResources {
    pub(crate) fn from_page_table(
        page_table: ArchNestedPageTable,
        device_plan: crate::arch::current::ArchVmPlan,
        build_nested_paging: impl FnOnce(HostPhysAddr) -> AxVmResult<NestedPagingConfig>,
    ) -> AxVmResult<Self> {
        let address_space = AddrSpace::new_empty(
            page_table,
            GuestPhysAddr::from(VM_ASPACE_BASE),
            VM_ASPACE_SIZE,
        )
        .map_err(|error| AxVmError::from_addrspace("create guest address space", error))?;
        let nested_paging = build_nested_paging(address_space.page_table_root())?;
        let address_space = Arc::new(RawSpinLock::new(address_space));
        let stage2_remap = Arc::new(stage2::AxStage2Remap::new(Arc::clone(&address_space)));
        Ok(Self {
            address_space,
            stage2_remap,
            stage2_writer: Stage2WriterProvenance::Issued,
            nested_paging,
            memory_regions: Vec::new(),
            phys_cpu_ls: PhysCpuList::default(),
            vcpu_list: None,
            devices: None,
            interrupt_controller: None,
            address_layout: None,
            boot_description: GuestBootDescription::none(),
            device_plan: Arc::new(device_plan),
            memory_leases: Vec::new(),
        })
    }

    pub(crate) fn planned_devices(&self) -> &crate::vm::prepare::device_plan::VmDevicePlan {
        use crate::vm::prepare::device_plan::ArchitectureVmPlan;

        self.device_plan.devices()
    }

    pub(crate) fn devices(&self) -> AxVmResult<Arc<DeviceRuntime>> {
        self.devices
            .clone()
            .ok_or_else(|| ax_err_type!(BadState, "VM devices are not prepared"))
    }

    pub(crate) fn reset_transient_resources(&mut self) -> AxVmResult<Option<Arc<DeviceRuntime>>> {
        if let Some(devices) = &self.devices {
            devices
                .stop_lifecycle_devices()
                .map_err(|error| AxVmError::device("stop VM devices", error))?;
        }
        self.vcpu_list = None;
        self.interrupt_controller = None;
        self.address_layout = None;
        // A retired run's nonissuance does not carry over: the next assembly
        // re-derives it, and until then this VM is treated as device-written.
        self.stage2_writer = Stage2WriterProvenance::Issued;
        let mut address_space = self.address_space.lock_irqsave();
        address_space.clear();
        self.stage2_remap.reset_registry();
        for lease in &self.memory_leases {
            address_space
                .map_linear(
                    lease.range.start,
                    lease.host,
                    lease.range.length,
                    lease.flags,
                )
                .map_err(|error| AxVmError::from_addrspace("restore guest RAM mappings", error))?;
        }
        Ok(self.devices.take())
    }
}

pub struct FwCfgDeviceConfig {
    pub base: GuestPhysAddr,
    pub size: usize,
    pub kernel: FwCfgKernelPayload,
    pub initrd: Option<Arc<[u8]>>,
    pub cmdline: Option<String>,
    pub cpu_num: u16,
    pub platform: FwCfgPlatformConfig,
}

/// Represents a memory region in a virtual machine.
#[derive(Debug, Clone)]
pub struct VMMemoryRegion {
    /// Guest physical address.
    pub gpa: GuestPhysAddr,
    /// Host virtual address.
    pub hva: HostVirtAddr,
    /// Host physical address the provider really served for this region.
    ///
    /// This is recorded from the mapping lease and never derived from the guest
    /// address or translated back from the host virtual view.
    pub hpa: HostPhysAddr,
    /// Memory layout of the region.
    pub layout: Layout,
    /// Whether this region was allocated by the allocator and needs to be deallocated
    pub needs_dealloc: bool,
}

impl VMMemoryRegion {
    /// Returns the size of the memory region.
    pub fn size(&self) -> usize {
        self.layout.size()
    }

    /// Returns the host physical address backing this guest memory region.
    pub fn host_paddr(&self) -> HostPhysAddr {
        self.hpa
    }

    /// Returns `true` if the guest physical address is identical to the host physical address.
    pub fn is_identical(&self) -> bool {
        self.gpa.as_usize() == self.host_paddr().as_usize()
    }
}

/// Construction state. It is moved into one control owner and is never shared.
pub(crate) struct AxVM {
    id: VMId,
    name: String,
    config: AxVMConfig,
    pub(crate) resources: AxVMResources,
    ports: RuntimeAccessPorts,
    fw_cfg_payload: Arc<FwCfgPayloadSlot>,
}

impl AxVM {
    pub(crate) fn new(mut config: AxVMConfig, ports: RuntimeAccessPorts) -> AxVmResult<Self> {
        let fw_cfg_payload = Arc::new(FwCfgPayloadSlot::new());
        let resources = crate::arch::current::CurrentArch::create_vm_resources(
            &mut config,
            fw_cfg_payload.clone(),
        )?;
        Ok(Self {
            id: config.id(),
            name: config.name(),
            config,
            resources,
            ports,
            fw_cfg_payload,
        })
    }

    pub(crate) const fn id(&self) -> VMId {
        self.id
    }
    pub(crate) fn name(&self) -> String {
        self.name.clone()
    }
    pub(crate) const fn config(&self) -> &AxVMConfig {
        &self.config
    }
    pub(crate) fn config_mut(&mut self) -> &mut AxVMConfig {
        &mut self.config
    }
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn uses_passthrough_address_space(&self) -> bool {
        self.config.uses_passthrough_address_space()
    }
    pub(crate) fn memory_regions(&self) -> Vec<VMMemoryRegion> {
        self.resources.memory_regions.clone()
    }
    pub(crate) fn nested_page_table_root(&self) -> HostPhysAddr {
        self.resources
            .address_space
            .lock_irqsave()
            .page_table_root()
    }
    pub(crate) fn device_access_ports(&self) -> RuntimeAccessPorts {
        self.ports.clone()
    }
    pub(crate) fn replace_access_ports(&mut self, ports: RuntimeAccessPorts) {
        self.ports = ports;
    }
    pub(crate) fn get_vcpu_affinities_pcpu_ids(&self) -> Vec<(usize, Option<usize>, usize)> {
        self.config.phys_cpu_ls.get_vcpu_affinities_pcpu_ids()
    }
    pub(crate) fn get_vcpu_guest_mpidrs(&self) -> Vec<(usize, u64)> {
        self.resources
            .vcpu_list
            .iter()
            .flat_map(|cpus| cpus.iter())
            .flatten()
            .filter_map(|cpu| cpu.guest_mpidr().map(|mpidr| (cpu.id(), mpidr)))
            .collect()
    }
    pub(crate) fn vcpu_snapshots(&self) -> Vec<VcpuSnapshot> {
        self.resources
            .vcpu_list
            .iter()
            .flat_map(|cpus| cpus.iter())
            .flatten()
            .map(|cpu| VcpuSnapshot {
                id: cpu.id(),
                state: cpu.state(),
                phys_cpu_set: cpu.phys_cpu_set(),
                host_base_policy: None,
            })
            .collect()
    }
    pub(crate) fn get_devices(&self) -> AxVmResult<Arc<DeviceRuntime>> {
        self.resources.devices()
    }
    pub(crate) fn device_count(&self) -> usize {
        self.resources
            .devices
            .as_ref()
            .map_or(0, |devices| devices.devices().count())
    }
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn with_architecture_plan<R>(
        &self,
        read: impl FnOnce(&crate::arch::current::ArchVmPlan) -> AxVmResult<R>,
    ) -> AxVmResult<R> {
        read(&self.resources.device_plan)
    }
    #[cfg(not(target_arch = "aarch64"))]
    pub(crate) fn with_planned_device_graph<R>(
        &self,
        read: impl FnOnce(&axdevice::ResolvedDeviceGraph) -> AxVmResult<R>,
    ) -> AxVmResult<R> {
        read(self.resources.planned_devices().graph())
    }
    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) fn set_guest_device_tree(
        &mut self,
        address: GuestPhysAddr,
        bytes: Vec<u8>,
    ) -> AxVmResult {
        self.config.set_dtb_load_gpa(address);
        self.resources
            .boot_description
            .set_device_tree(crate::boot::GuestFdtBuilder::from_bytes(bytes).build(address));
        Ok(())
    }
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn set_guest_acpi_tables(
        &mut self,
        address: GuestPhysAddr,
        bytes: Vec<u8>,
    ) -> AxVmResult {
        self.resources
            .boot_description
            .set_acpi_tables(crate::boot::GuestAcpiTables::generated(address, bytes));
        Ok(())
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    pub(crate) fn add_fw_cfg_device(&mut self, config: FwCfgDeviceConfig) -> AxVmResult {
        self.fw_cfg_payload
            .set(axdevice::FwCfgPayloadConfig {
                base: config.base,
                size: config.size,
                kernel: config.kernel,
                initrd: config.initrd,
                cmdline: config.cmdline,
                cpu_num: config.cpu_num,
                platform: config.platform,
            })
            .map_err(Into::into)
    }

    /// Discards the previous boot input after its run has fully retired.
    pub(crate) fn clear_boot_payload(&mut self) {
        drop(self.fw_cfg_payload.clear());
    }

    pub(crate) fn alloc_memory_region(
        &mut self,
        layout: Layout,
        guest: Option<GuestPhysAddr>,
    ) -> AxVmResult {
        let pages = NonZeroUsize::new(layout.size() / PAGE_SIZE_4K)
            .filter(|_| layout.size().is_multiple_of(PAGE_SIZE_4K))
            .ok_or_else(|| ax_err_type!(InvalidInput, "guest RAM size must be a page multiple"))?;
        // The provider places and owns the block; this request only states the
        // size and the alignment the configured region needs.
        let alignment = layout.align().max(PAGE_SIZE_4K);
        let request = HostRamRequest::new(pages, alignment, alignment, None)?;
        let backing = RamBacking::allocate(request)?;
        let host = backing.physical_start();
        let guest = guest.unwrap_or_else(|| host.as_usize().into());
        let flags =
            MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE | MappingFlags::USER;
        let lease = MappingLease::new(
            GuestRange::new(guest, layout.size())?,
            flags,
            backing.clone(),
            0,
        )?;
        self.resources
            .address_space
            .lock_irqsave()
            .map_linear(guest, lease.host, layout.size(), flags)
            .map_err(|error| AxVmError::from_addrspace("map allocated guest RAM", error))?;
        self.resources.memory_regions.push(VMMemoryRegion {
            gpa: guest,
            hva: backing.address(),
            hpa: lease.host,
            layout,
            needs_dealloc: true,
        });
        self.resources.memory_leases.push(lease);
        Ok(())
    }

    /// Allocates and maps one named guest RAM region.
    ///
    /// The named schema separates where the bytes come from from where the
    /// guest sees them: an allocation request becomes one [`HostRamRequest`]
    /// carrying the configured alignment and half-open range, the served block
    /// stays the published extent, and an identity placement takes the guest
    /// address from that served host physical start instead of a configured
    /// value. An assigned region is rejected: a name alone does not prove that
    /// any platform owner holds those bytes.
    pub(crate) fn allocate_ram_request(&mut self, request: &GuestRamRequest) -> AxVmResult<()> {
        let constraints = match request.source() {
            RamSource::Allocate { constraints } => *constraints,
            RamSource::Assigned { region } => {
                return Err(ax_err_type!(
                    Unsupported,
                    std::format!(
                        "assigned guest RAM region \"{}\" has no platform owner that signs a lease",
                        region.as_str()
                    )
                ));
            }
        };
        let size = request.size_bytes();
        let pages = NonZeroUsize::new(size / PAGE_SIZE_4K)
            .filter(|_| size.is_multiple_of(PAGE_SIZE_4K))
            .ok_or_else(|| ax_err_type!(InvalidInput, "guest RAM size must be a page multiple"))?;
        let alignment = constraints.alignment().max(PAGE_SIZE_4K);
        let host_request =
            HostRamRequest::new(pages, alignment, alignment, constraints.physical_range())?;
        let backing = RamBacking::allocate(host_request)?;
        let host = backing.physical_start();
        let guest = match request.placement() {
            GuestPlacement::Fixed(gpa) => gpa,
            GuestPlacement::Identity => GuestPhysAddr::from(host.as_usize()),
        };
        let permissions = request.permissions();
        let mut flags = MappingFlags::USER;
        if permissions.read() {
            flags |= MappingFlags::READ;
        }
        if permissions.write() {
            flags |= MappingFlags::WRITE;
        }
        if permissions.execute() {
            flags |= MappingFlags::EXECUTE;
        }
        let layout = Layout::from_size_align(size, alignment).map_err(|error| {
            ax_err_type!(
                InvalidInput,
                std::format!("invalid guest RAM layout: {error:?}")
            )
        })?;
        let lease = MappingLease::new(GuestRange::new(guest, size)?, flags, backing.clone(), 0)?;
        self.resources
            .address_space
            .lock_irqsave()
            .map_linear(guest, lease.host, size, flags)
            .map_err(|error| AxVmError::from_addrspace("map allocated guest RAM", error))?;
        self.resources.memory_regions.push(VMMemoryRegion {
            gpa: guest,
            hva: backing.address(),
            hpa: lease.host,
            layout,
            needs_dealloc: true,
        });
        self.resources.memory_leases.push(lease);
        Ok(())
    }

    pub(crate) fn map_reserved_memory_region(
        &mut self,
        layout: Layout,
        guest: Option<GuestPhysAddr>,
        flags: MappingFlags,
    ) -> AxVmResult {
        let guest =
            guest.ok_or_else(|| ax_err_type!(InvalidInput, "reserved memory GPA is required"))?;
        let host = HostPhysAddr::from(guest.as_usize());
        let virtual_address = default_host().phys_to_virt(host);
        // SAFETY: both starts describe the same configured range, which this
        // legacy branch still takes from the MapReserved configuration contract
        // for RAM excluded from the host allocator: `host` is the configured
        // guest address and `virtual_address` its host direct view, `size` is the
        // configured region length, and `ReservedRam` pins that claim as the
        // caller's lifetime owner. This proves neither ownership nor
        // authorization for guest RAM, does not widen the claimed range, and
        // updates of passthrough resources still require a separate DMA quiet
        // proof; the named RAM schema and platform grant removes this branch.
        let backing = unsafe {
            RamBacking::legacy_reserved(host, virtual_address, layout.size(), Arc::new(ReservedRam))
        };
        let flags = flags | MappingFlags::USER;
        let lease = MappingLease::new(GuestRange::new(guest, layout.size())?, flags, backing, 0)?;
        self.resources
            .address_space
            .lock_irqsave()
            .map_linear(guest, host, layout.size(), flags)
            .map_err(|error| AxVmError::from_addrspace("map reserved guest RAM", error))?;
        self.resources.memory_regions.push(VMMemoryRegion {
            gpa: guest,
            hva: virtual_address,
            hpa: host,
            layout,
            needs_dealloc: false,
        });
        self.resources.memory_leases.push(lease);
        Ok(())
    }

    pub(crate) fn prepare_memory_layout(&mut self) -> AxVmResult<PreparedMemoryLayout> {
        let configs = self.config.memory_regions().to_vec();
        let layout = memory::MemoryLayoutBuilder::new(self, &configs).prepare()?;
        let main = layout.main_memory();
        boot::BootImagePlan::new(main.gpa, main.is_identical()).apply_to_config(&mut self.config);
        Ok(layout)
    }

    /// Copies boot-time bytes into RAM that a published lease already owns.
    ///
    /// The whole range is resolved before anything is written, so a hole, an
    /// MMIO mapping or an overflowing length cannot leave a partially loaded
    /// image behind. Each piece is copied through its own lease, which also
    /// covers a run whose guest addresses are contiguous but whose backing is
    /// not.
    pub(crate) fn write_to_guest(&mut self, guest: GuestPhysAddr, input: &[u8]) -> AxVmResult {
        copy_ram_leases(&self.resources.memory_leases, guest, input)
    }
}

/// Copies one boot image into the RAM owned by `leases`.
///
/// The preflight in [`resolve_ram_copy`] runs to completion first, so a rejected
/// range leaves every lease byte as it was.
fn copy_ram_leases(leases: &[MappingLease], guest: GuestPhysAddr, input: &[u8]) -> AxVmResult {
    let extents = resolve_ram_copy(leases, guest, input.len())?;
    for extent in extents {
        let address = extent.host.as_mut_ptr();
        for index in 0..extent.count {
            // SAFETY: `resolve_ram_copy` proved that this piece is writable guest
            // RAM inside one retained lease, so the host bytes exist, are byte
            // aligned and stay valid while the lease is held. No Rust reference to
            // guest memory is created; the only slice is the caller-owned input.
            unsafe {
                address
                    .add(index)
                    .write_volatile(input[extent.source + index])
            };
        }
        // A guest may read this image with caches off, so release the lines of
        // exactly the bytes this lease received.
        crate::arch::current::make_guest_memory_visible(extent.host, extent.count);
    }
    Ok(())
}

/// Resolves one guest copy into ordered pieces of writable RAM leases.
fn resolve_ram_copy(
    leases: &[MappingLease],
    guest: GuestPhysAddr,
    length: usize,
) -> AxVmResult<Vec<RamExtent>> {
    let start = guest.as_usize();
    let end = start
        .checked_add(length)
        .ok_or_else(|| ax_err_type!(InvalidInput, "guest copy range overflows"))?;
    let mut extents = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let lease = leases
            .iter()
            .find(|lease| {
                let lease_start = lease.range.start.as_usize();
                cursor >= lease_start && cursor - lease_start < lease.range.length
            })
            .ok_or_else(|| ax_err_type!(InvalidInput, "guest copy is not backed by RAM"))?;
        if !lease.flags.contains(MappingFlags::WRITE) {
            return Err(ax_err_type!(
                BadState,
                "guest copy target RAM is not writable"
            ));
        }
        let offset = cursor - lease.range.start.as_usize();
        let count = (lease.range.length - offset).min(end - cursor);
        let host = lease
            .host_virtual_extent(offset, count)
            .ok_or_else(|| ax_err_type!(InvalidData, "guest copy exceeds its RAM backing"))?;
        extents.push(RamExtent {
            host,
            source: cursor - start,
            count,
        });
        cursor += count;
    }
    Ok(extents)
}

/// One piece of a boot copy: host destination, input offset and byte count.
struct RamExtent {
    host: HostVirtAddr,
    source: usize,
    count: usize,
}

/// Placeholder lifetime owner of the legacy reserved-memory branch.
///
/// It carries no allocation and proves nothing about the configured range. The
/// named RAM schema and platform grant replaces this branch.
struct ReservedRam;

// The copy preflight needs real host-provided RAM leases, which only the same
// boundary that serves `HostRam` can allocate.
#[cfg(all(test, feature = "host-test", not(target_os = "none")))]
mod tests {
    use std::vec;

    use super::*;
    use crate::{
        MemoryRevision, RunId, VmKey,
        guest_memory::{CommittedRam, DecodeMemory, MemoryUpdate},
    };

    const PAGE: usize = PAGE_SIZE_4K;
    const BASE: usize = 0x1000_0000;

    fn writable() -> MappingFlags {
        MappingFlags::READ | MappingFlags::WRITE
    }

    fn ram_lease(gpa: usize, flags: MappingFlags) -> MappingLease {
        MappingLease::allocate(
            GuestRange::new(GuestPhysAddr::from(gpa), PAGE).expect("page-aligned RAM range"),
            flags,
        )
        .expect("host-provided guest RAM")
    }

    /// Reads one guest byte through the leases instead of a translation.
    fn guest_byte(leases: &[MappingLease], gpa: usize) -> u8 {
        DecodeMemory::new(leases.to_vec())
            .read_byte(GuestPhysAddr::from(gpa))
            .expect("lease-backed guest byte")
    }

    #[test]
    fn boot_copy_splits_across_backings_and_keeps_earlier_bytes_when_the_rest_is_rejected() {
        let first = ram_lease(BASE, writable());
        let second = ram_lease(BASE + PAGE, writable());
        let both = [first.clone(), second.clone()];

        // Two adjacent guest pages served by two different backings: each half
        // must reach its own lease from the matching input offset.
        let mut image = vec![0x11u8; PAGE];
        image.extend(vec![0x22u8; PAGE]);
        copy_ram_leases(&both, GuestPhysAddr::from(BASE), &image)
            .expect("copy across two backings");
        assert_eq!(guest_byte(&both, BASE), 0x11);
        assert_eq!(guest_byte(&both, BASE + PAGE), 0x22);

        // A hole after the first page is rejected before the first byte moves.
        let image = vec![0x33u8; PAGE];
        let start = BASE + PAGE / 2;
        assert!(
            copy_ram_leases(
                std::slice::from_ref(&first),
                GuestPhysAddr::from(start),
                &image
            )
            .is_err()
        );
        assert_eq!(guest_byte(std::slice::from_ref(&first), start), 0x11);
        assert_eq!(
            guest_byte(std::slice::from_ref(&first), BASE + PAGE - 1),
            0x11
        );

        // A read-only second page is rejected the same way, so the writable
        // prefix keeps its bytes as well.
        let read_only = ram_lease(BASE + PAGE, MappingFlags::READ);
        let blocked = [first.clone(), read_only];
        let image = vec![0x44u8; PAGE];
        assert!(copy_ram_leases(&blocked, GuestPhysAddr::from(start), &image).is_err());
        assert_eq!(guest_byte(&blocked, start), 0x11);
    }

    fn memory_revision(sequence: u64) -> MemoryRevision {
        MemoryRevision {
            run: RunId::new(VmKey::new(1, 1), 1),
            sequence,
        }
    }

    #[test]
    fn committed_ram_sorts_owned_grants_and_keeps_its_snapshot_on_rejection() {
        let low = ram_lease(BASE, writable());
        let high = ram_lease(BASE + 2 * PAGE, writable());
        let snapshot = CommittedRam::from_leases(memory_revision(1), &[high.clone(), low.clone()])
            .expect("both leases own their pages");

        // Sorted by guest address, with the exact host base and flags of each
        // lease, so both directions of the comparison can rely on this order.
        assert_eq!(snapshot.grants().len(), 2);
        assert_eq!(snapshot.grants()[0].range().start, low.range.start);
        assert_eq!(snapshot.grants()[0].host(), low.host);
        assert_eq!(snapshot.grants()[0].flags(), low.flags);
        assert_eq!(snapshot.grants()[1].range().start, high.range.start);
        assert_eq!(snapshot.grants()[1].host(), high.host);
        assert_eq!(snapshot.leases().len(), 2);
        assert_eq!(snapshot.revision(), memory_revision(1));

        // A range that overlaps committed guest pages is rejected, and the
        // snapshot keeps exactly the state it had before the request.
        let overlapping = ram_lease(BASE, writable());
        assert!(
            snapshot
                .commit(&MemoryUpdate::Map(overlapping), memory_revision(2))
                .is_err()
        );
        assert_eq!(snapshot.grants().len(), 2);
        assert_eq!(snapshot.revision(), memory_revision(1));
    }

    #[test]
    fn committed_ram_requires_full_owned_coverage_for_a_removal() {
        let owned = ram_lease(BASE, writable());
        let snapshot = CommittedRam::from_leases(memory_revision(1), &[owned]).expect("owned RAM");

        // A removal the ledger does not cover is rejected without touching it.
        let beyond = GuestRange::new(GuestPhysAddr::from(BASE + 4 * PAGE), PAGE).expect("range");
        assert!(
            snapshot
                .commit(&MemoryUpdate::Unmap(beyond), memory_revision(2))
                .is_err()
        );
        assert_eq!(snapshot.grants().len(), 1);

        // Removing exactly the owned page produces the exact next snapshot.
        let whole = GuestRange::new(GuestPhysAddr::from(BASE), PAGE).expect("range");
        let next = snapshot
            .commit(&MemoryUpdate::Unmap(whole), memory_revision(2))
            .expect("fully covered removal");
        assert!(next.grants().is_empty());
        assert_eq!(next.revision(), memory_revision(2));
    }

    #[test]
    fn committed_ram_rejects_a_lease_that_owns_no_pages() {
        // A reserved-mapping claim keeps a configured range alive but owns nothing,
        // so it can never become an installable grant.
        let reserved = unsafe {
            let backing = RamBacking::legacy_reserved(
                HostPhysAddr::from(BASE),
                default_host().phys_to_virt(HostPhysAddr::from(BASE)),
                PAGE,
                std::sync::Arc::new(ReservedRam),
            );
            MappingLease::new(
                GuestRange::new(GuestPhysAddr::from(BASE), PAGE).expect("range"),
                writable(),
                backing,
                0,
            )
            .expect("reserved claim lease")
        };
        assert!(CommittedRam::from_leases(memory_revision(1), &[reserved]).is_err());
    }
}
