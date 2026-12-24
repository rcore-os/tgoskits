//! AxVM-owned error contract.

use std::{fmt::Display, format, string::String};

use axaddrspace::AddrSpaceError;
use axdevice::{DeviceManagerError, ResourcePlanningError};
use axdevice_base::{DeviceError, IrqError, RegistryError};
use axhvc::HyperCallError;
use axvmconfig::AxVmConfigError;

use crate::{VMId, VmStatus};

/// Result type returned by AxVM operations.
pub type AxVmResult<T = ()> = Result<T, AxVmError>;

/// Errors reported by AxVM to a hypervisor application.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AxVmError {
    /// Allocation-free hardware failure carried out of a CPU-bound scope.
    #[error("virtualization operation {operation} failed: {source}")]
    Backend {
        /// Name of the CPU-bound virtualization operation that failed.
        operation: &'static str,
        /// Allocation-free backend error preserving hardware-specific facts.
        source: axvm_types::VmBackendError,
    },
    /// Carries native GIC facts out of a hardware binding without formatting.
    #[cfg(target_arch = "aarch64")]
    #[error("virtual interrupt operation {operation} failed: {source}")]
    InterruptController {
        /// Name of the virtual interrupt operation that failed.
        operation: &'static str,
        /// Native GIC error preserved without formatting.
        source: arm_vgic::VgicError,
    },
    /// A vCPU transition was rejected without formatting in a pinned scope.
    #[error("invalid vCPU state: expected {expected:?}, observed {actual:?}")]
    VcpuState {
        /// State required for the requested transition.
        expected: crate::VmVcpuState,
        /// State observed when the transition was attempted.
        actual: crate::VmVcpuState,
    },
    /// The operation belongs to an execution period that has retired.
    #[error("stale VM run {expected:?}; current run is {current:?}")]
    StaleRun {
        /// Run whose state the operation expected to observe.
        expected: crate::RunId,
        /// Most recently started run, or `None` if no run has started.
        current: Option<crate::RunId>,
    },
    /// The operation describes a memory generation the run has already replaced.
    #[error("stale memory revision {expected:?}; current revision is {current:?}")]
    StaleRevision {
        /// Memory revision the operation expected to observe.
        expected: crate::MemoryRevision,
        /// Most recently published memory revision.
        current: crate::MemoryRevision,
    },
    /// The control endpoint no longer admits commands for this instance.
    #[error("VM {vm:?} command entry is closed")]
    EntryClosed {
        /// Identity of the VM whose command endpoint is closed.
        vm: crate::VmKey,
    },
    /// The command owner exited before publishing a final result.
    #[error("VM operation {operation:?} was cancelled")]
    OperationCancelled {
        /// Identifier of the operation that did not complete.
        operation: crate::OperationId,
    },
    /// The VM configuration is internally inconsistent or malformed.
    #[error("invalid VM configuration: {detail}")]
    InvalidConfig {
        /// Diagnostic describing the malformed or inconsistent configuration.
        detail: String,
    },
    /// An operation received an invalid argument.
    #[error("invalid input for {operation}: {detail}")]
    InvalidInput {
        /// Operation that rejected its input.
        operation: &'static str,
        /// Diagnostic explaining why the argument is invalid.
        detail: String,
    },
    /// Runtime state does not allow the requested operation.
    #[error("invalid state for {operation}: {detail}")]
    InvalidState {
        /// Operation that could not run in the current state.
        operation: &'static str,
        /// Diagnostic describing the conflicting runtime state.
        detail: String,
    },
    /// A lifecycle transition is not valid.
    #[error("invalid VM lifecycle transition during {operation}: {from:?} -> {to:?}")]
    InvalidTransition {
        /// Lifecycle state before the rejected transition.
        from: VmStatus,
        /// Requested target lifecycle state.
        to: VmStatus,
        /// Lifecycle operation that requested the transition.
        operation: &'static str,
    },
    /// A lifecycle operation failed and its compensating cleanup also failed.
    #[error(
        "VM lifecycle operation {operation} failed: {primary}; rollback also failed: {rollback}"
    )]
    LifecycleRollback {
        /// Lifecycle operation that failed and required rollback.
        operation: &'static str,
        /// Formatted error from the original operation failure.
        primary: String,
        /// Formatted error from the compensating cleanup attempt.
        rollback: String,
    },
    /// No registered VM has the requested identifier.
    #[error("VM {vm_id} was not found")]
    VmNotFound {
        /// Numeric VM identifier that is not registered.
        vm_id: VMId,
    },
    /// A required VM resource is unavailable.
    #[error("VM resource {resource} is unavailable: {detail}")]
    ResourceUnavailable {
        /// Kind or name of the missing VM resource.
        resource: &'static str,
        /// Context identifying why the resource cannot be provided.
        detail: String,
    },
    /// A VM resource conflicts with an existing resource.
    #[error("VM resource {resource} conflicts: {detail}")]
    ResourceConflict {
        /// Kind or name of the conflicting VM resource.
        resource: &'static str,
        /// Context describing the conflicting owner or range.
        detail: String,
    },
    /// A physical device is permanently owned by the host.
    #[error("physical device {path} is a host-owned device")]
    HostOwnedDevice {
        /// Device path or identifier permanently owned by the host.
        path: String,
    },
    /// The requested operation is not implemented by this host or backend.
    #[error("unsupported VM operation {operation}: {detail}")]
    Unsupported {
        /// Operation not supported by the selected host or backend.
        operation: &'static str,
        /// Context describing the unsupported capability.
        detail: String,
    },
    /// Host memory allocation failed.
    #[error("out of memory while {operation}")]
    OutOfMemory {
        /// Operation whose host allocation failed.
        operation: &'static str,
    },
    /// The host could not serve a contiguous guest RAM request.
    #[error("cannot allocate {pages} guest RAM pages with alignment {alignment:#x} in {range:?}")]
    GuestRamAllocation {
        /// Number of contiguous guest RAM pages that were requested.
        pages: usize,
        /// Required alignment of the guest RAM run in bytes.
        alignment: usize,
        /// Optional guest physical address window the run had to fit into.
        range: Option<(usize, usize)>,
    },
    /// Guest boot preparation or image loading failed.
    #[error("guest boot operation {operation} failed: {detail}")]
    Boot {
        /// Guest boot preparation or image-loading step that failed.
        operation: &'static str,
        /// Diagnostic from image loading or boot planning.
        detail: String,
    },
    /// Guest memory or nested-paging work failed.
    #[error("VM memory operation {operation} failed: {detail}")]
    Memory {
        /// Guest memory or nested-paging operation that failed.
        operation: &'static str,
        /// Diagnostic from the mapping or memory backend.
        detail: String,
    },
    /// Virtual-device setup or emulation failed.
    #[error("VM device operation {operation} failed: {detail}")]
    Device {
        /// Virtual-device setup or emulation step that failed.
        operation: &'static str,
        /// Diagnostic from the device runtime or backend.
        detail: String,
    },
    /// A virtual CPU operation failed.
    #[error("vCPU operation {operation} failed: {detail}")]
    Vcpu {
        /// Virtual CPU setup, entry, or exit step that failed.
        operation: &'static str,
        /// Diagnostic from the architecture vCPU backend.
        detail: String,
    },
    /// Interrupt routing or injection failed.
    #[error("VM interrupt operation {operation} failed: {detail}")]
    Interrupt {
        /// Interrupt routing, delivery, or teardown step that failed.
        operation: &'static str,
        /// Diagnostic from the interrupt controller or routing layer.
        detail: String,
    },
    /// A host capability used by AxVM failed.
    #[error("host operation {operation} failed: {detail}")]
    Host {
        /// Host capability operation that failed.
        operation: &'static str,
        /// Diagnostic from the host adapter.
        detail: String,
    },
    /// Deterministic virtual-device resource planning failed.
    #[error(transparent)]
    DeviceResourcePlanning(#[from] ResourcePlanningError),
    /// Host-derived GIC firmware geometry is invalid.
    #[error(transparent)]
    GuestGicProfile(#[from] crate::machine::GuestGicProfileError),
    /// Host-derived PLIC firmware geometry is invalid.
    #[error(transparent)]
    GuestPlicProfile(#[from] crate::machine::GuestPlicProfileError),
}

impl AxVmError {
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn interrupt_controller(
        operation: &'static str,
        source: arm_vgic::VgicError,
    ) -> Self {
        Self::InterruptController { operation, source }
    }

    pub(crate) const fn invalid_transition(
        from: VmStatus,
        to: VmStatus,
        operation: &'static str,
    ) -> Self {
        Self::InvalidTransition {
            from,
            to,
            operation,
        }
    }

    pub(crate) fn lifecycle_rollback(
        operation: &'static str,
        primary: impl Display,
        rollback: impl Display,
    ) -> Self {
        Self::LifecycleRollback {
            operation,
            primary: format!("{primary}"),
            rollback: format!("{rollback}"),
        }
    }

    pub(crate) fn invalid_config(detail: impl Display) -> Self {
        Self::InvalidConfig {
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn invalid_input(operation: &'static str, detail: impl Display) -> Self {
        Self::InvalidInput {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn invalid_state(operation: &'static str, detail: impl Display) -> Self {
        Self::InvalidState {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn resource_unavailable(resource: &'static str, detail: impl Display) -> Self {
        Self::ResourceUnavailable {
            resource,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn resource_conflict(resource: &'static str, detail: impl Display) -> Self {
        Self::ResourceConflict {
            resource,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn unsupported(operation: &'static str, detail: impl Display) -> Self {
        Self::Unsupported {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn memory(operation: &'static str, detail: impl Display) -> Self {
        Self::Memory {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn device(operation: &'static str, detail: impl Display) -> Self {
        Self::Device {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn vcpu(operation: &'static str, detail: impl Display) -> Self {
        Self::Vcpu {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn interrupt(operation: &'static str, detail: impl Display) -> Self {
        Self::Interrupt {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn host(operation: &'static str, detail: impl Display) -> Self {
        Self::Host {
            operation,
            detail: format!("{detail}"),
        }
    }

    pub(crate) fn from_addrspace(operation: &'static str, error: AddrSpaceError) -> Self {
        match error {
            AddrSpaceError::OutOfRange { .. }
            | AddrSpaceError::Unaligned { .. }
            | AddrSpaceError::AddressOverflow { .. }
            | AddrSpaceError::InvalidMapping => Self::invalid_input(operation, error),
            AddrSpaceError::MappingConflict => Self::resource_conflict(
                "guest address range",
                format_args!("{operation} failed: {error}"),
            ),
            AddrSpaceError::UnleasedBacking
            | AddrSpaceError::MappingState
            | AddrSpaceError::NeedsRepair
            | AddrSpaceError::Unmapped { .. }
            | AddrSpaceError::InsufficientAccess { .. } => Self::memory(operation, error),
        }
    }
}

impl From<DeviceError> for AxVmError {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::InvalidInput { operation, detail } => {
                Self::InvalidInput { operation, detail }
            }
            DeviceError::InvalidData { detail, .. } => Self::InvalidConfig { detail },
            DeviceError::Unsupported { operation, detail } => {
                Self::Unsupported { operation, detail }
            }
            DeviceError::OutOfMemory { operation } => Self::OutOfMemory { operation },
            DeviceError::ResourceBusy {
                operation,
                resource,
            } => {
                Self::resource_conflict("device resource", format_args!("{operation}: {resource}"))
            }
            error => Self::device("access virtual device", error),
        }
    }
}

impl From<AxVmConfigError> for AxVmError {
    fn from(error: AxVmConfigError) -> Self {
        Self::invalid_config(error)
    }
}

impl From<HyperCallError> for AxVmError {
    fn from(error: HyperCallError) -> Self {
        match error {
            HyperCallError::InvalidCode(error) => Self::invalid_input("decode hypercall", error),
            HyperCallError::Unsupported { code, detail } => Self::Unsupported {
                operation: "execute hypercall",
                detail: format!("hypercall {code:?}: {detail}"),
            },
            HyperCallError::InvalidParameter {
                code,
                parameter,
                detail,
            } => Self::InvalidInput {
                operation: "execute hypercall",
                detail: format!("hypercall {code:?} parameter {parameter}: {detail}"),
            },
            HyperCallError::InvalidState { code, detail } => Self::InvalidState {
                operation: "execute hypercall",
                detail: format!("hypercall {code:?}: {detail}"),
            },
            HyperCallError::ResourceNotFound {
                code,
                resource,
                detail,
            } => Self::resource_unavailable(
                "hypercall resource",
                format_args!("hypercall {code:?} could not find {resource}: {detail}"),
            ),
            HyperCallError::ResourceConflict {
                code,
                resource,
                detail,
            } => Self::resource_conflict(
                "hypercall resource",
                format_args!("hypercall {code:?} conflict for {resource}: {detail}"),
            ),
            HyperCallError::OutOfMemory { operation, .. } => Self::OutOfMemory { operation },
            HyperCallError::GuestMemoryAccess {
                code,
                operation,
                address,
                detail,
            } => Self::Memory {
                operation,
                detail: format!("hypercall {code:?} guest address {address:#x}: {detail}"),
            },
            HyperCallError::Internal {
                code,
                operation,
                detail,
            } => Self::Host {
                operation,
                detail: format!("hypercall {code:?}: {detail}"),
            },
        }
    }
}

impl From<IrqError> for AxVmError {
    fn from(error: IrqError) -> Self {
        Self::interrupt("route virtual device interrupt", error)
    }
}

impl From<RegistryError> for AxVmError {
    fn from(error: RegistryError) -> Self {
        match error {
            RegistryError::AddressConflict { .. } => {
                Self::resource_conflict("device address range", error)
            }
            RegistryError::IrqLineConflict { .. } => {
                Self::resource_conflict("device IRQ line", error)
            }
            RegistryError::InvalidResource { .. } => {
                Self::invalid_input("register virtual device", error)
            }
            RegistryError::InvalidState { .. } => {
                Self::invalid_state("register virtual device", error)
            }
            RegistryError::BusKindNotSupported { .. } | RegistryError::ArchNotSupported { .. } => {
                Self::unsupported("register virtual device", error)
            }
        }
    }
}

impl From<DeviceManagerError> for AxVmError {
    fn from(error: DeviceManagerError) -> Self {
        match error {
            DeviceManagerError::InvalidConfig { detail, .. } => Self::InvalidConfig { detail },
            DeviceManagerError::InvalidInput { operation, detail } => {
                Self::InvalidInput { operation, detail }
            }
            DeviceManagerError::ResourceNotFound {
                operation,
                resource,
            } => Self::resource_unavailable(
                "device resource",
                format_args!("{operation}: {resource}"),
            ),
            DeviceManagerError::ResourceConflict { operation, detail } => {
                Self::resource_conflict("device resource", format_args!("{operation}: {detail}"))
            }
            DeviceManagerError::OutOfMemory { operation } => Self::OutOfMemory { operation },
            DeviceManagerError::Unsupported { operation, detail } => {
                Self::Unsupported { operation, detail }
            }
            DeviceManagerError::Irq(error) => error.into(),
            DeviceManagerError::Registry(error) => error.into(),
            DeviceManagerError::Device(error) => error.into(),
            error => Self::device("manage virtual devices", error),
        }
    }
}

macro_rules! ax_err_type {
    (InvalidInput $(, $detail:expr)?) => {
        $crate::AxVmError::invalid_input(module_path!(), $crate::ax_err_type!(@detail $($detail)?))
    };
    (InvalidData $(, $detail:expr)?) => {
        $crate::AxVmError::invalid_config($crate::ax_err_type!(@detail $($detail)?))
    };
    (BadState $(, $detail:expr)?) => {
        $crate::AxVmError::invalid_state(module_path!(), $crate::ax_err_type!(@detail $($detail)?))
    };
    (NotFound $(, $detail:expr)?) => {
        $crate::AxVmError::resource_unavailable("requested resource", $crate::ax_err_type!(@detail $($detail)?))
    };
    (AlreadyExists $(, $detail:expr)?) => {
        $crate::AxVmError::resource_conflict("requested resource", $crate::ax_err_type!(@detail $($detail)?))
    };
    (AddrInUse $(, $detail:expr)?) => {
        $crate::AxVmError::resource_conflict("address range", $crate::ax_err_type!(@detail $($detail)?))
    };
    (ResourceBusy $(, $detail:expr)?) => {
        $crate::AxVmError::resource_conflict("requested resource", $crate::ax_err_type!(@detail $($detail)?))
    };
    (Unsupported $(, $detail:expr)?) => {
        $crate::AxVmError::unsupported(module_path!(), $crate::ax_err_type!(@detail $($detail)?))
    };
    (NoMemory $(, $detail:expr)?) => {
        $crate::AxVmError::OutOfMemory { operation: module_path!() }
    };
    (Io $(, $detail:expr)?) => {
        $crate::AxVmError::host(module_path!(), $crate::ax_err_type!(@detail $($detail)?))
    };
    (@detail $detail:expr) => { $detail };
    (@detail) => { "no additional detail" };
}

macro_rules! ax_err {
    ($kind:ident $(, $detail:expr)? $(,)?) => {
        Err($crate::ax_err_type!($kind $(, $detail)?))
    };
}

pub(crate) use ax_err;
pub(crate) use ax_err_type;

impl From<crate::services::SignalError> for AxVmError {
    fn from(error: crate::services::SignalError) -> Self {
        Self::interrupt("runtime signal", error)
    }
}

#[cfg(test)]
mod tests {
    use std::string::ToString;

    use super::*;

    #[test]
    fn domain_errors_preserve_operation_context() {
        let error = AxVmError::memory("map guest region", "address conflict");

        assert!(matches!(error, AxVmError::Memory { .. }));
        assert_eq!(
            error.to_string(),
            "VM memory operation map guest region failed: address conflict"
        );
    }

    #[test]
    fn lower_layer_failures_map_to_matching_domains() {
        let cases = [
            AxVmError::memory("map stage-2 page", "invalid address"),
            AxVmError::device("register UART", "address in use"),
            AxVmError::vcpu("create vCPU", "backend rejected setup"),
            AxVmError::interrupt("inject IRQ", "controller unavailable"),
            AxVmError::host("enable virtualization", "unsupported CPU"),
        ];

        assert!(matches!(cases[0], AxVmError::Memory { .. }));
        assert!(matches!(cases[1], AxVmError::Device { .. }));
        assert!(matches!(cases[2], AxVmError::Vcpu { .. }));
        assert!(matches!(cases[3], AxVmError::Interrupt { .. }));
        assert!(matches!(cases[4], AxVmError::Host { .. }));
        for error in cases {
            let display = error.to_string();
            assert!(display.contains("operation"));
            assert!(display.contains("failed"));
        }
    }

    #[test]
    fn resource_and_capacity_errors_are_matchable() {
        let conflict = AxVmError::resource_conflict("guest address range", "already mapped");
        let exhausted = AxVmError::OutOfMemory {
            operation: "allocate guest RAM",
        };

        assert!(matches!(conflict, AxVmError::ResourceConflict { .. }));
        assert_eq!(
            conflict.to_string(),
            "VM resource guest address range conflicts: already mapped"
        );
        assert_eq!(
            exhausted.to_string(),
            "out of memory while allocate guest RAM"
        );
    }

    #[test]
    fn address_space_errors_map_to_axvm_domains() {
        assert!(matches!(
            AxVmError::from_addrspace("map guest RAM", AddrSpaceError::MappingConflict),
            AxVmError::ResourceConflict {
                resource: "guest address range",
                ..
            }
        ));
        assert!(matches!(
            AxVmError::from_addrspace(
                "map guest RAM",
                AddrSpaceError::Unaligned {
                    subject: "mapping size",
                    value: 1,
                    alignment: 0x1000,
                },
            ),
            AxVmError::InvalidInput {
                operation: "map guest RAM",
                ..
            }
        ));
        assert!(matches!(
            AxVmError::from_addrspace("query guest RAM", AddrSpaceError::MappingState),
            AxVmError::Memory {
                operation: "query guest RAM",
                ..
            }
        ));
    }

    #[test]
    fn configuration_errors_map_to_invalid_config() {
        let config_error = AxVmConfigError::UnsupportedBootProtocol {
            protocol: axvmconfig::VMBootProtocol::Uefi,
            arch: "aarch64".to_string(),
        };

        let error: AxVmError = config_error.into();

        assert!(matches!(error, AxVmError::InvalidConfig { .. }));
        assert!(error.to_string().contains("Uefi"));
        assert!(error.to_string().contains("aarch64"));
    }

    #[test]
    fn hypercall_errors_map_to_matching_axvm_domains() {
        let code = axhvc::HyperCallCode::PSCICpuOn;
        let invalid_code = AxVmError::from(HyperCallError::from(axhvc::InvalidHyperCallCode(0xff)));
        let cases = [
            AxVmError::from(HyperCallError::InvalidParameter {
                code,
                parameter: "entry_point",
                detail: "unaligned".to_string(),
            }),
            AxVmError::from(HyperCallError::InvalidState {
                code,
                detail: "vCPU is running".to_string(),
            }),
            AxVmError::from(HyperCallError::ResourceNotFound {
                code,
                resource: "vCPU 7".to_string(),
                detail: "not registered".to_string(),
            }),
            AxVmError::from(HyperCallError::ResourceConflict {
                code,
                resource: "vCPU 7".to_string(),
                detail: "already registered".to_string(),
            }),
            AxVmError::from(HyperCallError::OutOfMemory {
                code,
                operation: "allocate vCPU state",
            }),
            AxVmError::from(HyperCallError::GuestMemoryAccess {
                code,
                operation: "read entry point",
                address: 0x4000,
                detail: "unmapped".to_string(),
            }),
            AxVmError::from(HyperCallError::Unsupported {
                code,
                detail: "disabled".to_string(),
            }),
            AxVmError::from(HyperCallError::Internal {
                code,
                operation: "initialize vCPU",
                detail: "mapping failed".to_string(),
            }),
        ];

        assert!(matches!(invalid_code, AxVmError::InvalidInput { .. }));
        assert!(invalid_code.to_string().contains("0xff"));
        assert!(matches!(cases[0], AxVmError::InvalidInput { .. }));
        assert!(matches!(cases[1], AxVmError::InvalidState { .. }));
        assert!(matches!(cases[2], AxVmError::ResourceUnavailable { .. }));
        assert!(matches!(cases[3], AxVmError::ResourceConflict { .. }));
        assert!(matches!(cases[4], AxVmError::OutOfMemory { .. }));
        assert!(matches!(cases[5], AxVmError::Memory { .. }));
        assert!(matches!(cases[6], AxVmError::Unsupported { .. }));
        assert!(matches!(cases[7], AxVmError::Host { .. }));
    }
}
