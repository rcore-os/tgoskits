//! Code-registered constructors for open-ended virtual-device models.

use core::fmt;
use std::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

use axdevice::*;
use axdevice_base::{
    ControllerInputId, InterruptControllerId, InterruptSharing, InterruptTrigger, ItsId,
};
use axvmconfig::VirtualDeviceRequest;

use crate::{machine::GuestSerialFirmwareIdentity, *};

mod append;
mod devices;

pub use append::DefaultVirtualDeviceIntent;
pub(crate) use append::append_configured_devices;
pub use devices::{
    VIRTUAL_CPUFREQ_MAX_PERFORMANCE, VIRTUAL_CPUFREQ_MODEL, VirtualCpuFreqOptions,
    virtio_net::{
        PhysicalUplink, PhysicalUplinkError, install_physical_uplink, physical_uplink_installed,
        reserve_host_mac, switch_from_physical_rx,
    },
    virtio_pci::{VirtioPciFunction, virtio_capabilities},
};

pub(crate) fn register_devices(
    catalog: &mut ConfiguredDeviceCatalog,
) -> Result<(), ConfiguredDeviceError> {
    devices::register_devices(catalog)
}

/// Creates one graph node from a validated, model-specific request.
pub type ConfiguredModelConstructor = for<'a> fn(
    DeviceNodeId,
    &VirtualDeviceRequest,
    &'a DeviceInstantiationContext,
) -> Result<DeviceNodeSpec, ConfiguredDeviceError>;

/// One explicit catalog entry. Adding a device changes its module and the
/// catalog assembly site, not a framework-wide device enum.
#[derive(Clone, Copy)]
pub struct ConfiguredModelRegistration {
    /// Canonical model name matched against the device request.
    pub model: &'static str,
    /// Constructor that creates one device-graph node from a device request.
    pub create: ConfiguredModelConstructor,
}

#[derive(Clone)]
struct RegisteredModel {
    owner: &'static str,
    registration: ConfiguredModelRegistration,
}

/// Fixed wired interrupt route assigned to one device resource slot.
#[derive(Clone, Debug)]
pub struct FixedWiredBinding {
    /// Interrupt controller that owns the input.
    pub controller: InterruptControllerId,
    /// Controller-local interrupt input identifier.
    pub input: ControllerInputId,
    /// Electrical trigger mode for the wired input.
    pub trigger: InterruptTrigger,
    /// Whether other sources may share the input.
    pub sharing: InterruptSharing,
}

/// Planner-only fixed resources derived from a machine profile or host
/// firmware. These values never cross the user configuration boundary.
#[derive(Clone, Debug, Default)]
pub struct FixedDeviceBindings {
    mmio: BTreeMap<ResourceSlot, (u64, u64)>,
    pio: BTreeMap<ResourceSlot, (u16, u16)>,
    wired: BTreeMap<ResourceSlot, FixedWiredBinding>,
}

impl FixedDeviceBindings {
    /// Registers a fixed MMIO base and byte size for `slot`.
    ///
    /// Replaces any existing MMIO binding for the same slot.
    pub fn with_mmio(mut self, slot: ResourceSlot, base: u64, size: u64) -> Self {
        self.mmio.insert(slot, (base, size));
        self
    }

    /// Registers a fixed I/O-port base and port count for `slot`.
    ///
    /// Replaces any existing PIO binding for the same slot.
    pub fn with_pio(mut self, slot: ResourceSlot, base: u16, size: u16) -> Self {
        self.pio.insert(slot, (base, size));
        self
    }

    /// Registers a fixed wired interrupt route for `slot`.
    ///
    /// Replaces any existing wired binding for the same slot.
    pub fn with_wired(mut self, slot: ResourceSlot, binding: FixedWiredBinding) -> Self {
        self.wired.insert(slot, binding);
        self
    }

    /// Returns the fixed `(base, size)` MMIO range for `slot`, if present.
    pub fn mmio(&self, slot: &ResourceSlot) -> Option<(u64, u64)> {
        self.mmio.get(slot).copied()
    }

    /// Returns the fixed `(base, size)` I/O-port range for `slot`, if present.
    pub fn pio(&self, slot: &ResourceSlot) -> Option<(u16, u16)> {
        self.pio.get(slot).copied()
    }

    /// Returns the fixed wired interrupt binding for `slot`, if present.
    pub fn wired(&self, slot: &ResourceSlot) -> Option<&FixedWiredBinding> {
        self.wired.get(slot)
    }
}

/// VM-scoped inputs supplied to configured-device constructors during graph planning.
#[derive(Clone)]
pub struct DeviceInstantiationContext {
    vm_id: Option<usize>,
    default_wired_controller: Option<(DeviceNodeId, InterruptControllerId)>,
    default_pci_host_key: Option<PciHostKey>,
    default_message_controller: Option<(DeviceNodeId, InterruptControllerId, ItsId)>,
    fixed: FixedDeviceBindings,
    firmware_binding: DeviceFirmwareBinding,
    serial_profile: Option<crate::machine::GuestSerialProfile>,
    serial_backend_factory: Arc<dyn SerialBackendFactory>,
    host_console_by_default: bool,
    ivshmem_registry: Option<Arc<IvshmemLinkRegistry>>,
}

