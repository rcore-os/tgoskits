//! Plain device-node declarations.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{fmt, ops::Range};

use crate::*;

/// Stable identity of one node in a VM-local device graph.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DeviceNodeId(String);

impl DeviceNodeId {
    /// Creates a validated stable node identity.
    pub fn new(value: impl Into<String>) -> DeviceManagerResult<Self> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@')
            });
        if !valid {
            return Err(DeviceManagerError::InvalidInput {
                operation: "create device graph node identifier",
                detail: alloc::format!("'{value}' is not a stable device identifier"),
            });
        }
        Ok(Self(value))
    }

    /// Returns the stable textual identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceNodeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Ownership and firmware semantics of a graph node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceNodeKind {
    /// A device built entirely by the VMM.
    Virtual,
    /// A physical device exposed by direct mapping or forwarded register access.
    HostPassthrough,
    /// A virtual implementation replacing a host firmware device.
    HostReplacement,
    /// A node emitted only into guest firmware.
    FirmwareOnly,
}

impl DeviceNodeKind {
    pub(crate) const fn requires_factory(self) -> bool {
        matches!(self, Self::Virtual | Self::HostReplacement)
    }
}

/// Firmware identity retained independently from runtime device state.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum DeviceFirmwareBinding {
    /// A source or destination FDT node path.
    FdtNode(String),
    /// A normalized ACPI namespace path.
    AcpiDevice(String),
    /// No direct firmware node is emitted for this runtime node.
    #[default]
    None,
}

/// One normalized host range retained by a passthrough graph node.
///
/// The graph owns this plain descriptor; it never retains a firmware parser or
/// a borrowed host-device object. The guest range is also declared as a fixed
/// MMIO resource so passthrough and emulated devices participate in the same
/// conflict transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostPassthroughMapping {
    guest_base: u64,
    host_base: u64,
    length: u64,
}

impl HostPassthroughMapping {
    /// Creates a checked linear host mapping.
    pub fn new(guest_base: u64, host_base: u64, length: u64) -> DeviceManagerResult<Self> {
        if length == 0
            || guest_base.checked_add(length).is_none()
            || host_base.checked_add(length).is_none()
        {
            return Err(DeviceManagerError::InvalidConfig {
                operation: "snapshot host passthrough mapping",
                detail: alloc::format!(
                    "invalid mapping [{guest_base:#x}, +{length:#x}) -> {host_base:#x}"
                ),
            });
        }
        Ok(Self {
            guest_base,
            host_base,
            length,
        })
    }

    /// Returns the guest-visible base address.
    pub const fn guest_base(self) -> u64 {
        self.guest_base
    }

    /// Returns the host physical base address.
    pub const fn host_base(self) -> u64 {
        self.host_base
    }

    /// Returns the mapped byte length.
    pub const fn length(self) -> u64 {
        self.length
    }
}

/// Physical DMA retirement capability bound for one execution generation.
#[derive(Clone, Default)]
pub enum HostDmaCapability {
    /// The complete exposure cannot initiate DMA to guest backing.
    NoGuestDma,
    /// The physical owner implements synchronous suspend and terminal stop.
    Managed(Arc<dyn DeviceLifecycle>),
    /// There is no usable physical DMA retirement proof.
    #[default]
    Unmanaged,
}

/// Per-run source of a managed host assignment's DMA retirement handle.
///
/// A frozen device plan outlives one execution generation, so it stores this
/// binding source instead of a terminal capability handle.
///
/// # Safety
///
/// Every [`bind`](Self::bind) call must return a capability whose handle owns
/// this physical device and its DMA for exactly one execution generation,
/// confirms suspend and terminal stop synchronously, stays exclusive to that
/// run and is shared by every range of the assignment. A handle that reached
/// a terminal stop must never be returned again. A later run needs a fresh
/// binding, and the handle must not be registered again as a modeled producer.
pub unsafe trait HostDmaBinding: Send + Sync {
    /// Binds this assignment for one execution generation.
    fn bind(&self) -> HostDmaCapability;
}

/// DMA retirement evidence declared by a planned host assignment.
#[derive(Clone, Default)]
pub enum HostDmaEvidence {
    /// The complete exposure cannot initiate DMA to guest backing.
    NoGuestDma,
    /// The physical owner supplies a fresh binding for every generation.
    Managed(Arc<dyn HostDmaBinding>),
    /// There is no usable physical DMA retirement proof.
    #[default]
    Unmanaged,
}

/// An original assignment's ownership of a span within a normalized host mapping.
#[derive(Clone)]
pub struct HostMappingOwner {
    name: Arc<str>,
    guest_range: Range<u64>,
    evidence: HostDmaEvidence,
}

