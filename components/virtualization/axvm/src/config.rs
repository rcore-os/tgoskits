// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Runtime configuration structures for an AxVM instance.

use std::{string::String, sync::Arc, vec::Vec};

use axdevice::{NullSerialBackendFactory, SerialBackendFactory};
use axvm_types::InterruptTriggerMode;
pub use axvm_types::{
    GuestPhysAddr, GuestRamRequest, HostAddressAssignment, HostDeviceAssignment,
    HostPortAssignment, ReservedAddressConfig, VMBootProtocol,
};
pub use axvmconfig::GuestProfile;
use axvmconfig::VirtualDeviceRequest;
/// Electrical trigger semantics retained for physical-controller activation.
pub use rdif_intc::Trigger as ControllerIrqTrigger;

use crate::{
    arch::current::CurrentArch, architecture::MachinePlatform, machine::*,
    native_power::NativePowerGrant,
};

/// Policy used by AxVM when deriving runtime guest boot image addresses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestBootPolicy {
    /// Keep the load addresses exactly as provided by the VM config.
    #[default]
    KeepConfigured,
    /// Adjust the kernel load address for boot protocols that require a
    /// reserved area inside the primary guest memory region.
    AdjustKernelForBootProtocol {
        /// Boot protocol whose reserved boot area determines kernel placement.
        protocol: VMBootProtocol,
    },
}

/// A part of `AxVMConfig`, which represents a `VCpu`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AxVCpuConfig {
    /// The entry address in GPA for the Bootstrap Processor (BSP).
    pub bsp_entry: GuestPhysAddr,
    /// The entry address in GPA for the Application Processor (AP).
    pub ap_entry: GuestPhysAddr,
}

/// Ramdisk image information.
#[derive(Debug, Default, Clone)]
pub struct RamdiskInfo {
    /// The load address in GPA for the ramdisk image.
    pub load_gpa: GuestPhysAddr,
    /// The size in bytes of the ramdisk image, `None` if not known yet.
    pub size: Option<usize>,
}

/// A part of `AxVMConfig`, which stores configuration attributes related to the load address of VM images.
#[derive(Debug, Default, Clone)]
pub struct VMImageConfig {
    /// The load address in GPA for the kernel image.
    pub kernel_load_gpa: GuestPhysAddr,
    /// Whether VM images are loaded from the host filesystem.
    pub loaded_from_filesystem: bool,
    /// The load address in GPA for the BIOS image, `None` if not used.
    pub bios_load_gpa: Option<GuestPhysAddr>,
    /// The load address in GPA for the device tree blob (DTB), `None` if not used.
    pub dtb_load_gpa: Option<GuestPhysAddr>,
    /// Ramdisk image info, `None` if not used.
    pub ramdisk: Option<RamdiskInfo>,
}

/// Physical interrupt source forwarded through a guest's virtual controller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PassthroughInterrupt {
    /// Architecture-local physical interrupt source number.
    pub source: u32,
    /// Phandle of the source's interrupt controller in the host DTB.
    #[cfg(target_arch = "riscv64")]
    pub host_controller: u32,
    /// Trigger mode declared by firmware for the physical device.
    pub trigger: InterruptTriggerMode,
    /// Electrical trigger retained from the physical controller firmware.
    pub controller_trigger: Option<ControllerIrqTrigger>,
}

