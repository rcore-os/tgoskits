//! Platform-provided direct DMA capabilities and bus defaults.
//!
//! A device tree node describes where one device's registers are and how the
//! buses above it translate addresses. It cannot describe which machine, board
//! or emulator actually built that device. Some machines create DMA-capable
//! transports themselves and give them a fixed relationship to physical
//! memory; only the platform can decide whether that relationship holds here.
//! This module is where the platform installs that decision, and the single
//! entry point a driver uses to ask for it.
//!
//! # Contract
//!
//! - The platform installs exactly one provider, before devices are probed. The
//!   storage cell hands the value to the first installer only and reports
//!   "already installed" to every later one, so a second installation is refused
//!   instead of replacing the first and the published provider is never cleared.
//! - The provider is asked per requester, with the [`FdtInfo`] of the node that
//!   asked for DMA. There is no global "current device", and two different
//!   requesters never share a device scope. Asking again for the same requester is
//!   a retry of that one device, so the platform may answer it with the scope it
//!   already established for it instead of creating a second one; the built-in
//!   transport provider keeps exactly one scope per transport, because rdrive can
//!   probe one node again after a failed probe.
//! - [`fdt_direct_dma`] reports `Ok(None)` while no provider is installed, and a
//!   provider may itself answer `Ok(None)` when it proves nothing for that
//!   requester. The entry never falls back to declared `dma-ranges` windows, a
//!   board default or a PCI root: those are separate platform decisions that
//!   this contract must not take over.
//!
//! # Absence is not refusal
//!
//! `Ok(None)` says "this platform proves nothing for this requester", which a
//! caller may combine with another source. `Err` says "a platform fact that
//! applies here contradicts the claimed capability", and a caller must not read
//! it as absence: the platform has just refused that requester, so handing it a
//! capability from a weaker source would overrule the refusal.
//!
//! # Where the decision belongs
//!
//! The provider owns the whole decision: which machine it is, which node
//! actually asks, and what that requester may reach. This module therefore only
//! publishes and routes the answer. A caller that needs DMA asks once, with the
//! node it is probing, and receives either a capability of its own or a refusal;
//! it never selects a provider, edits the platform answer or shares a scope.

use ax_lazyinit::LazyInit;
pub use dma_api::{
    DeviceDma, DirectWindow, DirectWindows, DmaAddr, DmaCoherency, DmaConstraints, DmaPhysAddr,
};
use rdrive::{
    probe::{OnProbeError, fdt::NodeType, pci::PciAddress},
    register::FdtInfo,
};

/// The requester or host bridge whose bus rules are needed after route checks.
pub enum DmaBus<'a> {
    /// A non-PCI master described by the device tree.
    Fdt(NodeType<'a>),
    /// The enumerating device tree host bridge and its requester.
    PciFdt(NodeType<'a>, PciAddress),
    /// The full namespace path of an ACPI device.
    Acpi(&'a str),
    /// An enumerated ACPI requester, including whether AML was available.
    PciAcpi(PciAddress, bool),
}

/// Missing fields are not permission to assume identity or coherence.
#[derive(Default)]
pub struct BusDmaDefaults {
    /// Direct windows restricted to DMA-accessible RAM, if proven.
    pub windows: Option<DirectWindows>,
    /// Default cache policy when firmware specifies none.
    pub coherency: Option<DmaCoherency>,
}

/// Supplies only missing bus facts, never a replacement for broken firmware.
pub type BusDmaProvider = for<'a> fn(DmaBus<'a>) -> Result<BusDmaDefaults, OnProbeError>;

static BUS_DEFAULTS: LazyInit<BusDmaProvider> = LazyInit::new();

/// Installs the platform's direct bus rules before driver probing.
///
/// # Safety
/// For each supported bus the provider must guarantee the returned translation
/// over the full reported RAM ranges and the default cache policy for that bus.
/// Unknown facts must remain absent. A contradiction must return an error.
pub unsafe fn install_bus_dma(provider: BusDmaProvider) -> Result<(), ProviderInstallError> {
    BUS_DEFAULTS
        .call_once(|| provider)
        .map(|_| ())
        .ok_or(ProviderInstallError::AlreadyInstalled)
}

/// Ask for missing facts only after checking the requester's firmware route.
pub(crate) fn bus_defaults(bus: DmaBus<'_>) -> Result<BusDmaDefaults, OnProbeError> {
    match BUS_DEFAULTS.get() {
        Some(provider) => provider(bus),
        None => Ok(BusDmaDefaults::default()),
    }
}

/// One platform's answer for a requesting device tree node.
///
/// The signature is fixed so that a platform can install a plain function and a
/// driver can call it through [`fdt_direct_dma`] without naming the platform.
/// A provider must stay independent of the caller: the returned capability
/// belongs to the requester in `info` only.
pub type FdtDirectDmaProvider = for<'a> fn(&FdtInfo<'a>) -> Result<Option<DeviceDma>, OnProbeError>;