impl HostMappingOwner {
    /// Records an assignment without a DMA retirement proof.
    pub fn unmanaged(name: impl Into<Arc<str>>, mapping: HostPassthroughMapping) -> Self {
        Self {
            name: name.into(),
            guest_range: mapping.guest_base()..mapping.guest_base() + mapping.length(),
            evidence: HostDmaEvidence::Unmanaged,
        }
    }

    /// Attaches platform evidence to this assignment.
    ///
    /// # Safety
    ///
    /// The caller must verify the complete guest exposure, including bytes
    /// reached by page rounding, aliases and associated firmware calls. For
    /// `Managed`, the binding must supply the exclusive single-run handle for
    /// every execution generation, keep every range of this owner on that
    /// handle, and never reuse a terminally stopped handle or register it
    /// again as a modeled producer.
    pub unsafe fn with_dma_evidence(mut self, evidence: HostDmaEvidence) -> Self {
        self.evidence = evidence;
        self
    }

    /// Returns the device or raw assignment identity used in diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the original guest span still covered by this assignment.
    pub const fn guest_range(&self) -> &Range<u64> {
        &self.guest_range
    }

    /// Returns this assignment's declared physical DMA retirement evidence.
    pub const fn evidence(&self) -> &HostDmaEvidence {
        &self.evidence
    }

    /// Carries only the part of this assignment surviving a layout cut.
    pub fn clipped(&self, range: Range<u64>) -> Option<Self> {
        let start = self.guest_range.start.max(range.start);
        let end = self.guest_range.end.min(range.end);
        (start < end).then(|| Self {
            guest_range: start..end,
            ..self.clone()
        })
    }
}

/// One unsealed device graph node.
pub struct DeviceNodeSpec {
    pub(crate) id: DeviceNodeId,
    pub(crate) kind: DeviceNodeKind,
    pub(crate) parent: Option<DeviceNodeId>,
    pub(crate) dependencies: Vec<DeviceNodeId>,
    pub(crate) firmware: DeviceFirmwareBinding,
    pub(crate) firmware_spec: DeviceFirmwareSpec,
    pub(crate) model: Option<Arc<dyn DeviceModel>>,
    pub(crate) requirements: Option<DeviceRequirements>,
    pub(crate) host_mapping: Option<HostPassthroughMapping>,
    pub(crate) host_mapping_owners: Vec<HostMappingOwner>,
}

impl DeviceNodeSpec {
    /// Returns this declaration's stable graph identity.
    pub const fn id(&self) -> &DeviceNodeId {
        &self.id
    }

    /// Creates a runtime-backed virtual node.
    pub fn virtual_device(id: DeviceNodeId, model: Arc<dyn DeviceModel>) -> Self {
        Self::runtime(id, DeviceNodeKind::Virtual, model)
    }

    /// Creates a virtual replacement for one host-described device.
    pub fn host_replacement(id: DeviceNodeId, model: Arc<dyn DeviceModel>) -> Self {
        Self::runtime(id, DeviceNodeKind::HostReplacement, model)
    }

    /// Creates a passthrough node whose model forwards accesses to host hardware.
    pub fn forwarded_host_device(id: DeviceNodeId, model: Arc<dyn DeviceModel>) -> Self {
        Self::runtime(id, DeviceNodeKind::HostPassthrough, model)
    }

    /// Creates a host passthrough node with fixed resource reservations.
    pub fn host_passthrough(id: DeviceNodeId, requirements: DeviceRequirements) -> Self {
        Self {
            id,
            kind: DeviceNodeKind::HostPassthrough,
            parent: None,
            dependencies: Vec::new(),
            firmware: DeviceFirmwareBinding::None,
            firmware_spec: DeviceFirmwareSpec::None,
            model: None,
            requirements: Some(requirements),
            host_mapping: None,
            host_mapping_owners: Vec::new(),
        }
    }

    /// Creates a firmware-only container or provider node.
    pub fn firmware_only(id: DeviceNodeId) -> Self {
        Self {
            id,
            kind: DeviceNodeKind::FirmwareOnly,
            parent: None,
            dependencies: Vec::new(),
            firmware: DeviceFirmwareBinding::None,
            firmware_spec: DeviceFirmwareSpec::None,
            model: None,
            requirements: Some(DeviceRequirements::new()),
            host_mapping: None,
            host_mapping_owners: Vec::new(),
        }
    }

    fn runtime(id: DeviceNodeId, kind: DeviceNodeKind, model: Arc<dyn DeviceModel>) -> Self {
        let firmware_spec = model.firmware();
        Self {
            id,
            kind,
            parent: None,
            dependencies: Vec::new(),
            firmware: DeviceFirmwareBinding::None,
            firmware_spec,
            model: Some(model),
            requirements: None,
            host_mapping: None,
            host_mapping_owners: Vec::new(),
        }
    }

