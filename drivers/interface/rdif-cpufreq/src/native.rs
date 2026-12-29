//! Host-side ownership and immutable resource manifest for native CPU DVFS.
//!
//! The policy is fixed from trusted host boot arguments before device probing.
//! Platform drivers describe the complete hardware control group they would
//! require as a [`NativePowerResources`] manifest; AxVM and the runtime consult
//! that manifest rather than inferring ownership from driver availability or
//! device-tree properties.

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_sync::RawSpinLock;

pub use crate::DomainId;
use crate::DomainInfo;

/// Host boot argument naming the immutable builtin VM authorized to own native
/// CPU DVFS. Omitting it keeps control in the host.
pub const NATIVE_DVFS_OWNER_BOOTARG: &str = "axvisor.native_cpu_dvfs_owner";

/// Static host-side ownership policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NativePowerOwner {
    /// The host keeps the physical CPU frequency control group.
    #[default]
    Host,
    /// Exactly one immutable builtin VM is authorized to request native CPU DVFS.
    DelegatedTo {
        /// Immutable builtin VM identifier authorized by the host.
        builtin_vm_id: usize,
    },
}

impl NativePowerOwner {
    /// Returns the authorized builtin VM id, if any.
    pub const fn delegated_id(self) -> Option<usize> {
        match self {
            Self::Host => None,
            Self::DelegatedTo { builtin_vm_id } => Some(builtin_vm_id),
        }
    }

    /// Returns whether ownership is delegated.
    pub const fn is_delegated(self) -> bool {
        matches!(self, Self::DelegatedTo { .. })
    }
}

/// A contiguous physical MMIO range.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NativeMmioRange {
    /// Physical base address.
    pub base: u64,
    /// Length in bytes; must be nonzero.
    pub length: u64,
}

impl NativeMmioRange {
    /// Creates a checked range.
    pub const fn new(base: u64, length: u64) -> Self {
        Self { base, length }
    }

    /// Returns the exclusive end address, or `None` on overflow.
    pub const fn end(self) -> Option<u64> {
        self.base.checked_add(self.length)
    }

    /// Returns whether the range is nonempty and representable.
    pub const fn is_valid(self) -> bool {
        self.length != 0 && self.base.checked_add(self.length).is_some()
    }

    /// Returns whether two ranges overlap.
    pub const fn overlaps(self, other: Self) -> bool {
        match (self.end(), other.end()) {
            (Some(self_end), Some(other_end)) => {
                self.length != 0
                    && other.length != 0
                    && self.base < other_end
                    && other.base < self_end
            }
            _ => self.length != 0 && other.length != 0,
        }
    }
}

/// Reference from a CPU power binding to a provider and its exact specifier.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NativeProviderRef {
    /// Device-tree property name that carries the reference.
    pub binding: String,
    /// Provider phandle.
    pub phandle: u32,
    /// Exact provider specifier cells.
    pub specifier: Vec<u32>,
}

impl NativeProviderRef {
    /// Creates a provider reference.
    pub fn new(binding: impl Into<String>, phandle: u32, specifier: Vec<u32>) -> Self {
        Self {
            binding: binding.into(),
            phandle,
            specifier,
        }
    }
}

/// One immutable provider resource in the native control group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeProviderResource {
    /// Provider phandle.
    pub phandle: u32,
    /// Firmware node path used for diagnostics and assignment checks.
    pub path: String,
    /// Whether the provider has mutable hardware state.
    pub mutable: bool,
    /// Full mutable MMIO windows owned by the provider.
    pub mmio: Vec<NativeMmioRange>,
    /// Exact provider specifiers owned by this control group.
    pub specifiers: Vec<Vec<u32>>,
    /// Firmware channel index when the provider is serviced through a firmware
    /// channel instead of direct MMIO.
    pub firmware_channel: Option<usize>,
}

/// One firmware channel in the native control group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeFirmwareChannel {
    /// Firmware node path.
    pub node_path: String,
    /// Compatible string.
    pub compatible: String,
    /// SMC function identifier used as the doorbell.
    pub function_id: u64,
    /// Shared-memory window used by the channel.
    pub shmem: NativeMmioRange,
}

/// One host-owned voltage domain that can be mediated to a guest as a
/// constrained two-level regulator.
///
/// The physical provider remains protected from raw guest access. The guest
/// only observes a projected `regulator-gpio` control whose state changes are
/// validated by AxVM and applied by the host regulator driver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeVoltageDomainResource {
    /// Host-domain identifier passed to the registered voltage-domain proxy.
    pub domain_id: u32,
    /// Stable regulator name exposed to the guest firmware.
    pub name: String,
    /// Protected physical provider phandle.
    pub provider_phandle: u32,
    /// Protected physical provider firmware path.
    pub provider_path: String,
    /// Exact supported voltages in microvolts, strictly ascending.
    pub levels_uv: Vec<u32>,
}

/// One hardware CPU in the native control group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeCpuResource {
    /// Hardware CPU identifier (`reg` in the host FDT).
    pub hardware_id: usize,
    /// Index into the manifest's frequency domains.
    pub domain_index: usize,
    /// Power-control references carried by this CPU node.
    pub provider_refs: Vec<NativeProviderRef>,
    /// OPP frequencies described by the CPU's OPP table, ascending.
    pub opp_frequencies_hz: Vec<u64>,
}

/// One physical frequency domain in the native control group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeDomainResource {
    /// Runtime domain identifier, matching [`DomainInfo::id`].
    pub id: DomainId,
    /// Hardware CPU identifiers belonging to the domain.
    pub hardware_cpu_ids: Vec<usize>,
    /// OPP frequencies in hertz for the domain.
    pub opp_frequencies_hz: Vec<u64>,
    /// Power-control references shared by the domain.
    pub provider_refs: Vec<NativeProviderRef>,
}

/// Immutable complete native power-control resource manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NativePowerResources {
    /// Frequency domains controlled together.
    pub domains: Vec<NativeDomainResource>,
    /// Hardware CPUs controlled together.
    pub cpus: Vec<NativeCpuResource>,
    /// Providers whose state belongs to the control group.
    pub providers: Vec<NativeProviderResource>,
    /// Firmware channels owned by the control group.
    pub firmware_channels: Vec<NativeFirmwareChannel>,
    /// Read-only provider references that must remain accessible.
    pub read_only_refs: Vec<NativeProviderRef>,
    /// Host-owned voltage domains that may be exposed through a mediated
    /// regulator projection when a guest owns the corresponding consumer.
    pub voltage_domains: Vec<NativeVoltageDomainResource>,
    /// Thermal dependencies that must be validated before delegation.
    pub thermal_refs: Vec<NativeProviderRef>,
    /// Nonempty when the platform cannot prove a safe native handoff.
    pub unsupported: Option<String>,
}

impl NativePowerResources {
    /// Marks the manifest as unsupported with a deterministic reason.
    pub fn unsupported(reason: impl Into<String>) -> Self {
        Self {
            unsupported: Some(reason.into()),
            ..Default::default()
        }
    }

    /// Returns whether the platform can safely delegate this control group.
    pub fn is_supported(&self) -> bool {
        self.unsupported.is_none() && !self.domains.is_empty() && !self.cpus.is_empty()
    }

    /// Returns all mutable MMIO ranges owned by the control group.
    pub fn mutable_mmio_ranges(&self) -> Vec<NativeMmioRange> {
        let mut ranges: Vec<_> = self
            .providers
            .iter()
            .filter(|provider| provider.mutable)
            .flat_map(|provider| provider.mmio.iter().copied())
            .collect();
        ranges.extend(
            self.firmware_channels
                .iter()
                .map(|channel| channel.shmem)
                .filter(|range| range.is_valid()),
        );
        ranges.sort();
        ranges.dedup();
        ranges
    }