impl DeviceInstantiationContext {
    /// Creates an empty context with no VM identity or default controllers.
    ///
    /// Fixed bindings are empty, the firmware binding is `None`, and no
    /// ivshmem registry is installed.
    pub fn new() -> Self {
        Self {
            vm_id: None,
            default_wired_controller: None,
            default_pci_host_key: None,
            default_message_controller: None,
            fixed: FixedDeviceBindings::default(),
            firmware_binding: DeviceFirmwareBinding::None,
            serial_profile: None,
            serial_backend_factory: Arc::new(NullSerialBackendFactory),
            host_console_by_default: false,
            ivshmem_registry: None,
        }
    }

    pub(crate) fn with_vm_id(mut self, vm_id: usize) -> Self {
        self.vm_id = Some(vm_id);
        self
    }

    /// Returns the VM identifier bound to this context, if any.
    pub fn vm_id(&self) -> Option<usize> {
        self.vm_id
    }

    /// Selects the graph node and controller for the default wired interrupt domain.
    pub fn with_default_wired_controller(
        mut self,
        node: DeviceNodeId,
        controller: InterruptControllerId,
    ) -> Self {
        self.default_wired_controller = Some((node, controller));
        self
    }

    /// Returns the default wired interrupt controller, if one was injected.
    pub fn default_wired_controller(&self) -> Option<InterruptControllerId> {
        self.default_wired_controller
            .as_ref()
            .map(|(_, controller)| *controller)
    }

    /// Selects the architecture-owned default PCI host for PCI-backed models.
    pub fn with_default_pci_host_key(mut self, host: PciHostKey) -> Self {
        self.default_pci_host_key = Some(host);
        self
    }

    /// Returns the architecture-selected default PCI host, if one exists.
    pub fn default_pci_host_key(&self) -> Option<&PciHostKey> {
        self.default_pci_host_key.as_ref()
    }

    /// Returns the graph node that must precede users of the default wired domain.
    pub fn default_wired_controller_node(&self) -> Option<&DeviceNodeId> {
        self.default_wired_controller.as_ref().map(|(node, _)| node)
    }

    /// Injects the VM's default message-signaled interrupt domain.
    pub fn with_default_message_controller(
        mut self,
        node: DeviceNodeId,
        controller: InterruptControllerId,
        its: ItsId,
    ) -> Self {
        self.default_message_controller = Some((node, controller, its));
        self
    }

    /// Returns the controller and ITS identities of the default MSI domain.
    pub fn default_message_controller(&self) -> Option<(InterruptControllerId, ItsId)> {
        self.default_message_controller
            .as_ref()
            .map(|(_, controller, its)| (*controller, *its))
    }

    /// Returns the graph node that must precede users of the default MSI domain.
    pub fn default_message_controller_node(&self) -> Option<&DeviceNodeId> {
        self.default_message_controller
            .as_ref()
            .map(|(node, ..)| node)
    }

    /// Injects the process-level ivshmem link registry for this VM.
    pub fn with_ivshmem_registry(mut self, registry: Option<Arc<IvshmemLinkRegistry>>) -> Self {
        self.ivshmem_registry = registry;
        self
    }

    /// Returns the injected ivshmem link registry, if any.
    pub fn ivshmem_registry(&self) -> Option<Arc<IvshmemLinkRegistry>> {
        self.ivshmem_registry.clone()
    }

    /// Returns machine-derived resources fixed for the device being built.
    pub fn fixed_bindings(&self) -> &FixedDeviceBindings {
        &self.fixed
    }

    /// Returns the host firmware identity replaced by this virtual device, if any.
    pub fn firmware_binding(&self) -> &DeviceFirmwareBinding {
        &self.firmware_binding
    }

    pub(crate) fn with_serial_defaults(
        mut self,
        profile: crate::machine::GuestSerialProfile,
        backend_factory: Arc<dyn SerialBackendFactory>,
        fixed: FixedDeviceBindings,
        firmware_binding: DeviceFirmwareBinding,
        host_console_by_default: bool,
    ) -> Self {
        self.serial_profile = Some(profile);
        self.serial_backend_factory = backend_factory;
        self.fixed = fixed;
        self.firmware_binding = firmware_binding;
        self.host_console_by_default = host_console_by_default;
        self
    }

    pub(crate) const fn serial_profile(&self) -> Option<crate::machine::GuestSerialProfile> {
        self.serial_profile
    }

    pub(crate) fn serial_backend_factory(&self) -> Arc<dyn SerialBackendFactory> {
        self.serial_backend_factory.clone()
    }

    pub(crate) const fn host_console_by_default(&self) -> bool {
        self.host_console_by_default
    }
}