/// Runtime configuration for one VM.
#[derive(Debug)]
pub struct AxVMConfig {
    id: usize,
    name: String,
    pub(crate) phys_cpu_ls: PhysCpuList,
    /// vCPU configuration.
    pub cpu_config: AxVCpuConfig,
    /// VM image configuration.
    pub image_config: VMImageConfig,
    pass_through_devices: Vec<HostDeviceAssignment>,
    excluded_devices: Vec<Vec<String>>,
    pass_through_addresses: Vec<HostAddressAssignment>,
    reserved_address_ranges: Vec<ReservedAddressConfig>,
    pass_through_ports: Vec<HostPortAssignment>,
    guest_profile: GuestProfile,
    native_power_grant: Option<NativePowerGrant>,
    memory_regions: Vec<GuestRamRequest>,
    boot_policy: GuestBootPolicy,
    // Physical interrupt sources forwarded to the guest in passthrough mode.
    passthrough_irq_list: Vec<PassthroughInterrupt>,
    excluded_passthrough_irq_sources: Vec<u32>,
    serial_profile: GuestSerialProfile,
    serial_firmware_identity: Option<GuestSerialFirmwareIdentity>,
    gic_profile: Option<GuestGicProfile>,
    #[cfg(target_arch = "riscv64")]
    pub(crate) virtual_aia: Option<crate::arch::current::GuestImsic>,
    plic_profile: Option<GuestPlicProfile>,
    timer_profile: Option<GuestTimerProfile>,
    serial_backend_factory: Arc<dyn SerialBackendFactory>,
    virtual_device_requests: Vec<VirtualDeviceRequest>,
    virtual_device_catalog: Arc<crate::ConfiguredDeviceCatalog>,
    ivshmem_link_registry: Option<Arc<crate::IvshmemLinkRegistry>>,
    scmi_allowed_clock_ids: Vec<u32>,
    mediated_voltage_domains: Vec<rdif_cpufreq::native::NativeVoltageDomainResource>,
}

/// Parameters used to build an [`AxVMConfig`].
#[derive(Debug, Default)]
pub struct AxVMConfigParams {
    /// Numeric VM identifier assigned by configuration.
    pub id: usize,
    /// Human-readable VM name.
    pub name: String,
    /// vCPU count and physical CPU placement configuration.
    pub phys_cpu_ls: PhysCpuList,
    /// BSP and AP guest entry addresses.
    pub cpu_config: AxVCpuConfig,
    /// Kernel, firmware, DTB, and ramdisk image settings.
    pub image_config: VMImageConfig,
    /// Explicit host-device assignments passed through to the guest.
    pub pass_through_devices: Vec<HostDeviceAssignment>,
    /// Grouped physical-device paths excluded from default passthrough selection.
    pub excluded_devices: Vec<Vec<String>>,
    /// Resolved host addresses identity-mapped into the guest address space.
    pub pass_through_addresses: Vec<HostAddressAssignment>,
    /// Guest ranges excluded from default identity passthrough mapping.
    pub reserved_address_ranges: Vec<ReservedAddressConfig>,
    /// Host I/O-port ranges passed through to the guest.
    pub pass_through_ports: Vec<HostPortAssignment>,
    /// Discovery profile used to select the guest machine and devices.
    pub guest_profile: GuestProfile,
    /// Validated native CPU DVFS grant attached by host policy enforcement.
    pub native_power_grant: Option<NativePowerGrant>,
    /// Configured guest RAM requests describing the guest memory regions.
    pub memory_regions: Vec<GuestRamRequest>,
    /// Policy for deriving runtime kernel load addresses.
    pub boot_policy: GuestBootPolicy,
    /// Machine-owned virtual serial resources.
    pub serial_profile: Option<GuestSerialProfile>,
    /// App-owned backend factory for the mandatory virtual serial device.
    pub serial_backend_factory: Option<Arc<dyn SerialBackendFactory>>,
    /// Open-ended virtual-device requests parsed from guest configuration.
    pub virtual_device_requests: Vec<VirtualDeviceRequest>,
    /// Code-registered factories available to this VM.
    pub virtual_device_catalog: Arc<crate::ConfiguredDeviceCatalog>,
    /// Process-level ivshmem link registry shared by every VM of this AxVisor.
    pub ivshmem_link_registry: Option<Arc<crate::IvshmemLinkRegistry>>,
    /// Clock resource identifiers referenced by this guest's assigned devices.
    pub scmi_allowed_clock_ids: Vec<u32>,
    /// Host voltage domains projected to this guest through mediated GPIO
    /// regulator controls.
    pub mediated_voltage_domains: Vec<rdif_cpufreq::native::NativeVoltageDomainResource>,
}