    /// Finds a provider by phandle.
    pub fn provider(&self, phandle: u32) -> Option<&NativeProviderResource> {
        self.providers
            .iter()
            .find(|provider| provider.phandle == phandle)
    }

    /// Returns whether a hardware CPU id belongs to the manifest.
    pub fn contains_cpu(&self, hardware_id: usize) -> bool {
        self.cpus.iter().any(|cpu| cpu.hardware_id == hardware_id)
    }

    /// Returns the hardware CPU ids belonging to all exposed frequency domains.
    pub fn all_hardware_cpu_ids(&self) -> Vec<usize> {
        let mut ids: Vec<_> = self
            .domains
            .iter()
            .flat_map(|domain| domain.hardware_cpu_ids.iter().copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Validates structural invariants of the manifest without requiring the
    /// platform to be capable of native handoff. Host-owned mutable ranges are
    /// still consumed for MMIO protection when native handoff is unsupported.
    pub fn validate_structure(&self) -> Result<(), String> {
        if self.domains.is_empty() || self.cpus.is_empty() {
            return Err("native power manifest has no CPU frequency domains".into());
        }
        let mut domain_ids = Vec::new();
        for domain in &self.domains {
            if domain.hardware_cpu_ids.is_empty() {
                return Err(format!("native domain {} has no CPUs", domain.id.raw()));
            }
            if domain.opp_frequencies_hz.is_empty()
                || domain
                    .opp_frequencies_hz
                    .windows(2)
                    .any(|pair| pair[0] >= pair[1])
            {
                return Err(format!(
                    "native domain {} has an invalid OPP table",
                    domain.id.raw()
                ));
            }
            if domain_ids.contains(&domain.id) {
                return Err(format!("duplicate native domain {}", domain.id.raw()));
            }
            domain_ids.push(domain.id);
            for &cpu in &domain.hardware_cpu_ids {
                if !self.contains_cpu(cpu) {
                    return Err(format!(
                        "native domain {} names missing CPU {cpu:#x}",
                        domain.id.raw()
                    ));
                }
            }
            for reference in &domain.provider_refs {
                if !self.provides(reference.phandle, &reference.specifier) {
                    return Err(provider_missing_message(
                        reference.phandle,
                        &reference.binding,
                    ));
                }
            }
        }
        let mut cpu_ids = Vec::new();
        for cpu in &self.cpus {
            if cpu_ids.contains(&cpu.hardware_id) {
                return Err(format!("duplicate native CPU {:#x}", cpu.hardware_id));
            }
            cpu_ids.push(cpu.hardware_id);
            let Some(domain) = self.domains.get(cpu.domain_index) else {
                return Err(format!(
                    "native CPU {:#x} references missing domain {}",
                    cpu.hardware_id, cpu.domain_index
                ));
            };
            if !domain.hardware_cpu_ids.contains(&cpu.hardware_id) {
                return Err(format!(
                    "native CPU {:#x} is not listed in its domain {}",
                    cpu.hardware_id,
                    domain.id.raw()
                ));
            }
            if cpu.opp_frequencies_hz.is_empty()
                || cpu
                    .opp_frequencies_hz
                    .windows(2)
                    .any(|pair| pair[0] >= pair[1])
            {
                return Err(format!(
                    "native CPU {:#x} has an invalid OPP table",
                    cpu.hardware_id
                ));
            }
            for reference in &cpu.provider_refs {
                if !self.provides(reference.phandle, &reference.specifier) {
                    return Err(provider_missing_message(
                        reference.phandle,
                        &reference.binding,
                    ));
                }
            }
        }
        for domain in &self.domains {
            for &hardware_id in &domain.hardware_cpu_ids {
                let count = self
                    .cpus
                    .iter()
                    .filter(|cpu| cpu.hardware_id == hardware_id)
                    .count();
                if count != 1 {
                    return Err(format!(
                        "native CPU {hardware_id:#x} is described {count} times"
                    ));
                }
            }
        }
        let mut provider_phandles = Vec::new();
        for provider in &self.providers {
            if provider_phandles.contains(&provider.phandle) {
                return Err(format!(
                    "duplicate native provider phandle {:#x}",
                    provider.phandle
                ));
            }
            provider_phandles.push(provider.phandle);
            if provider.path.is_empty() {
                return Err(format!(
                    "native provider {:#x} has no firmware path",
                    provider.phandle
                ));
            }
            if provider.mutable {
                if provider.mmio.is_empty() && provider.firmware_channel.is_none() {
                    return Err(format!(
                        "mutable native provider {:#x} has no MMIO range or firmware channel",
                        provider.phandle
                    ));
                }
                for range in &provider.mmio {
                    if !range.is_valid() {
                        return Err(format!(
                            "native provider {:#x} has an invalid MMIO range",
                            provider.phandle
                        ));
                    }
                }
            }
            if let Some(channel) = provider.firmware_channel
                && channel >= self.firmware_channels.len()
            {
                return Err(format!(
                    "native provider {:#x} references missing firmware channel {channel}",
                    provider.phandle
                ));
            }
        }
        for (index, channel) in self.firmware_channels.iter().enumerate() {
            if channel.function_id == 0 || !channel.shmem.is_valid() {
                return Err(format!(
                    "native firmware channel {index} has an invalid doorbell or shared memory"
                ));
            }
            if self
                .firmware_channels
                .iter()
                .enumerate()
                .any(|(other, candidate)| {
                    other < index
                        && (candidate.function_id == channel.function_id
                            || candidate.shmem.overlaps(channel.shmem))
                })
            {
                return Err(format!(
                    "native firmware channel {index} duplicates a doorbell or shared memory"
                ));
            }
            if channel.node_path.is_empty() || channel.compatible.is_empty() {
                return Err(format!(
                    "native firmware channel {index} has no firmware identity"
                ));
            }
        }
        let mut mutable_ranges = Vec::new();
        for provider in self.providers.iter().filter(|provider| provider.mutable) {
            for range in &provider.mmio {
                if let Some((owner, _)) = mutable_ranges
                    .iter()
                    .find(|(_, existing): &&(u32, NativeMmioRange)| existing.overlaps(*range))
                {
                    return Err(format!(
                        "native provider {:#x} MMIO range {:#x}+{:#x} overlaps provider {owner:#x}",
                        provider.phandle, range.base, range.length
                    ));
                }
                mutable_ranges.push((provider.phandle, *range));
            }
        }
        for reference in self.read_only_refs.iter().chain(self.thermal_refs.iter()) {
            if !self.provides(reference.phandle, &reference.specifier) {
                return Err(provider_missing_message(
                    reference.phandle,
                    &reference.binding,
                ));
            }
        }
        let mut domain_ids = Vec::new();
        let mut domain_names: Vec<String> = Vec::new();
        for domain in &self.voltage_domains {
            if domain_ids.contains(&domain.domain_id) {
                return Err(format!(
                    "duplicate mediated voltage domain id {}",
                    domain.domain_id
                ));
            }
            domain_ids.push(domain.domain_id);
            if domain.name.is_empty() || domain.provider_path.is_empty() {
                return Err(format!(
                    "mediated voltage domain {} has no name or provider path",
                    domain.domain_id
                ));
            }
            if domain_names.iter().any(|name| name == &domain.name) {
                return Err(format!(
                    "duplicate mediated voltage domain name `{}`",
                    domain.name
                ));
            }
            domain_names.push(domain.name.clone());
            if domain.levels_uv.len() != 2
                || domain.levels_uv[0] == 0
                || domain.levels_uv[0] >= domain.levels_uv[1]
            {
                return Err(format!(
                    "mediated voltage domain {} must describe exactly two ascending voltage levels",
                    domain.domain_id
                ));
            }
            let Some(provider) = self
                .providers
                .iter()
                .find(|provider| provider.phandle == domain.provider_phandle)
            else {
                return Err(format!(
                    "mediated voltage domain {} references unknown provider {:#x}",
                    domain.domain_id, domain.provider_phandle
                ));
            };
            if provider.path != domain.provider_path {
                return Err(format!(
                    "mediated voltage domain {} provider {:#x} resolves to {}, expected {}",
                    domain.domain_id, domain.provider_phandle, provider.path, domain.provider_path
                ));
            }
        }
        Ok(())
    }

    /// Validates that the platform can safely hand off this control group.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(reason) = &self.unsupported {
            return Err(reason.clone());
        }
        self.validate_structure()
    }

