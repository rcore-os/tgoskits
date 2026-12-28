#![no_std]

//! Device registry and exclusive, guard-owned device borrows.
//!
//! Process IDs are diagnostic labels, not authority to revoke a borrow. A
//! guard may outlive its acquiring process after transfer to a kernel worker.
//! File release and device-specific shutdown belong in OS adapters; neither
//! may invalidate a live Rust reference by force-unlocking the registry.
//!
//! There is deliberately no safe PID-based revocation API:
//! ```compile_fail
//! rdrive::reclaim_all_held_by(42);
//! ```

#[macro_use]
extern crate alloc;
#[macro_use]
extern crate log;

use core::ptr::NonNull;

use ax_lazyinit::OnceLock;
// The registry is not hard-IRQ safe, but it is also used by runtime discovery
// paths that must not trigger task preemption hooks on lock release.
use ax_sync::{RawSpinLock, RawSpinLockUnpinnedGuard};
pub use fdt_edit::{Fdt, Phandle};
use register::{DriverRegister, ProbeLevel, ProbePriority};

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_support;

mod descriptor;
/// Platform device registration and driver interface helpers.
pub mod driver;
/// Error types for platform discovery and FDT child publication.
pub mod error;
mod id;
mod lock;
mod manager;
mod osal;

/// Firmware-specific device discovery backends and probe errors.
pub mod probe;
/// Driver registration metadata and probe ordering.
pub mod register;

pub use descriptor::*;
pub use driver::PlatformDevice;
pub use lock::*;
pub use manager::*;
pub use osal::*;
pub use probe::ProbeError;
pub use rdif_base::{DriverGeneric, KError, irq::IrqId};
pub use rdrive_macros::*;

use crate::{error::DriverError, probe::OnProbeError};

static CONTAINER: OnceLock<RawSpinLock<Manager>> = OnceLock::new();

#[derive(Debug, Clone)]
/// Platform source used to initialize the global rdrive registry.
pub enum Platform {
    /// Uses drivers that probe without firmware discovery.
    Static,
    /// Discovers devices from a flattened device tree.
    Fdt {
        /// Physical address of the FDT blob.
        addr: NonNull<u8>,
    },
    /// Discovers devices from ACPI tables with an AML interpreter.
    #[cfg(feature = "acpi")]
    Acpi(
        /// Root descriptor for locating and mapping ACPI tables.
        probe::acpi::AcpiRoot,
    ),
    /// Discovers devices from ACPI tables without loading AML.
    #[cfg(feature = "acpi")]
    AcpiWithoutAml(
        /// Root descriptor for locating and mapping ACPI tables.
        probe::acpi::AcpiRoot,
    ),
}

unsafe impl Send for Platform {}

#[derive(Debug, Clone, Copy)]
/// One discovery source accepted by [`init_sources`].
pub enum PlatformSource {
    /// Drivers that probe without firmware discovery.
    Static,
    /// Discovers devices from the FDT blob at this physical address.
    Fdt(
        /// Physical address of the FDT blob.
        NonNull<u8>,
    ),
    /// Discovers devices from ACPI tables with an AML interpreter.
    #[cfg(feature = "acpi")]
    Acpi(
        /// Root descriptor for locating and mapping ACPI tables.
        probe::acpi::AcpiRoot,
    ),
    /// Discovers devices from ACPI tables without loading AML.
    #[cfg(feature = "acpi")]
    AcpiWithoutAml(
        /// Root descriptor for locating and mapping ACPI tables.
        probe::acpi::AcpiRoot,
    ),
}

unsafe impl Send for PlatformSource {}

pub(crate) fn container() -> &'static RawSpinLock<Manager> {
    CONTAINER.get().expect("rdrive not init")
}

fn lock_container() -> RawSpinLockUnpinnedGuard<'static, Manager> {
    // SAFETY: registry operations run in serialized discovery/runtime paths
    // which preserve the legacy raw-lock exclusion contract.
    unsafe { container().lock_raw() }
}

/// Returns whether the global rdrive registry has been initialized.
pub fn is_initialized() -> bool {
    CONTAINER.get().is_some()
}

/// Runs an IRQ-side operation while task-side registry access is excluded.
#[cfg(axtest)]
pub fn with_registry_locked_for_test<T>(f: impl FnOnce() -> T) -> T {
    let _guard = container().lock_irqsave();
    f()
}

