use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
    rc::Rc,
    string::{String, ToString},
    vec::Vec,
};
use core::{mem::size_of, ptr::NonNull, str::FromStr};

use acpi::{
    AcpiError, AcpiTables, AmlTable, Handler, PhysicalMapping, RawPhysicalMapping,
    address::{AddressSpace, GenericAddress},
    aml::{
        AmlError, Interpreter,
        namespace::{AmlName, NamespaceLevelKind},
        object::{FieldUnit, FieldUnitKind, FieldUpdateRule, Object, ObjectType},
        op_region::{OpRegion, RegionSpace},
        pci_routing::{IrqDescriptor, PciRoutingTable, Pin},
        resource::{
            AddressSpaceResourceType, InterruptPolarity, InterruptTrigger, Irqs, Resource,
            resource_descriptor_list,
        },
    },
    platform::{
        AcpiPlatform,
        interrupt::{Polarity, TriggerMode},
    },
    sdt::{
        SdtHeader, Signature,
        facs::Facs,
        fadt::Fadt,
        mcfg::Mcfg,
        spcr::{Spcr, SpcrInterfaceType},
    },
};
use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;
pub use pcie::ConfigSpaceLayout;
pub use rdif_base::irq::{AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger};

use crate::{
    DeviceId, DriverGeneric, PlatformDevice,
    error::DriverError,
    probe::{
        OnProbeError, ProbeError,
        pci::{PciAddress, PciInfo, PciIntxRoute},
    },
    register::{DriverRegister, ProbeKind},
};

mod aarch64;
mod dma;
mod dma_remap;
mod loongarch64;
mod x86_64;

pub use aarch64::{ArmGenericTimerIrq, ArmGenericTimerKind, GicV2Resources};
pub use dma::{AcpiDmaConfig, AcpiDmaRange};
pub use dma_remap::AcpiSmmuV3Route;
pub use loongarch64::{AcpiEioPic, AcpiLioPic, AcpiPchPic};
pub use x86_64::{AcpiIoApic, AcpiIsaIrqOverride};
use x86_64::{
    pci_legacy_read_u8, pci_legacy_write_u8, read_io_u8, read_io_u16, read_io_u32, write_io_u8,
    write_io_u16, write_io_u32,
};

/// First interrupt vector assigned to ACPI PCI INTx routes.
///
/// A route with Global System Interrupt `gsi` uses
/// `PCI_INTX_VECTOR_BASE + gsi`.
pub const PCI_INTX_VECTOR_BASE: usize = 0x30;
// Use the four-byte NameSeg spelling emitted by `AmlName::as_string`.
// Otherwise a bridge with both a HID and _PRT appears under two identities.
const PCI_ROOT_FALLBACK_PATHS: &[&str] =
    &["\\_SB_.PCI0", "\\_SB_.PCI1", "\\_SB_.PC00", "\\_SB_.PC01"];