    /// Returns whether a provider and exact specifier are present in the manifest.
    pub fn provides(&self, phandle: u32, specifier: &[u32]) -> bool {
        let Some(provider) = self.provider(phandle) else {
            return false;
        };
        if provider.specifiers.is_empty() {
            specifier.is_empty()
        } else {
            provider
                .specifiers
                .iter()
                .any(|candidate| candidate.as_slice() == specifier)
        }
    }

    /// Returns whether `function_id` selects an owned SMC firmware channel.
    pub fn firmware_channel(&self, function_id: u64) -> Option<&NativeFirmwareChannel> {
        self.firmware_channels
            .iter()
            .find(|channel| channel.function_id == function_id)
    }
}

/// Typed resources reserved from host driver initialization by the early
/// policy. Platform drivers consume this generic description instead of
/// parsing Axvisor-specific boot arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DriverResourceReservation {
    /// The complete native CPU DVFS control group is owned by the delegated
    /// guest path until a validated handoff is installed.
    CpuDvfsControlGroup,
    /// A physical MMIO range must not be touched by host probe.
    Mmio(NativeMmioRange),
    /// An SMC firmware channel and its shared memory must not be initialized
    /// by the host driver.
    FirmwareChannel {
        /// SMC function identifier.
        function_id: u64,
        /// Shared-memory physical window.
        shmem: NativeMmioRange,
    },
    /// A hardware CPU is part of the delegated control group.
    Cpu(usize),
}

/// Errors produced while acquiring or validating a native power lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NativePowerError {
    /// Current host policy keeps native power under host control.
    NotDelegated,
    /// The host authorized a different builtin VM.
    WrongVm {
        /// VM allowed by the host policy.
        authorized: usize,
        /// VM that attempted to claim ownership.
        requested: usize,
    },
    /// Dynamic configurations cannot claim builtin authorization.
    NonBuiltin {
        /// Dynamic VM identifier.
        requested: usize,
    },
    /// The platform cannot safely delegate its native control group.
    Unsupported(String),
    /// No complete native resource manifest was published.
    MissingManifest,
    /// Another live VM instance owns the native control group.
    AlreadyOwned {
        /// VM identifier of the current owner.
        owner_vm: usize,
        /// Instance generation of the current owner.
        owner_generation: u64,
    },
    /// The VM configuration does not satisfy the native grant contract.
    InvalidRequest(String),
    /// Host-side resources and the requested grant conflict.
    ResourceConflict(String),
}

impl fmt::Display for NativePowerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDelegated => formatter.write_str("native CPU DVFS is not delegated"),
            Self::WrongVm {
                authorized,
                requested,
            } => write!(
                formatter,
                "native CPU DVFS is authorized for builtin VM {authorized}, not VM {requested}"
            ),
            Self::NonBuiltin { requested } => write!(
                formatter,
                "dynamic VM {requested} cannot claim native CPU DVFS authorization"
            ),
            Self::Unsupported(reason) => {
                write!(formatter, "native CPU DVFS is unsupported: {reason}")
            }
            Self::MissingManifest => {
                formatter.write_str("native CPU DVFS resource manifest is unavailable")
            }
            Self::AlreadyOwned {
                owner_vm,
                owner_generation,
            } => write!(
                formatter,
                "native CPU DVFS is already owned by VM {owner_vm} generation {owner_generation}"
            ),
            Self::InvalidRequest(reason) => {
                write!(formatter, "invalid native CPU DVFS request: {reason}")
            }
            Self::ResourceConflict(reason) => {
                write!(formatter, "native CPU DVFS resource conflict: {reason}")
            }
        }
    }
}

/// Returns the native host policy parsed from trusted host command line.
pub fn parse_host_policy(bootargs: Option<&str>) -> Result<NativePowerOwner, String> {
    let mut owner = None;
    for token in bootargs
        .unwrap_or("")
        .split_whitespace()
        .take_while(|token| *token != "--")
    {
        if token == NATIVE_DVFS_OWNER_BOOTARG {
            return Err(format!(
                "host command line parameter `{NATIVE_DVFS_OWNER_BOOTARG}` requires a value"
            ));
        }
        let Some(rest) = token.strip_prefix(NATIVE_DVFS_OWNER_BOOTARG) else {
            continue;
        };
        if !rest.starts_with('=') {
            continue;
        }
        let value = &rest[1..];
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("invalid native CPU DVFS owner VM id `{value}`"));
        }
        let id = value
            .parse::<usize>()
            .map_err(|_| format!("invalid native CPU DVFS owner VM id `{value}`"))?;
        if id == 0 {
            return Err("native CPU DVFS owner VM id must be nonzero".into());
        }
        if owner.replace(id).is_some() {
            return Err(format!(
                "host command line parameter `{NATIVE_DVFS_OWNER_BOOTARG}` appears more than once"
            ));
        }
    }
    Ok(owner.map_or(NativePowerOwner::Host, |builtin_vm_id| {
        NativePowerOwner::DelegatedTo { builtin_vm_id }
    }))
}

/// One SCMI request copied out of a guest-private shared-memory window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScmiMessage {
    /// Message header word including protocol, message id and token.
    pub header: u32,
    /// Request payload bytes following the shared-memory header.
    pub payload: Vec<u8>,
}

/// One SCMI response produced by the host agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScmiResponse {
    /// Response message header word.
    pub header: u32,
    /// Response payload bytes starting with the SCMI status word.
    pub payload: Vec<u8>,
}

/// Host capability for proxying bounded SCMI protocol messages over the single
/// host-owned physical channel.
pub trait ScmiProxy: Send + Sync {
    /// Describes the physical firmware channel serviced by this proxy.
    fn channel(&self) -> NativeFirmwareChannel;

    /// Returns whether a clock resource is protected for host use and must
    /// never be changed through a guest proxy request.
    fn is_clock_protected(&self, clock_id: u32) -> bool;

    /// Executes one already size-bounded transaction on the host agent.
    fn transact(&self, message: &ScmiMessage) -> Result<ScmiResponse, ScmiProxyError>;
}

/// Host capability for validated voltage changes on one mediated voltage
/// domain. The implementation owns all physical provider access; AxVM only
/// supplies a bounded domain identifier and an exact requested microvolt.
pub trait VoltageDomainProxy: Send + Sync {
    /// Reads the confirmed current voltage of `domain_id`.
    fn voltage(&self, domain_id: u32) -> Result<u32, ScmiProxyError>;

