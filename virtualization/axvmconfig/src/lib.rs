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

//! [ArceOS-Hypervisor](https://github.com/arceos-hypervisor/arceos-umhv)
//! [VM](https://github.com/arceos-hypervisor/axvm) config module.
//! [`GuestConfig`]: the user-facing guest configuration structure.
//! It is generated from a TOML file and converted to AxVM's internal runtime
//! configuration before VM creation.
#![cfg_attr(not(all(feature = "std", any(windows, unix))), no_std)]

extern crate alloc;
#[macro_use]
extern crate log;

use alloc::{
    collections::BTreeSet,
    string::{String, ToString},
    vec,
    vec::Vec,
};

pub use axvm_types::{
    GuestPermissions, GuestPlacement, GuestRamAccess, GuestRamRequest, GuestRamRequestError,
    HostAddressAssignment, HostDeviceAssignment, HostPortAssignment, PageConstraints, RamRegionId,
    RamSource, ReservedAddressConfig, VMBootProtocol,
};

mod error;

/// Stable location of boot assets installed from the host initramfs.
pub const BUILTIN_GUEST_DIR: &str = "/guest/builtin";

/// TOML fields containing boot files, excluding writable guest disks.
pub const BOOT_IMAGE_PATH_FIELDS: [&str; 5] = [
    "kernel_path",
    "dtb_path",
    "bios_path",
    "uefi_firmware_path",
    "ramdisk_path",
];

pub use error::*;

/// Default allocation alignment of one guest RAM region.
const DEFAULT_GUEST_RAM_ALIGNMENT: usize = 2 * 1024 * 1024;

