//! Parser-independent ACPI descriptor types shared by every build.

#[cfg(feature = "acpi")]
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::{string::String, vec::Vec};

#[cfg(feature = "acpi")]
use ax_sync::RawSpinLock;
use log::warn;
pub use pcie::ConfigSpaceLayout;
pub use rdif_base::irq::{AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger};

#[cfg(not(feature = "acpi"))]
use crate::error::DriverError;
use crate::{
    DeviceId, DriverGeneric, PlatformDevice,
    probe::{
        OnProbeError,
        pci::{PciAddress, PciIntxRoute},
    },
};

/// First interrupt vector assigned to ACPI PCI INTx routes.
///
/// A route with Global System Interrupt `gsi` uses
/// `PCI_INTX_VECTOR_BASE + gsi`.
pub const PCI_INTX_VECTOR_BASE: usize = 0x30;

#[derive(Clone, Copy)]
/// Locates and maps the ACPI root and its firmware tables.
pub struct AcpiRoot {
    /// Physical address of the ACPI Root System Description Pointer (RSDP).
    pub rsdp: usize,
    /// Converts a physical ACPI table address into a mapped virtual pointer.
    pub phys_to_virt: fn(usize) -> *mut u8,
}

impl core::fmt::Debug for AcpiRoot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AcpiRoot")
            .field("rsdp", &self.rsdp)
            .finish_non_exhaustive()
    }
}

impl AcpiRoot {
    /// Creates an ACPI root from an RSDP address and a physical-to-virtual
    /// conversion function.
    pub const fn new(rsdp: usize, phys_to_virt: fn(usize) -> *mut u8) -> Self {
        Self { rsdp, phys_to_virt }
    }

    /// Creates an ACPI root whose physical addresses are identity-mapped.
    pub const fn identity(rsdp: usize) -> Self {
        Self::new(rsdp, identity_phys_to_virt)
    }
}