    /// Sets `domain_id` to an exact supported voltage and returns the
    /// read-back-confirmed value.
    fn set_voltage(&self, domain_id: u32, microvolt: u32) -> Result<u32, ScmiProxyError>;

    /// Restores the platform-safe default voltage for `domain_id`.
    fn restore_default(&self, domain_id: u32) -> Result<(), ScmiProxyError>;
}

/// Errors from the host SCMI proxy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScmiProxyError {
    /// The requested protocol/message/resource is outside the whitelist.
    Denied(String),
    /// The request size or payload is malformed.
    InvalidMessage(String),
    /// The host firmware rejected the transaction.
    Firmware(String),
    /// No host SCMI capability is available.
    Unavailable,
}

impl fmt::Display for ScmiProxyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(reason) => write!(formatter, "SCMI proxy denied request: {reason}"),
            Self::InvalidMessage(reason) => {
                write!(formatter, "SCMI proxy rejected malformed request: {reason}")
            }
            Self::Firmware(reason) => write!(formatter, "SCMI firmware error: {reason}"),
            Self::Unavailable => formatter.write_str("host SCMI capability is unavailable"),
        }
    }
}

/// Copies one bounded request snapshot out of a guest-private SCMI shmem
/// window. The returned header and payload bytes are validated before the host
/// proxy may observe them.
pub fn validate_scmi_request(shmem: &[u8]) -> Result<(u32, Vec<u8>), String> {
    const HEADER_FIELDS_END: usize = 0x1c;
    if shmem.len() < HEADER_FIELDS_END + 4 {
        return Err("SCMI shared-memory window is too small".into());
    }
    let header = u32::from_le_bytes([shmem[0x18], shmem[0x19], shmem[0x1a], shmem[0x1b]]);
    let length = u32::from_le_bytes([shmem[0x14], shmem[0x15], shmem[0x16], shmem[0x17]]);
    let payload_len = usize::try_from(length)
        .ok()
        .and_then(|length| length.checked_sub(4))
        .ok_or_else(|| String::from("SCMI message length is invalid"))?;
    validate_scmi_request_header(shmem.len(), header, payload_len)?;
    let payload = shmem[HEADER_FIELDS_END..HEADER_FIELDS_END + payload_len].to_vec();
    Ok((header, payload))
}

/// Returns whether a buffer starts with a well-formed SCMI shared-memory
/// message header and payload length within the bounded window.
pub fn validate_scmi_request_header(
    shmem_length: usize,
    message_header: u32,
    payload_len: usize,
) -> Result<(u8, u8, usize), String> {
    const SHMEM_PAYLOAD_OFFSET: usize = 0x1c;
    const MAX_SHMEM_LENGTH: usize = 0x100;
    const MAX_REQUEST_PAYLOAD: usize = 128;
    if !(SHMEM_PAYLOAD_OFFSET..=MAX_SHMEM_LENGTH + SHMEM_PAYLOAD_OFFSET).contains(&shmem_length) {
        return Err("invalid SCMI shared-memory window size".into());
    }
    let available = shmem_length - SHMEM_PAYLOAD_OFFSET;
    if payload_len > MAX_REQUEST_PAYLOAD
        || payload_len > available
        || !payload_len.is_multiple_of(4)
    {
        return Err("invalid SCMI message length".into());
    }
    let protocol = ((message_header >> 10) & 0xff) as u8;
    let message_id = (message_header & 0xff) as u8;
    let message_type = (message_header >> 8) & 0x3;
    if protocol == 0 || message_id > 0x3f || message_type != 0 || (message_header >> 28) != 0 {
        return Err(
            "invalid SCMI protocol, message identifier, message type, or reserved bits".into(),
        );
    }
    let words = payload_len / 4;
    Ok((protocol, message_id, words))
}

/// Validates one SCMI clock protocol request against an explicit resource
/// whitelist and host-protected clock set.
pub fn validate_scmi_clock_message(
    message_id: u8,
    payload_words: &[u32],
    clock_id_allowed: impl Fn(u32) -> bool,
) -> Result<(), ScmiProxyError> {
    let expected_words = match message_id {
        0 | 1 => 0,
        2 | 3 | 6 => 1,
        4 | 7 => 2,
        5 => 4,
        _ => {
            return Err(ScmiProxyError::Denied(format!(
                "SCMI clock message {message_id:#x} is not whitelisted"
            )));
        }
    };
    if payload_words.len() != expected_words {
        return Err(ScmiProxyError::InvalidMessage(format!(
            "clock message {message_id:#x} has {} payload words, expected {expected_words}",
            payload_words.len()
        )));
    }
    // PROTOCOL_VERSION, PROTOCOL_ATTRIBUTES, PROTOCOL_MESSAGE_ATTRIBUTES are
    // protocol metadata and carry no clock resource selector.
    if message_id <= 2 {
        return Ok(());
    }
    let clock_id = if message_id == 5 {
        payload_words[1]
    } else {
        payload_words[0]
    };
    if !clock_id_allowed(clock_id) {
        return Err(ScmiProxyError::Denied(format!(
            "clock resource {clock_id:#x} is not assigned to this guest"
        )));
    }
    match message_id {
        // CLOCK_RATE_SET: only synchronous requests are proven safe; async or
        // atomic flags would permit untracked completion semantics.
        5 => {
            if payload_words[0] != 0 {
                return Err(ScmiProxyError::Denied(
                    "async or atomic CLOCK_RATE_SET flags are not supported".into(),
                ));
            }
            let rate = u64::from(payload_words[2]) | (u64::from(payload_words[3]) << 32);
            if rate == 0 {
                return Err(ScmiProxyError::InvalidMessage(
                    "CLOCK_RATE_SET requires a nonzero rate".into(),
                ));
            }
        }
        // CLOCK_CONFIG_SET: only the standard enable bit is allowed; vendor or
        // reserved configuration attributes are rejected.
        7 if payload_words[1] & !1 != 0 => {
            return Err(ScmiProxyError::Denied(
                "unsupported CLOCK_CONFIG_SET attributes".into(),
            ));
        }
        // CLOCK_ATTRIBUTES, CLOCK_DESCRIBE_RATES, CLOCK_RATE_GET, CLOCK_CONFIG_SET
        3..=7 => {}
        _ => unreachable!("clock message range checked above"),
    }
    Ok(())
}

/// Returns the runtime domain membership expected by AxVM validation.
pub fn manifest_domain_infos(resources: &NativePowerResources) -> Vec<DomainInfo> {
    resources
        .domains
        .iter()
        .map(|domain| DomainInfo {
            id: domain.id,
            cpu_ids: domain.hardware_cpu_ids.clone(),
        })
        .collect()
}

/// Formats a deterministic diagnostic for a manifest provider mismatch.
pub fn provider_missing_message(phandle: u32, binding: &str) -> String {
    format!(
        "provider {phandle:#x} referenced by `{binding}` is not part of the exact native power \
         resource manifest"
    )
}

/// Runs manifest validation and converts failures to a typed unsupported error.
pub fn validate_manifest(resources: &NativePowerResources) -> Result<(), NativePowerError> {
    resources.validate().map_err(NativePowerError::Unsupported)
}