/// One named guest RAM record as written in a guest TOML file.
///
/// The fields stay flat so every source and placement rejects the modifiers
/// that do not belong to it instead of silently ignoring them.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GuestRamRequestSerde {
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<RamAccessSerde>,
    gpa: Option<usize>,
    size: usize,
    source: RamSourceKindSerde,
    placement: GuestPlacementKindSerde,
    region: Option<String>,
    alignment: Option<usize>,
    physical_range: Option<[usize; 2]>,
    permissions: GuestPermissionsSerde,
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum RamSourceKindSerde {
    #[default]
    Allocated,
    Assigned,
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum GuestPlacementKindSerde {
    #[default]
    Fixed,
    Identity,
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GuestPermissionsSerde {
    read: bool,
    write: bool,
    execute: bool,
}

impl Default for GuestPermissionsSerde {
    fn default() -> Self {
        Self {
            read: true,
            write: true,
            execute: true,
        }
    }
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RamAccessSerde {
    HostShared,
    GuestExclusive,
}

impl TryFrom<GuestRamRequestSerde> for GuestRamRequest {
    type Error = String;

    fn try_from(value: GuestRamRequestSerde) -> Result<Self, Self::Error> {
        let size = core::num::NonZeroUsize::new(value.size)
            .ok_or("guest RAM `size` must be non-zero".to_string())?;
        let permissions = GuestPermissions::new(
            value.permissions.read,
            value.permissions.write,
            value.permissions.execute,
        );
        let placement = match value.placement {
            GuestPlacementKindSerde::Fixed => GuestPlacement::Fixed(
                value
                    .gpa
                    .ok_or("fixed guest RAM requires `gpa`".to_string())?
                    .into(),
            ),
            GuestPlacementKindSerde::Identity => {
                if value.gpa.is_some() {
                    return Err(
                        "identity guest RAM must not set `gpa`; its GPA is the served HPA"
                            .to_string(),
                    );
                }
                GuestPlacement::Identity
            }
        };
        let source = match value.source {
            RamSourceKindSerde::Allocated => {
                if value.region.is_some() {
                    return Err("`region` is only valid with source \"assigned\"".to_string());
                }
                let alignment = value.alignment.unwrap_or(DEFAULT_GUEST_RAM_ALIGNMENT);
                RamSource::Allocate {
                    constraints: PageConstraints::from_bounds(
                        alignment,
                        value.physical_range.map(|[start, end]| (start, end)),
                    ),
                }
            }
            RamSourceKindSerde::Assigned => {
                if value.alignment.is_some() || value.physical_range.is_some() {
                    return Err(
                        "`alignment` and `physical_range` are only valid with source \"allocated\""
                            .to_string(),
                    );
                }
                let region = value
                    .region
                    .filter(|name| !name.is_empty())
                    .ok_or("assigned guest RAM requires a non-empty `region`".to_string())?;
                RamSource::Assigned {
                    region: RamRegionId::new(region),
                }
            }
        };
        GuestRamRequest::try_new(size, source, placement, permissions)
            .map(|request| {
                request.with_access(match value.access {
                    None | Some(RamAccessSerde::HostShared) => GuestRamAccess::HostShared,
                    Some(RamAccessSerde::GuestExclusive) => GuestRamAccess::GuestExclusive,
                })
            })
            .map_err(|error: GuestRamRequestError| error.to_string())
    }
}

impl From<&GuestRamRequest> for GuestRamRequestSerde {
    fn from(value: &GuestRamRequest) -> Self {
        let (source, region, alignment, physical_range) = match value.source() {
            RamSource::Allocate { constraints } => (
                RamSourceKindSerde::Allocated,
                None,
                Some(constraints.alignment()).filter(|value| *value != DEFAULT_GUEST_RAM_ALIGNMENT),
                constraints
                    .physical_range()
                    .map(|range| [range.start.as_usize(), range.end.as_usize()]),
            ),
            RamSource::Assigned { region } => (
                RamSourceKindSerde::Assigned,
                Some(String::from(region.as_str())),
                None,
                None,
            ),
        };
        let permissions = value.permissions();
        Self {
            access: match value.access() {
                GuestRamAccess::HostShared => None,
                GuestRamAccess::GuestExclusive => Some(RamAccessSerde::GuestExclusive),
            },
            gpa: value.fixed_gpa().map(|gpa| gpa.as_usize()),
            size: value.size_bytes(),
            source,
            placement: if value.fixed_gpa().is_some() {
                GuestPlacementKindSerde::Fixed
            } else {
                GuestPlacementKindSerde::Identity
            },
            region,
            alignment,
            physical_range,
            permissions: GuestPermissionsSerde {
                read: permissions.read(),
                write: permissions.write(),
                execute: permissions.execute(),
            },
        }
    }
}

mod memory_region_vec_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

    use super::*;

    pub fn serialize<S>(value: &[GuestRamRequest], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = value
            .iter()
            .map(GuestRamRequestSerde::from)
            .collect::<Vec<_>>();
        value.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<GuestRamRequest>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::<GuestRamRequestSerde>::deserialize(deserializer)?
            .into_iter()
            .map(GuestRamRequest::try_from)
            .collect::<Result<Vec<_>, String>>()
            .map_err(de::Error::custom)
    }
}

mod guest_type_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

    use super::*;

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum GuestProfileInput {
        Named(GuestProfile),
        LegacyVmType(u8),
    }

    pub fn serialize<S>(value: &GuestProfile, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<GuestProfile, D::Error>
    where
        D: Deserializer<'de>,
    {
        match GuestProfileInput::deserialize(deserializer)? {
            GuestProfileInput::Named(guest_type) => Ok(guest_type),
            GuestProfileInput::LegacyVmType(0 | 1) => Ok(GuestProfile::Passthrough),
            GuestProfileInput::LegacyVmType(2) => Ok(GuestProfile::Virtualized),
            GuestProfileInput::LegacyVmType(value) => Err(de::Error::custom(alloc::format!(
                "unsupported legacy vm_type {value}"
            ))),
        }
    }
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum VMBootProtocolSerde {
    #[serde(rename = "direct")]
    #[default]
    Direct,
    #[serde(rename = "multiboot")]
    Multiboot,
    #[serde(rename = "uefi")]
    Uefi,
}

impl From<VMBootProtocolSerde> for VMBootProtocol {
    fn from(value: VMBootProtocolSerde) -> Self {
        match value {
            VMBootProtocolSerde::Direct => Self::Direct,
            VMBootProtocolSerde::Multiboot => Self::Multiboot,
            VMBootProtocolSerde::Uefi => Self::Uefi,
        }
    }
}

impl From<&VMBootProtocol> for VMBootProtocolSerde {
    fn from(value: &VMBootProtocol) -> Self {
        match value {
            VMBootProtocol::Direct => Self::Direct,
            VMBootProtocol::Multiboot => Self::Multiboot,
            VMBootProtocol::Uefi => Self::Uefi,
        }
    }
}

mod vm_boot_protocol_option_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::*;

    pub fn serialize<S>(value: &Option<VMBootProtocol>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value
            .as_ref()
            .map(VMBootProtocolSerde::from)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<VMBootProtocol>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<VMBootProtocolSerde>::deserialize(deserializer)?.map(Into::into))
    }
}

struct BootProtocolSupport {
    protocol: VMBootProtocol,
    supported_arches: &'static [&'static str],
    requires_firmware_path: bool,
    requires_firmware_load_addr: bool,
    optional_firmware_requires_load_addr: bool,
}