impl AxVMConfig {
    /// Builds a runtime VM configuration from `params`.
    ///
    /// Machine profile defaults supply the GIC, PLIC, and timer profiles and
    /// the serial profile when `params.serial_profile` is `None`. If no serial
    /// backend factory is supplied, the configuration uses
    /// [`NullSerialBackendFactory`].
    pub fn new(params: AxVMConfigParams) -> Self {
        let machine = crate::machine::current_machine_profile(params.phys_cpu_ls.cpu_num());
        let serial_profile = params.serial_profile.unwrap_or(machine.serial);
        Self {
            id: params.id,
            name: params.name,
            phys_cpu_ls: params.phys_cpu_ls,
            cpu_config: params.cpu_config,
            image_config: params.image_config,
            pass_through_devices: params.pass_through_devices,
            excluded_devices: params.excluded_devices,
            pass_through_addresses: params.pass_through_addresses,
            reserved_address_ranges: params.reserved_address_ranges,
            pass_through_ports: params.pass_through_ports,
            guest_profile: params.guest_profile,
            native_power_grant: params.native_power_grant,
            memory_regions: params.memory_regions,
            boot_policy: params.boot_policy,
            passthrough_irq_list: Vec::new(),
            excluded_passthrough_irq_sources: Vec::new(),
            serial_profile,
            serial_firmware_identity: None,
            gic_profile: machine.gic,
            #[cfg(target_arch = "riscv64")]
            virtual_aia: None,
            plic_profile: machine.plic,
            timer_profile: machine.timer,
            serial_backend_factory: params
                .serial_backend_factory
                .unwrap_or_else(|| Arc::new(NullSerialBackendFactory)),
            virtual_device_requests: params.virtual_device_requests,
            virtual_device_catalog: params.virtual_device_catalog,
            ivshmem_link_registry: params.ivshmem_link_registry,
            scmi_allowed_clock_ids: params.scmi_allowed_clock_ids,
            mediated_voltage_domains: params.mediated_voltage_domains,
        }
    }

    #[cfg(test)]
    pub(crate) fn default_for_test(id: usize, name: &str) -> Self {
        Self::new(AxVMConfigParams {
            id,
            name: String::from(name),
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            ..Default::default()
        })
    }

    /// Returns VM id.
    pub fn id(&self) -> usize {
        self.id
    }

    /// Returns VM name.
    pub fn name(&self) -> String {
        self.name.clone()
    }

    /// Returns configurations related to VM image load addresses.
    pub fn image_config(&self) -> &VMImageConfig {
        &self.image_config
    }

    /// Returns the injected ivshmem link registry, if any.
    pub fn ivshmem_link_registry(&self) -> Option<Arc<crate::IvshmemLinkRegistry>> {
        self.ivshmem_link_registry.clone()
    }

    /// Clears the configured DTB load address when no guest DTB is available.
    pub fn clear_dtb_load_gpa(&mut self) {
        self.image_config.dtb_load_gpa = None;
    }

    /// Sets the DTB load address used as an architecture boot argument.
    pub fn set_dtb_load_gpa(&mut self, dtb_load_gpa: GuestPhysAddr) {
        self.image_config.dtb_load_gpa = Some(dtb_load_gpa);
    }

    /// Returns whether VM images are loaded from the host filesystem.
    pub fn images_loaded_from_filesystem(&self) -> bool {
        self.image_config.loaded_from_filesystem
    }

    /// Returns the entry address in GPA for the Bootstrap Processor (BSP).
    pub fn bsp_entry(&self) -> GuestPhysAddr {
        // Retrieves BSP entry from the CPU configuration.
        self.cpu_config.bsp_entry
    }

    /// Returns the entry address in GPA for the Application Processor (AP).
    pub fn ap_entry(&self) -> GuestPhysAddr {
        // Retrieves AP entry from the CPU configuration.
        self.cpu_config.ap_entry
    }

    /// Returns a mutable reference to the physical CPU list.
    pub fn phys_cpu_ls_mut(&mut self) -> &mut PhysCpuList {
        &mut self.phys_cpu_ls
    }

    /// Returns the immutable vCPU placement configuration.
    pub fn phys_cpu_ls(&self) -> &PhysCpuList {
        &self.phys_cpu_ls
    }

    /// Returns the configured virtual-device requests before graph expansion.
    pub fn virtual_device_requests(&self) -> &[VirtualDeviceRequest] {
        &self.virtual_device_requests
    }

    /// Returns the list of excluded devices.
    pub fn excluded_devices(&self) -> &[Vec<String>] {
        &self.excluded_devices
    }

