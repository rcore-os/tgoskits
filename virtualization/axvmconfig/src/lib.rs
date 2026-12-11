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
    AddressSpacePolicy, GuestPermissions, GuestPlacement, GuestRamRequest, GuestRamRequestError,
    HostAddressAssignment, HostDeviceAssignment, HostPortAssignment, PageConstraints, RamRegionId,
    RamSource, ReservedAddressConfig, VMBootProtocol, VmMemConfig, VmMemMappingType,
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

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, serde_repr::Serialize_repr, serde_repr::Deserialize_repr)]
#[repr(u8)]
enum VmMemMappingTypeSerde {
    Alloc     = 0,
    Identical = 1,
    Reserved  = 2,
}

impl From<VmMemMappingTypeSerde> for VmMemMappingType {
    fn from(value: VmMemMappingTypeSerde) -> Self {
        match value {
            VmMemMappingTypeSerde::Alloc => Self::MapAlloc,
            VmMemMappingTypeSerde::Identical => Self::MapIdentical,
            VmMemMappingTypeSerde::Reserved => Self::MapReserved,
        }
    }
}

impl From<&VmMemMappingType> for VmMemMappingTypeSerde {
    fn from(value: &VmMemMappingType) -> Self {
        match value {
            VmMemMappingType::MapAlloc => Self::Alloc,
            VmMemMappingType::MapIdentical => Self::Identical,
            VmMemMappingType::MapReserved => Self::Reserved,
        }
    }
}

/// Default allocation alignment of one guest RAM region.
const DEFAULT_GUEST_RAM_ALIGNMENT: usize = 2 * 1024 * 1024;

/// Exact kind of one configured guest RAM region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestRamKind {
    /// Allocated RAM mapped at a configured GPA.
    AllocatedFixed,
    /// Allocated RAM mapped at the served host physical address.
    AllocatedIdentity,
    /// Legacy reserved mapping that allocates nothing.
    Reserved,
}

/// A configured guest RAM range whose end does not fit the address width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestRamRangeOverflow {
    /// Configured base address.
    pub base: usize,
    /// Configured length in bytes.
    pub size: usize,
}

impl core::fmt::Display for GuestRamRangeOverflow {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "guest RAM range at {:#x} with size {:#x} overflows the address space",
            self.base, self.size
        )
    }
}

/// One `[kernel] memory_regions` entry.
///
/// The positional numeric form carries the historical `map_type` value and is
/// still accepted; the named form states source, placement and permissions
/// explicitly. Both forms are the same configuration list, so their order
/// stays the declaration order.
#[derive(Clone, Debug, PartialEq)]
pub enum MemoryRegionConfig {
    /// Legacy positional record `[gpa, size, flags, map_type]`.
    Legacy(VmMemConfig),
    /// Named record describing source, placement and permissions.
    Named(GuestRamRequest),
}

impl MemoryRegionConfig {
    /// Returns the legacy record when this entry uses the positional form.
    pub fn legacy(&self) -> Option<&VmMemConfig> {
        match self {
            Self::Legacy(region) => Some(region),
            Self::Named(_) => None,
        }
    }

    /// Returns the named request when this entry uses the named form.
    pub fn named(&self) -> Option<&GuestRamRequest> {
        match self {
            Self::Legacy(_) => None,
            Self::Named(request) => Some(request),
        }
    }

    /// Exact kind of this entry.
    ///
    /// An `assigned` region has no provider in this integration, so it has no
    /// committed kind.
    pub fn ram_kind(&self) -> Option<GuestRamKind> {
        match self {
            Self::Legacy(region) => Some(match region.map_type {
                VmMemMappingType::MapAlloc => GuestRamKind::AllocatedFixed,
                VmMemMappingType::MapIdentical => GuestRamKind::AllocatedIdentity,
                VmMemMappingType::MapReserved => GuestRamKind::Reserved,
            }),
            Self::Named(request) => match request.source() {
                RamSource::Allocate { .. } => Some(match request.placement() {
                    GuestPlacement::Fixed(_) => GuestRamKind::AllocatedFixed,
                    GuestPlacement::Identity => GuestRamKind::AllocatedIdentity,
                }),
                RamSource::Assigned { .. } => None,
            },
        }
    }