const BOOT_PROTOCOL_MATRIX: &[BootProtocolSupport] = &[
    BootProtocolSupport {
        protocol: VMBootProtocol::Direct,
        supported_arches: &["x86_64", "aarch64", "riscv64", "loongarch64"],
        requires_firmware_path: false,
        requires_firmware_load_addr: false,
        optional_firmware_requires_load_addr: false,
    },
    BootProtocolSupport {
        protocol: VMBootProtocol::Multiboot,
        supported_arches: &["x86_64"],
        requires_firmware_path: false,
        requires_firmware_load_addr: false,
        optional_firmware_requires_load_addr: true,
    },
    BootProtocolSupport {
        protocol: VMBootProtocol::Uefi,
        supported_arches: &["x86_64", "loongarch64"],
        requires_firmware_path: true,
        requires_firmware_load_addr: true,
        optional_firmware_requires_load_addr: false,
    },
];

fn boot_protocol_support(protocol: VMBootProtocol) -> &'static BootProtocolSupport {
    BOOT_PROTOCOL_MATRIX
        .iter()
        .find(|support| support.protocol == protocol)
        .expect("all VMBootProtocol variants must be described")
}

fn boot_protocol_name(protocol: VMBootProtocol) -> &'static str {
    match protocol {
        VMBootProtocol::Direct => "direct",
        VMBootProtocol::Multiboot => "multiboot",
        VMBootProtocol::Uefi => "uefi",
    }
}

/// Owner of physical CPU frequency and voltage control.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CpuDvfsOwner {
    /// Keep native frequency control with the host.
    #[default]
    Host,
    /// Expose native frequency control to this guest.
    Guest,
}

impl CpuDvfsOwner {
    /// Whether this configuration claims native CPU DVFS.
    pub const fn is_guest(&self) -> bool {
        matches!(self, Self::Guest)
    }

    fn is_host(&self) -> bool {
        !self.is_guest()
    }
}