    /// Adds one physical-device path to the passthrough exclusion set.
    pub fn exclude_device_path(&mut self, path: String) {
        if !self
            .excluded_devices
            .iter()
            .flatten()
            .any(|excluded| excluded == &path)
        {
            self.excluded_devices.push(std::vec![path]);
        }
    }

    /// Returns the list of passthrough address configurations.
    pub fn pass_through_addresses(&self) -> &[HostAddressAssignment] {
        &self.pass_through_addresses
    }

    /// Returns guest address ranges reserved from default passthrough mapping.
    pub fn reserved_address_ranges(&self) -> &[ReservedAddressConfig] {
        &self.reserved_address_ranges
    }

    /// Adds a guest address range reserved from default passthrough mapping.
    /// Coalesces overlapping or adjacent reservations from multiple firmware
    /// sources. Invalid ranges remain intact for address-layout validation.
    pub fn add_reserved_address_range(&mut self, mut range: ReservedAddressConfig) {
        let Some(mut end) = range
            .base_gpa
            .checked_add(range.length)
            .filter(|_| range.length != 0)
        else {
            self.reserved_address_ranges.push(range);
            return;
        };
        let mut index = 0;
        while index < self.reserved_address_ranges.len() {
            let existing = &self.reserved_address_ranges[index];
            let Some(existing_end) = existing
                .base_gpa
                .checked_add(existing.length)
                .filter(|_| existing.length != 0)
            else {
                index += 1;
                continue;
            };
            if existing.base_gpa > end || range.base_gpa > existing_end {
                index += 1;
                continue;
            }
            range.base_gpa = range.base_gpa.min(existing.base_gpa);
            end = end.max(existing_end);
            self.reserved_address_ranges.swap_remove(index);
            // Merging can connect earlier, unsorted reservations as well.
            index = 0;
        }
        range.length = end - range.base_gpa;
        self.reserved_address_ranges.push(range);
    }

    /// Returns the list of passthrough host I/O port configurations.
    pub fn pass_through_ports(&self) -> &[HostPortAssignment] {
        &self.pass_through_ports
    }

    /// Returns the discovery profile used to select the guest machine and devices.
    pub fn guest_profile(&self) -> GuestProfile {
        self.guest_profile
    }

    /// Returns configurations related to VM memory regions.
    pub fn memory_regions(&self) -> &[GuestRamRequest] {
        &self.memory_regions
    }

    /// Replaces configurations related to VM memory regions.
    pub fn set_memory_regions(&mut self, memory_regions: Vec<GuestRamRequest>) {
        self.memory_regions = memory_regions;
    }

    /// Returns the policy used to adjust runtime boot image addresses.
    pub fn boot_policy(&self) -> GuestBootPolicy {
        self.boot_policy
    }

    /// Sets the policy used to adjust runtime boot image addresses.
    pub fn set_boot_policy(&mut self, boot_policy: GuestBootPolicy) {
        self.boot_policy = boot_policy;
    }

    /// Returns configurations related to VM passthrough devices.
    pub fn pass_through_devices(&self) -> &[HostDeviceAssignment] {
        &self.pass_through_devices
    }

    /// Adds a new passthrough device to the VM configuration.
    pub fn add_pass_through_device(&mut self, device: HostDeviceAssignment) {
        self.pass_through_devices.push(device);
    }

    /// Removes passthrough device from the VM configuration.
    pub fn remove_pass_through_device(&mut self, device: HostDeviceAssignment) {
        self.pass_through_devices.retain(|d| d != &device);
    }

    /// Clears all passthrough devices from the VM configuration.
    pub fn clear_pass_through_devices(&mut self) {
        self.pass_through_devices.clear();
    }

    /// Adds a batch of physical routes, rejecting conflicting descriptions.
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64", test))]
    pub(crate) fn add_pass_through_irqs(
        &mut self,
        routes: impl IntoIterator<Item = PassthroughInterrupt>,
    ) -> crate::AxVmResult {
        let mut pending = Vec::new();
        for route in routes {
            if self
                .excluded_passthrough_irq_sources
                .contains(&route.source)
            {
                continue;
            }
            match self
                .passthrough_irq_list
                .iter()
                .chain(&pending)
                .find(|existing| existing.source == route.source)
            {
                Some(existing) if *existing != route => {
                    return Err(crate::AxVmError::resource_conflict(
                        "passthrough IRQ",
                        std::format!(
                            "source {:#x} has conflicting routes: {existing:?} and {route:?}",
                            route.source
                        ),
                    ));
                }
                Some(_) => {}
                None => pending.push(route),
            }
        }
        self.passthrough_irq_list.extend(pending);
        Ok(())
    }

