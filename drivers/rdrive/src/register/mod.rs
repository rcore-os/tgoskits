use alloc::vec::Vec;
use core::ops::Deref;

pub use fdt::NodeType as Node;

#[cfg(feature = "acpi")]
use crate::probe::acpi;
#[cfg(feature = "acpi")]
pub use crate::probe::acpi::{AcpiInfo, ProbeAcpi};
use crate::probe::{fdt, pci, static_};
pub use crate::probe::{
    fdt::{FdtInfo, ProbeFdt},
    pci::{PciInfo, ProbePci},
};

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
/// Probe priority within a [`ProbeLevel`].
///
/// Lower numeric values are probed first.
pub struct ProbePriority(
    /// Raw numeric priority value; lower values probe first.
    pub usize,
);

impl ProbePriority {
    /// Priority for clock controllers that other drivers depend on.
    pub const CLK: ProbePriority = ProbePriority(6);
    /// Priority for interrupt controllers.
    pub const INTC: ProbePriority = ProbePriority(10);
    /// Priority for timer devices.
    pub const TIMER: ProbePriority = ProbePriority(20);
    /// Priority for message-signalled interrupt controllers.
    pub const MSI: ProbePriority = ProbePriority(30);
    /// Priority for devices that must exist before ordinary devices.
    pub const EARLY_DEVICE: ProbePriority = ProbePriority(128);
    /// Default priority for ordinary drivers.
    pub const DEFAULT: ProbePriority = ProbePriority(256);
    /// Priority that places a driver after every finite priority.
    pub const LAST: ProbePriority = ProbePriority(usize::MAX);
}

impl From<usize> for ProbePriority {
    fn from(value: usize) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// Kernel phase in which a registered driver is probed.
pub enum ProbeLevel {
    /// Probed during early kernel bring-up before the full runtime is started.
    PreKernel,
    /// Probed after pre-kernel probing has completed.
    PostKernel,
}

impl ProbeLevel {
    /// Returns the default probe level, [`ProbeLevel::PostKernel`].
    pub const fn new() -> Self {
        Self::PostKernel
    }
}

impl Default for ProbeLevel {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
/// Driver metadata and probe backends registered with rdrive.
pub struct DriverRegister {
    /// Human-readable driver name used for diagnostics and deduplication.
    pub name: &'static str,
    /// Kernel phase in which this driver should be probed.
    pub level: ProbeLevel,
    /// Ordering within the probe level; lower priorities run first.
    pub priority: ProbePriority,
    /// Probe backends and callbacks that can instantiate this driver.
    pub probe_kinds: &'static [ProbeKind],
}

unsafe impl Send for DriverRegister {}
unsafe impl Sync for DriverRegister {}

/// Backend-specific matching rule and callback for a driver probe.
pub enum ProbeKind {
    /// Probes once without matching a firmware-described device.
    Static {
        /// Callback that receives a synthetic platform device.
        on_probe: static_::FnOnProbe,
    },
    /// Probes FDT nodes whose `compatible` property matches one of the strings.
    Fdt {
        /// Compatible strings accepted by this driver.
        compatibles: &'static [&'static str],
        /// Callback invoked for each matching FDT node.
        on_probe: fdt::FnOnProbe,
    },
    /// Probes ACPI devices whose hardware or compatible IDs match.
    ///
    /// When `ids` is empty or targets `ACPIIOAP`, a single synthetic root
    /// provider probe is performed instead of namespace device matching.
    #[cfg(feature = "acpi")]
    Acpi {
        /// ACPI hardware/compatible IDs accepted by this driver.
        ids: &'static [acpi::AcpiId],
        /// Callback invoked for each matching ACPI namespace device.
        on_probe: acpi::FnOnProbe,
    },
    /// Probes every enumerated PCI endpoint.
    Pci {
        /// Callback invoked for each PCI endpoint.
        on_probe: pci::FnOnProbe,
    },
}

#[repr(C)]
/// Raw linker-section view containing an array of [`DriverRegister`] values.
pub struct DriverRegisterSlice {
    data: *const u8,
    len: usize,
}

impl DriverRegisterSlice {
    /// Creates a registration slice from raw linker-section bytes.
    ///
    /// The bytes must remain live for `'static` and, when [`Self::as_slice`]
    /// is used, be aligned for [`DriverRegister`] and contain complete values.
    pub fn from_raw(data: &'static [u8]) -> Self {
        Self {
            data: data.as_ptr(),
            len: data.len(),
        }
    }

    /// Borrows the wrapped bytes as a slice of driver registrations.
    ///
    /// Returns an empty slice when no bytes are wrapped. Non-empty inputs must
    /// satisfy the layout requirements documented by [`Self::from_raw`].
    pub fn as_slice(&self) -> &[DriverRegister] {
        if self.len == 0 {
            return &[];
        }
        unsafe {
            core::slice::from_raw_parts(self.data as _, self.len / size_of::<DriverRegister>())
        }
    }

    /// Creates an empty registration slice.
    pub fn empty() -> Self {
        Self {
            data: core::ptr::null(),
            len: 0,
        }
    }
}

impl Deref for DriverRegisterSlice {
    type Target = [DriverRegister];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[derive(Default)]
/// Mutable collection of driver registrations waiting to be probed.
pub struct RegisterContainer {
    registers: Vec<DriverRegister>,
}

impl RegisterContainer {
    /// Creates an empty registration container.
    pub const fn new() -> Self {
        Self {
            registers: Vec::new(),
        }
    }

    /// Adds one driver registration to the container.
    pub fn add(&mut self, register: DriverRegister) {
        self.registers.push(register);
    }

    /// Clones and appends every registration in `register`.
    pub fn append(&mut self, register: &[DriverRegister]) {
        for one in register {
            self.add(one.clone());
        }
    }

    /// Returns a clone of all registrations in insertion order.
    pub fn unregistered(&self) -> Vec<DriverRegister> {
        self.registers.to_vec()
    }
}