/// The configuration structure for the guest VM base info.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VMBaseConfig {
    /// VM ID.
    pub id: usize,
    /// VM name.
    pub name: String,
    /// Guest profile selecting the default devices and machine baseline.
    #[serde(alias = "vm_type", with = "guest_type_serde")]
    #[cfg_attr(
        all(feature = "std", any(windows, unix)),
        schemars(with = "GuestProfile")
    )]
    pub guest_type: GuestProfile,
    /// Native CPU DVFS owner. Omit to keep control with the host.
    #[serde(skip_serializing_if = "CpuDvfsOwner::is_host")]
    pub cpu_dvfs: CpuDvfsOwner,
    // Resources.
    /// The number of virtual CPUs.
    pub cpu_num: usize,
    /// The physical CPU ids.
    /// - if `phys_cpu_sets` is `Some`, these are the guest-visible vCPU ids.
    /// - otherwise, these select host hardware CPU identities and also become the guest IDs.
    ///   FDT-backed paths use the CPU node's `reg`, independently of its node name.
    ///
    /// Some ARM platforms will provide a specified cpu hw id in the device tree, which is
    /// read from `MPIDR_EL1` register (probably for clustering).
    pub phys_cpu_ids: Option<Vec<usize>>,
    /// The final host affinity mask for each vCPU.
    ///
    /// - If `None`, vcpu will be scheduled on available physical CPUs randomly.
    /// - If set, each vcpu will be scheduled on the specified physical CPUs.
    ///
    ///   FDT-backed AArch64 and RISC-V paths require one mask per `phys_cpu_ids` entry;
    ///   each mask must be non-zero, fit the host CPU width, and select one host CPU.
    ///   Other scheduler paths may support masks selecting multiple physical CPUs.
    pub phys_cpu_sets: Option<Vec<usize>>,
    /// Zero-based vCPU indices that require exclusive host CPU leases.
    /// Each selected vCPU needs a singleton affinity in the host's exclusive pool.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclusive_vcpus: Vec<usize>,
}

/// The configuration structure for the guest VM kernel.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VMKernelConfig {
    /// The entry point of the kernel image.
    pub entry_point: usize,
    /// The file path of the kernel image.
    pub kernel_path: String,
    /// The load address of the kernel image.
    pub kernel_load_addr: usize,
    /// Whether to enable BIOS boot flow for this VM.
    #[serde(default)]
    pub enable_bios: bool,
    /// Guest boot protocol. When omitted, `enable_bios` selects `multiboot`;
    /// otherwise direct boot is used.
    #[serde(default)]
    #[cfg_attr(
        all(feature = "std", any(windows, unix)),
        schemars(with = "Option<VMBootProtocolSerde>")
    )]
    #[serde(with = "vm_boot_protocol_option_serde")]
    pub boot_protocol: Option<VMBootProtocol>,
    /// The file path of the BIOS image, `None` if not used.
    #[serde(default)]
    pub bios_path: Option<String>,
    /// The file path of the UEFI firmware image, `None` if not used.
    #[serde(default)]
    pub uefi_firmware_path: Option<String>,
    /// The load address of the BIOS image, `None` if not used.
    pub bios_load_addr: Option<usize>,
    /// The file path of the device tree blob (DTB), `None` if not used.
    pub dtb_path: Option<String>,
    /// The load address of the device tree blob (DTB), `None` if not used.
    pub dtb_load_addr: Option<usize>,
    /// The file path of the ramdisk image, `None` if not used.
    pub ramdisk_path: Option<String>,
    /// The load address of the ramdisk image, `None` if not used.
    pub ramdisk_load_addr: Option<usize>,
    /// The command line of the kernel.
    pub cmdline: Option<String>,
    /// Memory Information
    #[cfg_attr(
        all(feature = "std", any(windows, unix)),
        schemars(with = "Vec<GuestRamRequestSerde>")
    )]
    #[serde(with = "memory_region_vec_serde")]
    pub memory_regions: Vec<GuestRamRequest>,
}

impl VMKernelConfig {
    /// Returns every configured boot file, including firmware and guest initrd.
    pub fn boot_image_paths(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.kernel_path.as_str()),
            self.dtb_path.as_deref(),
            self.bios_path.as_deref(),
            self.uefi_firmware_path.as_deref(),
            self.ramdisk_path.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    /// Returns the effective boot protocol.
    pub fn effective_boot_protocol(&self) -> VMBootProtocol {
        self.boot_protocol.unwrap_or({
            if self.enable_bios {
                VMBootProtocol::Multiboot
            } else {
                VMBootProtocol::Direct
            }
        })
    }