struct VoltageDomainOwner {
    domain_id: u32,
    owner_vm: usize,
    token: u64,
    state: VoltageDomainOwnerState,
    recovery: Arc<dyn VoltageDomainProxy>,
    default_uv: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VoltageDomainOwnerState {
    Reserved,
    Touched,
    RecoveryRequired,
}

struct HostNativeState {
    policy: NativePowerOwner,
    resources: Option<NativePowerResources>,
    policy_locked: bool,
    scmi_proxy: Option<Arc<dyn ScmiProxy>>,
    voltage_domain_proxy: Option<Arc<dyn VoltageDomainProxy>>,
    voltage_domain_owners: Vec<VoltageDomainOwner>,
    reservations: Vec<DriverResourceReservation>,
}

impl HostNativeState {
    const fn new() -> Self {
        Self {
            policy: NativePowerOwner::Host,
            resources: None,
            policy_locked: false,
            scmi_proxy: None,
            voltage_domain_proxy: None,
            voltage_domain_owners: Vec::new(),
            reservations: Vec::new(),
        }
    }
}

static HOST_STATE: RawSpinLock<HostNativeState> = RawSpinLock::new(HostNativeState::new());
static NEXT_VOLTAGE_DOMAIN_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Exclusive consumer ownership claim for one host-mediated physical voltage
/// domain.
///
/// The claim is issued against the published host resource manifest and moves
/// from `Reserved` to `Touched` before hardware access. Only a confirmed
/// restore to the default voltage may release a touched claim; abnormal drops
/// retain an isolated owner record so another consumer cannot acquire a rail
/// whose state is unknown or non-default.
pub struct VoltageDomainClaim {
    domain_id: u32,
    token: Option<u64>,
}

impl VoltageDomainClaim {
    /// Returns the physical host domain owned by this claim.
    pub const fn domain_id(&self) -> u32 {
        self.domain_id
    }

    /// Marks this claim as having touched the physical domain.
    ///
    /// This must be called before any `restore_default` or `set_voltage`
    /// operation. Dropping a touched claim without a confirmed release keeps
    /// the domain isolated for host recovery.
    pub fn mark_touched(&self) -> Result<(), NativePowerError> {
        let token = self.active_token()?;
        let mut state = HOST_STATE.lock();
        let Some(owner) = state
            .voltage_domain_owners
            .iter_mut()
            .find(|owner| owner.domain_id == self.domain_id && owner.token == token)
        else {
            return Err(NativePowerError::ResourceConflict(format!(
                "voltage domain {} claim is no longer active",
                self.domain_id
            )));
        };
        match owner.state {
            VoltageDomainOwnerState::Reserved => {
                owner.state = VoltageDomainOwnerState::Touched;
                Ok(())
            }
            VoltageDomainOwnerState::Touched => Ok(()),
            VoltageDomainOwnerState::RecoveryRequired => {
                Err(NativePowerError::ResourceConflict(format!(
                    "voltage domain {} is isolated pending confirmed recovery",
                    self.domain_id
                )))
            }
        }
    }

    /// Releases the claim after the caller has confirmed the default voltage.
    ///
    /// This is only valid for a touched, active claim. Any other state is kept
    /// intact and reported as a conflict instead of being silently discarded.
    pub fn release_confirmed(&mut self) -> Result<(), NativePowerError> {
        let token = self.active_token()?;
        release_voltage_domain_owner_confirmed(self.domain_id, token)?;
        self.token = None;
        Ok(())
    }

    /// Removes this claim's ability to release its owner record while keeping
    /// the domain isolated for trusted host recovery.
    pub fn isolate(&mut self) -> Result<(), NativePowerError> {
        let token = self.active_token()?;
        isolate_voltage_domain_owner(self.domain_id, token)?;
        self.token = None;
        Ok(())
    }

    fn active_token(&self) -> Result<u64, NativePowerError> {
        self.token.ok_or_else(|| {
            NativePowerError::ResourceConflict(format!(
                "voltage domain {} claim is no longer active",
                self.domain_id
            ))
        })
    }
}

impl Drop for VoltageDomainClaim {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            abandon_voltage_domain_owner(self.domain_id, token);
        }
    }
}

/// Claims exclusive host-resource ownership of one mediated physical voltage
/// domain for `owner_vm`.
///
/// Returns `ResourceConflict` when the manifest does not describe the domain,
/// does not define a default voltage level, or another consumer owns/isolates
/// it. The returned claim stores the recovery capability in the host owner
/// record until the owning device completes a confirmed stop.
pub fn claim_voltage_domain(
    owner_vm: usize,
    domain_id: u32,
    recovery: Arc<dyn VoltageDomainProxy>,
) -> Result<VoltageDomainClaim, NativePowerError> {
    let mut state = HOST_STATE.lock();
    let default_uv = {
        let Some(resources) = state.resources.as_ref() else {
            return Err(NativePowerError::MissingManifest);
        };
        let Some(domain) = resources
            .voltage_domains
            .iter()
            .find(|domain| domain.domain_id == domain_id)
        else {
            return Err(NativePowerError::ResourceConflict(format!(
                "voltage domain {domain_id} is not described by the published native power \
                 manifest"
            )));
        };
        domain.levels_uv.get(1).copied().ok_or_else(|| {
            NativePowerError::ResourceConflict(format!(
                "voltage domain {domain_id} does not define a default voltage level"
            ))
        })?
    };
    if let Some(owner) = state
        .voltage_domain_owners
        .iter()
        .find(|owner| owner.domain_id == domain_id)
    {
        let reason = match owner.state {
            VoltageDomainOwnerState::Reserved | VoltageDomainOwnerState::Touched => format!(
                "voltage domain {domain_id} is already owned by VM {}",
                owner.owner_vm
            ),
            VoltageDomainOwnerState::RecoveryRequired => format!(
                "voltage domain {domain_id} is isolated pending confirmed default-voltage \
                 recovery (last owner VM {})",
                owner.owner_vm
            ),
        };
        return Err(NativePowerError::ResourceConflict(reason));
    }
    let token = NEXT_VOLTAGE_DOMAIN_TOKEN.fetch_add(1, Ordering::Relaxed);
    state.voltage_domain_owners.push(VoltageDomainOwner {
        domain_id,
        owner_vm,
        token,
        state: VoltageDomainOwnerState::Reserved,
        recovery,
        default_uv,
    });
    Ok(VoltageDomainClaim {
        domain_id,
        token: Some(token),
    })
}

fn release_voltage_domain_owner_confirmed(
    domain_id: u32,
    token: u64,
) -> Result<(), NativePowerError> {
    let mut state = HOST_STATE.lock();
    let Some(index) = state
        .voltage_domain_owners
        .iter()
        .position(|owner| owner.domain_id == domain_id && owner.token == token)
    else {
        return Err(NativePowerError::ResourceConflict(format!(
            "voltage domain {domain_id} claim is no longer active"
        )));
    };
    match state.voltage_domain_owners[index].state {
        VoltageDomainOwnerState::Touched => {
            state.voltage_domain_owners.remove(index);
            Ok(())
        }
        VoltageDomainOwnerState::Reserved => Err(NativePowerError::ResourceConflict(format!(
            "voltage domain {domain_id} claim was not marked touched before release"
        ))),
        VoltageDomainOwnerState::RecoveryRequired => {
            Err(NativePowerError::ResourceConflict(format!(
                "voltage domain {domain_id} is isolated pending confirmed recovery and cannot be \
                 released by a VM claim"
            )))
        }
    }
}