    /// Returns the physical interrupt sources forwarded to the guest.
    pub fn pass_through_irqs(&self) -> &[PassthroughInterrupt] {
        &self.passthrough_irq_list
    }

    /// Removes a physical interrupt source from passthrough assignment.
    pub fn exclude_pass_through_irq_source(&mut self, source: u32) {
        if !self.excluded_passthrough_irq_sources.contains(&source) {
            self.excluded_passthrough_irq_sources.push(source);
        }
        self.passthrough_irq_list
            .retain(|interrupt| interrupt.source != source);
    }

    /// Returns physical interrupt sources removed from passthrough assignment.
    pub fn excluded_passthrough_irq_sources(&self) -> &[u32] {
        &self.excluded_passthrough_irq_sources
    }

    /// Returns whether device selection starts from the host machine.
    pub fn uses_host_profile(&self) -> bool {
        self.guest_profile == GuestProfile::Passthrough
    }

    /// Returns SCMI clock resource identifiers referenced by this guest's
    /// assigned devices. The host proxy permits only these identifiers and
    /// never a host-protected clock.
    pub fn scmi_allowed_clock_ids(&self) -> &[u32] {
        &self.scmi_allowed_clock_ids
    }

    /// Stores the host-derived SCMI clock whitelist for this guest.
    pub fn set_scmi_allowed_clock_ids(&mut self, clock_ids: Vec<u32>) {
        self.scmi_allowed_clock_ids = clock_ids;
    }

    /// Returns host voltage domains mediated to this guest through projected
    /// GPIO-controlled regulators.
    pub fn mediated_voltage_domains(&self) -> &[rdif_cpufreq::native::NativeVoltageDomainResource] {
        &self.mediated_voltage_domains
    }

    /// Stores the host voltage domains projected to this guest.
    pub fn set_mediated_voltage_domains(
        &mut self,
        domains: Vec<rdif_cpufreq::native::NativeVoltageDomainResource>,
    ) {
        self.mediated_voltage_domains = domains;
    }

    /// Returns the validated native CPU DVFS grant, if this VM is the
    /// explicitly authorized builtin owner.
    pub fn native_power_grant(&self) -> Option<&NativePowerGrant> {
        self.native_power_grant.as_ref()
    }

    /// Attaches a grant produced by the host-level native power planner.
    pub fn set_native_power_grant(&mut self, grant: Option<NativePowerGrant>) {
        self.native_power_grant = grant;
    }

    /// Returns whether the guest uses the host passthrough profile.
    pub fn uses_passthrough_address_space(&self) -> bool {
        self.uses_host_profile()
    }

    /// Returns the machine-owned virtual serial resources.
    pub(crate) const fn serial_profile(&self) -> GuestSerialProfile {
        self.serial_profile
    }

    /// Replaces the machine serial resources and firmware identity atomically.
    pub fn replace_machine_serial(
        &mut self,
        profile: GuestSerialProfile,
        identity: Option<GuestSerialFirmwareIdentity>,
    ) -> crate::AxVmResult {
        self.serial_profile = profile;
        self.serial_firmware_identity = identity;
        Ok(())
    }

    /// Returns firmware identity retained for the virtual serial node.
    pub fn serial_firmware_identity(&self) -> Option<&GuestSerialFirmwareIdentity> {
        self.serial_firmware_identity.as_ref()
    }

    /// Replaces the virtual GIC windows with validated firmware resources.
    pub fn replace_machine_gic(&mut self, profile: GuestGicProfile) -> crate::AxVmResult {
        if self.gic_profile.is_none() {
            return Err(crate::AxVmError::invalid_config(
                "the selected machine has no AArch64 GIC",
            ));
        }
        let cpu_num = self.phys_cpu_ls.cpu_num().max(1);
        self.gic_profile = Some(profile.normalized_for_vcpus(cpu_num)?);
        Ok(())
    }