/// Initializes the global registry from one platform discovery source.
///
/// The source is validated and its backend initialized before the manager is
/// published. Repeated calls do not replace an already initialized registry.
///
/// # Errors
///
/// Returns [`DriverError`] if firmware validation or backend initialization
/// fails.
pub fn init(platform: Platform) -> Result<(), DriverError> {
    match platform {
        Platform::Static => init_sources(&[PlatformSource::Static])?,
        Platform::Fdt { addr } => init_sources(&[PlatformSource::Fdt(addr)])?,
        #[cfg(feature = "acpi")]
        Platform::Acpi(root) => init_sources(&[PlatformSource::Acpi(root)])?,
        #[cfg(feature = "acpi")]
        Platform::AcpiWithoutAml(root) => init_sources(&[PlatformSource::AcpiWithoutAml(root)])?,
    }
    Ok(())
}

/// Initializes the global registry from multiple platform discovery sources.
///
/// Every source is validated before any backend is initialized, after which
/// the backends are initialized in the supplied order. The manager itself is
/// created and published only after all sources succeed.
///
/// # Errors
///
/// Returns [`DriverError`] if any source cannot be validated or initialized.
pub fn init_sources(sources: &[PlatformSource]) -> Result<(), DriverError> {
    for source in sources {
        match source {
            PlatformSource::Static => {}
            PlatformSource::Fdt(addr) => probe::fdt::check_addr(*addr)?,
            #[cfg(feature = "acpi")]
            PlatformSource::Acpi(root) | PlatformSource::AcpiWithoutAml(root) => {
                probe::acpi::check_root(*root)?
            }
        }
    }

    for source in sources {
        match source {
            PlatformSource::Static => probe::static_::init()?,
            PlatformSource::Fdt(addr) => probe::fdt::init(*addr)?,
            #[cfg(feature = "acpi")]
            PlatformSource::Acpi(root) => probe::acpi::init(*root)?,
            #[cfg(feature = "acpi")]
            PlatformSource::AcpiWithoutAml(root) => probe::acpi::init_without_aml(*root)?,
        }
    }

    let m = Manager::new()?;
    CONTAINER.call_once(|| RawSpinLock::new_initialized(m));
    Ok(())
}

pub(crate) fn edit<F, T>(f: F) -> T
where
    F: FnOnce(&mut Manager) -> T,
{
    let mut g = lock_container();
    f(&mut g)
}

pub(crate) fn read<F, T>(f: F) -> T
where
    F: FnOnce(&Manager) -> T,
{
    let g = lock_container();
    f(&g)
}

/// Adds a driver registration to the global registry.
///
/// # Panics
///
/// Panics if [`init`] or [`init_sources`] has not initialized the registry.
pub fn register_add(register: DriverRegister) {
    edit(|manager| manager.registers.add(register));
}

/// Appends cloned driver registrations to the global registry.
///
/// # Panics
///
/// Panics if [`init`] or [`init_sources`] has not initialized the registry.
pub fn register_append(registers: &[DriverRegister]) {
    edit(|manager| manager.registers.append(registers))
}

/// Probes unregistered pre-kernel drivers up to `max_priority` in order.
///
/// Registrations are grouped by priority. Each group tries static, FDT, and
/// ACPI backends before moving to the next priority. When `stop_if_fail` is
/// true, the first probe failure is returned; otherwise failures are logged and
/// probing continues.
///
/// # Errors
///
/// Returns [`ProbeError`] if probe metadata cannot be read or a fatal backend
/// or driver error occurs.
pub fn probe_pre_kernel_until(
    max_priority: ProbePriority,
    stop_if_fail: bool,
) -> Result<(), ProbeError> {
    let unregistered = edit(|manager| manager.unregistered())?;
    let registers = unregistered
        .into_iter()
        .filter(|one| matches!(one.level, ProbeLevel::PreKernel))
        .filter(|one| one.priority <= max_priority)
        .collect::<Vec<_>>();
    probe_system(&registers, stop_if_fail)?;

    Ok(())
}

/// Probes every unregistered pre-kernel driver, stopping on the first failure.
///
/// # Errors
///
/// Returns [`ProbeError`] if probe metadata cannot be read or any probe fails.
pub fn probe_pre_kernel() -> Result<(), ProbeError> {
    probe_pre_kernel_until(ProbePriority::LAST, true)
}

fn probe_system(registers: &[DriverRegister], stop_if_fail: bool) -> Result<(), ProbeError> {
    let mut start = 0;
    while start < registers.len() {
        let level = registers[start].level;
        let priority = registers[start].priority;
        let mut end = start + 1;
        while end < registers.len()
            && registers[end].level == level
            && registers[end].priority == priority
        {
            end += 1;
        }
        probe_priority_group(&registers[start..end], priority, stop_if_fail)?;
        start = end;
    }

    Ok(())
}