    /// Places this node below a firmware parent.
    pub fn with_parent(mut self, parent: DeviceNodeId) -> Self {
        self.parent = Some(parent);
        self
    }

    /// Adds an explicit construction dependency.
    pub fn with_dependency(mut self, dependency: DeviceNodeId) -> Self {
        self.dependencies.push(dependency);
        self
    }

    /// Associates this node with normalized firmware identity.
    pub fn with_firmware_binding(mut self, binding: DeviceFirmwareBinding) -> Self {
        self.firmware = binding;
        self
    }

    /// Retains the checked mapping and its original assignments.
    ///
    /// # Safety
    ///
    /// The supplied assignments must describe the entire mapping, follow the
    /// same linear GPA/HPA relation, and carry every owner of overlapping
    /// exposures. Omitting an unknown owner can allow unsafe DMA reclamation.
    pub unsafe fn with_host_mapping(
        mut self,
        mapping: HostPassthroughMapping,
        owners: Vec<HostMappingOwner>,
    ) -> Self {
        self.host_mapping = Some(mapping);
        self.host_mapping_owners = owners;
        self
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct CountingFirmwareModel {
        calls: Arc<AtomicUsize>,
    }

    struct StaticFirmwareModel(DeviceFirmwareSpec);

    impl DeviceModel for CountingFirmwareModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            Ok(DeviceRequirements::new())
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            self.calls.fetch_add(1, Ordering::Relaxed);
            DeviceFirmwareSpec::interfaces(
                Some(alloc::vec![FdtContributionSpec::Conventional(
                    FdtNodeSpec::new("counted"),
                )]),
                None,
            )
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            unreachable!("the declaration regression does not build the device")
        }
    }

    impl DeviceModel for StaticFirmwareModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            Ok(DeviceRequirements::new())
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            self.0.clone()
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            unreachable!("firmware support tests do not build devices")
        }
    }

    fn resolved_firmware(spec: DeviceFirmwareSpec) -> ResolvedDeviceGraph {
        let mut graph = DeviceGraphBuilder::new();
        graph
            .add(DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("firmware-matrix").unwrap(),
                Arc::new(StaticFirmwareModel(spec)),
            ))
            .unwrap();
        graph
            .declare()
            .unwrap()
            .resolve(ResourcePools::new())
            .unwrap()
    }

    #[test]
    fn runtime_node_freezes_firmware_when_declared() {
        let calls = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(CountingFirmwareModel {
            calls: Arc::clone(&calls),
        });

        let _node = DeviceNodeSpec::virtual_device(DeviceNodeId::new("counted").unwrap(), model);

        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn firmware_interface_matrix_is_explicit() {
        let fdt = || {
            FdtContributionSpec::Conventional(FdtNodeSpec::new("matrix").with_compatible("test"))
        };
        let acpi = || AcpiContributionSpec::Conventional(AcpiDeviceSpec::new("MTRX", "TEST0001"));

        let none = resolved_firmware(DeviceFirmwareSpec::None);
        assert!(none.validate_fdt_support().is_ok());
        assert!(none.validate_acpi_support().is_ok());

        let fdt_only = resolved_firmware(DeviceFirmwareSpec::interfaces(
            Some(alloc::vec![fdt()]),
            None,
        ));
        assert!(fdt_only.validate_fdt_support().is_ok());
        assert!(fdt_only.validate_acpi_support().is_err());

        let acpi_only = resolved_firmware(DeviceFirmwareSpec::interfaces(
            None,
            Some(alloc::vec![acpi()]),
        ));
        assert!(acpi_only.validate_fdt_support().is_err());
        assert!(acpi_only.validate_acpi_support().is_ok());

        let both = resolved_firmware(DeviceFirmwareSpec::interfaces(
            Some(alloc::vec![fdt()]),
            Some(alloc::vec![acpi()]),
        ));
        assert!(both.validate_fdt_support().is_ok());
        assert!(both.validate_acpi_support().is_ok());
    }

    #[test]
    fn empty_firmware_interfaces_are_rejected_during_declaration() {
        let mut graph = DeviceGraphBuilder::new();
        graph
            .add(DeviceNodeSpec::virtual_device(
                DeviceNodeId::new("invalid-firmware").unwrap(),
                Arc::new(StaticFirmwareModel(DeviceFirmwareSpec::interfaces(
                    None, None,
                ))),
            ))
            .unwrap();

        assert!(matches!(
            graph.declare(),
            Err(DeviceGraphError::Declaration { .. })
        ));
    }
}