    /// Returns the configured boot firmware image path.
    ///
    /// For UEFI, prefer the explicit UEFI firmware path and fall back to the
    /// generic firmware path carried by `bios_path`.
    pub fn boot_firmware_path(&self) -> Option<&str> {
        match self.effective_boot_protocol() {
            VMBootProtocol::Uefi => self
                .uefi_firmware_path
                .as_deref()
                .or(self.bios_path.as_deref()),
            _ => self.bios_path.as_deref(),
        }
    }

    /// Validate that the configured boot protocol has the firmware inputs it needs.
    pub fn validate_boot_config(&self) -> AxVmConfigResult {
        self.validate_boot_config_for_arch(BUILD_TARGET_ARCH)
    }

    /// Rejects named RAM sources that have no provider in this integration.
    ///
    /// An assigned region needs a platform owner that recognizes the name and
    /// signs a lease for the bytes behind it. No such provider exists here, so
    /// the configuration is rejected instead of mapping a bare name.
    fn validate_memory_region_sources(&self) -> AxVmConfigResult {
        for request in &self.memory_regions {
            if let RamSource::Assigned { region } = request.source() {
                return Err(AxVmConfigError::UnsupportedGuestRamSource {
                    detail: alloc::format!(
                        "assigned region \"{}\" needs a platform RAM owner that signs a lease",
                        region.as_str()
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_boot_config_for_arch(&self, arch: &str) -> AxVmConfigResult {
        let protocol = self.effective_boot_protocol();
        if !self.enable_bios {
            if protocol != VMBootProtocol::Direct {
                return Err(AxVmConfigError::BootProtocolConflict {
                    protocol,
                    enable_bios: self.enable_bios,
                });
            }
            return Ok(());
        }

        if protocol == VMBootProtocol::Direct {
            return Err(AxVmConfigError::BootProtocolConflict {
                protocol,
                enable_bios: self.enable_bios,
            });
        }

        let support = boot_protocol_support(protocol);
        if !support.supported_arches.contains(&arch) {
            warn!(
                "boot_protocol={} is only supported on {}; rejecting config on {arch}",
                boot_protocol_name(protocol),
                support.supported_arches.join(", ")
            );
            return Err(AxVmConfigError::UnsupportedBootProtocol {
                protocol,
                arch: arch.into(),
            });
        }

        if support.requires_firmware_path && self.boot_firmware_path().is_none() {
            return Err(AxVmConfigError::MissingFirmwarePath { protocol });
        }

        if support.requires_firmware_load_addr && self.bios_load_addr.is_none() {
            return Err(AxVmConfigError::MissingFirmwareLoadAddress { protocol });
        }

        if support.optional_firmware_requires_load_addr
            && self.bios_path.is_some()
            && self.bios_load_addr.is_none()
        {
            return Err(AxVmConfigError::MissingFirmwareLoadAddress { protocol });
        }

        Ok(())
    }
}

#[cfg(target_arch = "x86_64")]
const BUILD_TARGET_ARCH: &str = "x86_64";

#[cfg(target_arch = "aarch64")]
const BUILD_TARGET_ARCH: &str = "aarch64";

#[cfg(target_arch = "riscv64")]
const BUILD_TARGET_ARCH: &str = "riscv64";

#[cfg(target_arch = "loongarch64")]
const BUILD_TARGET_ARCH: &str = "loongarch64";

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "loongarch64"
)))]
const BUILD_TARGET_ARCH: &str = "unknown";

/// Selects the default devices and machine baseline of a guest.
///
/// The TOML key `guest_type` keeps its name and its `"virtualized"` and
/// `"passthrough"` values. A profile only decides what discovery and
/// configuration start from; it grants no address, IRQ, or mapping permission.
///
/// Virtualized guests start with no physical-device mappings. Passthrough
/// guests start with all guest-assignable physical devices and then remove the
/// devices listed in [`GuestDevices::disabled`].
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestProfile {
    /// Only explicitly selected physical devices are mapped into the guest.
    #[default]
    Virtualized,
    /// All guest-assignable physical devices are mapped unless disabled.
    Passthrough,
}

/// A structured reference to a host physical device.
///
/// The initial selector is an absolute device-tree path. Raw addresses and IRQ
/// numbers deliberately are not part of the user-facing configuration.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalDeviceRef {
    /// Absolute device-tree path identifying the physical device, or `/` for
    /// the root baseline a `passthrough` guest already starts from. `/` is only
    /// valid in the `passthrough` list of a passthrough guest.
    pub path: String,
}

impl PhysicalDeviceRef {
    fn validate(&self) -> AxVmConfigResult {
        if !self.path.starts_with('/') {
            return Err(AxVmConfigError::InvalidPhysicalDevicePath {
                path: self.path.clone(),
            });
        }
        Ok(())
    }