fn isolate_voltage_domain_owner(domain_id: u32, token: u64) -> Result<(), NativePowerError> {
    let mut state = HOST_STATE.lock();
    let Some(owner) = state
        .voltage_domain_owners
        .iter_mut()
        .find(|owner| owner.domain_id == domain_id && owner.token == token)
    else {
        return Err(NativePowerError::ResourceConflict(format!(
            "voltage domain {domain_id} claim is no longer active"
        )));
    };
    owner.state = VoltageDomainOwnerState::RecoveryRequired;
    Ok(())
}

fn abandon_voltage_domain_owner(domain_id: u32, token: u64) {
    let mut state = HOST_STATE.lock();
    let Some(index) = state
        .voltage_domain_owners
        .iter()
        .position(|owner| owner.domain_id == domain_id && owner.token == token)
    else {
        return;
    };
    if state.voltage_domain_owners[index].state == VoltageDomainOwnerState::Reserved {
        state.voltage_domain_owners.remove(index);
    } else {
        state.voltage_domain_owners[index].state = VoltageDomainOwnerState::RecoveryRequired;
    }
}

/// Retries recovery of an isolated host voltage domain through its stored
/// [`VoltageDomainProxy`].
///
/// Only a domain isolated by a failed prepare or abnormal drop is eligible.
/// The proxy calls intentionally run outside the host spin lock; the owner
/// record is removed only after a fresh read-back confirms the manifest default
/// voltage. Any failure keeps the domain isolated for a later retry.
pub fn recover_voltage_domain(domain_id: u32) -> Result<(), NativePowerError> {
    let (token, recovery, default_uv, owner_vm) = {
        let state = HOST_STATE.lock();
        let Some(owner) = state
            .voltage_domain_owners
            .iter()
            .find(|owner| owner.domain_id == domain_id)
        else {
            return Err(NativePowerError::ResourceConflict(format!(
                "voltage domain {domain_id} has no claimed owner to recover"
            )));
        };
        if owner.state != VoltageDomainOwnerState::RecoveryRequired {
            return Err(NativePowerError::ResourceConflict(format!(
                "voltage domain {domain_id} is not isolated for host recovery (state={:?}, owner \
                 VM {})",
                owner.state, owner.owner_vm
            )));
        }
        (
            owner.token,
            owner.recovery.clone(),
            owner.default_uv,
            owner.owner_vm,
        )
    };
    let restore_result = recovery.restore_default(domain_id);
    let confirm_result = recovery.voltage(domain_id);
    match confirm_result {
        Ok(confirmed) if confirmed == default_uv => {
            let mut state = HOST_STATE.lock();
            let Some(index) = state
                .voltage_domain_owners
                .iter()
                .position(|owner| owner.domain_id == domain_id && owner.token == token)
            else {
                return Err(NativePowerError::ResourceConflict(format!(
                    "voltage domain {domain_id} recovery ownership changed before release"
                )));
            };
            if state.voltage_domain_owners[index].state != VoltageDomainOwnerState::RecoveryRequired
            {
                return Err(NativePowerError::ResourceConflict(format!(
                    "voltage domain {domain_id} recovery state changed before release"
                )));
            }
            state.voltage_domain_owners.remove(index);
            Ok(())
        }
        Ok(confirmed) => Err(NativePowerError::ResourceConflict(format!(
            "voltage domain {domain_id} recovery for VM {owner_vm} confirmed {confirmed} uV \
             instead of default {default_uv} uV (restore result: {restore_result:?}); domain \
             remains isolated"
        ))),
        Err(error) => Err(NativePowerError::ResourceConflict(format!(
            "voltage domain {domain_id} recovery for VM {owner_vm} could not confirm default \
             {default_uv} uV (restore result: {restore_result:?}, read-back error: {error}); \
             domain remains isolated"
        ))),
    }
}

/// Installs the host policy from the trusted command line. Subsequent policy
/// changes are rejected so the driver probe cannot observe a changed owner.
pub fn install_host_policy(policy: NativePowerOwner) -> Result<(), String> {
    let mut state = HOST_STATE.lock();
    if state.policy_locked && state.policy != policy {
        return Err(format!(
            "native CPU DVFS policy is already fixed as {:?}",
            state.policy
        ));
    }
    state.policy = policy;
    state.policy_locked = true;
    if policy.is_delegated()
        && !state
            .reservations
            .contains(&DriverResourceReservation::CpuDvfsControlGroup)
    {
        state
            .reservations
            .push(DriverResourceReservation::CpuDvfsControlGroup);
    }
    Ok(())
}

/// Returns the current host policy.
pub fn host_policy() -> NativePowerOwner {
    HOST_STATE.lock().policy
}

/// Returns whether native power ownership is delegated by host policy.
pub fn is_delegated() -> bool {
    host_policy().is_delegated()
}

/// Returns whether this build includes a platform native power protection /
/// SCMI mediation path. Builds without this capability preserve their legacy
/// unmediated guest firmware behavior instead of requiring a manifest.
pub const fn native_power_protection_compiled() -> bool {
    cfg!(feature = "native-power-protection")
}

/// Adds a generic typed resource reservation for host driver initialization.
pub fn reserve_driver_resource(reservation: DriverResourceReservation) -> Result<(), String> {
    let mut state = HOST_STATE.lock();
    if !state.policy_locked {
        return Err("native CPU DVFS policy must be fixed before driver reservations".into());
    }
    if !state.reservations.contains(&reservation) {
        state.reservations.push(reservation);
    }
    Ok(())
}

/// Returns whether a typed resource is reserved by the early driver policy.
pub fn driver_resource_reserved(reservation: &DriverResourceReservation) -> bool {
    let state = HOST_STATE.lock();
    if !state.policy_locked {
        return false;
    }
    state
        .reservations
        .iter()
        .any(|item| match (item, reservation) {
            (
                DriverResourceReservation::CpuDvfsControlGroup,
                DriverResourceReservation::CpuDvfsControlGroup,
            ) => true,
            (DriverResourceReservation::Cpu(cpu), DriverResourceReservation::Cpu(other)) => {
                cpu == other
            }
            (DriverResourceReservation::Mmio(range), DriverResourceReservation::Mmio(other)) => {
                range.overlaps(*other)
            }
            (
                DriverResourceReservation::FirmwareChannel { function_id, shmem },
                DriverResourceReservation::FirmwareChannel {
                    function_id: other_id,
                    shmem: other_shmem,
                },
            ) => function_id == other_id || shmem.overlaps(*other_shmem),
            _ => false,
        })
}

/// Returns whether the early policy prohibits host CPU DVFS driver probe and
/// policy worker initialization.
pub fn cpu_dvfs_driver_reserved() -> bool {
    driver_resource_reserved(&DriverResourceReservation::CpuDvfsControlGroup)
}

/// Publishes the immutable platform resource manifest discovered during probe.
pub fn publish_native_power_resources(resources: NativePowerResources) -> Result<(), String> {
    let mut state = HOST_STATE.lock();
    if let Some(existing) = &state.resources {
        if existing == &resources {
            return Ok(());
        }
        return Err("native CPU DVFS resource manifest was already published".into());
    }
    state.resources = Some(resources);
    Ok(())
}

/// Returns the published manifest, if any.
pub fn native_power_resources() -> Option<NativePowerResources> {
    HOST_STATE.lock().resources.clone()
}

/// Returns the published manifest or a typed error.
pub fn require_native_power_resources() -> Result<NativePowerResources, NativePowerError> {
    native_power_resources().ok_or(NativePowerError::MissingManifest)
}

/// Installs the host-mode bounded SCMI proxy capability.
pub fn install_scmi_proxy(proxy: Arc<dyn ScmiProxy>) -> Result<(), String> {
    let mut state = HOST_STATE.lock();
    if state.scmi_proxy.is_some() {
        return Err("host SCMI proxy is already installed".into());
    }
    state.scmi_proxy = Some(proxy);
    Ok(())
}