pub(super) fn identity_phys_to_virt(paddr: usize) -> *mut u8 {
    paddr as *mut u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// ACPI hardware ID and compatible IDs used to match a namespace device.
pub struct AcpiId {
    /// Primary ACPI hardware ID (`_HID`).
    pub hid: &'static str,
    /// ACPI compatible IDs (`_CID`) accepted by the driver.
    pub cids: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// PCI Enhanced Configuration Access Mechanism window discovered from ACPI.
pub struct AcpiPciEcam {
    /// PCI segment group served by this configuration window.
    pub segment_group: u16,
    /// First PCI bus number covered by the window.
    pub bus_start: u8,
    /// Last PCI bus number covered by the window.
    pub bus_end: u8,
    /// Physical base address of the configuration aperture.
    pub base_address: u64,
    /// One layout shared by AML accesses and the PCI controller driver.
    pub layout: ConfigSpaceLayout,
    /// Firmware-declared cache coherency for the matching ACPI PCI root.
    /// `None` means that `_CCA` was not present.
    pub dma_coherent: Option<bool>,
}

impl AcpiPciEcam {
    /// Returns the byte size of the configuration-space window covered by this
    /// ECAM region.
    pub fn size(&self) -> usize {
        self.layout
            .window_size(self.bus_end.saturating_sub(self.bus_start))
    }
}

const LOONGARCH_LIO_GSI_BASE: u32 = 16;
const LOONGARCH_LIO_INPUTS: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcpiGsiSource {
    controller: AcpiGsiController,
    controller_id: u16,
    controller_address: u64,
    gsi_base: u32,
    gsi_count: u16,
}

impl AcpiGsiSource {
    fn contains_gsi(self, gsi: u32) -> bool {
        let start = self.gsi_base;
        let end = start.saturating_add(u32::from(self.gsi_count));
        (start..end).contains(&gsi)
    }

    fn route(
        self,
        gsi: u32,
        trigger: AcpiIrqTrigger,
        polarity: AcpiIrqPolarity,
    ) -> Option<AcpiGsiRoute> {
        let controller_input = u8::try_from(gsi.checked_sub(self.gsi_base)?).ok()?;
        Some(AcpiGsiRoute {
            gsi,
            vector: PCI_INTX_VECTOR_BASE + gsi as usize,
            controller: self.controller,
            controller_id: self.controller_id,
            controller_address: self.controller_address,
            controller_input,
            trigger,
            polarity,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// I/O APIC discovered from the ACPI MADT.
pub struct AcpiIoApic {
    /// Hardware I/O APIC identifier.
    pub id: u8,
    /// Physical MMIO base address of the I/O APIC registers.
    pub address: u32,
    /// First Global System Interrupt routed by this I/O APIC.
    pub gsi_base: u32,
    /// Number of redirection entries supported by the I/O APIC.
    pub redirection_entries: u8,
}

impl AcpiIoApic {
    fn gsi_source(self) -> AcpiGsiSource {
        AcpiGsiSource {
            controller: AcpiGsiController::IoApic,
            controller_id: u16::from(self.id),
            controller_address: u64::from(self.address),
            gsi_base: self.gsi_base,
            gsi_count: u16::from(self.redirection_entries),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// MADT Interrupt Source Override for a legacy ISA IRQ.
pub struct AcpiIsaIrqOverride {
    /// Legacy ISA IRQ number being overridden.
    pub source: u8,
    /// Global System Interrupt that replaces the legacy IRQ number.
    pub gsi: u32,
    /// Interrupt trigger mode required by the override.
    pub trigger: AcpiIrqTrigger,
    /// Interrupt polarity required by the override.
    pub polarity: AcpiIrqPolarity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// LoongArch PCH-PIC interrupt controller described by a MADT BIO_PIC entry.
pub struct AcpiPchPic {
    /// Firmware-assigned PCH-PIC identifier.
    pub id: u16,
    /// Physical MMIO base address of the controller registers.
    pub address: u64,
    /// Size in bytes of the controller's MMIO register window.
    pub mmio_size: u16,
    /// Number of Global System Interrupts handled by this controller.
    pub gsi_count: u16,
    /// First Global System Interrupt assigned to this controller.
    pub gsi_base: u32,
}

impl AcpiPchPic {
    fn gsi_source(self) -> AcpiGsiSource {
        AcpiGsiSource {
            controller: AcpiGsiController::PchPic,
            controller_id: self.id,
            controller_address: self.address,
            gsi_base: self.gsi_base,
            gsi_count: self.gsi_count,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Firmware LIOPIC wiring. Only version 1 and one instance are supported.
pub struct AcpiLioPic {
    /// LIOPIC hardware interface version; only version 1 is supported.
    pub version: u8,
    /// Physical MMIO base address of the controller registers.
    pub address: u64,
    /// Size in bytes of the controller's MMIO register window.
    pub mmio_size: u16,
    /// CPU interrupt cascade lines for the two wired parent inputs.
    pub cascade: [u8; 2],
    /// Input bitmaps for the corresponding CPU cascade lines.
    pub cascade_map: [u32; 2],
}

impl AcpiLioPic {
    fn route(self, gsi: u32) -> Option<AcpiGsiRoute> {
        let input = gsi.checked_sub(LOONGARCH_LIO_GSI_BASE)?;
        if input >= LOONGARCH_LIO_INPUTS {
            return None;
        }
        let Some(parent) = self
            .cascade_map
            .iter()
            .position(|map| map & (1u32 << input) != 0)
        else {
            warn!(
                "ACPI LIOPIC at {:#x} does not route GSI {gsi} (input {input}, cascade maps {:?})",
                self.address, self.cascade_map
            );
            return None;
        };
        Some(AcpiGsiRoute {
            gsi,
            vector: usize::from(self.cascade[parent]),
            controller: AcpiGsiController::LioPic,
            controller_id: 0,
            controller_address: self.address,
            controller_input: input as u8,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveHigh,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Firmware EIOPIC metadata, retained for CPU cascade conflict checks.
pub struct AcpiEioPic {
    /// EIOPIC hardware interface version.
    pub version: u8,
    /// CPU interrupt cascade line used by the controller.
    pub cascade: u8,
    /// NUMA node associated with this EIOPIC.
    pub node: u8,
    /// Bitmap of NUMA nodes wired to this EIOPIC.
    pub node_map: u64,
}

#[derive(Debug, Clone)]
/// GSI routing model assembled from ACPI MADT interrupt controller entries.
pub struct AcpiRouting {
    pub(super) io_apics: Vec<AcpiIoApic>,
    pub(super) pch_pics: Vec<AcpiPchPic>,
    pub(super) lio_pics: Vec<AcpiLioPic>,
    pub(super) eio_pics: Vec<AcpiEioPic>,
    pub(super) isa_overrides: Vec<AcpiIsaIrqOverride>,
}

impl AcpiRouting {
    /// Creates an empty routing model.
    pub const fn new() -> Self {
        Self {
            io_apics: Vec::new(),
            pch_pics: Vec::new(),
            lio_pics: Vec::new(),
            eio_pics: Vec::new(),
            isa_overrides: Vec::new(),
        }
    }

    /// Adds an I/O APIC to the GSI routing model.
    pub fn add_io_apic(&mut self, io_apic: AcpiIoApic) {
        self.io_apics.push(io_apic);
    }

    /// Returns all registered I/O APICs in MADT order.
    pub fn io_apics(&self) -> &[AcpiIoApic] {
        &self.io_apics
    }

    /// Adds an ISA interrupt source override to the routing model.
    pub fn add_isa_irq_override(&mut self, irq_override: AcpiIsaIrqOverride) {
        self.isa_overrides.push(irq_override);
    }

    /// Resolves a legacy ISA IRQ through any MADT Interrupt Source Override.
    pub fn resolve_isa_irq(&self, irq: u8) -> Option<AcpiGsiRoute> {
        let gsi = self
            .isa_overrides
            .iter()
            .find(|irq_override| irq_override.source == irq)
            .map_or(u32::from(irq), |irq_override| irq_override.gsi);
        self.resolve_gsi(gsi)
    }

    /// Adds a PCH-PIC to the LoongArch GSI routing model.
    pub fn add_pch_pic(&mut self, pch_pic: AcpiPchPic) {
        self.pch_pics.push(pch_pic);
    }

    /// Returns all registered PCH-PIC controllers.
    pub fn pch_pics(&self) -> &[AcpiPchPic] {
        &self.pch_pics
    }

    /// Returns all registered LIOPIC controllers.
    pub fn lio_pics(&self) -> &[AcpiLioPic] {
        &self.lio_pics
    }

    /// Returns all registered EIOPIC controllers.
    pub fn eio_pics(&self) -> &[AcpiEioPic] {
        &self.eio_pics
    }

    fn lio_pic_for_gsi(&self, gsi: u32) -> Option<&AcpiLioPic> {
        self.lio_pics.first().filter(|_| {
            (LOONGARCH_LIO_GSI_BASE..LOONGARCH_LIO_GSI_BASE + LOONGARCH_LIO_INPUTS).contains(&gsi)
        })
    }

    /// Resolves `gsi` to the interrupt controller input that handles it.
    ///
    /// LIOPIC wiring is checked first, followed by I/O APIC and PCH-PIC ranges.
    /// Default trigger and polarity follow matching ISA overrides, or the legacy
    /// edge/active-high and level/active-low conventions below GSI 16.
    ///
    /// Returns `None` when no controller covers the GSI or a LIOPIC input is
    /// not wired by its cascade maps.
    pub fn resolve_gsi(&self, gsi: u32) -> Option<AcpiGsiRoute> {
        if let Some(lio) = self.lio_pic_for_gsi(gsi) {
            return lio.route(gsi);
        }
        self.gsi_sources()
            .find(|source| source.contains_gsi(gsi))?
            .route(gsi, self.default_trigger(gsi), self.default_polarity(gsi))
    }

    fn gsi_sources(&self) -> impl Iterator<Item = AcpiGsiSource> + '_ {
        self.io_apics
            .iter()
            .copied()
            .map(AcpiIoApic::gsi_source)
            .chain(self.pch_pics.iter().copied().map(AcpiPchPic::gsi_source))
    }

    /// Resolves a PCI INTx vector back to its GSI route.
    ///
    /// Vectors below [`PCI_INTX_VECTOR_BASE`] and routes backed only by a
    /// LIOPIC cascade cannot be mapped back to a device input and return `None`.
    pub fn resolve_vector(&self, vector: usize) -> Option<AcpiGsiRoute> {
        // LIO CPU parent lines cannot identify one device input.
        let gsi = u32::try_from(vector.checked_sub(PCI_INTX_VECTOR_BASE)?).ok()?;
        self.gsi_sources()
            .find(|source| source.contains_gsi(gsi))?
            .route(gsi, self.default_trigger(gsi), self.default_polarity(gsi))
    }

    fn default_trigger(&self, gsi: u32) -> AcpiIrqTrigger {
        self.isa_overrides
            .iter()
            .find(|irq_override| irq_override.gsi == gsi)
            .map(|irq_override| irq_override.trigger)
            .unwrap_or(if gsi < 16 {
                AcpiIrqTrigger::Edge
            } else {
                AcpiIrqTrigger::Level
            })
    }

    fn default_polarity(&self, gsi: u32) -> AcpiIrqPolarity {
        self.isa_overrides
            .iter()
            .find(|irq_override| irq_override.gsi == gsi)
            .map(|irq_override| irq_override.polarity)
            .unwrap_or(if gsi < 16 {
                AcpiIrqPolarity::ActiveHigh
            } else {
                AcpiIrqPolarity::ActiveLow
            })
    }
}

impl Default for AcpiRouting {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Resolved ACPI interrupt route for one PCI endpoint INTx pin.
pub struct AcpiPciIrqRoute {
    /// Segment, bus, device, and function address of the endpoint.
    pub address: PciAddress,
    /// Root interrupt pin (INTA through INTD) reported by firmware.
    pub interrupt_pin: u8,
    /// Firmware INTx route from the endpoint to the root controller.
    pub intx_route: PciIntxRoute,
    /// Controller route and trigger/polarity information for the resolved GSI.
    pub gsi: AcpiGsiRoute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Address range described by an ACPI memory or I/O resource descriptor.
pub struct AcpiResourceRange {
    /// Base address of the range.
    pub base: u64,
    /// Length of the range in bytes.
    pub size: u64,
}

/// Register model selected by the host SPCR table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiSerialInterface {
    /// 16550-compatible UART, including the 16450 and generic 16550 SPCR types.
    Uart16550,
    /// ARM PrimeCell PL011 UART.
    Pl011,
}

/// Address-space kind selected by the host SPCR table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiSerialAddressSpace {
    /// Registers are accessed through system memory.
    Memory,
    /// Registers are accessed through system I/O ports.
    Io,
}

/// Owned, parser-independent host serial-console description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpiSerialConsole {
    /// UART register model selected by the SPCR table.
    pub interface: AcpiSerialInterface,
    /// Address space containing the UART registers.
    pub address_space: AcpiSerialAddressSpace,
    /// Register window base and size in bytes.
    pub registers: AcpiResourceRange,
    /// Width in bytes of each UART register access.
    pub access_size: u8,
    /// Global System Interrupt used by the UART, when supplied.
    pub irq: Option<u32>,
    /// Configured baud rate in bits per second, when supplied.
    pub baud_rate: Option<u32>,
    /// UART input clock frequency in hertz, when supplied.
    pub clock_hz: Option<u32>,
    /// ACPI namespace path of the console device, when non-empty.
    pub namespace_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Owned description of an ACPI namespace device and its resources.
pub struct AcpiResourceDevice {
    /// Full ACPI namespace path of the device.
    pub path: String,
    /// Primary hardware ID (`_HID`), when present.
    pub hid: Option<String>,
    /// Compatible IDs (`_CID`) declared by the device.
    pub cids: Vec<String>,
    /// System-memory ranges owned by the device.
    pub memory_ranges: Vec<AcpiResourceRange>,
    /// System I/O ranges owned by the device.
    pub io_ranges: Vec<AcpiResourceRange>,
    /// Resolved interrupt routes declared by the device.
    pub irq_routes: Vec<AcpiGsiRoute>,
    /// Firmware-declared DMA coherency after ACPI `_CCA` inheritance.
    pub dma_coherent: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Address space of an ACPI resource address used for device lookup.
pub enum AcpiResourceAddressSpace {
    /// A system-memory resource.
    Memory,
    /// A system I/O port resource.
    Io,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Address-space-qualified resource base used as an ACPI device lookup key.
pub struct AcpiResourceAddress {
    /// Address space containing the resource.
    pub space: AcpiResourceAddressSpace,
    /// Base address of the resource.
    pub base: u64,
}

impl AcpiResourceAddress {
    /// Creates a system-memory resource address.
    pub const fn memory(base: u64) -> Self {
        Self {
            space: AcpiResourceAddressSpace::Memory,
            base,
        }
    }

    /// Creates a system I/O resource address.
    pub const fn io(base: u64) -> Self {
        Self {
            space: AcpiResourceAddressSpace::Io,
            base,
        }
    }

    /// Converts an ACPI generic address when it uses memory or I/O space.
    ///
    /// Returns `None` for address spaces rdrive does not expose as resource
    /// lookup keys.
    #[cfg(feature = "acpi")]
    pub fn from_generic_address(address: acpi::address::GenericAddress) -> Option<Self> {
        use acpi::address::AddressSpace;

        match address.address_space {
            AddressSpace::SystemMemory => Some(Self::memory(address.address)),
            AddressSpace::SystemIo => Some(Self::io(address.address)),
            _ => None,
        }
    }
}

/// Probe-time view of one ACPI namespace device.
pub struct AcpiInfo<'a> {
    /// ACPI system that owns the device and its namespace.
    pub root: &'a System,
    /// Full ACPI namespace path of the device.
    pub path: &'a str,
    /// Primary resolved IRQ route, when one was declared.
    pub irq_route: Option<AcpiGsiRoute>,
    pub(super) device: Option<&'a AcpiResourceDevice>,
}

impl AcpiInfo<'_> {
    /// Returns the primary resolved IRQ route for this device.
    pub const fn irq_route(&self) -> Option<AcpiGsiRoute> {
        self.irq_route
    }

    /// Returns the device's primary ACPI hardware ID (`_HID`).
    pub fn hid(&self) -> Option<&str> {
        self.device
            .as_ref()
            .and_then(|device| device.hid.as_deref())
    }

    /// Returns the device's ACPI compatible IDs (`_CID`).
    pub fn cids(&self) -> &[String] {
        self.device
            .as_ref()
            .map(|device| device.cids.as_slice())
            .unwrap_or_default()
    }

    /// Returns the device's system-memory resource ranges.
    pub fn memory_ranges(&self) -> &[AcpiResourceRange] {
        self.device
            .as_ref()
            .map(|device| device.memory_ranges.as_slice())
            .unwrap_or_default()
    }

    /// Returns the device's system I/O resource ranges.
    pub fn io_ranges(&self) -> &[AcpiResourceRange] {
        self.device
            .as_ref()
            .map(|device| device.io_ranges.as_slice())
            .unwrap_or_default()
    }

    /// Returns all interrupt routes declared by the device.
    pub fn irq_routes(&self) -> &[AcpiGsiRoute] {
        self.device
            .as_ref()
            .map(|device| device.irq_routes.as_slice())
            .unwrap_or_default()
    }

    /// Returns the inherited ACPI `_CCA` value for this device.
    ///
    /// `None` means no ACPI device in this device's ancestor chain declared
    /// `_CCA`; the consuming architecture decides whether that is supported.
    pub fn dma_coherent(&self) -> Option<bool> {
        self.device.and_then(|device| device.dma_coherent)
    }
}

/// Context passed to an ACPI driver probe callback.
pub struct ProbeAcpi<'a> {
    info: AcpiInfo<'a>,
    platform: PlatformDevice,
}

impl<'a> ProbeAcpi<'a> {
    #[cfg(feature = "acpi")]
    pub(crate) fn new(info: AcpiInfo<'a>, platform: PlatformDevice) -> Self {
        Self { info, platform }
    }

    /// Returns the probed device's ACPI identity and resource information.
    pub const fn info(&self) -> &AcpiInfo<'a> {
        &self.info
    }

    /// Returns this probe's existing device identity without registering it.
    ///
    /// Root providers can reserve resources for this owner before consuming
    /// the probe with `register_root_resource_device`.
    pub fn device_id(&self) -> DeviceId {
        self.platform.descriptor().device_id()
    }

    /// Consumes the probe context and returns its platform device.
    pub fn into_platform_device(self) -> PlatformDevice {
        self.platform
    }

    /// Consumes the probe context and returns its ACPI information and
    /// platform device separately.
    pub fn into_parts(self) -> (AcpiInfo<'a>, PlatformDevice) {
        (self.info, self.platform)
    }

    /// Registers a device discovered by an ACPI root callback and associates
    /// its register address with the resulting device identity.
    pub fn register_root_resource_device<T: DriverGeneric>(
        self,
        address: AcpiResourceAddress,
        driver: T,
    ) {
        debug_assert!(self.info.device.is_none());
        let device_id = self.platform.descriptor().device_id();
        self.platform.register(driver);
        self.info.root.note_populated_resource(device_id, address);
    }
}

/// Callback invoked for each ACPI namespace device matched by a registration.
pub type FnOnProbe = for<'a> fn(ProbeAcpi<'a>) -> Result<(), OnProbeError>;

/// Initialized ACPI discovery state, including tables, routing, and namespace.
pub struct System {
    #[cfg(feature = "acpi")]
    pub(super) ecam_regions: Vec<AcpiPciEcam>,
    #[cfg(feature = "acpi")]
    pub(super) routing: AcpiRouting,
    #[cfg(feature = "acpi")]
    pub(super) interpreter: Option<acpi::aml::Interpreter<super::implementation::AcpiHandler>>,
    #[cfg(feature = "acpi")]
    pub(super) handler: super::implementation::AcpiHandler,
    #[cfg(feature = "acpi")]
    pub(super) pci: Option<super::implementation::AcpiPciNamespace>,
    #[cfg(feature = "acpi")]
    pub(super) probed_names: RawSpinLock<BTreeSet<&'static str>>,
    #[cfg(feature = "acpi")]
    pub(super) populated_paths: RawSpinLock<BTreeMap<String, DeviceId>>,
    #[cfg(feature = "acpi")]
    pub(super) populated_resources: RawSpinLock<BTreeMap<AcpiResourceAddress, DeviceId>>,
}

unsafe impl Send for System {}
unsafe impl Sync for System {}

#[cfg(not(feature = "acpi"))]
impl System {
    /// Creates an ACPI system; unavailable without the `acpi` feature.
    pub fn new(_root: AcpiRoot) -> Result<Self, DriverError> {
        Err(DriverError::Unsupported("ACPI"))
    }

    /// Creates an ACPI system without AML; unavailable without the `acpi` feature.
    pub fn new_without_aml(_root: AcpiRoot) -> Result<Self, DriverError> {
        Err(DriverError::Unsupported("ACPI"))
    }

    /// Returns the device ID of a probed namespace path.
    pub fn path_to_device_id(&self, _path: &str) -> Option<DeviceId> {
        None
    }

    /// Returns the device ID registered for an ACPI resource address.
    pub fn resource_address_to_device_id(&self, _address: AcpiResourceAddress) -> Option<DeviceId> {
        None
    }

    /// Returns the device ID of the SPCR console; unavailable without ACPI discovery.
    pub fn spcr_console_device_id(&self) -> Option<DeviceId> {
        None
    }

    pub(crate) fn note_populated_resource(
        &self,
        _device_id: DeviceId,
        _address: AcpiResourceAddress,
    ) {
    }
}