fn probe_priority_group(
    registers: &[DriverRegister],
    priority: ProbePriority,
    stop_if_fail: bool,
) -> Result<(), ProbeError> {
    for one in registers {
        probe_backend(one, probe::static_::try_probe_register(one), stop_if_fail)?;
    }

    probe_backend_results(
        "fdt",
        probe::fdt::try_probe_registers_by_fdt_order(registers, priority),
        stop_if_fail,
    )?;

    #[cfg(feature = "acpi")]
    for one in registers {
        probe_backend(one, probe::acpi::try_probe_register(one), stop_if_fail)?;
    }

    Ok(())
}

fn probe_backend(
    register: &DriverRegister,
    results: Option<Result<Vec<Result<(), OnProbeError>>, ProbeError>>,
    stop_if_fail: bool,
) -> Result<(), ProbeError> {
    probe_backend_results(register.name, results, stop_if_fail)
}

fn probe_backend_results(
    name: &str,
    results: Option<Result<Vec<Result<(), OnProbeError>>, ProbeError>>,
    stop_if_fail: bool,
) -> Result<(), ProbeError> {
    let Some(results) = results else {
        return Ok(());
    };

    for r in results? {
        match r {
            Ok(_) => {}
            Err(OnProbeError::NotMatch) => {}
            Err(e) => {
                if stop_if_fail {
                    return Err(e.into());
                } else {
                    warn!("Probe failed for [{name}]: {e}");
                }
            }
        }
    }

    Ok(())
}

/// Probes all unregistered drivers and then enumerates PCI endpoints.
///
/// Pre-kernel and post-kernel registrations are processed in level and priority
/// order. Within each priority group, static, FDT, and ACPI probes run before
/// PCI enumeration. If `stop_if_fail` is true, the first failure is returned;
/// otherwise individual probe failures are logged.
///
/// # Errors
///
/// Returns [`ProbeError`] if probe metadata cannot be read or a fatal backend
/// or driver error occurs.
pub fn probe_all(stop_if_fail: bool) -> Result<(), ProbeError> {
    let unregistered = edit(|manager| manager.unregistered())?;
    probe_system(&unregistered, stop_if_fail)?;

    debug!("probe pci devices");
    probe::pci::probe_with(&unregistered, stop_if_fail)?;

    Ok(())
}

/// Returns all registered devices that implement `T`.
///
/// Not hard-IRQ safe: this takes the global rdrive registry lock and allocates
/// the returned `Vec`. Hard IRQ handlers must use pre-published IRQ-side state
/// instead of looking devices up through rdrive.
pub fn get_list<T: DriverGeneric>() -> Vec<Device<T>> {
    read(|manager| manager.dev_container.devices())
}

/// Returns a registered device by id and expected interface type.
///
/// Not hard-IRQ safe: this takes the global rdrive registry lock. Hard IRQ
/// handlers must use pre-published IRQ-side state instead of looking devices up
/// through rdrive.
pub fn get<T: DriverGeneric>(id: DeviceId) -> Result<Device<T>, GetDeviceError> {
    read(|manager| manager.dev_container.get_typed(id))
}

/// Returns one registered device that implements `T`.
///
/// Not hard-IRQ safe: this takes the global rdrive registry lock and scans the
/// registry. Hard IRQ handlers must use pre-published IRQ-side state instead of
/// looking devices up through rdrive.
pub fn get_one<T: DriverGeneric>() -> Option<Device<T>> {
    read(|manager| manager.dev_container.get_one())
}

/// Resolves an FDT phandle to the device ID assigned by the FDT backend.
///
/// Returns `None` when FDT discovery is not initialized or the phandle does not
/// identify a node in the active tree.
pub fn fdt_phandle_to_device_id(phandle: Phandle) -> Option<DeviceId> {
    probe::fdt::try_system().and_then(|system| system.phandle_to_device_id(phandle))
}

/// Resolves a previously recorded FDT node path to its device ID.
///
/// Returns `None` when FDT discovery is not initialized or no populated device
/// has recorded the path.
pub fn fdt_path_to_device_id(path: &str) -> Option<DeviceId> {
    probe::fdt::try_system().and_then(|system| system.path_to_device_id(path))
}

/// Records the device ID associated with an FDT node path.
///
/// Returns `false` when FDT discovery is not initialized, the path does not
/// exist in the active tree, or the path is already associated with a different
/// device ID.
pub fn note_fdt_device_path(path: &str, device_id: DeviceId) -> bool {
    probe::fdt::try_system().is_some_and(|system| system.note_device_path(path, device_id))
}

/// Resolves a populated ACPI namespace path to its device ID.
///
/// Returns `None` when ACPI discovery is not initialized or the path has not
/// been populated by a successful probe.
#[cfg(feature = "acpi")]
pub fn acpi_path_to_device_id(path: &str) -> Option<DeviceId> {
    probe::acpi::try_system().and_then(|system| system.path_to_device_id(path))
}