/// Returns the installed host SCMI proxy.
pub fn scmi_proxy() -> Option<Arc<dyn ScmiProxy>> {
    HOST_STATE.lock().scmi_proxy.clone()
}

/// Installs the host-mode mediated voltage-domain capability.
pub fn install_voltage_domain_proxy(proxy: Arc<dyn VoltageDomainProxy>) -> Result<(), String> {
    let mut state = HOST_STATE.lock();
    if state.voltage_domain_proxy.is_some() {
        return Err("host voltage-domain proxy is already installed".into());
    }
    state.voltage_domain_proxy = Some(proxy);
    Ok(())
}

/// Returns the installed host mediated voltage-domain proxy.
pub fn voltage_domain_proxy() -> Option<Arc<dyn VoltageDomainProxy>> {
    HOST_STATE.lock().voltage_domain_proxy.clone()
}

/// Resets host state for deterministic host tests.
#[doc(hidden)]
pub fn reset_host_state_for_test() {
    *HOST_STATE.lock() = HostNativeState::new();
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    static HOST_TEST_LOCK: RawSpinLock<()> = RawSpinLock::new(());

    fn manifest() -> NativePowerResources {
        let reference = NativeProviderRef::new("clocks", 10, vec![1]);
        let channel = NativeFirmwareChannel {
            node_path: "/scmi".into(),
            compatible: "arm,scmi-smc".into(),
            function_id: 0x8200_0010,
            shmem: NativeMmioRange::new(0x1000, 0x100),
        };
        NativePowerResources {
            domains: vec![NativeDomainResource {
                id: DomainId::new(0),
                hardware_cpu_ids: vec![0],
                opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
                provider_refs: vec![reference.clone()],
            }],
            cpus: vec![NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                provider_refs: vec![reference],
                opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
            }],
            providers: vec![NativeProviderResource {
                phandle: 10,
                path: "/scmi/protocol@14".into(),
                mutable: true,
                mmio: vec![],
                specifiers: vec![vec![1]],
                firmware_channel: Some(0),
            }],
            firmware_channels: vec![channel],
            read_only_refs: vec![],
            voltage_domains: vec![],
            thermal_refs: vec![],
            unsupported: None,
        }
    }

    #[test]
    fn parses_owner_policy_strictly() {
        assert_eq!(parse_host_policy(None).unwrap(), NativePowerOwner::Host);
        assert_eq!(
            parse_host_policy(Some("root=/dev/vda axvisor.native_cpu_dvfs_owner=2")).unwrap(),
            NativePowerOwner::DelegatedTo { builtin_vm_id: 2 }
        );
        for invalid in [
            "axvisor.native_cpu_dvfs_owner",
            "axvisor.native_cpu_dvfs_owner=",
            "axvisor.native_cpu_dvfs_owner=0",
            "axvisor.native_cpu_dvfs_owner=x",
            "axvisor.native_cpu_dvfs_owner=1 axvisor.native_cpu_dvfs_owner=2",
            "axvisor.native_cpu_dvfs_owner=1 axvisor.native_cpu_dvfs_owner=1",
        ] {
            assert!(parse_host_policy(Some(invalid)).is_err(), "{invalid}");
        }
        assert_eq!(
            parse_host_policy(Some(
                "axvisor.native_cpu_dvfs_owner=1 -- axvisor.native_cpu_dvfs_owner=2"
            ))
            .unwrap(),
            NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }
        );
    }

    #[test]
    fn mmio_ranges_check_bounds_and_overlap() {
        let range = NativeMmioRange::new(0x1000, 0x100);
        assert!(range.is_valid());
        assert_eq!(range.end(), Some(0x1100));
        assert!(range.overlaps(NativeMmioRange::new(0x1080, 0x100)));
        assert!(!range.overlaps(NativeMmioRange::new(0x1100, 0x100)));
        assert!(!NativeMmioRange::new(u64::MAX, 1).is_valid());
    }

    #[test]
    fn scmi_clock_whitelist_checks_resource_ids() {
        assert!(validate_scmi_clock_message(6, &[7], |id| id == 7).is_ok());
        assert!(validate_scmi_clock_message(5, &[0, 7, 1, 0], |id| id == 7).is_ok());
        assert!(validate_scmi_clock_message(5, &[1, 7, 1, 0], |id| id == 7).is_err());
        assert!(validate_scmi_clock_message(5, &[0, 7, 0, 0], |id| id == 7).is_err());
        assert!(validate_scmi_clock_message(7, &[7, 1], |id| id == 7).is_ok());
        assert!(validate_scmi_clock_message(7, &[7, 2], |id| id == 7).is_err());
        assert!(validate_scmi_clock_message(6, &[8], |id| id == 7).is_err());
        assert!(validate_scmi_clock_message(0x30, &[], |_| true).is_err());
        assert!(validate_scmi_clock_message(3, &[], |_| true).is_err());
        assert!(validate_scmi_clock_message(4, &[], |_| true).is_err());
    }

    #[test]
    fn scmi_request_snapshot_rejects_malicious_lengths_headers_and_bounds() {
        fn window(header: u32, length: u32, size: usize) -> Vec<u8> {
            let mut bytes = vec![0u8; size];
            bytes[0x14..0x18].copy_from_slice(&length.to_le_bytes());
            if size >= 0x20 {
                bytes[0x18..0x1c].copy_from_slice(&header.to_le_bytes());
                bytes[0x1c..0x20].copy_from_slice(&7u32.to_le_bytes());
            }
            bytes
        }
        let valid_header = (0x14u32 << 10) | 6;
        let (header, payload) = validate_scmi_request(&window(valid_header, 8, 0x40)).unwrap();
        assert_eq!(header, valid_header);
        assert_eq!(payload, 7u32.to_le_bytes());
        for (header, length, size) in [
            (valid_header, 3, 0x40),                    // shorter than header
            (valid_header, 9, 0x40),                    // not word aligned
            (valid_header, 8, 0x1f),                    // insufficient window
            (valid_header, 0x1000, 0x200),              // payload beyond window
            (0, 8, 0x40),                               // protocol zero
            (valid_header | (1 << 8), 8, 0x40),         // notification type
            (0x14u32 << 10 | 0x40, 8, 0x40),            // message id too large
            (0xffu32 << 10 | 6, 8, 0x40),               // unknown protocol is checked upstream
            ((0x14u32 << 10) | 6 | (1 << 28), 8, 0x40), // reserved header bits
        ] {
            let result = validate_scmi_request(&window(header, length, size));
            if header == (0xffu32 << 10 | 6) {
                assert!(result.is_ok());
            } else {
                assert!(
                    result.is_err(),
                    "header={header:#x} length={length} size={size}"
                );
            }
        }
        assert!(validate_scmi_request(&[0u8; 0x10]).is_err());
    }

    #[test]
    fn manifest_requires_exact_specifier_and_consistent_membership() {
        let mut manifest = manifest();
        manifest.validate().unwrap();
        manifest.providers[0].specifiers = vec![vec![2]];
        assert!(manifest.validate().is_err());
        let mut manifest = self::manifest();
        manifest.cpus.push(manifest.cpus[0].clone());
        assert!(manifest.validate().is_err());
        let mut manifest = self::manifest();
        manifest
            .firmware_channels
            .push(manifest.firmware_channels[0].clone());
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn unsupported_manifest_stays_structurally_usable_for_protection() {
        let mut manifest = manifest();
        manifest.unsupported = Some("shared channel".into());
        assert!(manifest.validate().is_err());
        manifest.validate_structure().unwrap();
        assert_eq!(manifest.mutable_mmio_ranges().len(), 1);
        manifest.providers[0].mmio.push(NativeMmioRange::new(0, 0));
        assert!(manifest.validate_structure().is_err());
    }

    #[test]
    fn early_policy_reserves_driver_cpu_dvfs_before_manifest() {
        let _guard = HOST_TEST_LOCK.lock();
        reset_host_state_for_test();
        assert!(!cpu_dvfs_driver_reserved());
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        assert!(cpu_dvfs_driver_reserved());
        assert!(is_delegated());
        reset_host_state_for_test();
        assert!(!is_delegated());
    }

    struct TestVoltageProxy {
        actual_uv: core::sync::atomic::AtomicU32,
        restore_calls: core::sync::atomic::AtomicUsize,
        voltage_fails: core::sync::atomic::AtomicBool,
    }

    impl TestVoltageProxy {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                actual_uv: core::sync::atomic::AtomicU32::new(3_300_000),
                restore_calls: core::sync::atomic::AtomicUsize::new(0),
                voltage_fails: core::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    impl VoltageDomainProxy for TestVoltageProxy {
        fn voltage(&self, domain_id: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            if self.voltage_fails.load(Ordering::SeqCst) {
                return Err(ScmiProxyError::Firmware("injected read failure".into()));
            }
            Ok(self.actual_uv.load(Ordering::SeqCst))
        }

        fn set_voltage(&self, domain_id: u32, microvolt: u32) -> Result<u32, ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            self.actual_uv.store(microvolt, Ordering::SeqCst);
            Ok(microvolt)
        }

        fn restore_default(&self, domain_id: u32) -> Result<(), ScmiProxyError> {
            if domain_id != 0 {
                return Err(ScmiProxyError::Denied("unknown domain".into()));
            }
            self.restore_calls.fetch_add(1, Ordering::SeqCst);
            self.actual_uv.store(3_300_000, Ordering::SeqCst);
            Ok(())
        }
    }

    fn voltage_domain_manifest() -> NativePowerResources {
        let mut resources = manifest();
        resources.voltage_domains.push(NativeVoltageDomainResource {
            domain_id: 0,
            name: "vccio_sd_s0".into(),
            provider_phandle: 0x44,
            provider_path: "/pmic".into(),
            levels_uv: vec![1_800_000, 3_300_000],
        });
        resources
    }

    #[test]
    fn voltage_domain_claim_is_exclusive_until_released() {
        let _guard = HOST_TEST_LOCK.lock();
        reset_host_state_for_test();
        let proxy = TestVoltageProxy::new();
        assert_eq!(
            claim_voltage_domain(1, 0, proxy.clone()).err(),
            Some(NativePowerError::MissingManifest)
        );
        publish_native_power_resources(voltage_domain_manifest()).unwrap();
        assert!(matches!(
            claim_voltage_domain(1, 7, proxy.clone()),
            Err(NativePowerError::ResourceConflict(_))
        ));
        let claim = claim_voltage_domain(1, 0, proxy.clone()).unwrap();
        assert_eq!(claim.domain_id(), 0);
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(NativePowerError::ResourceConflict(_))
        ));
        drop(claim);
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        assert_eq!(replacement.domain_id(), 0);
        drop(replacement);
        reset_host_state_for_test();
    }

    #[test]
    fn touched_claim_drop_isolates_domain_until_confirmed_recovery() {
        let _guard = HOST_TEST_LOCK.lock();
        reset_host_state_for_test();
        let proxy = TestVoltageProxy::new();
        publish_native_power_resources(voltage_domain_manifest()).unwrap();

        let claim = claim_voltage_domain(1, 0, proxy.clone()).unwrap();
        claim.mark_touched().unwrap();
        // Active ownership is not eligible for host recovery.
        assert!(recover_voltage_domain(0).is_err());
        drop(claim);

        // An abnormal drop of a touched claim keeps the domain isolated.
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(NativePowerError::ResourceConflict(_))
        ));
        proxy.voltage_fails.store(true, Ordering::SeqCst);
        assert!(recover_voltage_domain(0).is_err());
        assert!(matches!(
            claim_voltage_domain(2, 0, proxy.clone()),
            Err(NativePowerError::ResourceConflict(_))
        ));

        proxy.voltage_fails.store(false, Ordering::SeqCst);
        recover_voltage_domain(0).unwrap();
        assert_eq!(proxy.restore_calls.load(Ordering::SeqCst), 2);
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        drop(replacement);
        reset_host_state_for_test();
    }

    #[test]
    fn confirmed_release_requires_touched_claim_and_allows_next_owner() {
        let _guard = HOST_TEST_LOCK.lock();
        reset_host_state_for_test();
        let proxy = TestVoltageProxy::new();
        publish_native_power_resources(voltage_domain_manifest()).unwrap();

        let mut untouched = claim_voltage_domain(1, 0, proxy.clone()).unwrap();
        assert!(untouched.release_confirmed().is_err());
        drop(untouched);
        assert!(claim_voltage_domain(1, 0, proxy.clone()).is_ok());

        reset_host_state_for_test();
        publish_native_power_resources(voltage_domain_manifest()).unwrap();
        let mut claim = claim_voltage_domain(1, 0, proxy.clone()).unwrap();
        claim.mark_touched().unwrap();
        claim.release_confirmed().unwrap();
        let replacement = claim_voltage_domain(2, 0, proxy.clone()).unwrap();
        drop(replacement);
        reset_host_state_for_test();
    }
}
// Host component tests exercise the real wrapper with atomic spin storage.
// IRQ masking and native scheduler semantics require the kernel runtime.
#[cfg(test)]
mod host_spin {
    use core::sync::atomic::{AtomicBool, Ordering};