    /// Configured GPA of an allocated region that fixes one.
    pub fn configured_gpa(&self) -> Option<usize> {
        match self {
            Self::Legacy(region) if region.map_type == VmMemMappingType::MapAlloc => {
                Some(region.gpa)
            }
            Self::Named(request) => request.fixed_gpa().map(|gpa| gpa.as_usize()),
            _ => None,
        }
    }

    /// Half-open range of one allocated region whose GPA is configured.
    ///
    /// `Ok(None)` means the entry has no statically known guest range. A range
    /// whose end does not fit the address width is an explicit error instead of
    /// a wrapped or silently absent range.
    pub fn allocated_fixed_range(&self) -> Result<Option<(u64, u64)>, GuestRamRangeOverflow> {
        if self.ram_kind() != Some(GuestRamKind::AllocatedFixed) {
            return Ok(None);
        }
        match self.declared_extent() {
            Some((base, size)) => checked_extent(base, size).map(Some),
            None => Ok(None),
        }
    }

    /// Base and length this entry declares, if it declares any.
    fn declared_extent(&self) -> Option<(usize, usize)> {
        match self {
            Self::Legacy(region) => Some((region.gpa, region.size)),
            Self::Named(request) => request
                .fixed_gpa()
                .map(|gpa| (gpa.as_usize(), request.size_bytes())),
        }
    }

    /// Bytes this entry configures.
    pub fn size(&self) -> usize {
        match self {
            Self::Legacy(region) => region.size,
            Self::Named(request) => request.size_bytes(),
        }
    }

    /// Whether the entry acquires its guest address from the host allocator.
    pub fn is_identity(&self) -> bool {
        match self {
            Self::Legacy(region) => region.map_type == VmMemMappingType::MapIdentical,
            Self::Named(request) => matches!(request.placement(), GuestPlacement::Identity),
        }
    }

    /// Half-open range this entry already fixes, if it fixes one.
    ///
    /// `Ok(None)` means the entry has no statically known range: an identity
    /// placement acquires its guest address at runtime, and an assigned region
    /// has no provider yet. A range whose end does not fit the address width is
    /// an explicit error instead of a wrapped or silently absent range.
    pub fn configured_range(&self) -> Result<Option<(u64, u64)>, GuestRamRangeOverflow> {
        if self.is_identity() {
            return Ok(None);
        }
        match self.declared_extent() {
            Some((base, size)) => checked_extent(base, size).map(Some),
            None => Ok(None),
        }
    }
}

fn checked_extent(base: usize, size: usize) -> Result<(u64, u64), GuestRamRangeOverflow> {
    let base = base as u64;
    let size = size as u64;
    base.checked_add(size)
        .map(|end| (base, end))
        .ok_or(GuestRamRangeOverflow {
            base: base as usize,
            size: size as usize,
        })
}

impl From<VmMemConfig> for MemoryRegionConfig {
    fn from(value: VmMemConfig) -> Self {
        Self::Legacy(value)
    }
}

impl From<GuestRamRequest> for MemoryRegionConfig {
    fn from(value: GuestRamRequest) -> Self {
        Self::Named(value)
    }
}

#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum MemoryRegionConfigSerde {
    /// Positional record, the historical form.
    Legacy([usize; 4]),
    /// Named record.
    Named(GuestRamRequestSerde),
}

impl TryFrom<MemoryRegionConfigSerde> for MemoryRegionConfig {
    type Error = String;