    /// Converts this selector into the internal unresolved FDT device form.
    pub fn unresolved_assignment(&self) -> HostDeviceAssignment {
        HostDeviceAssignment {
            name: self.path.clone(),
            ..Default::default()
        }
    }
}

/// User-selectable physical-device configuration.
///
/// Virtual platform devices, including the serial port and interrupt
/// controller, are selected by the machine profile and never appear here.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestDevices {
    /// Physical devices explicitly assigned to the guest.
    pub passthrough: Vec<PhysicalDeviceRef>,
    /// Physical devices removed from a passthrough guest's default assignment.
    ///
    /// The root baseline selector `/` is not valid here. An empty `passthrough`
    /// list still keeps the baseline; starting from no physical devices requires
    /// `guest_type = "virtualized"`.
    pub disabled: Vec<PhysicalDeviceRef>,
    /// Virtual devices instantiated through the code-registered model catalog.
    #[serde(rename = "virtual")]
    #[cfg_attr(
        all(feature = "std", any(windows, unix)),
        schemars(with = "Vec<VirtualDeviceRequestSchema>")
    )]
    pub virtual_devices: Vec<VirtualDeviceRequest>,
}

impl GuestDevices {
    fn validate(&self, profile: GuestProfile) -> AxVmConfigResult {
        // The root selector `/` names the passthrough root baseline, which a
        // virtualized guest does not have. Reject it here with a targeted error
        // instead of relying on the parser's runtime root-selector guard.
        if profile != GuestProfile::Passthrough
            && self.passthrough.iter().any(|device| device.path == "/")
        {
            return Err(AxVmConfigError::RootBaselineSelectorNotAllowed {
                guest_type: profile,
            });
        }

        for device in self.passthrough.iter().chain(&self.disabled) {
            device.validate()?;
        }

        // `/` names the root baseline, so it is not a per-device exclusion. An
        // empty passthrough list still keeps the baseline; keeping no physical
        // devices requires the virtualized guest type.
        if self.disabled.iter().any(|device| device.path == "/") {
            return Err(AxVmConfigError::RootSelectorNotDisableable);
        }

        if let Some(device) = self
            .passthrough
            .iter()
            .find(|selected| self.disabled.contains(selected))
        {
            return Err(AxVmConfigError::ConflictingPhysicalDeviceSelection {
                path: device.path.clone(),
            });
        }
        let mut ids = BTreeSet::new();
        for request in &self.virtual_devices {
            request.validate()?;
            if !ids.insert(request.id.clone()) {
                return Err(AxVmConfigError::DuplicateVirtualDeviceId {
                    id: request.id.clone(),
                });
            }
        }
        Ok(())
    }

    /// Builds the unresolved FDT selectors consumed by AxVM's boot pipeline.
    pub fn unresolved_host_devices(&self) -> Vec<HostDeviceAssignment> {
        self.passthrough
            .iter()
            .map(PhysicalDeviceRef::unresolved_assignment)
            .collect()
    }