    /// Returns the selected firmware resources retained by the virtual GIC.
    pub fn gic_profile(&self) -> Option<&GuestGicProfile> {
        self.gic_profile.as_ref()
    }

    /// Replaces the AArch64 architectural timer resources with validated host firmware data.
    pub fn replace_machine_timer(&mut self, profile: GuestTimerProfile) -> crate::AxVmResult {
        if self.timer_profile.is_none() {
            return Err(crate::AxVmError::invalid_config(
                "the selected machine has no AArch64 architectural timer",
            ));
        }
        profile
            .validated_intids()
            .map_err(crate::AxVmError::invalid_config)?;
        self.timer_profile = Some(profile);
        Ok(())
    }

    /// Returns the machine-owned AArch64 architectural timer resources.
    pub fn timer_profile(&self) -> Option<&GuestTimerProfile> {
        self.timer_profile.as_ref()
    }

    /// Replaces the virtual PLIC window with host firmware resources.
    pub fn replace_machine_plic(&mut self, profile: GuestPlicProfile) -> crate::AxVmResult {
        if self.plic_profile.is_none() {
            return Err(crate::AxVmError::invalid_config(
                "the selected machine has no RISC-V PLIC",
            ));
        }
        profile.validate_for_vcpus(self.phys_cpu_ls.cpu_num())?;
        self.plic_profile = Some(profile);
        Ok(())
    }

    /// Returns host firmware resources retained by the virtual PLIC.
    pub fn plic_profile(&self) -> Option<&GuestPlicProfile> {
        self.plic_profile.as_ref()
    }

    /// Returns the factory that creates a backend for each virtual UART graph.
    pub fn serial_backend_factory(&self) -> Arc<dyn SerialBackendFactory> {
        self.serial_backend_factory.clone()
    }

    pub(crate) fn virtual_device_catalog(&self) -> &crate::ConfiguredDeviceCatalog {
        &self.virtual_device_catalog
    }

    /// Relocate the guest kernel image while preserving the configured
    /// entry-point offsets relative to the load address.
    pub fn relocate_kernel_image(&mut self, kernel_load_gpa: GuestPhysAddr) {
        let old_load = self.image_config.kernel_load_gpa.as_usize();
        let new_load = kernel_load_gpa.as_usize();

        let bsp_offset = self
            .cpu_config
            .bsp_entry
            .as_usize()
            .checked_sub(old_load)
            .expect("BSP entry must not be below kernel load address");
        let ap_offset = self
            .cpu_config
            .ap_entry
            .as_usize()
            .checked_sub(old_load)
            .expect("AP entry must not be below kernel load address");

        self.image_config.kernel_load_gpa = kernel_load_gpa;
        self.cpu_config.bsp_entry = GuestPhysAddr::from(new_load + bsp_offset);
        self.cpu_config.ap_entry = GuestPhysAddr::from(new_load + ap_offset);
    }
}

impl Default for AxVMConfig {
    fn default() -> Self {
        Self::new(AxVMConfigParams::default())
    }
}

/// Represents the list of physical CPUs available for the VM.
#[derive(Debug, Default, Clone)]
pub struct PhysCpuList {
    cpu_num: usize,
    phys_cpu_ids: Option<Vec<usize>>,
    phys_cpu_sets: Option<Vec<usize>>,
    exclusive_vcpus: Vec<usize>,
}

impl PhysCpuList {
    /// Creates a physical CPU list.
    pub fn new(
        cpu_num: usize,
        phys_cpu_ids: Option<Vec<usize>>,
        phys_cpu_sets: Option<Vec<usize>>,
    ) -> Self {
        Self {
            cpu_num,
            phys_cpu_ids,
            phys_cpu_sets,
            exclusive_vcpus: Vec::new(),
        }
    }

    /// Requests exclusive CPU leases for the selected vCPUs.
    /// Placement and host capabilities are validated during VM preparation.
    pub fn with_exclusive_vcpus(mut self, vcpus: Vec<usize>) -> Self {
        self.exclusive_vcpus = vcpus;
        self
    }

    pub(crate) fn exclusive_vcpus(&self) -> &[usize] {
        &self.exclusive_vcpus
    }