static SYSTEM: OnceLock<System> = OnceLock::new();
static NULL_LOCK: RawSpinLock<()> = RawSpinLock::new(());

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
    /// Returns the physical base address corresponding to `bus_start`.
    ///
    /// Standard ACPI MCFG stores the segment's bus-0 base address, so a
    /// non-zero `bus_start` advances the mapped ECAM aperture by
    /// `bus_start << 20`. Loongson CFG1 apertures keep type-0 root-bus
    /// registers at offset 0 of the controller base.
    pub fn mapped_base_address(&self) -> Option<u64> {
        match self.layout {
            ConfigSpaceLayout::Ecam => self
                .base_address
                .checked_add(u64::from(self.bus_start) << 20),
            ConfigSpaceLayout::Loongson => Some(self.base_address),
        }
    }

    /// Returns the byte size of the configuration-space window covered by this
    /// ECAM region.
    pub fn size(&self) -> usize {
        self.layout
            .window_size(self.bus_end.saturating_sub(self.bus_start))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AcpiGsiSource {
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

#[derive(Debug, Clone)]
/// GSI routing model assembled from ACPI MADT interrupt controller entries.
pub struct AcpiRouting {
    io_apics: Vec<AcpiIoApic>,
    pch_pics: Vec<AcpiPchPic>,
    lio_pics: Vec<AcpiLioPic>,
    eio_pics: Vec<AcpiEioPic>,
    isa_overrides: Vec<AcpiIsaIrqOverride>,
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

#[derive(Debug, Clone)]
struct AcpiDeviceInfo {
    path: String,
    hid: Option<String>,
    cids: Vec<String>,
    memory_ranges: Vec<AcpiResourceRange>,
    io_ranges: Vec<AcpiResourceRange>,
    irq_routes: Vec<AcpiGsiRoute>,
    dma_coherent: Option<bool>,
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
    pub fn from_generic_address(address: GenericAddress) -> Option<Self> {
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
    device: Option<&'a AcpiDeviceInfo>,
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

    /// Evaluates ACPI DMA configuration facts (`_DMA`, `_CRS`, and inherited
    /// `_CCA`) for this device without falling back to MCFG windows.
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError`] if the device path is missing from the loaded
    /// AML namespace, `_DMA` lacks `_CRS`, a resource descriptor is invalid, or
    /// `_DMA`/`_CRS`/`_CCA` evaluation fails.
    pub fn dma_config(&self) -> Result<AcpiDmaConfig, OnProbeError> {
        dma::read_device_dma_config(self.root, self.path)
    }
}

impl From<AcpiDeviceInfo> for AcpiResourceDevice {
    fn from(value: AcpiDeviceInfo) -> Self {
        Self {
            path: value.path,
            hid: value.hid,
            cids: value.cids,
            memory_ranges: value.memory_ranges,
            io_ranges: value.io_ranges,
            irq_routes: value.irq_routes,
            dma_coherent: value.dma_coherent,
        }
    }
}

/// Context passed to an ACPI driver probe callback.
pub struct ProbeAcpi<'a> {
    info: AcpiInfo<'a>,
    platform: PlatformDevice,
}

impl<'a> ProbeAcpi<'a> {
    #[allow(dead_code)]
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

/// Validates that `root` refers to an accessible ACPI table set.
///
/// # Errors
///
/// Returns [`DriverError`] when the RSDP is null or the ACPI tables cannot be
/// opened.
pub fn check_root(root: AcpiRoot) -> Result<(), DriverError> {
    if root.rsdp == 0 {
        return Err(acpi_error(AcpiError::NoValidRsdp));
    }
    root.tables().map(|_| ()).map_err(acpi_error)
}

/// Initializes the ACPI probe backend and loads AML for full namespace
/// evaluation.
///
/// # Errors
///
/// Returns [`DriverError`] if the tables, MADT routing, PCI ECAM windows, or
/// AML namespace cannot be initialized.
pub fn init(root: AcpiRoot) -> Result<(), DriverError> {
    let system = System::new(root)?;
    init_system(system)
}

/// Initializes the ACPI probe backend from static tables without loading AML.
///
/// This mode exposes ECAM windows and MADT routing but cannot evaluate AML
/// namespace devices or PCI `_PRT` routing.
///
/// # Errors
///
/// Returns [`DriverError`] if the required ACPI tables cannot be parsed.
pub fn init_without_aml(root: AcpiRoot) -> Result<(), DriverError> {
    let system = System::new_without_aml(root)?;
    init_system(system)
}

fn init_system(system: System) -> Result<(), DriverError> {
    info!(
        "ACPI initialized: {} PCI ECAM region(s), {} IOAPIC(s), {} PCH-PIC(s)",
        system.pci_ecam_regions().len(),
        system.routing().io_apics().len(),
        system.routing().pch_pics().len()
    );
    SYSTEM.call_once(|| system);
    Ok(())
}

pub(crate) fn try_probe_register(
    register: &DriverRegister,
) -> Option<Result<alloc::vec::Vec<Result<(), OnProbeError>>, ProbeError>> {
    SYSTEM.get().map(|system| system.probe_register(register))
}

pub(crate) fn try_system() -> Option<&'static System> {
    SYSTEM.get()
}

/// Invokes `f` with the initialized ACPI system, if available.
///
/// Returns `None` without calling `f` when ACPI discovery is not initialized.
pub fn with_acpi<T>(f: impl FnOnce(&System) -> T) -> Option<T> {
    try_system().map(f)
}

/// Returns the device ID of the serial console selected by the SPCR table.
///
/// Returns `None` when ACPI discovery is unavailable or no populated device
/// matches the SPCR console.
pub fn spcr_console_device_id() -> Option<DeviceId> {
    try_system().and_then(System::spcr_console_device_id)
}

fn acpi_error(err: AcpiError) -> DriverError {
    DriverError::Unknown(format!("{err:?}"))
}

fn on_probe_error(err: impl core::fmt::Debug) -> OnProbeError {
    OnProbeError::other(format!("{err:?}"))
}

fn identity_phys_to_virt(paddr: usize) -> *mut u8 {
    paddr as *mut u8
}

#[derive(Clone)]
struct AcpiHandler {
    root: AcpiRoot,
    pci_ecam_regions: Rc<Vec<AcpiPciEcam>>,
}

enum PciRegisterAccess {
    Mapped(NonNull<u8>),
    Legacy,
    Unavailable,
}

impl AcpiHandler {
    fn new(root: AcpiRoot, pci_ecam_regions: Vec<AcpiPciEcam>) -> Self {
        Self {
            root,
            pci_ecam_regions: Rc::new(pci_ecam_regions),
        }
    }

    fn virt_addr(&self, physical_address: usize) -> usize {
        (self.root.phys_to_virt)(physical_address) as usize
    }

    fn pci_register(&self, address: acpi::PciAddress, offset: u16) -> PciRegisterAccess {
        if offset >= 4096 {
            return PciRegisterAccess::Unavailable;
        }

        let bus = address.bus();
        let Some(region) = self.pci_ecam_regions.iter().find(|region| {
            address.segment() == region.segment_group
                && bus >= region.bus_start
                && bus <= region.bus_end
        }) else {
            return PciRegisterAccess::Legacy;
        };
        let local_address = PciAddress::new(
            address.segment(),
            bus - region.bus_start,
            address.device(),
            address.function(),
        );
        let physical_address = region
            .layout
            .register_offset(local_address, offset)
            .and_then(|offset| {
                usize::try_from(region.mapped_base_address()?)
                    .ok()?
                    .checked_add(offset)
            });
        let Some(physical_address) = physical_address else {
            return PciRegisterAccess::Unavailable;
        };
        NonNull::new((self.root.phys_to_virt)(physical_address))
            .map_or(PciRegisterAccess::Unavailable, PciRegisterAccess::Mapped)
    }
}

impl Handler for AcpiHandler {
    unsafe fn map_physical_region<T>(
        &self,
        physical_address: usize,
        size: usize,
    ) -> RawPhysicalMapping<T> {
        let virtual_start = NonNull::new(self.virt_addr(physical_address) as *mut T)
            .expect("ACPI physical mapping must not be null");
        // SAFETY: The caller supplies a valid T and its complete extent. The
        // root reserves permanent firmware backing; this descriptor transfers
        // the borrowed mapping to ACPI without allocating or freeing memory.
        unsafe { RawPhysicalMapping::new(physical_address, virtual_start, size, size) }
    }

    unsafe fn unmap_physical_region<T>(&self, _region: RawPhysicalMapping<T>) {}

    fn read_u8(&self, address: usize) -> u8 {
        unsafe { (self.virt_addr(address) as *const u8).read_volatile() }
    }

    fn read_u16(&self, address: usize) -> u16 {
        unsafe { (self.virt_addr(address) as *const u16).read_volatile() }
    }

    fn read_u32(&self, address: usize) -> u32 {
        unsafe { (self.virt_addr(address) as *const u32).read_volatile() }
    }

    fn read_u64(&self, address: usize) -> u64 {
        unsafe { (self.virt_addr(address) as *const u64).read_volatile() }
    }

    fn write_u8(&self, address: usize, value: u8) {
        unsafe { (self.virt_addr(address) as *mut u8).write_volatile(value) }
    }

    fn write_u16(&self, address: usize, value: u16) {
        unsafe { (self.virt_addr(address) as *mut u16).write_volatile(value) }
    }

    fn write_u32(&self, address: usize, value: u32) {
        unsafe { (self.virt_addr(address) as *mut u32).write_volatile(value) }
    }

    fn write_u64(&self, address: usize, value: u64) {
        unsafe { (self.virt_addr(address) as *mut u64).write_volatile(value) }
    }

    fn read_io_u8(&self, port: u16) -> u8 {
        read_io_u8(port)
    }

    fn read_io_u16(&self, port: u16) -> u16 {
        read_io_u16(port)
    }

    fn read_io_u32(&self, port: u16) -> u32 {
        read_io_u32(port)
    }

    fn write_io_u8(&self, port: u16, value: u8) {
        write_io_u8(port, value);
    }

    fn write_io_u16(&self, port: u16, value: u16) {
        write_io_u16(port, value);
    }

    fn write_io_u32(&self, port: u16, value: u32) {
        write_io_u32(port, value);
    }

    fn read_pci_u8(&self, address: acpi::PciAddress, offset: u16) -> u8 {
        match self.pci_register(address, offset) {
            PciRegisterAccess::Mapped(ptr) => {
                // SAFETY: The region owns a permanent firmware mapping, and
                // pci_register checked the byte's layout and address range.
                unsafe { ptr.as_ptr().read_volatile() }
            }
            PciRegisterAccess::Legacy => pci_legacy_read_u8(address, offset).unwrap_or(u8::MAX),
            PciRegisterAccess::Unavailable => u8::MAX,
        }
    }

    fn read_pci_u16(&self, address: acpi::PciAddress, offset: u16) -> u16 {
        let lo = u16::from(self.read_pci_u8(address, offset));
        let hi = u16::from(self.read_pci_u8(address, offset.saturating_add(1)));
        lo | (hi << 8)
    }

    fn read_pci_u32(&self, address: acpi::PciAddress, offset: u16) -> u32 {
        let b0 = u32::from(self.read_pci_u8(address, offset));
        let b1 = u32::from(self.read_pci_u8(address, offset.saturating_add(1)));
        let b2 = u32::from(self.read_pci_u8(address, offset.saturating_add(2)));
        let b3 = u32::from(self.read_pci_u8(address, offset.saturating_add(3)));
        b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
    }

    fn write_pci_u8(&self, address: acpi::PciAddress, offset: u16, value: u8) {
        match self.pci_register(address, offset) {
            PciRegisterAccess::Mapped(ptr) => {
                // SAFETY: The permanent firmware mapping contains this byte;
                // no Rust reference to the device register is constructed.
                unsafe { ptr.as_ptr().write_volatile(value) };
            }
            PciRegisterAccess::Legacy => pci_legacy_write_u8(address, offset, value),
            PciRegisterAccess::Unavailable => {}
        }
    }

    fn write_pci_u16(&self, address: acpi::PciAddress, offset: u16, value: u16) {
        self.write_pci_u8(address, offset, value as u8);
        self.write_pci_u8(address, offset.saturating_add(1), (value >> 8) as u8);
    }

    fn write_pci_u32(&self, address: acpi::PciAddress, offset: u16, value: u32) {
        self.write_pci_u8(address, offset, value as u8);
        self.write_pci_u8(address, offset.saturating_add(1), (value >> 8) as u8);
        self.write_pci_u8(address, offset.saturating_add(2), (value >> 16) as u8);
        self.write_pci_u8(address, offset.saturating_add(3), (value >> 24) as u8);
    }

    fn nanos_since_boot(&self) -> u64 {
        0
    }

    fn stall(&self, microseconds: u64) {
        for _ in 0..microseconds.saturating_mul(100) {
            core::hint::spin_loop();
        }
    }

    fn sleep(&self, milliseconds: u64) {
        self.stall(milliseconds.saturating_mul(1000));
    }

    fn create_mutex(&self) -> acpi::Handle {
        acpi::Handle(0)
    }

    fn acquire(&self, _mutex: acpi::Handle, _timeout: u16) -> Result<(), acpi::aml::AmlError> {
        let _guard = NULL_LOCK.lock();
        Ok(())
    }

    fn release(&self, _mutex: acpi::Handle) {}

    fn handle_fatal_error(&self, fatal_type: u8, fatal_code: u32, fatal_arg: u64) {
        panic!(
            "Fatal AML error: type={fatal_type:#x}, code={fatal_code:#x}, argument={fatal_arg:#x}"
        );
    }
}

fn load_aml_interpreter(
    platform: &AcpiPlatform<AcpiHandler>,
) -> Result<Interpreter<AcpiHandler>, DriverError> {
    let dsdt = platform.tables.dsdt().map_err(acpi_error)?;
    let facs = platform
        .tables
        .find_table::<Fadt>()
        .and_then(|fadt| fadt.facs_address().ok())
        .map(|address| {
            // SAFETY: The platform's FADT identifies firmware-owned FACS memory.
            // AcpiHandler uses a permanent mapping, retained by the interpreter.
            unsafe { PhysicalMapping::new(address, size_of::<Facs>(), platform.handler.clone()) }
        });
    let interpreter = Interpreter::new(
        platform.handler.clone(),
        dsdt.revision,
        platform.registers.clone(),
        facs,
    );
    // SAFETY: These descriptors originate from this platform's firmware tables.
    // The ACPI root reserves their immutable backing for the whole load.
    unsafe {
        load_aml_tables(
            &interpreter,
            &platform.handler,
            core::iter::once(dsdt).chain(platform.tables.ssdts()),
        )?;
    }
    Ok(interpreter)
}

/// Loads firmware tables in order, stopping at the first malformed table.
///
/// # Safety
///
/// For an accepted range, each table must describe initialized, immutable firmware
/// memory accessible through `handler` until this call returns. This is a backing
/// and mapping precondition, not a claim that the table checksum was validated.
unsafe fn load_aml_tables(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    tables: impl IntoIterator<Item = AmlTable>,
) -> Result<(), DriverError> {
    let header_length = size_of::<SdtHeader>();
    for table in tables {
        let length = table.length as usize;
        if length < header_length
            || length > isize::MAX as usize
            || table.phys_address.checked_add(length).is_none()
        {
            return Err(DriverError::Unsupported("invalid AML table range"));
        }
        // SAFETY: The caller guarantees live immutable firmware backing.
        // The checked extent includes the header and fits a Rust slice.
        let mapping = unsafe { PhysicalMapping::<_, u8>::new(table.phys_address, length, handler) };
        // SAFETY: The mapping covers `length` initialized bytes; byte alignment is
        // sufficient. The mapping remains live until load_table returns.
        let bytes = unsafe { core::slice::from_raw_parts(mapping.as_ptr(), length) };
        interpreter
            .load_table(&bytes[header_length..])
            .map_err(|error| acpi_error(AcpiError::Aml(error)))?;
    }
    Ok(())
}

impl AcpiRoot {
    fn handler(self) -> AcpiHandler {
        AcpiHandler::new(self, Vec::new())
    }

    fn handler_with_pci_ecam(self, pci_ecam_regions: Vec<AcpiPciEcam>) -> AcpiHandler {
        AcpiHandler::new(self, pci_ecam_regions)
    }

    fn tables(self) -> Result<AcpiTables<AcpiHandler>, AcpiError> {
        unsafe { AcpiTables::from_rsdp(self.handler(), self.rsdp) }
    }
}

/// Initialized ACPI discovery state, including tables, routing, and namespace.
pub struct System {
    ecam_regions: Vec<AcpiPciEcam>,
    routing: AcpiRouting,
    interpreter: Option<Interpreter<AcpiHandler>>,
    handler: AcpiHandler,
    pci: Option<AcpiPciNamespace>,
    pci_error: Option<String>,
    dma_remap: Result<dma_remap::AcpiDmaRemap, dma_remap::DmaRemapError>,
    probed_names: RawSpinLock<BTreeSet<&'static str>>,
    populated_paths: RawSpinLock<BTreeMap<String, DeviceId>>,
    populated_resources: RawSpinLock<BTreeMap<AcpiResourceAddress, DeviceId>>,
}

unsafe impl Send for System {}
unsafe impl Sync for System {}

struct AcpiPciNamespace {
    link_allocator: RawSpinLock<PciLinkAllocator>,
    roots: Vec<AcpiPciRoot>,
}

struct AcpiPciRoot {
    segment: u16,
    bus: u8,
    bus_ranges: Vec<(u8, u8)>,
    path: String,
    dma_coherent: Option<bool>,
    prt: Option<PciRoutingTable>,
    link_prt: Option<PciLinkRoutingTable>,
}

impl System {
    /// Creates an ACPI system and loads AML for namespace evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the ACPI tables, interrupt routing, PCI ECAM
    /// windows, or AML namespace cannot be initialized.
    pub fn new(root: AcpiRoot) -> Result<Self, DriverError> {
        Self::new_with_options(root, true)
    }

    /// Creates an ACPI system from static tables without loading AML.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if the required ACPI tables cannot be parsed.
    pub fn new_without_aml(root: AcpiRoot) -> Result<Self, DriverError> {
        Self::new_with_options(root, false)
    }

    fn new_with_options(root: AcpiRoot, load_aml: bool) -> Result<Self, DriverError> {
        let handler = root.handler();
        let tables =
            unsafe { AcpiTables::from_rsdp(handler.clone(), root.rsdp) }.map_err(acpi_error)?;
        let mut ecam_regions = read_pci_ecam_regions(&tables)?;
        let routing = read_interrupt_routing(&tables)?;
        let dma_remap = dma_remap::parse_tables(&tables, &handler);
        let namespace_handler = root.handler_with_pci_ecam(ecam_regions.clone());
        let (interpreter, pci, pci_error) = if load_aml {
            let platform =
                AcpiPlatform::new(tables, namespace_handler.clone()).map_err(acpi_error)?;
            let interpreter = load_aml_interpreter(&platform)?;
            interpreter.initialize_namespace();
            let (pci, pci_error) = match read_pci_namespace(&interpreter) {
                Ok(pci) => (Some(pci), None),
                Err(err) => {
                    warn!("failed to discover ACPI PCI namespace: {err:?}");
                    (None, Some(format!("{err:?}")))
                }
            };
            if let Some(pci) = &pci {
                apply_pci_root_dma_coherency(&mut ecam_regions, pci)?;
            }
            (Some(interpreter), pci, pci_error)
        } else {
            (None, None, None)
        };

        Ok(Self {
            ecam_regions,
            routing,
            interpreter,
            handler: namespace_handler,
            pci,
            pci_error,
            dma_remap,
            probed_names: RawSpinLock::new_initialized(BTreeSet::new()),
            populated_paths: RawSpinLock::new_initialized(BTreeMap::new()),
            populated_resources: RawSpinLock::new_initialized(BTreeMap::new()),
        })
    }

    /// Returns the PCI ECAM configuration windows discovered from the MCFG
    /// table and annotated with ACPI `_CCA` information.
    pub fn pci_ecam_regions(&self) -> &[AcpiPciEcam] {
        &self.ecam_regions
    }

    /// Returns the MADT-derived GSI routing model.
    pub fn routing(&self) -> &AcpiRouting {
        &self.routing
    }

    /// Returns the device ID of a successfully probed ACPI namespace path.
    ///
    /// Returns `None` when the path has not been populated.
    pub fn path_to_device_id(&self, path: &str) -> Option<DeviceId> {
        self.populated_paths.lock().get(path).copied()
    }

    /// Returns the device ID registered for an ACPI memory or I/O resource
    /// address.
    pub fn resource_address_to_device_id(&self, address: AcpiResourceAddress) -> Option<DeviceId> {
        self.populated_resources.lock().get(&address).copied()
    }

    /// Returns the device ID of the serial console selected by the SPCR table.
    ///
    /// Returns `None` when no supported SPCR console matches a populated ACPI
    /// device.
    pub fn spcr_console_device_id(&self) -> Option<DeviceId> {
        let tables = unsafe { AcpiTables::from_rsdp(self.handler.clone(), self.handler.root.rsdp) }
            .map_err(acpi_error)
            .ok()?;
        tables
            .find_tables::<Spcr>()
            .filter(|spcr| is_supported_spcr_interface(spcr.interface_type()))
            .find_map(|spcr| {
                spcr_namespace_device_id(self, &spcr)
                    .or_else(|| spcr_resource_device_id(self, &spcr))
            })
    }

    /// Evaluates and returns owned resource descriptions for all ACPI namespace
    /// devices with hardware IDs.
    ///
    /// Returns an empty vector when this system was initialized without AML.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError`] if namespace traversal or AML resource evaluation
    /// fails.
    pub fn resource_devices(&self) -> Result<Vec<AcpiResourceDevice>, ProbeError> {
        self.device_infos().map(|devices| {
            devices
                .into_iter()
                .map(AcpiResourceDevice::from)
                .collect::<Vec<_>>()
        })
    }

    /// Returns the SPCR-selected serial console as an owned descriptor.
    pub fn serial_console(&self) -> Result<Option<AcpiSerialConsole>, DriverError> {
        let tables = unsafe { AcpiTables::from_rsdp(self.handler.clone(), self.handler.root.rsdp) }
            .map_err(acpi_error)?;
        let Some(spcr) = tables.find_tables::<Spcr>().next() else {
            return Ok(None);
        };
        let interface = match spcr.interface_type() {
            SpcrInterfaceType::Full16550
            | SpcrInterfaceType::Full16450
            | SpcrInterfaceType::Generic16550 => AcpiSerialInterface::Uart16550,
            SpcrInterfaceType::ArmPL011 => AcpiSerialInterface::Pl011,
            _ => return Err(DriverError::Unsupported("host SPCR serial interface")),
        };
        let address = spcr
            .base_address()
            .ok_or_else(|| DriverError::Unknown("host SPCR has no serial register address".into()))?
            .map_err(acpi_error)?;
        let address_space = match address.address_space {
            AddressSpace::SystemMemory => AcpiSerialAddressSpace::Memory,
            AddressSpace::SystemIo => AcpiSerialAddressSpace::Io,
            _ => return Err(DriverError::Unsupported("host SPCR serial address space")),
        };
        let namespace_path = spcr
            .namespace_string()
            .map_err(|error| {
                DriverError::Unknown(format!("invalid host SPCR namespace: {error:?}"))
            })?
            .trim_end_matches('\0')
            .to_string();
        Ok(Some(AcpiSerialConsole {
            interface,
            address_space,
            registers: AcpiResourceRange {
                base: address.address,
                size: spcr_uart_register_size(address.access_size),
            },
            access_size: address.access_size,
            irq: spcr
                .global_system_interrupt()
                .or_else(|| spcr.irq().map(u32::from)),
            baud_rate: spcr.baud_rate().map(|value| value.get()),
            clock_hz: spcr.uart_clock_frequency().map(|value| value.get()),
            namespace_path: (!namespace_path.is_empty() && namespace_path != ".")
                .then_some(namespace_path),
        }))
    }

    /// Resolves the ACPI interrupt route for a PCI endpoint's INTx pin.
    ///
    /// Returns `Ok(None)` when the endpoint has no firmware INTx route, no
    /// matching `_PRT` entry, or a disabled GSI. The returned route includes
    /// the endpoint's root interrupt pin and the resolved GSI controller route.
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError`] if the ACPI PCI routing table is malformed or
    /// the resolved GSI is not covered by a registered controller.
    pub fn pci_irq_for_endpoint(
        &self,
        info: PciInfo,
    ) -> Result<Option<AcpiPciIrqRoute>, OnProbeError> {
        let Some(intx_route) = info.intx_route else {
            return Ok(None);
        };
        let Some(irq) = self.resolve_endpoint_gsi(info.address, intx_route)? else {
            return Ok(None);
        };
        let Some(gsi) = pci_irq_descriptor_gsi(&irq) else {
            return Err(OnProbeError::other(format!(
                "ACPI PCI endpoint {} pin {} returned an invalid IRQ descriptor: {:?}",
                info.address, intx_route.root_pin, irq
            )));
        };
        if gsi == 0 {
            return Ok(None);
        }

        let Some(route) = self.routing.resolve_gsi(gsi) else {
            return Err(OnProbeError::other(format!(
                "ACPI GSI {} for PCI endpoint {} is not covered by a registered GSI controller",
                gsi, info.address
            )));
        };
        let route = route_with_irq_descriptor_flags(route, &irq);

        Ok(Some(AcpiPciIrqRoute {
            address: info.address,
            interrupt_pin: intx_route.root_pin,
            intx_route,
            gsi: route,
        }))
    }

    /// Resolves ACPI DMA configuration facts for a PCI endpoint using its
    /// segment, root bus, and root-to-parent bridge path.
    ///
    /// `bridges` must be ordered from the root side to the immediate parent
    /// bridge and must not include `address`. MCFG windows are never treated as
    /// DMA memory windows.
    ///
    /// # Errors
    ///
    /// Returns [`OnProbeError`] if the PCI namespace failed to load, the bridge
    /// path or root matching is invalid or ambiguous, or AML `_DMA`/`_CRS`/`_CCA`
    /// validation fails.
    pub fn pci_dma_config(
        &self,
        address: PciAddress,
        bridges: &[PciAddress],
    ) -> Result<AcpiDmaConfig, OnProbeError> {
        dma::read_pci_dma_config(self, address, bridges)
    }

    fn resolve_endpoint_gsi(
        &self,
        address: PciAddress,
        route: PciIntxRoute,
    ) -> Result<Option<IrqDescriptor>, OnProbeError> {
        let pin = acpi_pin(route.root_pin)?;
        let Some(pci) = &self.pci else {
            return Ok(None);
        };
        let roots = self.pci_root_candidates(address, pci);
        if roots.is_empty() {
            return Ok(None);
        }

        for root in roots {
            let Some(prt) = &root.prt else {
                continue;
            };

            if let Some(link_prt) = &root.link_prt
                && let Some(route) = link_prt
                    .route(
                        u16::from(route.root_device),
                        u16::from(route.root_function),
                        pin,
                        self.interpreter
                            .as_ref()
                            .expect("ACPI PCI routing requires an AML interpreter"),
                        &self.handler,
                        &mut pci.link_allocator.lock(),
                    )
                    .map_err(on_probe_error)?
            {
                return Ok(Some(route));
            }

            match prt.route(
                u16::from(route.root_device),
                u16::from(route.root_function),
                pin,
                self.interpreter
                    .as_ref()
                    .expect("ACPI PCI routing requires an AML interpreter"),
            ) {
                Ok(route) => return Ok(Some(route)),
                Err(AmlError::PrtNoEntry) => {}
                Err(err) => return Err(on_probe_error(err)),
            }
        }

        Ok(None)
    }

    fn pci_root_candidates<'a>(
        &self,
        address: PciAddress,
        pci: &'a AcpiPciNamespace,
    ) -> Vec<&'a AcpiPciRoot> {
        let mut roots = Vec::new();
        if let Some(root) = pci
            .roots
            .iter()
            .find(|root| root.segment == address.segment() && root.bus == address.bus())
            .or_else(|| {
                pci.roots
                    .iter()
                    .find(|root| root.segment == address.segment() && root.bus == 0)
            })
        {
            roots.push(root);
        }
        for path in PCI_ROOT_FALLBACK_PATHS {
            if let Some(root) = pci.roots.iter().find(|root| root.path == *path)
                && !roots.iter().any(|candidate| candidate.path == root.path)
            {
                roots.push(root);
            }
        }
        roots
    }

    fn device_infos_for_ids(&self, ids: &[AcpiId]) -> Result<Vec<AcpiDeviceInfo>, ProbeError> {
        let Some(interpreter) = &self.interpreter else {
            return Ok(Vec::new());
        };
        let mut devices = Vec::new();
        let mut device_paths = Vec::new();
        let mut namespace = interpreter.namespace.lock().clone();
        namespace
            .traverse(|path, level| {
                if level.kind != NamespaceLevelKind::Device {
                    return Ok(true);
                }
                device_paths.push(path.clone());
                let Some((hid, cids)) = acpi_device_ids(interpreter, path)? else {
                    return Ok(true);
                };
                if !acpi_ids_match(&hid, &cids, ids) {
                    return Ok(true);
                }
                let resources = read_device_resources(interpreter, path, &self.routing)?;
                devices.push(AcpiDeviceInfo {
                    path: path.as_string(),
                    hid: Some(hid),
                    cids,
                    memory_ranges: resources.memory_ranges,
                    io_ranges: resources.io_ranges,
                    irq_routes: resources.irq_routes,
                    dma_coherent: inherited_device_cca(interpreter, path, &device_paths),
                });
                Ok(true)
            })
            .map_err(|err| ProbeError::OnProbe(OnProbeError::other(format!("{err:?}"))))?;
        Ok(devices)
    }

    fn device_infos(&self) -> Result<Vec<AcpiDeviceInfo>, ProbeError> {
        let Some(interpreter) = &self.interpreter else {
            return Ok(Vec::new());
        };
        let mut devices = Vec::new();
        let mut device_paths = Vec::new();
        let mut namespace = interpreter.namespace.lock().clone();
        namespace
            .traverse(|path, level| {
                if level.kind != NamespaceLevelKind::Device {
                    return Ok(true);
                }
                device_paths.push(path.clone());
                let Some((hid, cids)) = acpi_device_ids(interpreter, path)? else {
                    return Ok(true);
                };
                let resources = read_device_resources(interpreter, path, &self.routing)?;
                devices.push(AcpiDeviceInfo {
                    path: path.as_string(),
                    hid: Some(hid),
                    cids,
                    memory_ranges: resources.memory_ranges,
                    io_ranges: resources.io_ranges,
                    irq_routes: resources.irq_routes,
                    dma_coherent: inherited_device_cca(interpreter, path, &device_paths),
                });
                Ok(true)
            })
            .map_err(|err| ProbeError::OnProbe(OnProbeError::other(format!("{err:?}"))))?;
        Ok(devices)
    }

    fn probe_register(
        &self,
        register: &DriverRegister,
    ) -> Result<Vec<Result<(), OnProbeError>>, ProbeError> {
        let mut out = Vec::new();
        for probe in register.probe_kinds {
            let ProbeKind::Acpi { ids, on_probe } = probe else {
                continue;
            };
            if self.probed_names.lock().contains(register.name) {
                continue;
            }

            if !ids.is_empty() && !x86_64::has_ioapic_id(ids) {
                for device in self.device_infos_for_ids(ids)? {
                    if self.probed_names.lock().contains(register.name) {
                        continue;
                    }
                    let desc = crate::Descriptor {
                        name: register.name,
                        device_id: DeviceId::new(),
                        irq_parent: None,
                        fdt_node: None,
                    };
                    let device_id = desc.device_id();
                    let info = AcpiInfo {
                        root: self,
                        path: &device.path,
                        irq_route: device.irq_routes.first().copied(),
                        device: Some(&device),
                    };
                    let res = on_probe(ProbeAcpi::new(info, PlatformDevice::new(desc)));
                    if res.is_ok() {
                        self.probed_names.lock().insert(register.name);
                        self.note_populated_device(device_id, &device);
                    }
                    out.push(res);
                }
                continue;
            }

            let desc = crate::Descriptor {
                name: register.name,
                device_id: DeviceId::new(),
                irq_parent: None,
                fdt_node: None,
            };
            let info = AcpiInfo {
                root: self,
                path: "\\",
                irq_route: None,
                device: None,
            };
            let res = on_probe(ProbeAcpi::new(info, PlatformDevice::new(desc)));
            if res.is_ok() {
                self.probed_names.lock().insert(register.name);
            }
            out.push(res);
        }
        Ok(out)
    }

    fn note_populated_device(&self, device_id: DeviceId, device: &AcpiDeviceInfo) {
        self.populated_paths
            .lock()
            .insert(device.path.clone(), device_id);

        let mut resources = self.populated_resources.lock();
        for range in &device.memory_ranges {
            resources.insert(AcpiResourceAddress::memory(range.base), device_id);
        }
        for range in &device.io_ranges {
            resources.insert(AcpiResourceAddress::io(range.base), device_id);
        }
    }

    fn note_populated_resource(&self, device_id: DeviceId, address: AcpiResourceAddress) {
        self.populated_resources.lock().insert(address, device_id);
    }
}

fn is_supported_spcr_interface(interface: SpcrInterfaceType) -> bool {
    matches!(
        interface,
        SpcrInterfaceType::Full16550
            | SpcrInterfaceType::Full16450
            | SpcrInterfaceType::Generic16550
            | SpcrInterfaceType::ArmPL011
            | SpcrInterfaceType::ArmSBSAGeneric32bit
            | SpcrInterfaceType::ArmSBSAGeneric
    )
}

fn spcr_namespace_device_id(system: &System, spcr: &Spcr) -> Option<DeviceId> {
    let namespace = spcr.namespace_string().ok()?.trim_end_matches('\0');
    if namespace.is_empty() || namespace == "." {
        return None;
    }
    system.path_to_device_id(namespace)
}

fn spcr_resource_device_id(system: &System, spcr: &Spcr) -> Option<DeviceId> {
    let address = spcr.base_address()?.ok()?;
    let address = AcpiResourceAddress::from_generic_address(address)?;
    system.resource_address_to_device_id(address)
}

fn read_pci_ecam_regions(
    tables: &AcpiTables<AcpiHandler>,
) -> Result<Vec<AcpiPciEcam>, DriverError> {
    let mcfg = tables
        .find_table::<Mcfg>()
        .ok_or_else(|| acpi_error(AcpiError::TableNotFound(Signature::MCFG)))?;
    let header = mcfg.header;
    let oem_revision = header.oem_revision;
    info!(
        "ACPI MCFG: OEM {:?}/{:?}, revision {oem_revision:#x}",
        header.oem_id, header.oem_table_id,
    );
    let mut regions = Vec::with_capacity(mcfg.entries().len());
    for region in mcfg.entries() {
        let segment_group = region.pci_segment_group;
        let bus_start = region.bus_number_start;
        let bus_end = region.bus_number_end;
        if bus_start > bus_end {
            return Err(DriverError::Unknown(format!(
                "ACPI MCFG segment {} has inverted bus range {}..={}",
                segment_group, bus_start, bus_end
            )));
        }
        regions.push(AcpiPciEcam {
            segment_group,
            bus_start,
            bus_end,
            base_address: region.base_address,
            layout: if loongarch64::uses_loongson_pci_layout(&header, region.pci_segment_group) {
                ConfigSpaceLayout::Loongson
            } else {
                ConfigSpaceLayout::Ecam
            },
            dma_coherent: None,
        });
    }
    Ok(regions)
}

fn read_interrupt_routing(tables: &AcpiTables<AcpiHandler>) -> Result<AcpiRouting, DriverError> {
    let mut routing = AcpiRouting::new();
    x86_64::read_apic_routing(tables, &mut routing)?;
    loongarch64::read_interrupt_routing(tables, &mut routing)?;
    Ok(routing)
}

fn spcr_uart_register_size(access_size: u8) -> u64 {
    let access_bytes = match access_size {
        1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        _ => 1,
    };
    access_bytes * 8
}

#[derive(Default)]
struct AcpiDeviceResources {
    memory_ranges: Vec<AcpiResourceRange>,
    io_ranges: Vec<AcpiResourceRange>,
    irq_routes: Vec<AcpiGsiRoute>,
}

fn acpi_ids_match(hid: &str, cids: &[String], ids: &[AcpiId]) -> bool {
    ids.iter().any(|id| {
        id.hid == hid
            || id.cids.contains(&hid)
            || cids
                .iter()
                .any(|cid| id.hid == cid || id.cids.contains(&cid.as_str()))
    })
}

fn acpi_device_ids(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
) -> Result<Option<(String, Vec<String>)>, AmlError> {
    let Some(hid_object) = eval_child(interpreter, path, "_HID")? else {
        return Ok(None);
    };
    let Some(hid) = acpi_id_from_object(&hid_object) else {
        return Ok(None);
    };
    let cids = match eval_child(interpreter, path, "_CID")? {
        Some(value) => acpi_ids_from_object(&value),
        None => Vec::new(),
    };
    Ok(Some((hid, cids)))
}

fn acpi_id_from_object(value: &Object) -> Option<String> {
    match value {
        Object::String(id) => Some(id.clone()),
        Object::Integer(id) => decode_eisa_id(*id as u32),
        _ => None,
    }
}

fn acpi_ids_from_object(value: &Object) -> Vec<String> {
    match value {
        Object::Package(values) => values
            .iter()
            .filter_map(|value| acpi_id_from_object(value))
            .collect(),
        _ => acpi_id_from_object(value).into_iter().collect(),
    }
}

fn read_device_resources(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
    routing: &AcpiRouting,
) -> Result<AcpiDeviceResources, AmlError> {
    let Some(value) = eval_wrapped_child(interpreter, path, "_CRS")? else {
        return Ok(AcpiDeviceResources::default());
    };
    let resources = resource_descriptor_list(value)?;
    let mut out = AcpiDeviceResources::default();
    for resource in resources {
        match resource {
            Resource::MemoryRange(memory) => match memory {
                acpi::aml::resource::MemoryRangeDescriptor::FixedLocation {
                    base_address,
                    range_length,
                    ..
                } => out.memory_ranges.push(AcpiResourceRange {
                    base: u64::from(base_address),
                    size: u64::from(range_length),
                }),
            },
            Resource::AddressSpace(address) => {
                let range = AcpiResourceRange {
                    base: address.address_range.0,
                    size: address.length,
                };
                match address.resource_type {
                    AddressSpaceResourceType::MemoryRange => out.memory_ranges.push(range),
                    AddressSpaceResourceType::IORange => out.io_ranges.push(range),
                    AddressSpaceResourceType::BusNumberRange => {}
                }
            }
            Resource::IOPort(io) => out.io_ranges.push(AcpiResourceRange {
                base: u64::from(io.memory_range.0),
                size: u64::from(io.range_length),
            }),
            Resource::Irq(irq) => {
                for &gsi in &irq.irqs {
                    if let Some(route) = routing.resolve_gsi(gsi) {
                        out.irq_routes
                            .push(route_with_irq_descriptor_flags(route, &irq));
                    } else {
                        warn!(
                            "ACPI device {} _CRS GSI {gsi} has no controller route",
                            path.as_string()
                        );
                    }
                }
            }
            // DMA and controller connections are not scalar MMIO, port-I/O or
            // GSI resources. Do not reinterpret their channels or pins as GSIs.
            Resource::Dma(_) | Resource::SerialBus(_) | Resource::GPIO(_) => {}
        }
    }
    Ok(out)
}

fn read_pci_namespace(
    interpreter: &Interpreter<AcpiHandler>,
) -> Result<AcpiPciNamespace, DriverError> {
    let mut roots = Vec::new();
    let mut device_paths = Vec::new();
    {
        let mut namespace = interpreter.namespace.lock().clone();
        namespace
            .traverse(|path, level| {
                if level.kind != NamespaceLevelKind::Device {
                    return Ok(true);
                }
                device_paths.push(path.clone());
                if is_pci_root(interpreter, path) {
                    let segment = eval_integer_child(interpreter, path, "_SEG")?.unwrap_or(0);
                    let bus = eval_integer_child(interpreter, path, "_BBN")?.unwrap_or(0);
                    roots.push(AcpiPciRoot {
                        segment: u16::try_from(segment)
                            .map_err(|_| AmlError::InvalidResourceDescriptor)?,
                        bus: u8::try_from(bus).map_err(|_| AmlError::InvalidResourceDescriptor)?,
                        bus_ranges: Vec::new(),
                        path: path.as_string(),
                        dma_coherent: inherited_device_cca(interpreter, path, &device_paths),
                        prt: None,
                        link_prt: None,
                    });
                }
                Ok(true)
            })
            .map_err(|err| DriverError::Unknown(format!("{err:?}")))?;
    }

    for root in &mut roots {
        let root_name = AmlName::from_str(&root.path)
            .map_err(|err| DriverError::Unknown(format!("{err:?}")))?;
        root.bus_ranges = dma::read_pci_root_bus_ranges(interpreter, &root_name)?;
        root.prt = read_pci_routing_table(interpreter, &root.path).map_err(acpi_error)?;
        root.link_prt = read_pci_link_routing_table(interpreter, &root.path).map_err(acpi_error)?;
    }
    for path in PCI_ROOT_FALLBACK_PATHS {
        if roots.iter().any(|root| root.path == *path) {
            continue;
        }
        let Some(prt) = read_pci_routing_table(interpreter, path).map_err(acpi_error)? else {
            continue;
        };
        let link_prt = read_pci_link_routing_table(interpreter, path).map_err(acpi_error)?;
        let root_name =
            AmlName::from_str(path).map_err(|err| DriverError::Unknown(format!("{err:?}")))?;
        let bus_ranges = dma::read_pci_root_bus_ranges(interpreter, &root_name)?;
        roots.push(AcpiPciRoot {
            segment: 0,
            bus: 0,
            bus_ranges,
            path: path.to_string(),
            dma_coherent: inherited_device_cca(interpreter, &root_name, &device_paths),
            prt: Some(prt),
            link_prt,
        });
    }

    Ok(AcpiPciNamespace {
        link_allocator: RawSpinLock::new_initialized(PciLinkAllocator::default()),
        roots,
    })
}

fn inherited_device_cca(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
    device_paths: &[AmlName],
) -> Option<bool> {
    let mut lineage = Vec::new();
    let mut current = path.clone();
    loop {
        lineage.push(current.clone());
        match current.parent() {
            Ok(parent) => current = parent,
            Err(AmlError::RootHasNoParent) => break,
            Err(_) => return None,
        }
    }
    lineage.reverse();

    for ancestor in lineage {
        if !device_paths.iter().any(|device| device == &ancestor) {
            continue;
        }
        // Linux treats any failed `_CCA` integer evaluation as absent. On
        // architectures that require `_CCA`, the consumer rejects the final
        // `None`; other architectures apply their specified coherent default.
        if let Ok(Some(value)) = eval_integer_child(interpreter, &ancestor, "_CCA") {
            return Some(value != 0);
        }
    }
    None
}

fn apply_pci_root_dma_coherency(
    regions: &mut [AcpiPciEcam],
    pci: &AcpiPciNamespace,
) -> Result<(), DriverError> {
    for region in regions {
        let mut declared = pci
            .roots
            .iter()
            .filter(|root| {
                root.segment == region.segment_group
                    && (region.bus_start..=region.bus_end).contains(&root.bus)
            })
            .filter_map(|root| root.dma_coherent);
        let first = declared.next();
        if declared.any(|value| Some(value) != first) {
            return Err(DriverError::Unknown(format!(
                "ACPI PCI roots in segment {} buses {}..={} declare conflicting _CCA values",
                region.segment_group, region.bus_start, region.bus_end
            )));
        }
        region.dma_coherent = first;
    }
    Ok(())
}

fn read_pci_routing_table(
    interpreter: &Interpreter<AcpiHandler>,
    root_path: &str,
) -> Result<Option<PciRoutingTable>, AcpiError> {
    let prt_path = AmlName::from_str(&format!("{root_path}._PRT")).map_err(AcpiError::Aml)?;
    match PciRoutingTable::from_prt_path(prt_path, interpreter) {
        Ok(prt) => Ok(Some(prt)),
        Err(AmlError::ObjectDoesNotExist(_)) | Err(AmlError::LevelDoesNotExist(_)) => Ok(None),
        Err(err) => Err(AcpiError::Aml(err)),
    }
}

fn read_pci_link_routing_table(
    interpreter: &Interpreter<AcpiHandler>,
    root_path: &str,
) -> Result<Option<PciLinkRoutingTable>, AcpiError> {
    let prt_path = AmlName::from_str(&format!("{root_path}._PRT")).map_err(AcpiError::Aml)?;
    match PciLinkRoutingTable::from_prt_path(prt_path, interpreter) {
        Ok(prt) => Ok(Some(prt)),
        Err(AmlError::ObjectDoesNotExist(_)) | Err(AmlError::LevelDoesNotExist(_)) => Ok(None),
        Err(err) => Err(AcpiError::Aml(err)),
    }
}

fn is_pci_root(interpreter: &Interpreter<AcpiHandler>, path: &AmlName) -> bool {
    has_pci_root_id(interpreter, path, "_HID") || has_pci_root_id(interpreter, path, "_CID")
}

fn has_pci_root_id(interpreter: &Interpreter<AcpiHandler>, path: &AmlName, name: &str) -> bool {
    let Ok(Some(value)) = eval_child(interpreter, path, name) else {
        return false;
    };
    object_matches_pci_root_id(&value)
}

fn object_matches_pci_root_id(value: &Object) -> bool {
    match value {
        Object::String(id) => matches!(id.as_str(), "PNP0A03" | "PNP0A08"),
        Object::Integer(id) => {
            let id = decode_eisa_id(*id as u32);
            matches!(id.as_deref(), Some("PNP0A03" | "PNP0A08"))
        }
        Object::Package(values) => values.iter().any(|value| object_matches_pci_root_id(value)),
        _ => false,
    }
}

fn eval_integer_child(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
    name: &str,
) -> Result<Option<u64>, AmlError> {
    eval_child(interpreter, path, name)?
        .map(|value| value.as_integer())
        .transpose()
}

fn eval_child(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
    name: &str,
) -> Result<Option<Rc<Object>>, AmlError> {
    match eval_wrapped_child(interpreter, path, name)? {
        Some(value) => Ok(Some(Rc::new((*value).clone()))),
        None => Ok(None),
    }
}

fn eval_wrapped_child(
    interpreter: &Interpreter<AcpiHandler>,
    path: &AmlName,
    name: &str,
) -> Result<Option<acpi::aml::object::WrappedObject>, AmlError> {
    let child = AmlName::from_str(name)?.resolve(path)?;
    interpreter.evaluate_if_present(child, Vec::new())
}

fn decode_eisa_id(raw: u32) -> Option<String> {
    if raw == 0 {
        return None;
    }
    let bytes = raw.to_le_bytes();
    let chars = [
        ((bytes[0] >> 2) & 0x1f).wrapping_add(b'@'),
        (((bytes[0] & 0x03) << 3) | (bytes[1] >> 5)).wrapping_add(b'@'),
        (bytes[1] & 0x1f).wrapping_add(b'@'),
    ];
    if !chars.iter().all(u8::is_ascii_uppercase) {
        return None;
    }
    Some(format!(
        "{}{}{}{:02X}{:02X}",
        chars[0] as char, chars[1] as char, chars[2] as char, bytes[2], bytes[3]
    ))
}

#[derive(Debug)]
struct PciLinkRoutingTable {
    entries: Vec<PciLinkRoute>,
}

#[derive(Debug)]
struct PciLinkRoute {
    device: u16,
    function: u16,
    pin: Pin,
    link: AmlName,
    source_index: usize,
}

impl PciLinkRoutingTable {
    fn from_prt_path(
        prt_path: AmlName,
        interpreter: &Interpreter<AcpiHandler>,
    ) -> Result<Self, AmlError> {
        let prt = interpreter.evaluate(prt_path.clone(), Vec::new())?;
        let Object::Package(ref entries) = *prt else {
            return Err(AmlError::InvalidOperationOnObject {
                op: acpi::aml::Operation::DecodePrt,
                typ: prt.typ(),
            });
        };

        let mut routes = Vec::new();
        for entry in entries {
            let Object::Package(ref package) = **entry else {
                return Err(AmlError::InvalidOperationOnObject {
                    op: acpi::aml::Operation::DecodePrt,
                    typ: entry.typ(),
                });
            };
            if package.len() != 4 {
                return Err(AmlError::UnexpectedResourceType);
            }

            let Object::Integer(address) = *package[0] else {
                return Err(AmlError::PrtInvalidAddress);
            };
            let entry_device =
                u16::try_from((address >> 16) & 0xffff).map_err(|_| AmlError::PrtInvalidAddress)?;
            let entry_function =
                u16::try_from(address & 0xffff).map_err(|_| AmlError::PrtInvalidAddress)?;
            let entry_pin = match *package[1] {
                Object::Integer(0) => Pin::IntA,
                Object::Integer(1) => Pin::IntB,
                Object::Integer(2) => Pin::IntC,
                Object::Integer(3) => Pin::IntD,
                _ => return Err(AmlError::PrtInvalidPin),
            };
            let source = package[2].clone().unwrap_reference();
            let link = match *source {
                Object::NamePath {
                    ref name,
                    ref scope,
                } => interpreter.namespace.lock().search_for_level(name, scope)?,
                Object::String(ref name) => interpreter
                    .namespace
                    .lock()
                    .search_for_level(&AmlName::from_str(name)?, &prt_path)?,
                Object::Integer(0) => continue,
                _ => return Err(AmlError::PrtInvalidSource),
            };
            let Object::Integer(source_index) = *package[3] else {
                return Err(AmlError::PrtInvalidSource);
            };
            let source_index =
                usize::try_from(source_index).map_err(|_| AmlError::PrtInvalidSource)?;
            routes.push(PciLinkRoute {
                device: entry_device,
                function: entry_function,
                pin: entry_pin,
                link,
                source_index,
            });
        }

        Ok(Self { entries: routes })
    }

    fn route(
        &self,
        device: u16,
        function: u16,
        pin: Pin,
        interpreter: &Interpreter<AcpiHandler>,
        handler: &AcpiHandler,
        allocator: &mut PciLinkAllocator,
    ) -> Result<Option<IrqDescriptor>, AmlError> {
        let Some(route) = self.entries.iter().find(|entry| {
            entry.device == device
                && (entry.function == 0xffff || entry.function == function)
                && entry.pin == pin
        }) else {
            return Ok(None);
        };

        resolve_pci_link_irq(
            interpreter,
            handler,
            allocator,
            &route.link,
            route.source_index,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LinkIrqResourceKind {
    SmallIrq,
    ExtendedIrq,
}

#[derive(Clone, Debug)]
struct LinkIrqResource {
    kind: LinkIrqResourceKind,
    descriptor: IrqDescriptor,
}

struct LinkIrqSelection<'a> {
    resource: &'a LinkIrqResource,
    irq: u32,
    needs_programming: bool,
}

#[derive(Default)]
struct PciLinkAllocator {
    assigned: BTreeMap<String, u32>,
    irq_use_count: BTreeMap<u32, usize>,
}

impl PciLinkAllocator {
    fn assigned_irq(&self, link: &AmlName) -> Option<u32> {
        self.assigned.get(&link.as_string()).copied()
    }

    fn commit(&mut self, link: &AmlName, irq: u32) {
        let key = link.as_string();
        match self.assigned.insert(key, irq) {
            Some(old_irq) if old_irq == irq => return,
            Some(old_irq) => {
                if let Some(count) = self.irq_use_count.get_mut(&old_irq) {
                    *count = count.saturating_sub(1);
                }
            }
            None => {}
        }
        *self.irq_use_count.entry(irq).or_default() += 1;
    }

    fn penalty(&self, irq: u32) -> usize {
        let isa_penalty = match irq {
            0..=2 => usize::MAX / 2,
            3..=8 => 16 * 16 * 16 * 16,
            9..=11 => 0,
            12..=15 => 16 * 16 * 16 * 16 * 16,
            _ => 0,
        };
        isa_penalty + self.irq_use_count.get(&irq).copied().unwrap_or(0) * 16 * 16 * 16
    }
}

fn resolve_pci_link_irq(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    allocator: &mut PciLinkAllocator,
    link: &AmlName,
    source_index: usize,
) -> Result<Option<IrqDescriptor>, AmlError> {
    let current = evaluate_link_irq_resource(interpreter, link, "_CRS", source_index)?;
    let possible = evaluate_link_irq_resource(interpreter, link, "_PRS", source_index)?;
    let Some(selection) = select_pci_link_irq(link, current.as_ref(), possible.as_ref(), allocator)
    else {
        return Ok(None);
    };

    if selection.needs_programming {
        let srs = build_link_srs_buffer(selection.resource, selection.irq)?;
        let srs_path = AmlName::from_str("_SRS")?.resolve(link)?;
        if let Err(err) = interpreter.evaluate(srs_path.clone(), vec![Object::Buffer(srs).wrap()]) {
            if is_buffer_field_to_field_unit_store_gap(&err) {
                let _ = interpreter.namespace.lock().remove_level(srs_path);
                // Current acpi's AML Store path cannot coerce a BufferField into a FieldUnit.
                // SeaBIOS PIRQ link _SRS methods use that exact pattern; program the already
                // decoded link field directly so PCI link allocation still follows _PRS/_SRS.
                program_known_pci_link_field(interpreter, handler, link, selection.irq)?;
            } else {
                let _ = interpreter.namespace.lock().remove_level(srs_path);
                return Err(err);
            }
        }
    }

    allocator.commit(link, selection.irq);
    Ok(Some(selection.resource.descriptor_for_irq(selection.irq)))
}

fn evaluate_link_irq_resource(
    interpreter: &Interpreter<AcpiHandler>,
    link: &AmlName,
    method: &str,
    source_index: usize,
) -> Result<Option<LinkIrqResource>, AmlError> {
    let path = AmlName::from_str(method)?.resolve(link)?;
    let value = match interpreter.evaluate_if_present(path.clone(), Vec::new()) {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(None),
        Err(err) if method == "_CRS" && is_buffer_field_to_field_unit_store_gap(&err) => {
            let _ = interpreter.namespace.lock().remove_level(path);
            return Ok(None);
        }
        Err(err) => {
            let _ = interpreter.namespace.lock().remove_level(path);
            return Err(err);
        }
    };
    let resources = parse_link_irq_resources(&value)?;
    Ok(resources.into_iter().nth(source_index))
}

fn is_buffer_field_to_field_unit_store_gap(err: &AmlError) -> bool {
    matches!(
        err,
        AmlError::ObjectNotOfExpectedType {
            expected: ObjectType::Integer,
            got: ObjectType::BufferField,
        }
    )
}

fn program_known_pci_link_field(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    link: &AmlName,
    irq: u32,
) -> Result<(), AmlError> {
    let Some(field_path) = known_pci_link_irq_field(interpreter, link) else {
        return Err(AmlError::ObjectNotOfExpectedType {
            expected: ObjectType::Integer,
            got: ObjectType::BufferField,
        });
    };
    let field = interpreter.namespace.lock().get(field_path)?.clone();
    let Object::FieldUnit(ref field) = *field else {
        return Err(AmlError::ObjectNotOfExpectedType {
            expected: ObjectType::FieldUnit,
            got: field.typ(),
        });
    };
    write_field_unit(interpreter, handler, field, irq as u64)
}

fn known_pci_link_irq_field(
    interpreter: &Interpreter<AcpiHandler>,
    link: &AmlName,
) -> Option<AmlName> {
    let mut namespace = interpreter.namespace.lock();
    for field in pci_link_irq_field_candidates(link) {
        let path = AmlName::from_str(field).ok()?;
        if namespace.get(path.clone()).is_ok() {
            return Some(path);
        }
    }
    None
}

fn pci_link_irq_field_candidates(link: &AmlName) -> &'static [&'static str] {
    match link.as_string().rsplit('.').next().unwrap_or_default() {
        "LNKA" => &["\\_SB.PRQA", "\\_SB.PRQ0"],
        "LNKB" => &["\\_SB.PRQB", "\\_SB.PRQ1"],
        "LNKC" => &["\\_SB.PRQC", "\\_SB.PRQ2"],
        "LNKD" => &["\\_SB.PRQD", "\\_SB.PRQ3"],
        "LNKE" => &["\\_SB.PRQE"],
        "LNKF" => &["\\_SB.PRQF"],
        "LNKG" => &["\\_SB.PRQG"],
        "LNKH" => &["\\_SB.PRQH"],
        _ => &[],
    }
}

fn write_field_unit(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    field: &FieldUnit,
    value: u64,
) -> Result<(), AmlError> {
    let access_width_bits = field.flags.access_type_bytes()? * 8;
    let FieldUnitKind::Normal { ref region } = field.kind else {
        return Err(AmlError::LibUnimplemented);
    };
    let Object::OpRegion(ref region) = **region else {
        return Err(AmlError::ObjectNotOfExpectedType {
            expected: ObjectType::OpRegion,
            got: region.typ(),
        });
    };

    let value_bytes = value.to_le_bytes();
    let native_accesses =
        (field.bit_length + (field.bit_index % access_width_bits)).div_ceil(access_width_bits);
    let mut written_so_far = 0;

    for i in 0..native_accesses {
        let aligned_bit = align_down(field.bit_index + i * access_width_bits, access_width_bits);
        let dst_index = if i == 0 {
            field.bit_index % access_width_bits
        } else {
            0
        };
        let remaining = field.bit_length - written_so_far;
        let length = if i == 0 {
            usize::min(
                remaining,
                access_width_bits - (field.bit_index % access_width_bits),
            )
        } else {
            usize::min(remaining, access_width_bits)
        };

        let mut bytes = if dst_index > 0 || remaining < access_width_bits {
            match field.flags.update_rule() {
                FieldUpdateRule::Preserve => read_native_region(
                    interpreter,
                    handler,
                    region,
                    aligned_bit / 8,
                    access_width_bits / 8,
                )?
                .to_le_bytes(),
                FieldUpdateRule::WriteAsOnes => [0xff; 8],
                FieldUpdateRule::WriteAsZeros => [0; 8],
            }
        } else {
            [0; 8]
        };

        copy_bits(&value_bytes, written_so_far, &mut bytes, dst_index, length);
        write_native_region(
            interpreter,
            handler,
            region,
            aligned_bit / 8,
            access_width_bits / 8,
            u64::from_le_bytes(bytes),
        )?;
        written_so_far += length;
    }

    Ok(())
}

fn read_native_region(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    region: &OpRegion,
    offset: usize,
    length: usize,
) -> Result<u64, AmlError> {
    match region.space {
        RegionSpace::SystemMemory => {
            let address = region.base as usize + offset;
            match length {
                1 => Ok(u64::from(handler.read_u8(address))),
                2 => Ok(u64::from(handler.read_u16(address))),
                4 => Ok(u64::from(handler.read_u32(address))),
                8 => Ok(handler.read_u64(address)),
                _ => Err(AmlError::InvalidFieldFlags),
            }
        }
        RegionSpace::SystemIO => {
            let address = region.base as u16 + offset as u16;
            match length {
                1 => Ok(u64::from(handler.read_io_u8(address))),
                2 => Ok(u64::from(handler.read_io_u16(address))),
                4 => Ok(u64::from(handler.read_io_u32(address))),
                _ => Err(AmlError::InvalidFieldFlags),
            }
        }
        RegionSpace::PciConfig => {
            let address = pci_address_for_region(interpreter, region)?;
            let offset = region.base as u16 + offset as u16;
            match length {
                1 => Ok(u64::from(handler.read_pci_u8(address, offset))),
                2 => Ok(u64::from(handler.read_pci_u16(address, offset))),
                4 => Ok(u64::from(handler.read_pci_u32(address, offset))),
                _ => Err(AmlError::InvalidFieldFlags),
            }
        }
        _ => Err(AmlError::NoHandlerForRegionAccess(region.space)),
    }
}

fn write_native_region(
    interpreter: &Interpreter<AcpiHandler>,
    handler: &AcpiHandler,
    region: &OpRegion,
    offset: usize,
    length: usize,
    value: u64,
) -> Result<(), AmlError> {
    match region.space {
        RegionSpace::SystemMemory => {
            let address = region.base as usize + offset;
            match length {
                1 => handler.write_u8(address, value as u8),
                2 => handler.write_u16(address, value as u16),
                4 => handler.write_u32(address, value as u32),
                8 => handler.write_u64(address, value),
                _ => return Err(AmlError::InvalidFieldFlags),
            }
            Ok(())
        }
        RegionSpace::SystemIO => {
            let address = region.base as u16 + offset as u16;
            match length {
                1 => handler.write_io_u8(address, value as u8),
                2 => handler.write_io_u16(address, value as u16),
                4 => handler.write_io_u32(address, value as u32),
                _ => return Err(AmlError::InvalidFieldFlags),
            }
            Ok(())
        }
        RegionSpace::PciConfig => {
            let address = pci_address_for_region(interpreter, region)?;
            let offset = region.base as u16 + offset as u16;
            match length {
                1 => handler.write_pci_u8(address, offset, value as u8),
                2 => handler.write_pci_u16(address, offset, value as u16),
                4 => handler.write_pci_u32(address, offset, value as u32),
                _ => return Err(AmlError::InvalidFieldFlags),
            }
            Ok(())
        }
        _ => Err(AmlError::NoHandlerForRegionAccess(region.space)),
    }
}

fn pci_address_for_region(
    interpreter: &Interpreter<AcpiHandler>,
    region: &OpRegion,
) -> Result<acpi::PciAddress, AmlError> {
    let path = &region.parent_device_path;
    let segment = eval_integer_child(interpreter, path, "_SEG")?.unwrap_or(0) as u16;
    let bus = eval_integer_child(interpreter, path, "_BBN")?.unwrap_or(0) as u8;
    let address = eval_integer_child(interpreter, path, "_ADR")?.unwrap_or(0);
    Ok(acpi::PciAddress::new(
        segment,
        bus,
        ((address >> 16) & 0xff) as u8,
        (address & 0xff) as u8,
    ))
}

fn copy_bits(src: &[u8], src_offset: usize, dst: &mut [u8], dst_offset: usize, length: usize) {
    for bit in 0..length {
        let src_bit = src_offset + bit;
        let dst_bit = dst_offset + bit;
        let is_set = src[src_bit / 8] & (1 << (src_bit % 8)) != 0;
        if is_set {
            dst[dst_bit / 8] |= 1 << (dst_bit % 8);
        } else {
            dst[dst_bit / 8] &= !(1 << (dst_bit % 8));
        }
    }
}

fn align_down(value: usize, align: usize) -> usize {
    assert!(align.is_power_of_two());
    value & !(align - 1)
}

fn parse_link_irq_resources(
    value: &acpi::aml::object::WrappedObject,
) -> Result<Vec<LinkIrqResource>, AmlError> {
    let Object::Buffer(ref bytes) = **value else {
        return Err(AmlError::InvalidOperationOnObject {
            op: acpi::aml::Operation::ParseResource,
            typ: value.typ(),
        });
    };

    let mut resources = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        if rest[0] & 0x80 != 0 {
            if rest.len() < 3 {
                return Err(AmlError::InvalidResourceDescriptor);
            }
            let length = usize::from(u16::from_le_bytes([rest[1], rest[2]]));
            if rest.len() < length + 3 {
                return Err(AmlError::InvalidResourceDescriptor);
            }
            let descriptor = &rest[..length + 3];
            if rest[0] & 0x7f == 0x09 {
                resources.push(parse_extended_irq_resource(descriptor)?);
            }
            rest = &rest[length + 3..];
        } else {
            let length = usize::from(rest[0] & 0b111);
            if rest.len() < length + 1 {
                return Err(AmlError::InvalidResourceDescriptor);
            }
            let descriptor = &rest[..length + 1];
            match (rest[0] >> 3) & 0x0f {
                0x04 => resources.push(parse_small_irq_resource(descriptor)?),
                0x0f => break,
                _ => {}
            }
            rest = &rest[length + 1..];
        }
    }
    Ok(resources)
}

fn parse_extended_irq_resource(bytes: &[u8]) -> Result<LinkIrqResource, AmlError> {
    if bytes.len() < 5 {
        return Err(AmlError::InvalidResourceDescriptor);
    }
    let count = usize::from(bytes[4]);
    if bytes.len() < 5 + count * 4 {
        return Err(AmlError::InvalidResourceDescriptor);
    }

    let mut irqs = Irqs::new();
    for idx in 0..count {
        let start = 5 + idx * 4;
        irqs.push(u32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]));
    }

    Ok(LinkIrqResource {
        kind: LinkIrqResourceKind::ExtendedIrq,
        descriptor: IrqDescriptor {
            is_consumer: bytes[3] & 0b0000_0001 != 0,
            trigger: if bytes[3] & 0b0000_0010 != 0 {
                InterruptTrigger::Edge
            } else {
                InterruptTrigger::Level
            },
            polarity: if bytes[3] & 0b0000_0100 != 0 {
                InterruptPolarity::ActiveLow
            } else {
                InterruptPolarity::ActiveHigh
            },
            is_shared: bytes[3] & 0b0000_1000 != 0,
            is_wake_capable: bytes[3] & 0b0001_0000 != 0,
            irqs,
        },
    })
}

fn parse_small_irq_resource(bytes: &[u8]) -> Result<LinkIrqResource, AmlError> {
    if bytes.len() != 3 && bytes.len() != 4 {
        return Err(AmlError::InvalidResourceDescriptor);
    }

    let mask = u16::from_le_bytes([bytes[1], bytes[2]]);
    let mut irqs = Irqs::new();
    for irq in 0..16 {
        if mask & (1 << irq) != 0 {
            irqs.push(irq);
        }
    }

    let (trigger, polarity, is_shared, is_wake_capable) = if bytes.len() == 4 {
        (
            if bytes[3] & 0b0000_0001 != 0 {
                InterruptTrigger::Edge
            } else {
                InterruptTrigger::Level
            },
            if bytes[3] & 0b0000_1000 != 0 {
                InterruptPolarity::ActiveLow
            } else {
                InterruptPolarity::ActiveHigh
            },
            bytes[3] & 0b0001_0000 != 0,
            bytes[3] & 0b0010_0000 != 0,
        )
    } else {
        (
            InterruptTrigger::Edge,
            InterruptPolarity::ActiveHigh,
            false,
            false,
        )
    };

    Ok(LinkIrqResource {
        kind: LinkIrqResourceKind::SmallIrq,
        descriptor: IrqDescriptor {
            is_consumer: false,
            trigger,
            polarity,
            is_shared,
            is_wake_capable,
            irqs,
        },
    })
}

fn select_pci_link_irq<'a>(
    link: &AmlName,
    current: Option<&'a LinkIrqResource>,
    possible: Option<&'a LinkIrqResource>,
    allocator: &PciLinkAllocator,
) -> Option<LinkIrqSelection<'a>> {
    if let Some(irq) = allocator.assigned_irq(link) {
        let resource = possible
            .filter(|possible| possible.descriptor.irqs.contains(&irq))
            .or(current.filter(|current| current.descriptor.irqs.contains(&irq)))?;
        return Some(LinkIrqSelection {
            resource,
            irq,
            needs_programming: current
                .is_none_or(|current| pci_irq_descriptor_gsi(&current.descriptor) != Some(irq)),
        });
    }

    if let Some(current) = current
        && let Some(irq) = pci_irq_descriptor_gsi(&current.descriptor).filter(|irq| *irq != 0)
        && possible.is_none_or(|possible| possible.descriptor.irqs.contains(&irq))
    {
        return Some(LinkIrqSelection {
            resource: possible.unwrap_or(current),
            irq,
            needs_programming: false,
        });
    }

    let possible = possible?;
    let irq = preferred_pci_link_irq(&possible.descriptor.irqs, allocator)?;
    Some(LinkIrqSelection {
        resource: possible,
        irq,
        needs_programming: true,
    })
}

fn preferred_pci_link_irq(irqs: &[u32], allocator: &PciLinkAllocator) -> Option<u32> {
    irqs.iter()
        .copied()
        .filter(|irq| *irq != 0)
        .min_by_key(|irq| (allocator.penalty(*irq), link_irq_tiebreaker(*irq)))
}

fn link_irq_tiebreaker(irq: u32) -> usize {
    match irq {
        10 => 0,
        11 => 1,
        9 => 2,
        16.. => 3 + irq as usize,
        _ => 1024 + irq as usize,
    }
}

fn build_link_srs_buffer(resource: &LinkIrqResource, irq: u32) -> Result<Vec<u8>, AmlError> {
    match resource.kind {
        LinkIrqResourceKind::ExtendedIrq => {
            let mut buffer = Vec::new();
            buffer.extend_from_slice(&[
                0x89,
                0x06,
                0x00,
                extended_irq_flags(&resource.descriptor),
                1,
            ]);
            buffer.extend_from_slice(&irq.to_le_bytes());
            buffer.extend_from_slice(&[0x79, 0x00]);
            Ok(buffer)
        }
        LinkIrqResourceKind::SmallIrq => {
            if irq >= 16 {
                return Err(AmlError::InvalidResourceDescriptor);
            }
            let mask = 1u16 << irq;
            let mut buffer = Vec::new();
            buffer.push((0x04 << 3) | 3);
            buffer.extend_from_slice(&mask.to_le_bytes());
            buffer.push(small_irq_flags(&resource.descriptor));
            buffer.extend_from_slice(&[0x79, 0x00]);
            Ok(buffer)
        }
    }
}

impl LinkIrqResource {
    fn descriptor_for_irq(&self, irq: u32) -> IrqDescriptor {
        let mut descriptor = self.descriptor.clone();
        descriptor.irqs = Irqs::from_buf([irq]);
        descriptor
    }
}

fn extended_irq_flags(descriptor: &IrqDescriptor) -> u8 {
    let mut flags = 0;
    if descriptor.is_consumer {
        flags |= 1 << 0;
    }
    if descriptor.trigger == InterruptTrigger::Edge {
        flags |= 1 << 1;
    }
    if descriptor.polarity == InterruptPolarity::ActiveLow {
        flags |= 1 << 2;
    }
    if descriptor.is_shared {
        flags |= 1 << 3;
    }
    if descriptor.is_wake_capable {
        flags |= 1 << 4;
    }
    flags
}

fn small_irq_flags(descriptor: &IrqDescriptor) -> u8 {
    let mut flags = 0;
    if descriptor.trigger == InterruptTrigger::Edge {
        flags |= 1 << 0;
    }
    if descriptor.polarity == InterruptPolarity::ActiveLow {
        flags |= 1 << 3;
    }
    if descriptor.is_shared {
        flags |= 1 << 4;
    }
    if descriptor.is_wake_capable {
        flags |= 1 << 5;
    }
    flags
}

fn acpi_pin(interrupt_pin: u8) -> Result<Pin, OnProbeError> {
    match interrupt_pin {
        1 => Ok(Pin::IntA),
        2 => Ok(Pin::IntB),
        3 => Ok(Pin::IntC),
        4 => Ok(Pin::IntD),
        _ => Err(OnProbeError::other(format!(
            "invalid PCI interrupt pin {interrupt_pin}"
        ))),
    }
}

/// PCI routing requires one selected IRQ, never a list of possible choices.
fn pci_irq_descriptor_gsi(descriptor: &IrqDescriptor) -> Option<u32> {
    match descriptor.irqs.as_slice() {
        [irq] => Some(*irq),
        _ => None,
    }
}

fn route_with_irq_descriptor_flags(
    route: AcpiGsiRoute,
    descriptor: &IrqDescriptor,
) -> AcpiGsiRoute {
    AcpiGsiRoute {
        trigger: irq_trigger(descriptor.trigger),
        polarity: irq_polarity(descriptor.polarity),
        ..route
    }
}

fn irq_trigger(trigger: acpi::aml::resource::InterruptTrigger) -> AcpiIrqTrigger {
    match trigger {
        acpi::aml::resource::InterruptTrigger::Edge => AcpiIrqTrigger::Edge,
        acpi::aml::resource::InterruptTrigger::Level => AcpiIrqTrigger::Level,
    }
}

fn irq_polarity(polarity: acpi::aml::resource::InterruptPolarity) -> AcpiIrqPolarity {
    match polarity {
        acpi::aml::resource::InterruptPolarity::ActiveHigh => AcpiIrqPolarity::ActiveHigh,
        acpi::aml::resource::InterruptPolarity::ActiveLow => AcpiIrqPolarity::ActiveLow,
    }
}

/// Converts an ACPI interrupt trigger mode to rdrive's IRQ trigger type.
///
/// Reserved or unknown modes default to [`AcpiIrqTrigger::Level`].
pub fn acpi_trigger(trigger: TriggerMode) -> AcpiIrqTrigger {
    match trigger {
        TriggerMode::Edge => AcpiIrqTrigger::Edge,
        TriggerMode::Level => AcpiIrqTrigger::Level,
        _ => AcpiIrqTrigger::Level,
    }
}

/// Converts an ACPI interrupt polarity to rdrive's IRQ polarity type.
///
/// Reserved or unknown modes default to [`AcpiIrqPolarity::ActiveLow`].
pub fn acpi_polarity(polarity: Polarity) -> AcpiIrqPolarity {
    match polarity {
        Polarity::ActiveHigh => AcpiIrqPolarity::ActiveHigh,
        Polarity::ActiveLow => AcpiIrqPolarity::ActiveLow,
        _ => AcpiIrqPolarity::ActiveLow,
    }
}

#[cfg(test)]
mod tests {
    mod dma_config;
    mod pci_config;

    use alloc::{
        string::{String, ToString},
        sync::Arc,
        vec::Vec,
    };
    use core::str::FromStr;

    use acpi::{
        address::{AddressSpace, GenericAddress},
        aml::{
            Interpreter,
            namespace::{AmlName, NamespaceLevelKind},
            object::Object,
            pci_routing::IrqDescriptor,
            resource::{InterruptPolarity, InterruptTrigger, Irqs},
        },
        registers::{FixedRegisters, Pm1ControlRegisterBlock, Pm1EventRegisterBlock},
    };

    use super::{
        AcpiGsiController, AcpiHandler, AcpiId, AcpiIoApic, AcpiIrqPolarity, AcpiIrqTrigger,
        AcpiPciEcam, AcpiPciNamespace, AcpiPciRoot, AcpiResourceRange, AcpiRoot, AcpiRouting,
        LinkIrqResource, LinkIrqResourceKind, PciLinkAllocator, RawSpinLock, System,
        apply_pci_root_dma_coherency, inherited_device_cca,
        is_buffer_field_to_field_unit_store_gap, pci_irq_descriptor_gsi,
        pci_link_irq_field_candidates, route_with_irq_descriptor_flags, select_pci_link_irq,
    };
    use crate::register::{DriverRegister, ProbeKind, ProbeLevel, ProbePriority};

    #[expect(
        clippy::arc_with_non_send_sync,
        reason = "acpi::Interpreter requires Arc even for this single-threaded test handler"
    )]
    fn test_fixed_registers(handler: &AcpiHandler) -> Arc<FixedRegisters<AcpiHandler>> {
        let event_gas = GenericAddress {
            address_space: AddressSpace::SystemIo,
            bit_width: 16,
            bit_offset: 0,
            access_size: 2,
            address: 0x1000,
        };
        let event_enable_gas = GenericAddress {
            address: 0x1002,
            ..event_gas
        };
        let control_gas = GenericAddress {
            address_space: AddressSpace::SystemIo,
            bit_width: 16,
            bit_offset: 0,
            access_size: 2,
            address: 0x1004,
        };
        Arc::new(FixedRegisters {
            pm1_event_registers: Pm1EventRegisterBlock {
                pm1_event_length: 4,
                // SAFETY: These distinct 16-bit port ranges model the two
                // halves of the four-byte PM1 event block in this test handler.
                pm1a_sts: unsafe {
                    acpi::address::MappedGas::map_gas(event_gas, handler.clone()).unwrap()
                },
                pm1a_en: unsafe {
                    acpi::address::MappedGas::map_gas(event_enable_gas, handler.clone()).unwrap()
                },
                pm1b_sts: None,
                pm1b_en: None,
            },
            pm1_control_registers: Pm1ControlRegisterBlock {
                pm1a: unsafe {
                    acpi::address::MappedGas::map_gas(control_gas, handler.clone()).unwrap()
                },
                pm1b: None,
            },
        })
    }

    #[test]
    fn aml_tables_load_in_order_and_stop_on_error() {
        let table_bytes = |aml: &[u8]| {
            let mut bytes = vec![0; core::mem::size_of::<acpi::sdt::SdtHeader>()];
            bytes.extend_from_slice(aml);
            bytes
        };
        let first = table_bytes(&[0x08, b'O', b'U', b'T', b'0', 0x01]);
        let malformed = table_bytes(&[0xfe]);
        let last = table_bytes(&[0x08, b'L', b'A', b'T', b'E', 0x01]);
        let descriptor = |bytes: &[u8]| acpi::AmlTable {
            phys_address: bytes.as_ptr() as usize,
            length: bytes.len().try_into().unwrap(),
            revision: 2,
        };
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let interpreter =
            Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
        let expected = interpreter.load_table(&[0xfe]).unwrap_err();
        // SAFETY: The initialized buffers are immutable and remain allocated
        // until after the interpreter drops. Identity mapping borrows them.
        let result = unsafe {
            super::load_aml_tables(
                &interpreter,
                &handler,
                [
                    descriptor(&first),
                    descriptor(&malformed),
                    descriptor(&last),
                ],
            )
        };
        assert!(matches!(
            result,
            Err(crate::error::DriverError::Unknown(message))
                if message == format!("{:?}", acpi::AcpiError::Aml(expected))
        ));
        let value = interpreter
            .evaluate(AmlName::from_str("\\OUT0").unwrap(), Vec::new())
            .unwrap();
        assert!(matches!(*value, Object::Integer(1)));
        assert!(
            interpreter
                .evaluate(AmlName::from_str("\\LATE").unwrap(), Vec::new())
                .is_err()
        );

        // A truncated header is rejected before mapping or executing its AML.
        let mut short = descriptor(&last);
        short.length = core::mem::size_of::<acpi::sdt::SdtHeader>() as u32 - 1;
        // SAFETY: `last` remains immutable and outlives the interpreter.
        assert!(matches!(
            unsafe { super::load_aml_tables(&interpreter, &handler, [short]) },
            Err(crate::error::DriverError::Unsupported(
                "invalid AML table range"
            ))
        ));
    }

    #[test]
    #[should_panic(expected = "Fatal AML error")]
    fn aml_fatal_stops_execution() {
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let interpreter =
            Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
        // Fatal (type 1, code 2, argument One) must not inherit a log-only handler.
        let _ = interpreter.load_table(&[0x5b, 0x32, 0x01, 0x02, 0x00, 0x00, 0x00, 0x01]);
    }

    fn interpreter_with_devices(handler: AcpiHandler) -> Interpreter<AcpiHandler> {
        let interpreter =
            Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
        {
            let mut namespace = interpreter.namespace.lock();
            let pnp = AmlName::from_str("\\_SB.RTC0").unwrap();
            namespace
                .add_level(pnp.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_HID").unwrap().resolve(&pnp).unwrap(),
                    Object::Integer(0x000b_d041).wrap(),
                )
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CRS").unwrap().resolve(&pnp).unwrap(),
                    Object::Buffer(Vec::from([
                        0x47, 0x01, 0x70, 0x00, 0x70, 0x00, 0x01, 0x08, 0x22, 0x00, 0x01, 0x79,
                        0x00,
                    ]))
                    .wrap(),
                )
                .unwrap();

            let loon = AmlName::from_str("\\_SB.LRTC").unwrap();
            namespace
                .add_level(loon.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_HID").unwrap().resolve(&loon).unwrap(),
                    Object::String(String::from("LOON0001")).wrap(),
                )
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CRS").unwrap().resolve(&loon).unwrap(),
                    Object::Buffer(Vec::from([
                        0x86, 0x09, 0x00, 0x01, 0x00, 0x01, 0x0d, 0x10, 0x00, 0x01, 0x00, 0x00,
                        0x79, 0x00,
                    ]))
                    .wrap(),
                )
                .unwrap();
        }
        interpreter
    }

    fn test_system() -> System {
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });
        System {
            ecam_regions: Vec::new(),
            routing,
            interpreter: Some(interpreter_with_devices(handler.clone())),
            handler,
            pci: None,
            pci_error: None,
            dma_remap: Ok(Default::default()),
            probed_names: RawSpinLock::new_initialized(alloc::collections::BTreeSet::new()),
            populated_paths: RawSpinLock::new_initialized(alloc::collections::BTreeMap::new()),
            populated_resources: RawSpinLock::new_initialized(alloc::collections::BTreeMap::new()),
        }
    }

    static LAST_PATH: RawSpinLock<Option<String>> = RawSpinLock::new(None);

    fn probe_rtc(probe: super::ProbeAcpi<'_>) -> Result<(), crate::probe::OnProbeError> {
        let info = probe.info();
        assert_eq!(info.hid(), Some("PNP0B00"));
        assert_eq!(
            info.io_ranges(),
            &[AcpiResourceRange {
                base: 0x70,
                size: 8,
            }]
        );
        assert_eq!(
            info.irq_routes()
                .iter()
                .map(|route| route.gsi)
                .collect::<Vec<_>>(),
            Vec::from([8])
        );
        *LAST_PATH.lock() = Some(info.path.to_string());
        Ok(())
    }

    static RTC_REGISTER: DriverRegister = DriverRegister {
        name: "test acpi rtc",
        level: ProbeLevel::PostKernel,
        priority: ProbePriority::DEFAULT,
        probe_kinds: &[ProbeKind::Acpi {
            ids: &[AcpiId {
                hid: "PNP0B00",
                cids: &[],
            }],
            on_probe: probe_rtc,
        }],
    };

    #[test]
    fn acpi_probe_matches_namespace_device_and_exposes_io_and_irq_resources() {
        let system = test_system();

        let results = system.probe_register(&RTC_REGISTER).unwrap();

        assert_eq!(results.len(), 1);
        assert!(results.into_iter().all(|result| result.is_ok()));
        assert_eq!(LAST_PATH.lock().as_deref(), Some("\\_SB_.RTC0"));
    }

    #[test]
    fn acpi_info_exposes_loongson_memory_resource() {
        let system = test_system();
        let info = system
            .device_infos_for_ids(&[AcpiId {
                hid: "LOON0001",
                cids: &[],
            }])
            .unwrap()
            .into_iter()
            .next()
            .expect("LOON0001 device should be discovered");

        assert_eq!(info.hid.as_deref(), Some("LOON0001"));
        assert_eq!(
            info.memory_ranges.as_slice(),
            &[AcpiResourceRange {
                base: 0x100d_0100,
                size: 0x100,
            }]
        );
    }

    #[test]
    fn acpi_resources_preserve_irq_lists_and_resource_flags() {
        let mut system = test_system();
        super::loongarch64::add_test_routing(&mut system.routing);
        let interpreter = system.interpreter.as_ref().unwrap();
        let path = AmlName::from_str("\\_SB.IRQ0").unwrap();
        // FixedMemory32, five Extended IRQ numbers, one UART IRQ, Small IRQ
        // {4, 10}, and EndTag. The list order is deliberately not sorted.
        let mut bytes = Vec::from([
            0x86, 0x09, 0x00, 0x01, 0x00, 0x40, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x89, 0x16,
            0x00, 0x01, 0x05,
        ]);
        for irq in [124u32, 125, 126, 127, 123] {
            bytes.extend_from_slice(&irq.to_le_bytes());
        }
        bytes.extend_from_slice(&[
            0x89, 0x06, 0x00, 0x09, 0x01, 26, 0, 0, 0, 0x23, 0x10, 0x04, 0x01, 0x79, 0x00,
        ]);
        {
            let mut namespace = interpreter.namespace.lock();
            namespace
                .add_level(path.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CRS").unwrap().resolve(&path).unwrap(),
                    Object::Buffer(bytes).wrap(),
                )
                .unwrap();
        }
        let resources = super::read_device_resources(interpreter, &path, &system.routing).unwrap();
        assert_eq!(
            resources.memory_ranges,
            [AcpiResourceRange {
                base: 0x4000,
                size: 8
            }]
        );
        assert_eq!(
            resources
                .irq_routes
                .iter()
                .map(|route| route.gsi)
                .collect::<Vec<_>>(),
            [124, 125, 126, 127, 123, 26, 4, 10]
        );
        for route in &resources.irq_routes[..6] {
            assert_eq!(route.trigger, AcpiIrqTrigger::Level);
            assert_eq!(route.polarity, AcpiIrqPolarity::ActiveHigh);
        }
        let uart = resources.irq_routes[5];
        assert_eq!(uart.controller, AcpiGsiController::LioPic);
        assert_eq!(uart.controller_address, 0x2000);
        assert_eq!(uart.controller_input, 10);
        assert_eq!(uart.vector, 2);
        for route in &resources.irq_routes[6..] {
            assert_eq!(route.trigger, AcpiIrqTrigger::Edge);
            assert_eq!(route.polarity, AcpiIrqPolarity::ActiveHigh);
        }
    }

    #[test]
    fn acpi_eisa_integer_ids_decode_to_hid_strings() {
        assert_eq!(
            super::decode_eisa_id(0x000b_d041).as_deref(),
            Some("PNP0B00")
        );
        assert_eq!(
            super::decode_eisa_id(0x030a_d041).as_deref(),
            Some("PNP0A03")
        );
        assert_eq!(
            super::decode_eisa_id(0x080a_d041).as_deref(),
            Some("PNP0A08")
        );
    }

    #[test]
    fn acpi_ecam_coherency_comes_from_matching_pci_root_cca() {
        let mut regions = [AcpiPciEcam {
            segment_group: 0,
            bus_start: 0,
            bus_end: 0xff,
            base_address: 0x3000_0000,
            layout: super::ConfigSpaceLayout::Ecam,
            dma_coherent: None,
        }];
        let pci = AcpiPciNamespace {
            link_allocator: RawSpinLock::new_initialized(PciLinkAllocator::default()),
            roots: vec![AcpiPciRoot {
                segment: 0,
                bus: 0,
                bus_ranges: Vec::new(),
                path: String::from("\\\\_SB.PCI0"),
                dma_coherent: Some(true),
                prt: None,
                link_prt: None,
            }],
        };

        apply_pci_root_dma_coherency(&mut regions, &pci).unwrap();

        assert_eq!(regions[0].dma_coherent, Some(true));
    }

    #[test]
    fn acpi_ecam_rejects_conflicting_root_cca_values() {
        let mut regions = [AcpiPciEcam {
            segment_group: 0,
            bus_start: 0,
            bus_end: 0xff,
            base_address: 0x3000_0000,
            layout: super::ConfigSpaceLayout::Ecam,
            dma_coherent: None,
        }];
        let root = |bus, dma_coherent| AcpiPciRoot {
            segment: 0,
            bus,
            bus_ranges: Vec::new(),
            path: format!("\\\\_SB.PC{bus:02x}"),
            dma_coherent: Some(dma_coherent),
            prt: None,
            link_prt: None,
        };
        let pci = AcpiPciNamespace {
            link_allocator: RawSpinLock::new_initialized(PciLinkAllocator::default()),
            roots: vec![root(0, true), root(0x80, false)],
        };

        assert!(apply_pci_root_dma_coherency(&mut regions, &pci).is_err());
    }

    #[test]
    fn acpi_cca_uses_first_declaring_device_ancestor() {
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let interpreter =
            Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
        let parent = AmlName::from_str("\\_SB.DEV0").unwrap();
        let child = AmlName::from_str("\\_SB.DEV0.PCI0").unwrap();
        {
            let mut namespace = interpreter.namespace.lock();
            namespace
                .add_level(parent.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .add_level(child.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CCA").unwrap().resolve(&parent).unwrap(),
                    Object::Integer(0).wrap(),
                )
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CCA").unwrap().resolve(&child).unwrap(),
                    Object::Integer(1).wrap(),
                )
                .unwrap();
        }

        assert_eq!(
            inherited_device_cca(&interpreter, &child, &[parent, child.clone()]),
            Some(false)
        );
    }

    #[test]
    fn acpi_cca_without_a_declaring_device_remains_unspecified() {
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let interpreter =
            Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
        let device = AmlName::from_str("\\_SB.DEV0").unwrap();
        interpreter
            .namespace
            .lock()
            .add_level(device.clone(), NamespaceLevelKind::Device)
            .unwrap();

        assert_eq!(
            inherited_device_cca(&interpreter, &device, core::slice::from_ref(&device)),
            None
        );
    }

    #[test]
    fn pci_link_irq_can_route_to_legacy_ioapic_gsi() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });

        let descriptor = IrqDescriptor {
            is_consumer: false,
            trigger: InterruptTrigger::Level,
            polarity: InterruptPolarity::ActiveLow,
            is_shared: true,
            is_wake_capable: false,
            irqs: Irqs::from_buf([10]),
        };
        let gsi = pci_irq_descriptor_gsi(&descriptor).unwrap();

        assert_eq!(gsi, 10);
        let route = routing
            .resolve_gsi(gsi)
            .expect("IOAPIC routes the legacy GSI from the ACPI PCI link");
        assert_eq!(route.gsi, 10);
        assert_eq!(route.controller_input, 10);
    }

    #[test]
    fn pci_link_descriptor_reports_selected_power_of_two_gsi_directly() {
        let resource = LinkIrqResource {
            kind: LinkIrqResourceKind::SmallIrq,
            descriptor: IrqDescriptor {
                is_consumer: false,
                trigger: InterruptTrigger::Level,
                polarity: InterruptPolarity::ActiveLow,
                is_shared: true,
                is_wake_capable: false,
                irqs: Irqs::from_buf([4]),
            },
        };

        let descriptor = resource.descriptor_for_irq(4);
        assert_eq!(descriptor.irqs.as_slice(), &[4]);
        assert_eq!(pci_irq_descriptor_gsi(&descriptor), Some(4));
    }

    #[test]
    fn pci_link_irq_selects_prs_when_crs_is_unassigned() {
        let current = LinkIrqResource {
            kind: LinkIrqResourceKind::ExtendedIrq,
            descriptor: IrqDescriptor {
                is_consumer: true,
                trigger: InterruptTrigger::Level,
                polarity: InterruptPolarity::ActiveHigh,
                is_shared: true,
                is_wake_capable: false,
                irqs: Irqs::from_buf([0]),
            },
        };
        let possible = LinkIrqResource {
            kind: LinkIrqResourceKind::ExtendedIrq,
            descriptor: IrqDescriptor {
                is_consumer: true,
                trigger: InterruptTrigger::Level,
                polarity: InterruptPolarity::ActiveHigh,
                is_shared: true,
                is_wake_capable: false,
                irqs: [5, 10, 11].into_iter().collect(),
            },
        };

        let link = "\\_SB.LNKA".parse().unwrap();
        let allocator = PciLinkAllocator::default();
        let selection = select_pci_link_irq(&link, Some(&current), Some(&possible), &allocator)
            .expect("possible IRQs should allocate a PCI link");

        assert_eq!(selection.irq, 10);
        assert!(selection.needs_programming);
        assert_eq!(selection.resource.descriptor.irqs.as_slice(), &[5, 10, 11]);
        // A candidate list in _CRS is not an already selected interrupt.
        assert!(select_pci_link_irq(&link, Some(&possible), None, &allocator).is_none());
        let selection =
            select_pci_link_irq(&link, Some(&possible), Some(&possible), &allocator).unwrap();
        assert!(selection.needs_programming);
        assert_eq!(selection.irq, 10);
        assert_eq!(
            selection
                .resource
                .descriptor_for_irq(selection.irq)
                .irqs
                .as_slice(),
            &[10]
        );
    }

    #[test]
    fn pci_link_irq_allocator_spreads_unassigned_links() {
        let possible = LinkIrqResource {
            kind: LinkIrqResourceKind::ExtendedIrq,
            descriptor: IrqDescriptor {
                is_consumer: true,
                trigger: InterruptTrigger::Level,
                polarity: InterruptPolarity::ActiveHigh,
                is_shared: true,
                is_wake_capable: false,
                irqs: [5, 10, 11].into_iter().collect(),
            },
        };
        let first = "\\_SB.LNKA".parse().unwrap();
        let second = "\\_SB.LNKB".parse().unwrap();
        let mut allocator = PciLinkAllocator::default();

        let first_selection = select_pci_link_irq(&first, None, Some(&possible), &allocator)
            .expect("first link should allocate");
        assert_eq!(first_selection.irq, 10);
        allocator.commit(&first, first_selection.irq);

        let second_selection = select_pci_link_irq(&second, None, Some(&possible), &allocator)
            .expect("second link should allocate");
        assert_eq!(second_selection.irq, 11);
    }

    #[test]
    fn pci_link_sources_resolve_package_names_and_preserve_irq_allocation() {
        let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
        let interpreter = interpreter_with_devices(handler.clone());
        let root = AmlName::from_str("\\_SB.PCI0").unwrap();
        let prt_path = AmlName::from_str("_PRT").unwrap().resolve(&root).unwrap();
        let link = AmlName::from_str("\\_SB.LNKA").unwrap();
        {
            let mut namespace = interpreter.namespace.lock();
            namespace
                .add_level(root.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .add_level(link.clone(), NamespaceLevelKind::Device)
                .unwrap();
            let shadow = AmlName::from_str("LNKA").unwrap().resolve(&root).unwrap();
            namespace
                .add_level(shadow.clone(), NamespaceLevelKind::Device)
                .unwrap();
            namespace
                .insert(
                    AmlName::from_str("_CRS").unwrap().resolve(&shadow).unwrap(),
                    Object::Buffer(Vec::from([0x23, 0x00, 0x08, 0x18, 0x79, 0x00])).wrap(),
                )
                .unwrap();
            // Both NamePath's original scope and the legacy string form must
            // find the outer link despite a different link shadowing it in PCI0.
            let sources = [
                Object::NamePath {
                    name: AmlName::from_str("LNKA").unwrap(),
                    scope: AmlName::from_str("\\_SB").unwrap(),
                },
                Object::String(String::from("\\_SB.LNKA")),
            ];
            let entries = sources
                .into_iter()
                .enumerate()
                .map(|(device, source)| {
                    Object::Package(vec![
                        Object::Integer((device as u64) << 16 | 0xffff).wrap(),
                        Object::Integer(0).wrap(),
                        source.wrap(),
                        Object::Integer(0).wrap(),
                    ])
                    .wrap()
                })
                .collect();
            namespace
                .insert(prt_path.clone(), Object::Package(entries).wrap())
                .unwrap();
            // A selected Small IRQ {4} must stay the number 4 across routing.
            namespace
                .insert(
                    AmlName::from_str("_CRS").unwrap().resolve(&link).unwrap(),
                    Object::Buffer(Vec::from([0x23, 0x10, 0x00, 0x18, 0x79, 0x00])).wrap(),
                )
                .unwrap();
        }
        let table = super::PciLinkRoutingTable::from_prt_path(prt_path, &interpreter).unwrap();
        let mut allocator = PciLinkAllocator::default();
        for device in [0, 1] {
            let descriptor = table
                .route(
                    device,
                    0,
                    acpi::aml::pci_routing::Pin::IntA,
                    &interpreter,
                    &handler,
                    &mut allocator,
                )
                .unwrap()
                .unwrap();
            assert_eq!(pci_irq_descriptor_gsi(&descriptor), Some(4));
            assert_eq!(descriptor.trigger, InterruptTrigger::Level);
            assert_eq!(descriptor.polarity, InterruptPolarity::ActiveLow);
            assert!(descriptor.is_shared);
        }
    }

    #[test]
    fn pci_link_srs_gap_detection_is_narrow() {
        let gap = acpi::aml::AmlError::ObjectNotOfExpectedType {
            expected: acpi::aml::object::ObjectType::Integer,
            got: acpi::aml::object::ObjectType::BufferField,
        };
        let other = acpi::aml::AmlError::ObjectNotOfExpectedType {
            expected: acpi::aml::object::ObjectType::Buffer,
            got: acpi::aml::object::ObjectType::BufferField,
        };

        assert!(is_buffer_field_to_field_unit_store_gap(&gap));
        assert!(!is_buffer_field_to_field_unit_store_gap(&other));
    }

    #[test]
    fn qemu_pci_link_names_map_to_pirq_fields() {
        assert_eq!(
            pci_link_irq_field_candidates(&"\\_SB.LNKB".parse().unwrap()),
            ["\\_SB.PRQB", "\\_SB.PRQ1"]
        );
        assert_eq!(
            pci_link_irq_field_candidates(&"\\_SB.LNKG".parse().unwrap()),
            ["\\_SB.PRQG"]
        );
        assert!(pci_link_irq_field_candidates(&"\\_SB.LNKS".parse().unwrap()).is_empty());
    }

    #[test]
    fn pci_irq_route_preserves_descriptor_trigger_and_polarity() {
        let mut routing = AcpiRouting::new();
        routing.add_io_apic(AcpiIoApic {
            id: 0,
            address: 0xfec0_0000,
            gsi_base: 0,
            redirection_entries: 24,
        });
        let route = routing.resolve_gsi(16).unwrap();
        let descriptor = IrqDescriptor {
            is_consumer: true,
            trigger: InterruptTrigger::Edge,
            polarity: InterruptPolarity::ActiveHigh,
            is_shared: false,
            is_wake_capable: false,
            irqs: Irqs::from_buf([16]),
        };

        let route = route_with_irq_descriptor_flags(route, &descriptor);

        assert_eq!(route.trigger, AcpiIrqTrigger::Edge);
        assert_eq!(route.polarity, AcpiIrqPolarity::ActiveHigh);
    }
}