/// Resolves an ACPI memory or I/O resource address to its device ID.
///
/// Returns `None` when ACPI discovery is not initialized or no registered
/// device owns the address.
#[cfg(feature = "acpi")]
pub fn acpi_resource_address_to_device_id(
    address: probe::acpi::AcpiResourceAddress,
) -> Option<DeviceId> {
    probe::acpi::try_system().and_then(|system| system.resource_address_to_device_id(address))
}

/// Returns the device ID of the serial console selected by the SPCR table.
///
/// Returns `None` when ACPI discovery is unavailable, the table is absent, or
/// no populated ACPI device matches the console.
#[cfg(feature = "acpi")]
pub fn acpi_spcr_console_device_id() -> Option<DeviceId> {
    probe::acpi::spcr_console_device_id()
}

/// Invokes `f` with the active flattened device tree when FDT discovery is
/// initialized.
///
/// Returns `None` without calling `f` when the FDT backend is unavailable.
pub fn with_fdt<T>(f: impl FnOnce(&Fdt) -> T) -> Option<T> {
    probe::fdt::try_system().map(|system| f(system.fdt()))
}

/// Borrow the live device tree for the lifetime of the program.
///
/// The FDT is parsed once at init and never mutated, so this hands out a
/// `'static` reference with no lock and no copy. Prefer this over
/// `with_fdt(Clone::clone)`, which deep-copies the entire blob on every call —
/// a real cost when hot paths (e.g. concurrent device probes resolving phandles)
/// call it repeatedly.
pub fn fdt_ref() -> Option<&'static Fdt> {
    probe::fdt::try_system().map(|system| system.fdt())
}

/// Macro for generating a driver module.
///
/// This macro automatically generates a driver registration module that creates a static
/// `DriverRegister` struct containing driver metadata (such as name, probe level, priority,
/// and probe types). The generated static variable is placed in the special linker section
/// `.driver.register` to be automatically discovered and registered by the driver manager
/// at runtime.
///
/// # Parameters
/// - `$i:ident`: Field identifier (e.g., `name`, `level`, `priority`, `probe_kinds`)
/// - `$t:expr`: Expression for the corresponding field value
///
/// # Generated Code
///
/// The macro generates a module containing a static `DriverRegister` that:
/// - Uses `#[link_section = ".driver.register"]` attribute to place it in a special linker section
/// - Uses `#[no_mangle]` and `#[used]` to prevent compiler optimization
/// - Contains all driver registration information
///
/// # Example
///
/// ```rust,no_run
/// #![feature(used_with_arg)]
///
/// use rdrive::{driver::*, module_driver, probe::OnProbeError, register::ProbeFdt};
///
/// struct DemoDriver {}
///
/// impl DriverGeneric for DemoDriver {
///     fn name(&self) -> &str {
///         "DemoDriver"
///     }
/// }
///
/// // Define probe function
/// fn probe_clk(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
///     // Implement specific device probing logic
///     let dev = probe.into_platform_device();
///     dev.register(DemoDriver {});
///     Ok(())
/// }
///
/// // Use macro to generate driver registration module
/// module_driver! {
///     name: "CLK Driver",
///     level: ProbeLevel::PostKernel,
///     priority: ProbePriority::CLK,
///     probe_kinds: &[ProbeKind::Fdt {
///         compatibles: &["fixed-clock"],
///         // Use `probe_clk` above; this usage is because doctests cannot find the parent module.
///         on_probe: |_probe|{
///             Ok(())
///         },
///     }],
/// }
/// ```
///
/// # Notes
///
/// - This macro can only be used once per driver module
/// - The generated module name is automatically derived from the driver name
/// - All fields must be properly set, especially the `probe_kinds` array
/// - Probe functions must implement the correct signature and error handling
#[macro_export]
macro_rules! module_driver {
    (
        $($i:ident : $t:expr),+,
    ) => {
        /// Auto-generated driver registration module.
        #[allow(unused)]
        $crate::__mod_maker!{
            /// Module containing the generated driver registration static.
            pub mod some {
                use super::*;
                use $crate::register::*;

                /// Static instance of driver registration information.
                ///
                /// This static variable is placed in the `.driver.register` linker section
                /// so that the driver manager can automatically discover and load it during
                /// system startup.
                #[unsafe(link_section = ".driver.register")]
                #[unsafe(no_mangle)]
                #[used(linker)]
                pub static DRIVER: DriverRegister = DriverRegister {
                    $($i : $t),+
                };
            }
        }
    };
}