    /// Returns vCpu id list and its corresponding pCpu affinity list, as well as its physical id.
    /// If the pCpu affinity is None, it means the vCpu will be allocated to any available pCpu randomly.
    /// if the pCPU id is not provided, the vCpu's physical id will be set as vCpu id.
    ///
    /// Returns a vector of tuples, each tuple contains:
    /// - The vCpu id.
    /// - The pCpu affinity mask, `None` if not set.
    /// - The physical id of the vCpu, equal to vCpu id if not provided.
    pub fn get_vcpu_affinities_pcpu_ids(&self) -> Vec<(usize, Option<usize>, usize)> {
        if let Some(phys_cpu_ids) = &self.phys_cpu_ids
            && self.cpu_num != phys_cpu_ids.len()
        {
            error!(
                "ERROR!!!: cpu_num: {}, phys_cpu_ids: {:?}",
                self.cpu_num, self.phys_cpu_ids
            );
        }
        CurrentArch::vcpu_affinities(
            self.cpu_num,
            self.phys_cpu_ids.as_deref(),
            self.phys_cpu_sets.as_deref(),
        )
    }

    /// Returns the number of CPUs.
    pub fn cpu_num(&self) -> usize {
        self.cpu_num
    }

    /// Returns the physical CPU IDs.
    pub fn phys_cpu_ids(&self) -> &Option<Vec<usize>> {
        &self.phys_cpu_ids
    }

    /// Returns the physical CPU sets.
    pub fn phys_cpu_sets(&self) -> &Option<Vec<usize>> {
        &self.phys_cpu_sets
    }

    /// Sets the guest CPU sets.
    pub fn set_guest_cpu_sets(&mut self, phys_cpu_sets: Vec<usize>) {
        self.phys_cpu_sets = Some(phys_cpu_sets);
    }

    /// Sets the CPU IDs exposed to the guest.
    pub fn set_guest_phys_cpu_ids(&mut self, phys_cpu_ids: Vec<usize>) {
        self.phys_cpu_ids = Some(phys_cpu_ids);
    }
}

#[cfg(test)]
mod tests {
    use std::vec;

    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn controller_replacements_require_machine_capabilities() {
        let mut config = AxVMConfig::new(AxVMConfigParams {
            phys_cpu_ls: PhysCpuList::new(1, None, None),
            ..Default::default()
        });
        let gic = GuestGicProfile {
            compatible: "arm,gic-400".into(),
            node_path: "/interrupt-controller".into(),
            node_phandle: None,
            distributor: crate::machine::GuestMmioRegion {
                base: 0x1000,
                length: 0x1000,
            },
            cpu_region: crate::machine::GuestGicCpuRegion::CpuInterface(
                crate::machine::GuestMmioRegion {
                    base: 0x2000,
                    length: 0x2000,
                },
            ),
            its: Vec::new(),
        };
        let plic = GuestPlicProfile {
            node_path: "/plic".into(),
            node_phandle: None,
            base: 0x0c00_0000,
            length: 0x60_0000,
        };

        assert!(matches!(
            config.replace_machine_gic(gic),
            Err(crate::AxVmError::InvalidConfig { .. })
        ));
        assert!(matches!(
            config.replace_machine_plic(plic),
            Err(crate::AxVmError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn phys_cpu_list_pins_single_vcpu_to_isolated_core() {
        // aarch64/riscv64 arceos-smp1.toml: cpu_num=1, phys_cpu_ids=[1] → physical Core 1.
        let list = PhysCpuList::new(1, Some(vec![1]), None);
        assert_eq!(list.get_vcpu_affinities_pcpu_ids(), vec![(0, None, 1)]);

        // x86_64 arceos-smp1.toml: phys_cpu_sets=[2] → affinity mask 0b10 (Core 1).
        let list = PhysCpuList::new(1, None, Some(vec![2]));
        assert_eq!(list.get_vcpu_affinities_pcpu_ids(), vec![(0, Some(2), 0)]);

        // Default: no pinning, vcpu id equals physical id.
        let list = PhysCpuList::new(1, None, None);
        assert_eq!(list.get_vcpu_affinities_pcpu_ids(), vec![(0, None, 0)]);
    }
}