    /// Builds the exclusion paths consumed by AxVM's FDT discovery pipeline.
    pub fn disabled_device_paths(&self) -> Vec<Vec<String>> {
        self.disabled
            .iter()
            .map(|device| vec![device.path.clone()])
            .collect()
    }

    /// Returns virtual device requests from the structured model catalog.
    pub fn virtual_device_requests(&self) -> &[VirtualDeviceRequest] {
        &self.virtual_devices
    }
}

/// Open configuration boundary for one code-registered virtual-device model.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct VirtualDeviceRequest {
    /// Stable VM-local identity used for graph ordering and diagnostics.
    pub id: String,
    /// Canonical model name resolved by AxVM's configured-device catalog.
    pub model: String,
    /// Model-owned options retained until the catalog creates a typed instance.
    #[serde(flatten)]
    pub options: toml::Table,
}

impl<'de> serde::Deserialize<'de> for VirtualDeviceRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        let mut table = <toml::Table as serde::Deserialize>::deserialize(deserializer)?;
        let id = table
            .remove("id")
            .and_then(|value| value.as_str().map(String::from))
            .ok_or_else(|| D::Error::custom("virtual device requires string field 'id'"))?;
        let model = table
            .remove("model")
            .and_then(|value| value.as_str().map(String::from))
            .ok_or_else(|| D::Error::custom("virtual device requires string field 'model'"))?;
        Ok(Self {
            id,
            model,
            options: table,
        })
    }
}

impl VirtualDeviceRequest {
    /// Deserializes model-owned options into a device-specific configuration.
    pub fn deserialize_options<T>(&self) -> Result<T, toml::de::Error>
    where
        T: serde::de::DeserializeOwned,
    {
        toml::Value::Table(self.options.clone()).try_into()
    }

    fn validate(&self) -> AxVmConfigResult {
        let valid_id = !self.id.is_empty()
            && self.id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@')
            });
        if !valid_id {
            return Err(AxVmConfigError::InvalidVirtualDeviceId {
                id: self.id.clone(),
            });
        }
        let valid_model = !self.model.is_empty()
            && self.model.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
            });
        if !valid_model {
            return Err(AxVmConfigError::InvalidVirtualDeviceModel {
                model: self.model.clone(),
            });
        }
        const FRAMEWORK_RESOURCES: &[&str] = &[
            "irq_id",
            "base_gpa",
            "base_hpa",
            "legacy_base_gpa",
            "legacy_length",
            "mmio_base",
            "pio_base",
            "msi_device_id",
            "msi_event_id",
            "lpi_id",
        ];
        if let Some(option) = FRAMEWORK_RESOURCES
            .iter()
            .find(|option| self.options.contains_key(**option))
        {
            return Err(AxVmConfigError::ForbiddenVirtualDeviceResourceOption {
                id: self.id.clone(),
                option: String::from(*option),
            });
        }
        Ok(())
    }
}

#[cfg(all(feature = "std", any(windows, unix)))]
#[derive(schemars::JsonSchema)]
#[doc(hidden)]
pub struct VirtualDeviceRequestSchema {
    pub id: String,
    pub model: String,
}

/// The configuration structure for the guest VM serialized from a toml file provided by user,
/// and then converted to `AxVMConfig` for the VM creation.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestConfig {
    /// The base configuration for the VM.
    pub base: VMBaseConfig,
    /// The kernel configuration for the VM.
    pub kernel: VMKernelConfig,
    /// The devices configuration for the VM.
    pub devices: GuestDevices,
}

impl GuestConfig {
    /// Deserialize and validate a guest TOML configuration.
    pub fn from_toml(raw_cfg_str: &str) -> AxVmConfigResult<Self> {
        let config: Self = toml::from_str(raw_cfg_str)?;
        config.kernel.validate_boot_config()?;
        config.kernel.validate_memory_region_sources()?;
        config.devices.validate(config.base.guest_type)?;
        Ok(config)
    }
}

#[cfg(test)]
mod test;