    struct HostSpinOps;

    use ax_sync::spin::{SpinOps, SpinRequest, SpinState, SpinStorage};

    // SAFETY: this host fixture uses atomics for exclusive access and supplies
    // no kernel scheduling or IRQ operations. Every success is paired with one
    // Release store, using the same originating host thread's acquisition token.
    #[ax_sync::impl_extern_trait]
    unsafe impl SpinOps for HostSpinOps {
        fn init(_: &mut SpinStorage) {}

        fn lock(req: SpinRequest<'_>) -> SpinState {
            while !try_host_spin(req.storage()) {
                core::hint::spin_loop();
            }
            host_spin_state(&req)
        }

        fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
            try_host_spin(req.storage()).then(|| host_spin_state(&req))
        }

        unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
            release_host_spin(storage, state);
        }

        fn is_locked(storage: &SpinStorage) -> bool {
            host_spin_word(storage).load(Ordering::Acquire)
        }

        fn destroy(_: &mut SpinStorage) {}
    }

    fn host_spin_word(storage: &SpinStorage) -> &AtomicBool {
        // SAFETY: this provider never replaces its const-ready atomic word.
        unsafe { storage.native() }
    }

    fn try_host_spin(storage: &SpinStorage) -> bool {
        host_spin_word(storage)
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    fn host_spin_state(_req: &SpinRequest<'_>) -> SpinState {
        SpinState::new(())
    }

    fn release_host_spin(storage: &SpinStorage, state: SpinState) {
        // SAFETY: this provider always returns a unit token.
        unsafe { state.take::<()>() };
        host_spin_word(storage).store(false, Ordering::Release);
    }
}