impl Default for DeviceInstantiationContext {
    fn default() -> Self {
        Self::new()
    }
}

/// Catalog of virtual-device models available during VM graph construction.
pub struct ConfiguredDeviceCatalog {
    registrations: BTreeMap<String, RegisteredModel>,
}

impl ConfiguredDeviceCatalog {
    /// Creates an empty catalog. Every owning layer must register explicitly.
    pub fn new() -> Self {
        Self {
            registrations: BTreeMap::new(),
        }
    }

    /// Registers one model and records the source module for diagnostics.
    pub fn register(
        &mut self,
        owner: &'static str,
        registration: ConfiguredModelRegistration,
    ) -> Result<(), ConfiguredDeviceError> {
        let name = registration.model;
        validate_model_name(name)?;
        if let Some(existing) = self.registrations.get(name) {
            return Err(ConfiguredDeviceError::DuplicateModel {
                model: name.into(),
                first_owner: existing.owner.into(),
                duplicate_owner: owner.into(),
            });
        }
        self.registrations.insert(
            name.into(),
            RegisteredModel {
                owner,
                registration,
            },
        );
        Ok(())
    }

    /// Commits one owning layer's complete registration batch or none of it.
    pub(crate) fn register_transaction(
        &mut self,
        register: impl FnOnce(&mut Self) -> Result<(), ConfiguredDeviceError>,
    ) -> Result<(), ConfiguredDeviceError> {
        let mut staged = Self {
            registrations: self.registrations.clone(),
        };
        register(&mut staged)?;
        *self = staged;
        Ok(())
    }

    /// Builds one graph node for `request` with the matching registered model.
    ///
    /// Validates `request.id` as a `DeviceNodeId`, resolves `request.model`,
    /// and invokes the constructor with the node identity, request, and context.
    ///
    /// # Errors
    ///
    /// Returns `InvalidDeviceId` for an invalid request ID,
    /// `UnknownVirtualDeviceModel` when the model is not registered, or any
    /// error returned by the model constructor.
    pub fn instantiate_node(
        &self,
        request: &VirtualDeviceRequest,
        context: &DeviceInstantiationContext,
    ) -> Result<DeviceNodeSpec, ConfiguredDeviceError> {
        let id = DeviceNodeId::new(request.id.clone()).map_err(|error| {
            ConfiguredDeviceError::InvalidDeviceId {
                device: request.id.clone(),
                detail: std::format!("{error}"),
            }
        })?;
        let registration = self.registrations.get(&request.model).ok_or_else(|| {
            ConfiguredDeviceError::UnknownVirtualDeviceModel {
                model: request.model.clone(),
            }
        })?;
        (registration.registration.create)(id, request, context)
    }
}

impl Default for ConfiguredDeviceCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ConfiguredDeviceCatalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfiguredDeviceCatalog")
            .field("models", &self.registrations.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Failure while validating, registering, or instantiating a configured device model.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ConfiguredDeviceError {
    /// The catalog has no constructor registered for the requested model.
    #[error("unknown virtual device model '{model}'")]
    UnknownVirtualDeviceModel {
        /// Model name requested by the device configuration.
        model: String,
    },
    /// Two owners attempted to register the same model name.
    #[error(
        "virtual device model '{model}' from '{duplicate_owner}' is already registered by \
         '{first_owner}'"
    )]
    DuplicateModel {
        /// Model name registered more than once.
        model: String,
        /// Owner that first registered the model.
        first_owner: String,
        /// Owner that attempted the duplicate registration.
        duplicate_owner: String,
    },
    /// A model name is empty or uses unsupported characters.
    #[error("invalid virtual device model name '{model}'")]
    InvalidModelName {
        /// The rejected model name.
        model: String,
    },
    /// The request's `options` table is invalid for the selected model.
    #[error("invalid options for virtual device '{device}' ({model}): {detail}")]
    InvalidOptions {
        /// Identifier of the virtual device with invalid options.
        device: String,
        /// Model name used to interpret the options.
        model: String,
        /// Diagnostic explaining the invalid option.
        detail: String,
    },
    /// The registered model constructor could not create the device node.
    #[error("failed to instantiate virtual device '{device}' ({model}): {detail}")]
    Instantiation {
        /// Identifier of the virtual device being instantiated.
        device: String,
        /// Model name whose constructor failed.
        model: String,
        /// Diagnostic from the model constructor.
        detail: String,
    },
    /// The request ID cannot be converted into a device-node identifier.
    #[error("invalid virtual device id '{device}': {detail}")]
    InvalidDeviceId {
        /// Raw identifier from the device request.
        device: String,
        /// Diagnostic from device-node identifier validation.
        detail: String,
    },
}

fn validate_model_name(name: &str) -> Result<(), ConfiguredDeviceError> {
    let valid = !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        });
    if valid {
        Ok(())
    } else {
        Err(ConfiguredDeviceError::InvalidModelName { model: name.into() })
    }
}