    fn try_from(value: MemoryRegionConfigSerde) -> Result<Self, Self::Error> {
        match value {
            MemoryRegionConfigSerde::Legacy([gpa, size, flags, map_type]) => {
                let map_type = match map_type {
                    0 => VmMemMappingType::MapAlloc,
                    1 => VmMemMappingType::MapIdentical,
                    2 => VmMemMappingType::MapReserved,
                    other => return Err(alloc::format!("unsupported memory map type {other}")),
                };
                Ok(Self::Legacy(VmMemConfig {
                    gpa,
                    size,
                    flags,
                    map_type,
                }))
            }
            MemoryRegionConfigSerde::Named(named) => Ok(Self::Named(named.try_into()?)),
        }
    }
}

impl From<&MemoryRegionConfig> for MemoryRegionConfigSerde {
    fn from(value: &MemoryRegionConfig) -> Self {
        match value {
            MemoryRegionConfig::Legacy(region) => {
                let map_type = match region.map_type {
                    VmMemMappingType::MapAlloc => 0,
                    VmMemMappingType::MapIdentical => 1,
                    VmMemMappingType::MapReserved => 2,
                };
                Self::Legacy([region.gpa, region.size, region.flags, map_type])
            }
            MemoryRegionConfig::Named(request) => Self::Named(request.into()),
        }
    }
}

/// One named guest RAM record as written in a guest TOML file.
///
/// The fields stay flat so every source and placement rejects the modifiers
/// that do not belong to it instead of silently ignoring them.
#[cfg_attr(all(feature = "std", any(windows, unix)), derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GuestRamRequestSerde {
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

    pub fn serialize<S>(value: &[MemoryRegionConfig], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = value
            .iter()
            .map(MemoryRegionConfigSerde::from)
            .collect::<Vec<_>>();
        value.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<MemoryRegionConfig>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Vec::<MemoryRegionConfigSerde>::deserialize(deserializer)?
            .into_iter()
            .map(MemoryRegionConfig::try_from)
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
    // Resources.
    /// The number of virtual CPUs.
    pub cpu_num: usize,
    /// The physical CPU ids.
    /// - if `phys_cpu_sets` is `Some`, these are the guest-visible vCPU ids.
    /// - otherwise, these select host CPU identities and also become the guest IDs.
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
        schemars(with = "Vec<MemoryRegionConfigSerde>")
    )]
    #[serde(with = "memory_region_vec_serde")]
    pub memory_regions: Vec<MemoryRegionConfig>,
    /// Number of memory_regions that came directly from the user-provided config.
    #[serde(skip)]
    pub configured_memory_region_count: usize,
}

impl VMKernelConfig {
    /// Returns the entries that still use the legacy positional record.
    pub fn legacy_memory_regions(&self) -> impl Iterator<Item = &VmMemConfig> {
        self.memory_regions
            .iter()
            .filter_map(MemoryRegionConfig::legacy)
    }

    /// Returns the entries written in the named form.
    pub fn ram_requests(&self) -> impl Iterator<Item = &GuestRamRequest> {
        self.memory_regions
            .iter()
            .filter_map(MemoryRegionConfig::named)
    }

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
        for request in self.ram_requests() {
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

impl GuestProfile {
    /// Returns the address-space population policy the interim layout planner
    /// reads.
    ///
    /// Mapping width stays a layout decision, so this conversion only serves
    /// callers that still build that planner input.
    pub const fn address_space_policy(self) -> AddressSpacePolicy {
        match self {
            Self::Virtualized => AddressSpacePolicy::Virtualized,
            Self::Passthrough => AddressSpacePolicy::Passthrough,
        }
    }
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
        let mut config: Self = toml::from_str(raw_cfg_str)?;
        config.kernel.validate_boot_config()?;
        config.kernel.validate_memory_region_sources()?;
        config.devices.validate(config.base.guest_type)?;
        config.kernel.configured_memory_region_count = config.kernel.memory_regions.len();
        Ok(config)
    }
}

#[cfg(test)]
mod test;