/// The published provider.
///
/// [`LazyInit::call_once`] runs one initializer and gives the stored value to
/// that caller only; every later caller is told the cell was already filled. The
/// cell therefore enforces the single installation itself, without a second
/// hand-written state machine and without erasing the function pointer's type.
static PROVIDER: LazyInit<FdtDirectDmaProvider> = LazyInit::new();

/// Reports that the platform has already installed a direct DMA provider.
#[derive(Debug, thiserror::Error)]
pub enum ProviderInstallError {
    /// A provider was installed before this call.
    #[error("a platform direct DMA provider is already installed")]
    AlreadyInstalled,
}

/// Installs the platform's direct DMA provider.
///
/// This must happen after the platform description is available and before any
/// device probe can ask for DMA. Installation is a one-time decision: the first
/// provider stays authoritative and later calls are refused, so a probe can
/// never observe two different platform answers in one boot.
pub fn install_fdt_direct_dma(provider: FdtDirectDmaProvider) -> Result<(), ProviderInstallError> {
    PROVIDER
        .call_once(|| provider)
        .map(|_| ())
        .ok_or(ProviderInstallError::AlreadyInstalled)
}

/// Returns the installed platform's direct DMA capability for one requester.
///
/// The requester is the device tree node currently being probed, so the answer
/// is scoped to that device. `Ok(None)` means this platform proves nothing for
/// it, including when no provider was installed at all.
pub fn fdt_direct_dma(info: &FdtInfo<'_>) -> Result<Option<DeviceDma>, OnProbeError> {
    match installed_provider() {
        Some(provider) => provider(info),
        None => Ok(None),
    }
}

/// Returns the published provider.
///
/// Installation completes before device probing starts, so a reader cannot
/// observe a half-published provider here. If a reader did race the install, the
/// cell reports the value as absent and the answer stays `Ok(None)` instead of
/// blocking the probe.
fn installed_provider() -> Option<FdtDirectDmaProvider> {
    PROVIDER.get().copied()
}

/// Returns identity windows covering only the platform's allocatable guest RAM.
/// This describes memory, not permission for a particular device to access it.
pub type GuestRamWindows = fn(&str) -> Result<DirectWindows, OnProbeError>;

static GUEST_RAM: LazyInit<GuestRamWindows> = LazyInit::new();

/// Publish the platform memory map before transport discovery.
///
/// # Safety
/// Every window must name real guest RAM at its CPU physical address and
/// remain valid for the lifetime of all devices using this boot memory map.
pub unsafe fn install_guest_ram_windows(
    provider: GuestRamWindows,
) -> Result<(), ProviderInstallError> {
    GUEST_RAM
        .call_once(|| provider)
        .map(|_| ())
        .ok_or(ProviderInstallError::AlreadyInstalled)
}

#[cfg(any(
    feature = "virtio-gpu-base",
    feature = "virtio-input",
    feature = "virtio-socket",
    feature = "virtio-snd",
    feature = "virtio-net",
    feature = "virtio-blk"
))]
pub(crate) fn guest_ram_windows(requester: &str) -> Result<DirectWindows, OnProbeError> {
    let provider = GUEST_RAM
        .get()
        .ok_or_else(|| OnProbeError::other("platform guest RAM windows unavailable"))?;
    provider(requester)
}
