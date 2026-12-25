use alloc::string::String;
pub use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use ax_sync::atomic::AtomicU64;
use fdt_edit::NodeId;
pub use rdif_base::irq::IrqConfig;

use crate::custom_id;

custom_id!(DeviceId, u64);
custom_id!(DriverId, u64);

#[derive(Default, Debug, Clone)]
/// Discovery metadata and stable identity assigned to a platform device.
pub struct Descriptor {
    pub(crate) device_id: DeviceId,
    /// Human-readable driver or device name used in diagnostics and matching.
    pub name: &'static str,
    /// Device ID of the interrupt controller that receives this device's IRQs.
    pub irq_parent: Option<DeviceId>,
    pub(crate) fdt_node: Option<FdtNodeIdentity>,
    // pub irqs: Vec<IrqConfig>,
}

/// Stable firmware identity for a device originating from an FDT node.
#[derive(Debug, Clone)]
pub struct FdtNodeIdentity {
    node_id: NodeId,
    path: String,
}

impl FdtNodeIdentity {
    pub(crate) fn new(node_id: NodeId, path: String) -> Self {
        Self { node_id, path }
    }

    /// Returns the FDT node identifier recorded for this device.
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// Returns the canonical FDT path recorded for this device.
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Descriptor {
    /// Creates a descriptor with a fresh [`DeviceId`] and no firmware metadata.
    pub fn new() -> Self {
        Self {
            device_id: DeviceId::new(),
            ..Default::default()
        }
    }
}

impl Descriptor {
    /// Returns the stable identifier assigned to this device.
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// Returns the FDT identity when this descriptor was created for an FDT node.
    pub fn fdt_node(&self) -> Option<&FdtNodeIdentity> {
        self.fdt_node.as_ref()
    }
}

static ITER: AtomicU64 = AtomicU64::new(0);

impl DeviceId {
    /// Allocates a process-wide unique device identifier.
    pub fn new() -> Self {
        Self(ITER.fetch_add(1, Ordering::SeqCst))
    }
}

macro_rules! impl_driver_id_for {
    ($t:ty) => {
        impl From<$t> for DriverId {
            fn from(value: $t) -> Self {
                Self(value as _)
            }
        }
    };
}

impl_driver_id_for!(usize);
impl_driver_id_for!(u32);
