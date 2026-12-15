//! AxVM adapter for the ivshmem PCI endpoint.
//!
//! This module converts guest configuration into a reservation-backed PCI
//! function. Link identity, register semantics, and the shared BAR2 backing
//! live in `axdevice::ivshmem`; this file only parses options, declares PCI
//! resources, and routes BAR accesses to the reservation's link.

use std::{
    format,
    string::ToString,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use ax_std::os::arceos::sync::RawSpinLock;
use axdevice::*;
use axdevice_base::{
    AccessWidth, Device, DeviceAccess, DeviceContext, DeviceError, DeviceResult,
    InterruptControllerId, ItsId, MsiEndpoint, Resource,
};
use axvmconfig::VirtualDeviceRequest;

use crate::{ConfiguredDeviceError, ConfiguredModelRegistration, DeviceInstantiationContext};

const MODEL: &str = "ivshmem-pci";
/// Legacy QEMU ivshmem VID:DID retained as an explicit compatibility alias.
/// Drivers must additionally verify the AxVisor class, revision, and 0x09
/// transport capability before binding.
const IVSHMEM_VENDOR_ID: u16 = 0x1af4;
const IVSHMEM_DEVICE_ID: u16 = 0x1110;
const IVSHMEM_CLASS: PciClass = PciClass::new(0xff, 0x00, 0x00);
/// The single AxVisor ivshmem transport revision.
///
/// One revision covers both cache policies: the capability `protocol` field
/// selects non-cacheable (`0x4000`) or write-back (`0x4001`), so a driver never
/// has to branch on the revision. The fixed upstream `uio_ivshmem` module
/// requires revision 1 and fails the probe before touching BAR2.
const IVSHMEM_REVISION: u8 = 3;
const AXVISOR_TRANSPORT_CAPABILITY_ID: u8 = 0x09;
const AXVISOR_TRANSPORT_CAPABILITY_LENGTH: u8 = 36;
const AXVISOR_TRANSPORT_CAPABILITY_VERSION: u8 = 2;
const AXVISOR_TRANSPORT_CAPABILITY_MAGIC: u32 = 0x5649_5841; // "AXIV"
const AXVISOR_TRANSPORT_PROTOCOL_NC: u16 = 0x4000;
const AXVISOR_TRANSPORT_PROTOCOL_WB: u16 = 0x4001;
const AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH: u32 = 1 << 0;
/// Wire bit documented by `axivshmem::IVSHMEM_PCI_FEATURE_MESSAGE_LANES`.
const AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES: u32 = 1 << 1;
/// The endpoint publishes the 128-bit BAR0 doorbell-source bitmap.
const AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP: u32 = 1 << 2;
const AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE: usize = 34;
/// BAR0 is the ivshmem register page. BAR1 carries the MSI-X table/PBA
/// window, and BAR2 is the prefetchable shared memory of one link.
const REGISTER_BAR_INDEX: u8 = 0;
const SHARED_MEMORY_BAR_INDEX: u8 = 2;
const MSI_RESOURCE_SLOT: &str = "ivshmem-msix";
/// Endpoint-local identifier of the MSI-X Message Control config effect.
const MSIX_MESSAGE_CONTROL_EFFECT: PciConfigEffectId = PciConfigEffectId::new(0);
/// Capability-relative offset of the Message Control register.
const MSIX_MESSAGE_CONTROL_OFFSET: u8 = 2;
const REGISTER_ACCESS_WIDTH_DETAIL: &str =
    "ivshmem BAR0 registers only accept aligned 32-bit accesses";

/// Returns the capability protocol value of the confirmed memory type.
const fn transport_protocol(memory_type: SharedMemoryType) -> u16 {
    match memory_type {
        SharedMemoryType::NonCacheable => AXVISOR_TRANSPORT_PROTOCOL_NC,
        SharedMemoryType::WriteBack => AXVISOR_TRANSPORT_PROTOCOL_WB,
    }
}

fn axvisor_transport_capability(
    profile: LinkProfile,
    memory_type: SharedMemoryType,
    epoch_base_offset: u64,
    epoch_stride: u64,
) -> PciResult<PciCapabilitySpec> {
    let invalid = |field: &str| PciError::InvalidCapability {
        detail: format!("ivshmem {field} does not fit the AxVisor transport capability"),
    };
    let epoch_base_offset = u32::try_from(epoch_base_offset).map_err(|_| invalid("epoch base"))?;
    let epoch_stride = u32::try_from(epoch_stride).map_err(|_| invalid("epoch stride"))?;
    let common_size = u32::try_from(profile.common_size()).map_err(|_| invalid("common size"))?;
    let output_size = u32::try_from(profile.output_size()).map_err(|_| invalid("output size"))?;
    let protocol = transport_protocol(memory_type);
    let features = AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH
        | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
        | if profile.message_lanes() {
            AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        } else {
            0
        };
    let mut body = [0u8; AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE];
    body[0] = AXVISOR_TRANSPORT_CAPABILITY_LENGTH;
    body[1] = AXVISOR_TRANSPORT_CAPABILITY_VERSION;
    body[2..6].copy_from_slice(&AXVISOR_TRANSPORT_CAPABILITY_MAGIC.to_le_bytes());
    body[6..8].copy_from_slice(&protocol.to_le_bytes());
    body[10..14].copy_from_slice(&features.to_le_bytes());
    body[14..18].copy_from_slice(&epoch_base_offset.to_le_bytes());
    body[18..22].copy_from_slice(&epoch_stride.to_le_bytes());
    body[22..26].copy_from_slice(&common_size.to_le_bytes());
    body[26..30].copy_from_slice(&output_size.to_le_bytes());
    body[30..34].copy_from_slice(&u32::from(profile.max_peers()).to_le_bytes());
    PciCapabilitySpec::new(
        PciCapabilityId::new(AXVISOR_TRANSPORT_CAPABILITY_ID),
        body.to_vec(),
        std::vec![0u8; AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE],
    )
}

const REGISTRATION: ConfiguredModelRegistration = ConfiguredModelRegistration {
    model: MODEL,
    create: create_device_node,
};

pub(super) fn register(
    catalog: &mut crate::ConfiguredDeviceCatalog,
) -> Result<(), ConfiguredDeviceError> {
    catalog.register(module_path!(), REGISTRATION)
}

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct IvshmemPciOptions {
    /// Communication-group identity; peers of one group must use the same value.
    group_id: u32,
    /// Peer slot inside the link; dense IDs within `0..max_peers`.
    peer_id: u16,
    /// Peer count of the link; every peer of one link declares the same
    /// value.
    max_peers: u16,
    /// Common-section size in bytes; omitted values default to 0.
    /// Message-lane profiles require 0.
    #[serde(default)]
    common_size: u64,
    /// Per-peer output-section size in bytes.
    output_size: u64,
    /// Use per-peer Message V1 lanes in every owner output section.
    /// This is enabled by default; legacy raw/pair profiles must disable it
    /// explicitly. Message lanes require 3..=100 peers, no common section, and
    /// enough output space for a complete lane to every other peer.
    /// Message-lane BAR2 defaults to write-back unless `bar2_cache` explicitly
    /// selects non-cacheable.
    #[serde(default = "default_message_lanes")]
    message_lanes: bool,
    /// BAR2 guest cache policy. Write-back is an administrator assertion that
    /// the host and every attached managed guest provide coherent Normal
    /// Inner Shareable Write-Back mappings. Accepted values are
    /// `"non-cacheable"` and `"write-back"`. When omitted, raw profiles retain
    /// the legacy non-cacheable default and message-lane profiles default to
    /// write-back.
    #[serde(default)]
    bar2_cache: Option<Bar2CacheOption>,
}

fn default_message_lanes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Bar2CacheOption {
    NonCacheable,
    WriteBack,
}

impl From<Bar2CacheOption> for Bar2CachePolicy {
    fn from(option: Bar2CacheOption) -> Self {
        match option {
            Bar2CacheOption::NonCacheable => Self::NonCacheable,
            Bar2CacheOption::WriteBack => Self::WriteBack,
        }
    }
}

fn profile_from_options(options: &IvshmemPciOptions) -> Result<LinkProfile, IvshmemError> {
    let profile = if options.message_lanes {
        LinkProfile::new_message_lanes(options.max_peers, options.common_size, options.output_size)?
    } else {
        LinkProfile::new(options.max_peers, options.common_size, options.output_size)?
    };
    match options.bar2_cache {
        Some(bar2_cache) => profile.with_bar2_cache_policy(bar2_cache.into()),
        None => Ok(profile),
    }
}

fn create_device_node(
    id: DeviceNodeId,
    request: &VirtualDeviceRequest,
    context: &DeviceInstantiationContext,
) -> Result<DeviceNodeSpec, ConfiguredDeviceError> {
    let options = request
        .deserialize_options::<IvshmemPciOptions>()
        .map_err(|error| ConfiguredDeviceError::InvalidOptions {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: error.to_string(),
        })?;
    let profile =
        profile_from_options(&options).map_err(|error| ConfiguredDeviceError::Instantiation {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: error.to_string(),
        })?;
    // The endpoint must attach to whatever PCI root this architecture builds
    // for the VM; a missing default means the VM has no PCI host at all, which
    // is a configuration error rather than a silent fallback.
    let pci_host = context.default_pci_host_key().cloned().ok_or_else(|| {
        ConfiguredDeviceError::Instantiation {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: "ivshmem-pci requires a configured PCI host for this architecture".into(),
        }
    })?;
    let registry =
        context
            .ivshmem_registry()
            .ok_or_else(|| ConfiguredDeviceError::Instantiation {
                device: request.id.clone(),
                model: request.model.clone(),
                detail: "no ivshmem link registry was injected into this VM".into(),
            })?;
    let (message_controller, its) = context.default_message_controller().ok_or_else(|| {
        ConfiguredDeviceError::Instantiation {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: "no message-signaled interrupt domain was injected into this VM".into(),
        }
    })?;
    let message_controller_node = context
        .default_message_controller_node()
        .cloned()
        .ok_or_else(|| ConfiguredDeviceError::Instantiation {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: "the message-signaled interrupt domain has no graph owner".into(),
        })?;
    if profile.bar2_cache_policy() == Bar2CachePolicy::WriteBack && !cfg!(target_arch = "aarch64") {
        return Err(ConfiguredDeviceError::InvalidOptions {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: "write-back BAR2 cache policy is supported only on AArch64 hosts".into(),
        });
    }
    let reservation = registry
        .reserve_with_profile(options.group_id, options.peer_id, profile)
        .map_err(|error| ConfiguredDeviceError::Instantiation {
            device: request.id.clone(),
            model: request.model.clone(),
            detail: match context.vm_id() {
                Some(vm_id) => format!("vm {vm_id}: {error}"),
                None => error.to_string(),
            },
        })?;
    Ok(DeviceNodeSpec::virtual_device(
        id,
        Arc::new(IvshmemPciModel {
            reservation,
            message_controller,
            its,
            pci_host,
        }),
    )
    .with_dependency(message_controller_node))
}

struct IvshmemPciModel {
    reservation: PeerReservation,
    message_controller: InterruptControllerId,
    its: ItsId,
    /// Architecture-selected default PCI root bus of this VM.
    pci_host: PciHostKey,
}

impl DeviceModel for IvshmemPciModel {
    fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
        let profile = self.reservation.link().profile();
        // Publish the memory type the backing really carries, so a peer never
        // negotiates a transport protocol the mapped bytes do not follow. The
        // link stays active while this reservation holds a slot.
        let memory_type = self
            .reservation
            .link()
            .backing()
            .map_err(|error| DeviceManagerError::InvalidState {
                operation: "declare ivshmem requirements",
                detail: error.to_string(),
            })?
            .memory_type();
        let register_bar =
            PciMemoryBar::new(PciBarIndex::new(REGISTER_BAR_INDEX)?, REGISTER_PAGE_SIZE)?;
        let msix_bar = PciMemoryBar::new(PciBarIndex::new(MSIX_BAR_INDEX)?, MSIX_BAR_SIZE)?;
        let shared_memory_bar = PciMemoryBar::new(
            PciBarIndex::new(SHARED_MEMORY_BAR_INDEX)?,
            self.reservation.link().bar2_size(),
        )?
        .prefetchable();
        let function = PciFunctionRequirement::new(
            self.pci_host.clone(),
            PciEndpointIdentity::new(IVSHMEM_VENDOR_ID, IVSHMEM_DEVICE_ID, IVSHMEM_CLASS)
                .with_revision(IVSHMEM_REVISION),
        )
        .with_bar(register_bar)?
        .with_bar(msix_bar)?
        .with_bar(shared_memory_bar)?
        .with_capability(msix_capability_spec(1, MSIX_MESSAGE_CONTROL_EFFECT)?)
        .with_capability(axvisor_transport_capability(
            profile,
            memory_type,
            self.reservation.link().layout().peer_epoch_base_offset(),
            self.reservation.link().layout().peer_epoch_stride(),
        )?);
        DeviceRequirements::new()
            .with_msi(
                ResourceSlot::new(MSI_RESOURCE_SLOT)?,
                MsiResourceRequest::new(
                    self.message_controller,
                    self.its,
                    1,
                    ResourceRequest::Auto,
                    ResourceRequest::Auto,
                    ResourceRequest::Auto,
                )?,
            )?
            .with_pci_function(function)
    }

    fn firmware(&self) -> DeviceFirmwareSpec {
        DeviceFirmwareSpec::None
    }

    fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
        // The reservation survives build retries; only one endpoint may be
        // attached at a time, and a failed bundle drops its attachment.
        let attachment =
            self.reservation
                .attach()
                .map_err(|error| DeviceManagerError::InvalidState {
                    operation: "build ivshmem PCI endpoint",
                    detail: error.to_string(),
                })?;
        // BAR2 maps directly into the guest stage-2, so this endpoint needs
        // the VM's update port.
        let stage2_remap =
            context
                .stage2_remap()
                .ok_or_else(|| DeviceManagerError::InvalidConfig {
                    operation: "build ivshmem PCI endpoint",
                    detail: "no stage-2 update port was injected into this VM".into(),
                })?;
        let msi = context.msi(MSI_RESOURCE_SLOT)?;
        let registers = Arc::new(Mutex::new(IvshmemRegisters::new()));
        let msix = Arc::new(Mutex::new(MsixState::new()));
        let online = Arc::new(AtomicBool::new(true));
        let event_sink = Arc::new(MsixDoorbellSink::new(
            Arc::clone(&registers),
            Arc::clone(&msix),
            msi,
            Arc::clone(&online),
        ));
        let direct_plans =
            DirectPlanManager::new(context.node_id(), stage2_remap, Arc::clone(&online));
        let function = IvshmemPciFunction {
            attachment,
            registers,
            msix,
            event_sink: Arc::clone(&event_sink),
            online,
            stopped: AtomicBool::new(false),
            direct_plans,
        };
        function
            .attachment
            .set_event_sink(event_sink)
            .map_err(|error| DeviceManagerError::InvalidState {
                operation: "build ivshmem PCI endpoint",
                detail: error.to_string(),
            })?;
        let function = Arc::new(function);
        let mut bundle = DeviceBundle::new();
        bundle.add_pci_function(function)?;
        Ok(bundle)
    }
}

/// Config effects this endpoint implements through the PCI root.
static SUPPORTED_CONFIG_EFFECTS: [PciConfigEffectId; 1] = [MSIX_MESSAGE_CONTROL_EFFECT];

struct IvshmemPciFunction {
    attachment: PeerAttachment,
    registers: Arc<Mutex<IvshmemRegisters>>,
    /// MSI-X capability/table state shared with the doorbell sink.
    msix: Arc<Mutex<MsixState>>,
    /// Doorbell-to-MSI-X adapter used by unmask transitions for pending
    /// redelivery.
    event_sink: Arc<MsixDoorbellSink>,
    /// Cleared before any stop/reset teardown so a draining vCPU cannot make
    /// a stopped endpoint look online.
    online: Arc<AtomicBool>,
    /// Makes successful repeated stop calls idempotent.
    stopped: AtomicBool,
    /// Serialized ownership and revocation of this endpoint's BAR2 plan.
    direct_plans: DirectPlanManager,
}

/// Transactional owner of one endpoint's directly mapped BAR2 plan.
///
/// A BAR2 direct mapping is only meaningful while the guest has memory-space
/// decoding enabled: firmware enumerates BARs with decoding off and sets
/// `Command.MemorySpace` afterwards, and a guest may clear that bit again to
/// quiesce the device. The manager therefore records the last derived plan
/// together with the gate state and reconciles the guest stage-2 only when both
/// agree.
///
/// `transition` orders complete plan replacements, gate transitions and final
/// revocation. The stage-2 port is a leaf service for this lock: it performs
/// page-table work and never calls back into the endpoint, binding lifecycle,
/// or root. Holding the transition gate across that call therefore cannot form
/// a callback cycle or retain a blocking host lock.
struct DirectPlanManager {
    owner: DeviceNodeId,
    stage2_remap: Arc<dyn Stage2Remap>,
    online: Arc<AtomicBool>,
    transition: RawSpinLock<()>,
    state: RawSpinLock<DirectPlanState>,
}

/// Recorded BAR2 plan of one endpoint.
///
/// `plan` always describes the currently assigned BAR2 GPA, whether or not it
/// is installed, so the VM address-space build can reserve the range before the
/// guest enables decoding.
struct DirectPlanState {
    plan: Option<IvshmemDirectPlan>,
    /// Whether `plan` is currently installed in the guest stage-2.
    installed: bool,
    /// Newest accepted BAR relocation; older callbacks are ignored.
    latest_revision: Option<PciBarRevision>,
    /// Newest accepted command snapshot; older callbacks are ignored.
    latest_command_revision: Option<PciCommandRevision>,
    /// Guest `Command.MemorySpace` decode gate.
    memory_space_enabled: bool,
    /// BAR2 GPA restored by a PCI lifecycle reset.
    bound_gpa: Option<u64>,
}

impl DirectPlanManager {
    fn new(
        owner: DeviceNodeId,
        stage2_remap: Arc<dyn Stage2Remap>,
        online: Arc<AtomicBool>,
    ) -> Self {
        Self {
            owner,
            stage2_remap,
            online,
            transition: RawSpinLock::new(()),
            state: RawSpinLock::new(DirectPlanState {
                plan: None,
                installed: false,
                latest_revision: None,
                latest_command_revision: None,
                memory_space_enabled: false,
                bound_gpa: None,
            }),
        }
    }

    /// Records the bind-time plan and its power-on BAR2 GPA.
    ///
    /// Firmware has not enabled memory-space decoding yet at bind time, so the
    /// plan is usually recorded without touching stage-2. It is still reported
    /// through [`Self::mappings`] so the VM address-space build reserves the
    /// BAR2 GPA range before the first guest access.
    fn bind(&self, new_plan: IvshmemDirectPlan) -> DeviceResult {
        let bound_gpa = new_plan.bar2_gpa();
        let _transition = self.transition.lock_irqsave();
        self.ensure_online()?;
        self.reconcile(Some(new_plan))?;
        let mut state = self.state.lock_irqsave();
        state.latest_revision = Some(PciBarRevision::initial());
        state.bound_gpa = Some(bound_gpa);
        Ok(())
    }

    /// Records one accepted BAR2 relocation, ignoring stale callbacks.
    fn replace_ordered(
        &self,
        revision: PciBarRevision,
        new_plan: IvshmemDirectPlan,
    ) -> DeviceResult {
        let _transition = self.transition.lock_irqsave();
        self.ensure_online()?;
        if self
            .state
            .lock_irqsave()
            .latest_revision
            .is_some_and(|latest| revision <= latest)
        {
            return Ok(());
        }
        self.reconcile(Some(new_plan))?;
        self.state.lock_irqsave().latest_revision = Some(revision);
        Ok(())
    }

    /// Restores the power-on BAR2 plan after a PCI lifecycle reset.
    ///
    /// The root restored its power-on config too, so the command snapshot that
    /// comes with the reset decides the gate: a power-on `Command` keeps
    /// decoding disabled until the guest enables it again. The BAR revision
    /// keeps advancing across the reset, so the plan is replaced
    /// unconditionally just like the root's own BAR route.
    fn reset(&self, new_plan: IvshmemDirectPlan, command: PciCommandState) -> DeviceResult {
        let _transition = self.transition.lock_irqsave();
        self.ensure_online()?;
        let previous_gate = {
            let mut state = self.state.lock_irqsave();
            let previous = state.memory_space_enabled;
            state.memory_space_enabled = command.memory_space_enable();
            previous
        };
        if let Err(error) = self.reconcile(Some(new_plan)) {
            self.state.lock_irqsave().memory_space_enabled = previous_gate;
            return Err(error);
        }
        self.state.lock_irqsave().latest_command_revision = Some(command.revision());
        Ok(())
    }

    /// Applies one command snapshot to the memory-space gate.
    fn command_changed(
        &self,
        memory_space_enabled: bool,
        revision: PciCommandRevision,
    ) -> DeviceResult {
        let _transition = self.transition.lock_irqsave();
        self.ensure_online()?;
        let previous_gate = {
            let mut state = self.state.lock_irqsave();
            if state
                .latest_command_revision
                .is_some_and(|latest| revision <= latest)
            {
                return Ok(());
            }
            let previous = state.memory_space_enabled;
            state.memory_space_enabled = memory_space_enabled;
            previous
        };
        match self.reconcile(None) {
            Ok(()) => {
                self.state.lock_irqsave().latest_command_revision = Some(revision);
                Ok(())
            }
            Err(error) => {
                // A rejected stage-2 update must not leave the gate claiming a
                // state the guest stage-2 does not implement.
                self.state.lock_irqsave().memory_space_enabled = previous_gate;
                Err(error)
            }
        }
    }

    /// Reconciles the guest stage-2 with the recorded plan and gate.
    ///
    /// Runs with `transition` held. `next_plan` replaces the recorded plan; the
    /// ranges of the previously installed plan are revoked in the same update,
    /// so a relocation never exposes a window with no mapping.
    fn reconcile(&self, next_plan: Option<IvshmemDirectPlan>) -> DeviceResult {
        let (revoke, commit, installed) = {
            let state = self.state.lock_irqsave();
            let effective = next_plan.as_ref().or(state.plan.as_ref());
            let desired = state.memory_space_enabled && effective.is_some();
            let replacing = state.installed
                && next_plan.as_ref().is_some_and(|next| {
                    state
                        .plan
                        .as_ref()
                        .is_none_or(|current| current.bar2_gpa() != next.bar2_gpa())
                });
            let revoke = if state.installed && (!desired || replacing) {
                state
                    .plan
                    .as_ref()
                    .map(|plan| std::vec![plan.revocation_range()])
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let commit = if desired && (!state.installed || replacing) {
                effective
                    .map(|plan| plan.mappings().to_vec())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            (revoke, commit, desired)
        };
        if revoke.is_empty() && commit.is_empty() {
            let mut state = self.state.lock_irqsave();
            if let Some(plan) = next_plan {
                state.plan = Some(plan);
            }
            state.installed = installed;
            return Ok(());
        }
        self.ensure_online()?;
        self.stage2_remap
            .update(&self.owner, &revoke, &commit)
            .map_err(|error| DeviceError::Backend {
                operation: "commit ivshmem direct mappings",
                detail: error.to_string(),
            })?;
        let mut state = self.state.lock_irqsave();
        if let Some(plan) = next_plan {
            state.plan = Some(plan);
        }
        state.installed = installed;
        Ok(())
    }

    /// Closes the endpoint and revokes its installed BAR2 mapping.
    ///
    /// The online gate and plan transition share this lock, so no replacement
    /// can commit after stop has closed the endpoint. A failed stage-2 revoke
    /// keeps the plan recorded for lifecycle teardown to retry.
    fn close(&self) -> DeviceResult {
        let _transition = self.transition.lock_irqsave();
        // Closing is final: the gate stays shut so no later callback can
        // reinstall the mapping.
        let revoke = {
            let mut state = self.state.lock_irqsave();
            state.memory_space_enabled = false;
            if state.installed {
                state
                    .plan
                    .as_ref()
                    .map(|plan| std::vec![plan.revocation_range()])
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        if !revoke.is_empty() {
            self.stage2_remap
                .update(&self.owner, &revoke, &[])
                .map_err(|error| DeviceError::Backend {
                    operation: "revoke ivshmem direct mappings",
                    detail: error.to_string(),
                })?;
        }
        {
            let mut state = self.state.lock_irqsave();
            state.installed = false;
            state.plan = None;
        }
        self.online.store(false, Ordering::Release);
        Ok(())
    }

    fn ensure_online(&self) -> DeviceResult {
        if self.online.load(Ordering::Acquire) {
            return Ok(());
        }
        Err(DeviceError::InvalidState {
            operation: "commit ivshmem direct mappings",
            detail: "ivshmem endpoint is stopped".into(),
        })
    }

    /// Returns the mappings of the currently assigned BAR2 plan.
    ///
    /// The plan is reported even while the memory-space gate is closed, so the
    /// VM address-space build reserves the BAR2 GPA range before the guest can
    /// reach it.
    fn mappings(&self) -> std::vec::Vec<DirectMapping> {
        self.state
            .lock_irqsave()
            .plan
            .as_ref()
            .map(|plan| plan.mappings().to_vec())
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn bar2_gpa(&self) -> Option<u64> {
        self.state
            .lock_irqsave()
            .plan
            .as_ref()
            .map(IvshmemDirectPlan::bar2_gpa)
    }

    fn bound_gpa(&self) -> Option<u64> {
        self.state.lock_irqsave().bound_gpa
    }
}

/// Records doorbell state and injects the endpoint's planned MSI-X message.
///
/// Lock order is `registers -> msix`; message injection always runs after
/// both locks are released. BAR and config writes release their state lock
/// before requesting pending redelivery, so the order has no reverse edge.
struct MsixDoorbellSink {
    registers: Arc<Mutex<IvshmemRegisters>>,
    msix: Arc<Mutex<MsixState>>,
    msi: MsiEndpoint,
    online: Arc<AtomicBool>,
}

impl MsixDoorbellSink {
    fn new(
        registers: Arc<Mutex<IvshmemRegisters>>,
        msix: Arc<Mutex<MsixState>>,
        msi: MsiEndpoint,
        online: Arc<AtomicBool>,
    ) -> Self {
        Self {
            registers,
            msix,
            msi,
            online,
        }
    }

    /// Delivers one coalesced pending message when every device gate allows
    /// it. A failed controller injection restores the PBA bit for retry.
    fn redeliver_pending(&self) -> Result<(), IvshmemError> {
        let entry = {
            let registers = self.lock_registers("redeliver pending MSI-X event")?;
            if !registers.notifications_enabled() {
                return Ok(());
            }
            self.lock_msix("redeliver pending MSI-X event")?
                .take_pending_entry(0)
        };
        let Some(entry) = entry else {
            return Ok(());
        };
        let address =
            (u64::from(entry.message_upper_address()) << 32) | u64::from(entry.message_address());
        if let Err(error) = self.msi.signal_table(address, entry.message_data()) {
            self.lock_msix("restore failed MSI-X delivery")?
                .restore_pending(0);
            return Err(IvshmemError::EventDeliveryFailed {
                operation: "inject MSI-X doorbell",
                detail: error.to_string(),
            });
        }
        Ok(())
    }

    fn lock_registers(
        &self,
        operation: &'static str,
    ) -> Result<MutexGuard<'_, IvshmemRegisters>, IvshmemError> {
        self.registers
            .lock()
            .map_err(|_| IvshmemError::EventDeliveryFailed {
                operation,
                detail: "ivshmem register lock is poisoned".into(),
            })
    }

    fn lock_msix(
        &self,
        operation: &'static str,
    ) -> Result<MutexGuard<'_, MsixState>, IvshmemError> {
        self.msix
            .lock()
            .map_err(|_| IvshmemError::EventDeliveryFailed {
                operation,
                detail: "ivshmem MSI-X state lock is poisoned".into(),
            })
    }

    /// Records one doorbell for `source` and injects the planned message.
    ///
    /// The endpoint keeps the shared pending bit and the sender's own bitmap
    /// bit, so a guest can tell which peer rang it instead of scanning the
    /// state page.
    fn record_doorbell(&self, source: PeerId) -> Result<(), IvshmemError> {
        if !self.online.load(Ordering::Acquire) {
            return Ok(());
        }
        self.lock_registers("record doorbell event")?
            .record_doorbell(source);
        self.lock_msix("queue ivshmem MSI-X event")?.set_pending(0);
        self.redeliver_pending()
    }

    /// Records one peer lifecycle epoch change and injects the planned message.
    fn record_epoch_change(&self) -> Result<(), IvshmemError> {
        if !self.online.load(Ordering::Acquire) {
            return Ok(());
        }
        self.lock_registers("record peer epoch event")?
            .record_epoch_change();
        self.lock_msix("queue ivshmem MSI-X event")?.set_pending(0);
        self.redeliver_pending()
    }
}

impl IvshmemEventSink for MsixDoorbellSink {
    fn deliver(&self, event: DoorbellEvent) -> Result<(), IvshmemError> {
        // The source identity comes from the writing endpoint's attachment, so
        // a guest cannot forge the bitmap bit.
        self.record_doorbell(event.source())
    }

    fn peer_epoch_changed(&self, _peer: PeerId, _epoch: u64) -> Result<(), IvshmemError> {
        self.record_epoch_change()
    }
}

impl IvshmemPciFunction {
    fn ensure_online(&self, operation: &'static str) -> DeviceResult {
        if !self.online.load(Ordering::Acquire) || !self.attachment.is_current() {
            self.online.store(false, Ordering::Release);
            return Err(DeviceError::InvalidState {
                operation,
                detail: "ivshmem endpoint is stopped or its peer attachment is stale".into(),
            });
        }
        Ok(())
    }

    fn reset_endpoint_state(&self, operation: &'static str) -> DeviceResult {
        self.lock_registers(operation)?.reset();
        self.lock_msix(operation)?.reset();
        self.attachment
            .reset()
            .map_err(|error| DeviceError::InvalidState {
                operation,
                detail: error.to_string(),
            })
    }

    fn lock_registers(
        &self,
        operation: &'static str,
    ) -> DeviceResult<MutexGuard<'_, IvshmemRegisters>> {
        self.registers
            .lock()
            .map_err(|_| DeviceError::InvalidState {
                operation,
                detail: "ivshmem register lock is poisoned".into(),
            })
    }

    fn lock_msix(&self, operation: &'static str) -> DeviceResult<MutexGuard<'_, MsixState>> {
        self.msix.lock().map_err(|_| DeviceError::InvalidState {
            operation,
            detail: "ivshmem MSI-X state lock is poisoned".into(),
        })
    }

    fn redeliver_pending(&self, operation: &'static str) -> DeviceResult {
        self.event_sink
            .redeliver_pending()
            .map_err(|error| DeviceError::Backend {
                operation,
                detail: error.to_string(),
            })
    }

    /// Decodes one doorbell write and hands it to the link router.
    ///
    /// Inactive targets and unsupported vectors are specification no-ops
    /// inside the link, so this write always succeeds from the guest's point
    /// of view.
    fn deliver_doorbell(&self, value: u32) {
        let doorbell = Doorbell::from_write(value);
        self.attachment
            .link()
            .deliver_doorbell(self.attachment.peer_id(), doorbell);
    }

    /// Applies one guest Message Control access to the endpoint-owned MSI-X
    /// state. The effect region is capability-relative `[2, 4)`, and the
    /// runtime guarantees the access is contained in it.
    fn write_message_control_effect(&self, effect: PciConfigWriteEffect) -> DeviceResult {
        let lane = effect.offset() - MSIX_MESSAGE_CONTROL_OFFSET;
        let bits = (effect.width().size() * 8) as u32;
        // The runtime guarantees the access is contained in the 2-byte
        // Message Control region, so `bits` never exceeds 16.
        let lane_mask = (1u64 << bits) - 1;
        let shift = u64::from(lane) * 8;
        let should_redeliver = {
            let mut msix = self.lock_msix("write ivshmem MSI-X Message Control")?;
            let merged = (u64::from(msix.read_message_control()) & !(lane_mask << shift))
                | ((effect.value() & lane_mask) << shift);
            msix.write_message_control(merged as u16)
        };
        if should_redeliver {
            self.redeliver_pending("redeliver ivshmem MSI-X after Message Control write")?;
        }
        Ok(())
    }

    /// Reads the guest-visible Message Control bytes: read-only Table Size
    /// comes from the frozen capability snapshot, Enable/Function Mask from
    /// the endpoint-owned state.
    fn read_message_control_effect(&self, effect: PciConfigReadEffect) -> DeviceResult<u64> {
        let lane = effect.offset() - MSIX_MESSAGE_CONTROL_OFFSET;
        let shift = u64::from(lane) * 8;
        let snapshot = effect.capability_snapshot();
        let body = snapshot.bytes();
        let frozen = u64::from(u16::from_le_bytes([body[0], body[1]]));
        let writable = u64::from(MSIX_MESSAGE_CONTROL_ENABLE | MSIX_MESSAGE_CONTROL_FUNCTION_MASK);
        let value = (frozen & !writable)
            | u64::from(
                self.lock_msix("read ivshmem MSI-X Message Control")?
                    .read_message_control(),
            );
        Ok((value >> shift) & ((1u64 << (effect.width().size() * 8)) - 1))
    }

    /// Derives this peer's BAR2 direct-mapping plan from the resolved BAR2
    /// GPA.
    ///
    /// The plan splits BAR2 by section: the state table maps read-only, the
    /// peer's own output read-write, other peers' outputs read-only, and the
    /// reserved tail stays unmapped so stray accesses fault.
    fn derive_plan(&self, bar2_gpa: u64) -> DeviceResult<IvshmemDirectPlan> {
        let backing =
            self.attachment
                .link()
                .backing()
                .map_err(|error| DeviceError::InvalidState {
                    operation: "derive ivshmem direct-mapping plan",
                    detail: error.to_string(),
                })?;
        IvshmemDirectPlan::derive(
            self.attachment.link().layout(),
            bar2_gpa,
            backing,
            self.attachment.peer_id(),
        )
        .map_err(|error| DeviceError::InvalidState {
            operation: "derive ivshmem direct-mapping plan",
            detail: error.to_string(),
        })
    }

    /// Submits one BAR2 plan through the transactional plan owner after a PCI
    /// lifecycle reset restored the power-on BAR route.
    fn restore_direct_plan(
        &self,
        new_plan: IvshmemDirectPlan,
        command: PciCommandState,
    ) -> DeviceResult {
        self.direct_plans.reset(new_plan, command)
    }
}

/// Builds the denial error for one rejected BAR2 write.
///
/// The address is valid and the width legal; the peer simply may not write
/// the owning section. The root layer records this as a guest protocol
/// violation instead of a VM abort.
fn bar2_denial_error(offset: u64, peer: PeerId, section: Bar2Section) -> DeviceError {
    DeviceError::AccessDenied {
        operation: "write ivshmem BAR2",
        detail: format!(
            "peer {} may not write {} at offset {offset:#x}",
            peer.value(),
            section.name()
        ),
    }
}

fn bar_access_error(error: IvshmemError) -> DeviceError {
    match error {
        IvshmemError::SharedMemoryOutOfRange { offset, .. } => {
            DeviceError::OutOfRange { addr: offset }
        }
        IvshmemError::InvalidRegisterAccess { .. }
        | IvshmemError::InvalidSharedMemoryWidth { .. } => DeviceError::InvalidInput {
            operation: "access ivshmem BARs",
            detail: error.to_string(),
        },
        other => DeviceError::InvalidState {
            operation: "access ivshmem endpoint",
            detail: other.to_string(),
        },
    }
}

impl Device for IvshmemPciFunction {
    fn name(&self) -> &str {
        MODEL
    }

    fn resources(&self) -> &[Resource] {
        &[]
    }

    fn read(&self, _access: &DeviceAccess, _context: &mut dyn DeviceContext) -> DeviceResult<u64> {
        Err(DeviceError::Unsupported {
            operation: "access ivshmem PCI endpoint",
            detail: "direct access is routed through the BARs".into(),
        })
    }

    fn write(
        &self,
        _access: &DeviceAccess,
        _value: u64,
        _context: &mut dyn DeviceContext,
    ) -> DeviceResult {
        Err(DeviceError::Unsupported {
            operation: "access ivshmem PCI endpoint",
            detail: "direct access is routed through the BARs".into(),
        })
    }
}

impl PciFunction for IvshmemPciFunction {
    fn requires_delayed_config_commit(&self) -> bool {
        true
    }

    fn supported_config_effects(&self) -> &[PciConfigEffectId] {
        &SUPPORTED_CONFIG_EFFECTS
    }

    /// Tracks the guest `Command.MemorySpace` gate of the BAR2 direct mapping.
    ///
    /// Real PCI firmware enumerates BARs with decoding disabled and only then
    /// sets `Command.MemorySpace`, so the bind-time plan is usually recorded
    /// without a stage-2 mapping. Enabling the bit installs the current plan;
    /// clearing it revokes the mapping while keeping `bound_gpa` so a later
    /// re-enable can restore it. A snapshot older than the newest accepted one
    /// is ignored, because callbacks run outside the root lock.
    fn command_changed(
        &self,
        command: PciCommandState,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.ensure_online("apply ivshmem PCI command state")?;
        self.direct_plans
            .command_changed(command.memory_space_enable(), command.revision())
    }

    fn notify_bar_assignment(&self, bars: &[BarAssignment]) -> DeviceResult {
        self.ensure_online("bind ivshmem BAR2 mappings")?;
        let Some(assignment) = bars
            .iter()
            .find(|bar| bar.bar().value() == SHARED_MEMORY_BAR_INDEX)
        else {
            return Err(DeviceError::InvalidState {
                operation: "bind ivshmem PCI endpoint",
                detail: "the shared-memory BAR was not resolved".into(),
            });
        };
        let plan = self.derive_plan(assignment.gpa())?;
        self.direct_plans.bind(plan)
    }

    fn notify_bar_relocated(
        &self,
        bar: PciBarIndex,
        new_gpa: u64,
        revision: PciBarRevision,
    ) -> DeviceResult {
        if bar.value() != SHARED_MEMORY_BAR_INDEX {
            // Only BAR2 leaves the emulated path; other relocations do not
            // affect this endpoint's mappings.
            return Ok(());
        }
        self.ensure_online("relocate ivshmem BAR2 mappings")?;
        let plan = self.derive_plan(new_gpa)?;
        self.direct_plans.replace_ordered(revision, plan)
    }

    fn direct_mappings(&self) -> std::vec::Vec<DirectMapping> {
        self.direct_plans.mappings()
    }

    fn read_config_effect(
        &self,
        effect: PciConfigReadEffect,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult<u64> {
        self.ensure_online("read ivshmem PCI config effect")?;
        if effect.effect() != MSIX_MESSAGE_CONTROL_EFFECT {
            return Err(DeviceError::Unsupported {
                operation: "read ivshmem PCI config effect",
                detail: "unknown config effect".into(),
            });
        }
        self.read_message_control_effect(effect)
    }

    fn write_config_effect(
        &self,
        effect: PciConfigWriteEffect,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.ensure_online("write ivshmem PCI config effect")?;
        if effect.effect() != MSIX_MESSAGE_CONTROL_EFFECT {
            return Err(DeviceError::Unsupported {
                operation: "write ivshmem PCI config effect",
                detail: "unknown config effect".into(),
            });
        }
        self.write_message_control_effect(effect)
    }

    fn read_bar(
        &self,
        access: PciBarAccess,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult<u64> {
        self.ensure_online("read ivshmem BARs")?;
        match access.bar().value() {
            REGISTER_BAR_INDEX => {
                if access.width() != AccessWidth::Dword {
                    return Err(DeviceError::InvalidInput {
                        operation: "read ivshmem BAR0 registers",
                        detail: REGISTER_ACCESS_WIDTH_DETAIL.into(),
                    });
                }
                let link = self.attachment.link();
                let registers = self.lock_registers("read ivshmem BAR0 registers")?;
                registers
                    .read(access.offset(), self.attachment.peer_id(), link.profile())
                    .map(u64::from)
                    .map_err(bar_access_error)
            }
            MSIX_BAR_INDEX => {
                if access.width() != AccessWidth::Dword {
                    return Err(DeviceError::InvalidInput {
                        operation: "read ivshmem MSI-X BAR",
                        detail: "MSI-X table and PBA only accept aligned 32-bit accesses".into(),
                    });
                }
                self.lock_msix("read ivshmem MSI-X BAR")?
                    .read_bar(access.offset())
                    .map(u64::from)
            }
            SHARED_MEMORY_BAR_INDEX => {
                // The reserved tail belongs to the power-of-two BAR but not to
                // the allocated sections: it reads as zero, matching the write
                // path that ignores it without touching the backing.
                if self.attachment.link().layout().classify(access.offset())
                    == Bar2Section::Reserved
                {
                    return Ok(0);
                }
                let backing = self.attachment.link().backing().map_err(bar_access_error)?;
                backing
                    .read(access.offset(), access.width().size())
                    .map_err(bar_access_error)
            }
            _ => Err(DeviceError::OutOfRange {
                addr: access.offset(),
            }),
        }
    }

    fn write_bar(
        &self,
        access: PciBarAccess,
        value: u64,
        _context: &mut dyn PciEndpointContext,
    ) -> DeviceResult {
        self.ensure_online("write ivshmem BARs")?;
        match access.bar().value() {
            REGISTER_BAR_INDEX => {
                if access.width() != AccessWidth::Dword {
                    return Err(DeviceError::InvalidInput {
                        operation: "write ivshmem BAR0 registers",
                        detail: REGISTER_ACCESS_WIDTH_DETAIL.into(),
                    });
                }
                let value = u32::try_from(value).map_err(|_| DeviceError::InvalidInput {
                    operation: "write ivshmem BAR0 registers",
                    detail: REGISTER_ACCESS_WIDTH_DETAIL.into(),
                })?;
                // The doorbell routes through the link before any register
                // lock is taken: the writing endpoint must not hold its own
                // register lock while the target sink locks its registers.
                if access.offset() == DOORBELL_OFFSET {
                    self.deliver_doorbell(value);
                    return Ok(());
                }
                {
                    let mut registers = self.lock_registers("write ivshmem BAR0 registers")?;
                    registers
                        .write(access.offset(), value)
                        .map_err(bar_access_error)?;
                }
                if access.offset() == INTERRUPT_CONTROL_OFFSET {
                    self.redeliver_pending(
                        "redeliver ivshmem MSI-X after Interrupt Control write",
                    )?;
                }
                // The local register is the first state transition; the
                // state-table publish follows outside the register lock, so
                // the register and backing locks never nest. Between the two
                // steps another peer may observe a briefly stale table entry;
                // the state table remains the source of truth.
                if access.offset() == STATE_OFFSET {
                    self.attachment
                        .link()
                        .publish_state(self.attachment.peer_id(), value)
                        .map_err(|error| DeviceError::InvalidState {
                            operation: "publish ivshmem state",
                            detail: error.to_string(),
                        })?;
                }
                Ok(())
            }
            MSIX_BAR_INDEX => {
                if access.width() != AccessWidth::Dword {
                    return Err(DeviceError::InvalidInput {
                        operation: "write ivshmem MSI-X BAR",
                        detail: "MSI-X table and PBA only accept aligned 32-bit accesses".into(),
                    });
                }
                let value = u32::try_from(value).map_err(|_| DeviceError::InvalidInput {
                    operation: "write ivshmem MSI-X BAR",
                    detail: "MSI-X table and PBA only accept 32-bit values".into(),
                })?;
                let should_redeliver = self
                    .lock_msix("write ivshmem MSI-X BAR")?
                    .write_bar(access.offset(), value)?;
                if should_redeliver {
                    self.redeliver_pending("redeliver ivshmem MSI-X after vector control write")?;
                }
                Ok(())
            }
            SHARED_MEMORY_BAR_INDEX => {
                // One unified permission decision for every BAR2 write: the
                // state table denies, other peers' outputs deny, the own
                // output and a common section allow, and the reserved tail
                // is silently ignored without touching the backing.
                let section = self.attachment.link().layout().classify(access.offset());
                if section == Bar2Section::Reserved {
                    return Ok(());
                }
                if !section.allows_write(self.attachment.peer_id()) {
                    return Err(bar2_denial_error(
                        access.offset(),
                        self.attachment.peer_id(),
                        section,
                    ));
                }
                let backing = self.attachment.link().backing().map_err(bar_access_error)?;
                backing
                    .write(access.offset(), access.width().size(), value)
                    .map_err(bar_access_error)
            }
            _ => Err(DeviceError::OutOfRange {
                addr: access.offset(),
            }),
        }
    }

    fn reset(&self, command: PciCommandState) -> DeviceResult {
        // Endpoint reset clears the local registers, the MSI-X capability
        // state, zeroes this peer's state-table entry, and publishes a new
        // lifecycle epoch before notifying surviving peers. The rest of the
        // shared backing stays intact for the other peers. The root has already
        // restored its power-on BAR route, so the endpoint atomically restores
        // the matching bind-time plan; the power-on `Command` decides whether
        // that plan is mapped immediately or waits for the guest to enable
        // memory-space decoding again.
        self.ensure_online("reset ivshmem endpoint")?;
        let result = self
            .reset_endpoint_state("reset ivshmem endpoint")
            .and_then(|()| {
                let bound_gpa = self
                    .direct_plans
                    .bound_gpa()
                    .ok_or(DeviceError::InvalidState {
                        operation: "reset ivshmem direct mappings",
                        detail: "the endpoint has no bind-time BAR2 assignment".into(),
                    })?;
                self.restore_direct_plan(self.derive_plan(bound_gpa)?, command)
            });
        if result.is_err() {
            self.online.store(false, Ordering::Release);
        }
        result
    }

    fn stop(&self) -> DeviceResult {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        // Close the endpoint and revoke its direct mapping before releasing any
        // link or backing owner. The direct-plan transition gate sets `online`
        // false before inspecting the current plan, so an in-flight replacement
        // completes first and a later one observes the closed endpoint.
        self.direct_plans.close()?;
        let result = self.reset_endpoint_state("stop ivshmem endpoint");
        if result.is_ok() || !self.attachment.is_current() {
            self.stopped.store(true, Ordering::Release);
            return Ok(());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{alloc::Layout, collections::BTreeMap, vec::Vec};

    use axdevice_base::{
        ControllerInputId, InterruptTrigger, IrqResult, LpiId, MessageInterruptController,
        MessageInterruptSink, MsiDeviceId, MsiEventId, MsiMessage, VirtualInterruptController,
        WiredIrqInput, WiredIrqSink,
    };
    use axvmconfig::VirtualDeviceRequest;

    use super::*;

    /// PCI root key of the test host.
    ///
    /// The adapter only uses the key the instantiation context selected, so the
    /// tests build their own root under this name instead of depending on an
    /// architecture-specific key.
    const TEST_HOST_KEY: &str = "test-ecam";

    fn test_host_key() -> PciHostKey {
        PciHostKey::new(TEST_HOST_KEY).expect("static test PCI host key is valid")
    }

    impl DirectPlanManager {
        /// Test harness: opens the guest memory-space gate and reconciles.
        ///
        /// Only the PCI runtime can mint the root-owned command revision that
        /// [`DirectPlanManager::command_changed`] orders against, so a
        /// plan-manager unit test drives the gate directly.
        fn open_memory_space_for_test(&self) {
            let _transition = self.transition.lock_irqsave();
            self.state.lock_irqsave().memory_space_enabled = true;
            self.reconcile(None).unwrap();
        }
    }

    /// Provider for adapter tests: every request owns real page-aligned heap
    /// memory.
    ///
    /// The reported memory type is model evidence only: it lets the adapter be
    /// driven for both kinds of storage without a platform, and the grant, the
    /// stage-2 plans and the transport capability all publish what the owner
    /// states.
    #[derive(Default)]
    struct TestBackingProvider {
        live: Arc<Mutex<Vec<usize>>>,
    }

    /// One heap allocation owned by the adapter test provider.
    struct TestBackingOwner {
        base: usize,
        size: u64,
        memory_type: SharedMemoryType,
        live: Arc<Mutex<Vec<usize>>>,
    }

    // SAFETY: `base` is the start of one page-aligned `alloc_zeroed` block of
    // exactly `size` bytes, both reported bases are that block because the test
    // host is an identity address domain, the bytes are zeroed before the owner
    // leaves the provider, and no Rust reference is formed over them. The
    // reported memory type is the model evidence of this test provider.
    unsafe impl SharedMemory for TestBackingOwner {
        fn hpa_base(&self) -> u64 {
            self.base as u64
        }

        fn cpu_virtual_base(&self) -> *mut u8 {
            self.base as *mut u8
        }

        fn size(&self) -> u64 {
            self.size
        }

        fn memory_type(&self) -> SharedMemoryType {
            self.memory_type
        }

        unsafe fn retire(self: Box<Self>) -> Result<(), IvshmemError> {
            let layout = Layout::from_size_align(self.size as usize, 0x1000).map_err(|_| {
                IvshmemError::InvalidBacking {
                    detail: "test backing layout".into(),
                }
            })?;
            {
                let mut live = self.live.lock().unwrap();
                if !live.contains(&self.base) {
                    return Ok(());
                }
                live.retain(|base| *base != self.base);
            }
            // SAFETY: the block came from `alloc_zeroed` with this exact layout
            // and the ledger proved this owner still holds it.
            unsafe { std::alloc::dealloc(self.base as *mut u8, layout) };
            Ok(())
        }
    }

    // SAFETY: every owner is the unique handle to one page-aligned heap block of
    // exactly the requested size, zeroed before it leaves this provider, and the
    // reported type is this model's stated evidence.
    unsafe impl SharedMemoryProvider for TestBackingProvider {
        fn acquire(
            &self,
            request: SharedMemoryRequest,
        ) -> Result<Box<dyn SharedMemory>, IvshmemError> {
            let layout =
                Layout::from_size_align(request.size() as usize, request.alignment() as usize)
                    .map_err(|_| IvshmemError::InvalidBacking {
                        detail: "test backing layout".into(),
                    })?;
            // SAFETY: `alloc_zeroed` is called with the checked layout and its
            // result is tested for null before it becomes an owner.
            let pointer = unsafe { std::alloc::alloc_zeroed(layout) };
            if pointer.is_null() {
                return Err(IvshmemError::AllocationFailed {
                    operation: "test backing alloc",
                });
            }
            self.live.lock().unwrap().push(pointer as usize);
            Ok(Box::new(TestBackingOwner {
                base: pointer as usize,
                size: request.size(),
                memory_type: request.memory_type(),
                live: Arc::clone(&self.live),
            }))
        }
    }

    fn test_registry() -> Arc<IvshmemLinkRegistry> {
        Arc::new(IvshmemLinkRegistry::new(Arc::new(
            TestBackingProvider::default(),
        )))
    }

    /// In-memory stage-2 port for adapter tests: mappings are recorded, and
    /// per-owner commits replace each other without touching page tables.
    #[derive(Default)]
    struct TestStage2Remap {
        committed: Mutex<BTreeMap<DeviceNodeId, Vec<DirectMapping>>>,
        updates: Mutex<Vec<TestStage2Update>>,
        fail_next_update: AtomicBool,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct TestStage2Update {
        revoke: Vec<GpaRange>,
        commit: Vec<DirectMapping>,
    }

    impl TestStage2Remap {
        fn fail_next_update(&self) {
            self.fail_next_update.store(true, Ordering::Release);
        }

        fn updates(&self) -> Vec<TestStage2Update> {
            self.updates.lock().unwrap().clone()
        }
    }

    impl Stage2Remap for TestStage2Remap {
        fn update(
            &self,
            owner: &DeviceNodeId,
            revoke: &[GpaRange],
            commit: &[DirectMapping],
        ) -> Result<(), DeviceError> {
            self.updates.lock().unwrap().push(TestStage2Update {
                revoke: revoke.to_vec(),
                commit: commit.to_vec(),
            });
            if self.fail_next_update.swap(false, Ordering::AcqRel) {
                return Err(DeviceError::Backend {
                    operation: "test stage-2 update",
                    detail: "injected failure".into(),
                });
            }
            let mut committed = self.committed.lock().unwrap();
            let mut next = committed.remove(owner).unwrap_or_default();
            next.extend_from_slice(commit);
            next.retain(|mapping| {
                let start = mapping.gpa_base();
                let end = start + mapping.size();
                !revoke
                    .iter()
                    .any(|range| start >= range.base() && end <= range.base() + range.size())
            });
            committed.insert(owner.clone(), next);
            Ok(())
        }

        fn diagnose(&self, gpa: u64) -> Option<DirectMappingFault> {
            let committed = self.committed.lock().unwrap();
            for (owner, mappings) in committed.iter() {
                for mapping in mappings {
                    let start = mapping.gpa_base();
                    if gpa >= start && gpa < start + mapping.size() {
                        return Some(DirectMappingFault::new(
                            owner.clone(),
                            mapping.label(),
                            mapping.writable(),
                        ));
                    }
                }
            }
            None
        }
    }

    const APERTURE_BASE: u64 = 0x0c00_0000;
    const APERTURE_SIZE: u64 = 0x0400_0000;
    // Shared-region scratch offset: the first BAR2 page hosts the
    // host-maintained state table, so test payloads live past 0x1000.
    const TEST_OFFSET: u64 = 0x1100;
    const TEST_VALUE: u64 = 0x4956_5348_4d45_4d31;

    fn id(value: &str) -> DeviceNodeId {
        DeviceNodeId::new(value).unwrap()
    }

    fn slot(value: &str) -> ResourceSlot {
        ResourceSlot::new(value).unwrap()
    }

    fn request_with_default_profile(
        id: &str,
        group_id: u32,
        peer_id: u32,
        max_peers: i64,
        common_size: i64,
        output_size: i64,
    ) -> VirtualDeviceRequest {
        let mut options = toml::Table::new();
        options.insert("group_id".into(), toml::Value::Integer(group_id.into()));
        options.insert("peer_id".into(), toml::Value::Integer(peer_id as i64));
        options.insert("max_peers".into(), toml::Value::Integer(max_peers));
        options.insert("common_size".into(), toml::Value::Integer(common_size));
        options.insert("output_size".into(), toml::Value::Integer(output_size));
        VirtualDeviceRequest {
            id: id.into(),
            model: MODEL.into(),
            options,
        }
    }

    fn request_with_raw_profile(
        id: &str,
        group_id: u32,
        peer_id: u32,
        max_peers: i64,
        common_size: i64,
        output_size: i64,
    ) -> VirtualDeviceRequest {
        let mut request = request_with_default_profile(
            id,
            group_id,
            peer_id,
            max_peers,
            common_size,
            output_size,
        );
        request
            .options
            .insert("message_lanes".into(), toml::Value::Boolean(false));
        request
    }

    fn request(id: &str, group_id: u32, peer_id: u16) -> VirtualDeviceRequest {
        request_with_raw_profile(id, group_id, u32::from(peer_id), 2, 0, 0x7000)
    }

    fn request_with_bar2_cache(
        id: &str,
        group_id: u32,
        peer_id: u32,
        max_peers: i64,
        common_size: i64,
        output_size: i64,
        bar2_cache: &str,
    ) -> VirtualDeviceRequest {
        let mut request = request_with_default_profile(
            id,
            group_id,
            peer_id,
            max_peers,
            common_size,
            output_size,
        );
        request
            .options
            .insert("bar2_cache".into(), toml::Value::String(bar2_cache.into()));
        request
    }

    fn registered_catalog() -> crate::ConfiguredDeviceCatalog {
        let mut catalog = crate::ConfiguredDeviceCatalog::new();
        register(&mut catalog).unwrap();
        catalog
    }

    fn test_context(registry: &Arc<IvshmemLinkRegistry>) -> DeviceInstantiationContext {
        DeviceInstantiationContext::new()
            .with_ivshmem_registry(Some(registry.clone()))
            .with_default_pci_host_key(test_host_key())
            .with_default_message_controller(
                id("vgic"),
                InterruptControllerId::new(0),
                ItsId::new(0),
            )
    }

    fn model_for(
        registry: &Arc<IvshmemLinkRegistry>,
        link_id: u32,
        peer_id: u16,
    ) -> IvshmemPciModel {
        model_for_profile(registry, link_id, peer_id, LinkProfile::baseline())
    }

    fn model_for_profile(
        registry: &Arc<IvshmemLinkRegistry>,
        link_id: u32,
        peer_id: u16,
        profile: LinkProfile,
    ) -> IvshmemPciModel {
        let reservation = registry
            .reserve_with_profile(link_id, peer_id, profile)
            .unwrap();
        IvshmemPciModel {
            reservation,
            message_controller: InterruptControllerId::new(0),
            its: ItsId::new(0),
            pci_host: test_host_key(),
        }
    }

    #[test]
    fn requirements_declare_the_full_bar_inventory() {
        let registry = test_registry();
        let requirements = model_for(&registry, 7, 1).requirements().unwrap();
        let function = requirements.pci_function().unwrap();
        let profile = LinkProfile::baseline();
        let layout = IvshmemMemoryLayout::derive(profile.bar2_size(), profile).unwrap();
        let expected = PciFunctionRequirement::new(
            test_host_key(),
            PciEndpointIdentity::new(
                IVSHMEM_VENDOR_ID,
                IVSHMEM_DEVICE_ID,
                PciClass::new(0xff, 0, 0),
            )
            .with_revision(IVSHMEM_REVISION),
        )
        .with_bar(
            PciMemoryBar::new(
                PciBarIndex::new(REGISTER_BAR_INDEX).unwrap(),
                REGISTER_PAGE_SIZE,
            )
            .unwrap(),
        )
        .unwrap()
        .with_bar(
            PciMemoryBar::new(PciBarIndex::new(MSIX_BAR_INDEX).unwrap(), MSIX_BAR_SIZE).unwrap(),
        )
        .unwrap()
        .with_bar(
            PciMemoryBar::new(
                PciBarIndex::new(SHARED_MEMORY_BAR_INDEX).unwrap(),
                SHARED_MEMORY_SIZE,
            )
            .unwrap()
            .prefetchable(),
        )
        .unwrap()
        .with_capability(msix_capability_spec(1, MSIX_MESSAGE_CONTROL_EFFECT).unwrap())
        .with_capability(
            axvisor_transport_capability(
                profile,
                profile.shared_memory_request().memory_type(),
                layout.peer_epoch_base_offset(),
                layout.peer_epoch_stride(),
            )
            .unwrap(),
        );
        assert_eq!(function, &expected);
        let msi = requirements
            .entries()
            .iter()
            .find_map(|requirement| match requirement {
                DeviceRequirement::Msi { request, .. } => Some(*request),
                _ => None,
            })
            .unwrap();
        assert_eq!(msi.controller(), InterruptControllerId::new(0));
        assert_eq!(msi.its(), ItsId::new(0));
        assert_eq!(msi.count(), 1);
    }

    #[test]
    fn transport_capability_selects_cache_protocol_and_publishes_required_features() {
        let non_cacheable = LinkProfile::baseline();
        let write_back = non_cacheable
            .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
            .unwrap();
        let layout = IvshmemMemoryLayout::derive(non_cacheable.bar2_size(), non_cacheable).unwrap();
        let capability = |profile| {
            axvisor_transport_capability(
                profile,
                profile.shared_memory_request().memory_type(),
                layout.peer_epoch_base_offset(),
                layout.peer_epoch_stride(),
            )
            .unwrap()
        };
        let nc = capability(non_cacheable);
        let wb = capability(write_back);
        let protocol = |body: &[u8]| u16::from_le_bytes(body[6..8].try_into().unwrap());
        let features = |body: &[u8]| u32::from_le_bytes(body[10..14].try_into().unwrap());

        assert_eq!(
            nc.id(),
            PciCapabilityId::new(AXVISOR_TRANSPORT_CAPABILITY_ID)
        );
        assert_eq!(wb.id(), nc.id());
        assert_eq!(nc.body().len(), AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE);
        assert_eq!(wb.body().len(), nc.body().len());
        assert_eq!(nc.body()[0], AXVISOR_TRANSPORT_CAPABILITY_LENGTH);
        assert_eq!(wb.body()[0], nc.body()[0]);
        assert_eq!(nc.body()[1], AXVISOR_TRANSPORT_CAPABILITY_VERSION);
        assert_eq!(wb.body()[1], nc.body()[1]);
        assert_eq!(&nc.body()[..6], &wb.body()[..6]);
        assert_eq!(&nc.body()[8..], &wb.body()[8..]);
        assert_eq!(protocol(nc.body()), 0x4000);
        assert_eq!(protocol(wb.body()), 0x4001);
        // Both mandatory features are always advertised; message lanes add the
        // third bit only for lane profiles.
        let required =
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP;
        assert_eq!(features(nc.body()), required);
        assert_eq!(features(wb.body()), required);
        assert_eq!(nc.body()[1], 2);
        assert_eq!(nc.write_mask(), wb.write_mask());
        assert!(nc.write_mask().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn message_lanes_configuration_sets_feature_and_requires_identical_peer_profiles() {
        const OUTPUT_SIZE: i64 = 0x7000;

        let mut enabled = request_with_default_profile("ivshmem0", 21, 0, 3, 0, OUTPUT_SIZE);
        let _ = enabled.options.remove("common_size");
        let enabled_options = enabled.deserialize_options::<IvshmemPciOptions>().unwrap();
        assert_eq!(enabled_options.group_id, 21);
        assert_eq!(enabled_options.common_size, 0);
        let enabled_profile = profile_from_options(&enabled_options).unwrap();
        assert!(enabled_profile.message_lanes());
        assert_eq!(
            enabled_profile.bar2_cache_policy(),
            Bar2CachePolicy::WriteBack
        );
        assert_eq!(
            transport_protocol(enabled_profile.shared_memory_request().memory_type()),
            AXVISOR_TRANSPORT_PROTOCOL_WB
        );
        let layout =
            IvshmemMemoryLayout::derive(enabled_profile.bar2_size(), enabled_profile).unwrap();
        let enabled_capability = axvisor_transport_capability(
            enabled_profile,
            enabled_profile.shared_memory_request().memory_type(),
            layout.peer_epoch_base_offset(),
            layout.peer_epoch_stride(),
        )
        .unwrap();
        let protocol = |body: &[u8]| u16::from_le_bytes(body[6..8].try_into().unwrap());
        let features = |body: &[u8]| u32::from_le_bytes(body[10..14].try_into().unwrap());
        assert_eq!(
            enabled_capability.body().len(),
            AXVISOR_TRANSPORT_CAPABILITY_BODY_SIZE
        );
        assert_eq!(
            enabled_capability.body()[1],
            AXVISOR_TRANSPORT_CAPABILITY_VERSION
        );
        assert_eq!(protocol(enabled_capability.body()), 0x4001);
        assert_eq!(
            features(enabled_capability.body()),
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH
                | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
                | AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        );

        let benchmark =
            request_with_bar2_cache("ivshmem-nc", 24, 0, 3, 0, OUTPUT_SIZE, "non-cacheable");
        let benchmark_options = benchmark
            .deserialize_options::<IvshmemPciOptions>()
            .unwrap();
        let benchmark_profile = profile_from_options(&benchmark_options).unwrap();
        assert!(benchmark_profile.message_lanes());
        assert_eq!(
            benchmark_profile.bar2_cache_policy(),
            Bar2CachePolicy::NonCacheable
        );
        assert_eq!(
            transport_protocol(benchmark_profile.shared_memory_request().memory_type()),
            AXVISOR_TRANSPORT_PROTOCOL_NC
        );
        let benchmark_layout =
            IvshmemMemoryLayout::derive(benchmark_profile.bar2_size(), benchmark_profile).unwrap();
        let benchmark_capability = axvisor_transport_capability(
            benchmark_profile,
            benchmark_profile.shared_memory_request().memory_type(),
            benchmark_layout.peer_epoch_base_offset(),
            benchmark_layout.peer_epoch_stride(),
        )
        .unwrap();
        assert_eq!(protocol(benchmark_capability.body()), 0x4000);
        assert_eq!(
            features(benchmark_capability.body()),
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH
                | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
                | AXVISOR_TRANSPORT_FEATURE_MESSAGE_LANES
        );

        let raw_three = request_with_raw_profile("raw-three", 22, 0, 3, 0, OUTPUT_SIZE);
        let raw_options = raw_three
            .deserialize_options::<IvshmemPciOptions>()
            .unwrap();
        let raw_profile = profile_from_options(&raw_options).unwrap();
        assert!(!raw_profile.message_lanes());
        let raw_layout = IvshmemMemoryLayout::derive(raw_profile.bar2_size(), raw_profile).unwrap();
        let raw_capability = axvisor_transport_capability(
            raw_profile,
            raw_profile.shared_memory_request().memory_type(),
            raw_layout.peer_epoch_base_offset(),
            raw_layout.peer_epoch_stride(),
        )
        .unwrap();
        assert_eq!(protocol(raw_capability.body()), 0x4000);
        assert_eq!(
            features(raw_capability.body()),
            AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
        );

        let registry = test_registry();
        let catalog = registered_catalog();
        let context = test_context(&registry);
        let non_cacheable_peer0 =
            request_with_bar2_cache("ivshmem0", 21, 0, 3, 0, OUTPUT_SIZE, "non-cacheable");
        let _peer0 = catalog
            .instantiate_node(&non_cacheable_peer0, &context)
            .unwrap();
        let incompatible = request_with_raw_profile("ivshmem1", 21, 1, 3, 0, OUTPUT_SIZE);
        let Err(error) = catalog.instantiate_node(&incompatible, &context) else {
            panic!("a peer without message_lanes must not join the multi-lane link");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = error else {
            panic!("expected a reservation profile mismatch");
        };
        assert!(detail.contains("profile mismatch"));
        let compatible =
            request_with_bar2_cache("ivshmem1", 21, 1, 3, 0, OUTPUT_SIZE, "non-cacheable");
        catalog.instantiate_node(&compatible, &context).unwrap();

        // Two remote lanes inside 0x3000 bytes leave 4 KiB each, which cannot
        // hold the 8 KiB version-2 channel control area.
        let invalid_geometry = request_with_default_profile("invalid", 23, 0, 3, 0, 0x3000);
        let Err(error) = catalog.instantiate_node(&invalid_geometry, &context) else {
            panic!("message lanes must reject output sections without a complete lane");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = error else {
            panic!("expected a profile geometry error");
        };
        assert!(detail.contains("message-lane stride"));
    }

    #[test]
    fn configured_message_lanes_accepts_highest_peer_and_256_mib_payload_profile() {
        const REMOTE_PEERS: i64 = 99;
        const PAYLOAD_LANE: i64 = 16 * 1024;

        let request = request_with_default_profile(
            "ivshmem99",
            31,
            99,
            REMOTE_PEERS + 1,
            0,
            REMOTE_PEERS * PAYLOAD_LANE,
        );
        let options = request.deserialize_options::<IvshmemPciOptions>().unwrap();
        let profile = profile_from_options(&options).unwrap();
        assert_eq!(profile.max_peers(), 100);
        assert_eq!(profile.bar2_size(), MESSAGE_LANES_MAX_BAR2_SIZE);
        assert!(profile.message_lanes());
        assert_eq!(profile.bar2_cache_policy(), Bar2CachePolicy::WriteBack);

        let layout = IvshmemMemoryLayout::derive(profile.bar2_size(), profile).unwrap();
        assert_eq!(layout.peer_epoch_base_offset(), 0x200);
        assert_eq!(
            layout.peer_epoch_offset(PeerId::new(99), 100).unwrap(),
            0x518
        );
    }

    #[test]
    fn options_require_group_and_peer_identity() {
        let registry = test_registry();
        let catalog = registered_catalog();
        let context = test_context(&registry);

        let Err(missing) = catalog.instantiate_node(
            &VirtualDeviceRequest {
                id: "ivshmem0".into(),
                model: MODEL.into(),
                options: Default::default(),
            },
            &context,
        ) else {
            panic!("empty options must be rejected");
        };
        let ConfiguredDeviceError::InvalidOptions { detail, .. } = missing else {
            panic!("expected an options error");
        };
        assert!(detail.contains("missing field `group_id`"));

        let mut legacy_options = request("legacy", 1, 0).options;
        let _ = legacy_options.remove("group_id");
        legacy_options.insert("link_id".into(), toml::Value::Integer(1));
        let Err(unknown) = catalog.instantiate_node(
            &VirtualDeviceRequest {
                id: "ivshmem0".into(),
                model: MODEL.into(),
                options: legacy_options,
            },
            &context,
        ) else {
            panic!("the retired link_id option key must be rejected");
        };
        let ConfiguredDeviceError::InvalidOptions { detail, .. } = unknown else {
            panic!("expected an options error");
        };
        assert!(detail.contains("unknown field `link_id`"));

        let Err(out_of_profile) = catalog.instantiate_node(&request("ivshmem0", 1, 2), &context)
        else {
            panic!("peer 2 must be rejected by the profile");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = out_of_profile else {
            panic!("expected an instantiation error");
        };
        assert!(detail.contains("outside the current profile"));
    }

    #[cfg(not(target_arch = "aarch64"))]
    #[test]
    fn write_back_bar2_cache_fails_closed_off_aarch64() {
        let registry = test_registry();
        let catalog = registered_catalog();
        let context = test_context(&registry);
        let mut request = request("ivshmem0", 1, 0);
        request.options.insert(
            "bar2_cache".into(),
            toml::Value::String("write-back".into()),
        );

        let Err(error) = catalog.instantiate_node(&request, &context) else {
            panic!("write-back must not silently degrade to a cacheable mapping");
        };
        let ConfiguredDeviceError::InvalidOptions { detail, .. } = error else {
            panic!("expected an options error");
        };
        assert!(detail.contains("AArch64"));

        let default_message_lanes = request_with_default_profile("ivshmem1", 2, 0, 3, 0, 0x7000);
        let Err(error) = catalog.instantiate_node(&default_message_lanes, &context) else {
            panic!("the default message-lane policy must not silently degrade off AArch64");
        };
        let ConfiguredDeviceError::InvalidOptions { detail, .. } = error else {
            panic!("expected an options error");
        };
        assert!(detail.contains("AArch64"));
    }

    #[test]
    fn duplicate_peer_reservations_fail_the_second_vm() {
        let registry = test_registry();
        let catalog = registered_catalog();
        let context = test_context(&registry);
        // The first node spec keeps its reservation alive; dropping it would
        // retire the peer and change the second VM's error.
        let _first = catalog
            .instantiate_node(&request("ivshmem0", 1, 0), &context)
            .unwrap();
        let Err(error) = catalog.instantiate_node(&request("ivshmem1", 1, 0), &context) else {
            panic!("a second reservation of the same peer must fail");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = error else {
            panic!("expected an instantiation error");
        };
        assert!(detail.contains("already reserved"));
    }

    #[test]
    fn instantiation_requires_an_injected_registry_and_a_pci_host() {
        let catalog = registered_catalog();
        let no_registry =
            DeviceInstantiationContext::new().with_default_pci_host_key(test_host_key());
        let Err(error) = catalog.instantiate_node(&request("ivshmem0", 1, 0), &no_registry) else {
            panic!("a missing registry must fail instantiation");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = error else {
            panic!("expected an instantiation error");
        };
        assert!(detail.contains("ivshmem link registry"));

        // The endpoint never hardcodes a PCI root: without an architecture
        // default it must fail instead of attaching to a guessed host.
        let no_host = DeviceInstantiationContext::new();
        let registry = test_registry();
        let no_host = no_host.with_ivshmem_registry(Some(registry));
        let Err(error) = catalog.instantiate_node(&request("ivshmem0", 1, 0), &no_host) else {
            panic!("a missing PCI host must fail instantiation");
        };
        let ConfiguredDeviceError::Instantiation { detail, .. } = error else {
            panic!("expected an instantiation error");
        };
        assert!(detail.contains("PCI host"));
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TestMsiDelivery {
        message: MsiMessage,
        address: u64,
        data: u32,
    }

    #[derive(Default)]
    struct TestMessageSink {
        deliveries: Mutex<Vec<TestMsiDelivery>>,
    }

    impl MessageInterruptSink for TestMessageSink {
        fn signal(&self, message: MsiMessage) -> IrqResult {
            self.deliveries.lock().unwrap().push(TestMsiDelivery {
                message,
                address: 0,
                data: 0,
            });
            Ok(())
        }

        fn signal_table(&self, message: MsiMessage, address: u64, data: u32) -> IrqResult {
            self.deliveries.lock().unwrap().push(TestMsiDelivery {
                message,
                address,
                data,
            });
            Ok(())
        }
    }

    struct TestMessageController {
        sink: Arc<TestMessageSink>,
    }

    impl MessageInterruptController for TestMessageController {
        fn id(&self) -> InterruptControllerId {
            InterruptControllerId::new(0)
        }

        fn msi_endpoint(
            &self,
            its: ItsId,
            device: MsiDeviceId,
            event: MsiEventId,
            lpi: LpiId,
        ) -> IrqResult<MsiEndpoint> {
            Ok(MsiEndpoint::new(
                self.id(),
                MsiMessage::new(its, device, event, lpi),
                self.sink.clone(),
            ))
        }
    }

    struct TestWiredController;
    struct TestWiredSink;

    impl WiredIrqSink for TestWiredSink {
        fn set_level(&self, _input: ControllerInputId, _asserted: bool) -> IrqResult {
            Ok(())
        }

        fn pulse(&self, _input: ControllerInputId) -> IrqResult {
            Ok(())
        }
    }

    impl VirtualInterruptController for TestWiredController {
        fn id(&self) -> InterruptControllerId {
            InterruptControllerId::new(0)
        }

        fn wired_input(
            &self,
            input: ControllerInputId,
            trigger: InterruptTrigger,
        ) -> IrqResult<WiredIrqInput> {
            Ok(WiredIrqInput::new(
                self.id(),
                input,
                trigger,
                Arc::new(TestWiredSink),
            ))
        }
    }

    struct TestInterruptControllerModel {
        sink: Arc<TestMessageSink>,
    }

    impl DeviceModel for TestInterruptControllerModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            Ok(DeviceRequirements::new())
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(
            &self,
            _context: &mut DeviceBuildContext<'_>,
        ) -> DeviceManagerResult<DeviceBundle> {
            let wired: Arc<dyn VirtualInterruptController> = Arc::new(TestWiredController);
            let message: Arc<dyn MessageInterruptController> = Arc::new(TestMessageController {
                sink: self.sink.clone(),
            });
            Ok(DeviceBundle::from_registration(
                DeviceRegistration::InterruptController(
                    ControllerRegistration::new(InterruptControllerId::new(0), wired)
                        .with_message(message),
                ),
            ))
        }
    }

    struct HostModel {
        root: Arc<Mutex<Option<Arc<PciRootState>>>>,
        aperture_size: u64,
        aperture_alignment: u64,
    }

    impl DeviceModel for HostModel {
        fn requirements(&self) -> DeviceManagerResult<DeviceRequirements> {
            DeviceRequirements::new().with_mmio(
                slot("pci-memory"),
                self.aperture_size,
                self.aperture_alignment,
                ResourceRequest::Auto,
            )
        }

        fn firmware(&self) -> DeviceFirmwareSpec {
            DeviceFirmwareSpec::None
        }

        fn build(&self, context: &mut DeviceBuildContext<'_>) -> DeviceManagerResult<DeviceBundle> {
            let _ = context.mmio("pci-memory")?;
            let topology =
                context
                    .pci_host_topology()
                    .cloned()
                    .ok_or(DeviceManagerError::InvalidState {
                        operation: "build ivshmem test host",
                        detail: "test host topology was not resolved".into(),
                    })?;
            let root = Arc::new(PciRootState::new(topology));
            *self.root.lock().unwrap() = Some(root.clone());
            let binding = Arc::new(PciRootBinding::new(id("pci-host"), root));
            DeviceBundle::new().with_service::<PciRootBindingKey>(binding)
        }
    }

    struct TestEndpoint {
        // A live VM keeps its planned device graph (and with it the peer
        // reservations inside the endpoint models) for its whole lifetime;
        // holding the graph here mirrors that ownership.
        _graph: ResolvedDeviceGraph,
        _runtime: DeviceRuntime,
        stage2: Arc<TestStage2Remap>,
        msi_sink: Arc<TestMessageSink>,
        binding: Arc<PciRootBinding>,
        root: Arc<PciRootState>,
        bdf: PciBdf,
        register_bar: u64,
        msix_bar: u64,
        shared_bar: u64,
        memory_aperture: core::ops::Range<u64>,
    }

    impl TestEndpoint {
        fn enable_memory(&self) {
            // Command register bit 1 is Memory Space Enable. Real PCI firmware
            // writes it through the binding after assigning BARs, so the
            // endpoint's command callback must run here too.
            self.set_memory_space(true);
        }

        fn set_memory_space(&self, enabled: bool) {
            self.binding
                .write_config(
                    self.bdf,
                    ConfigOffset::new(4).unwrap(),
                    AccessWidth::Word,
                    u64::from(enabled) << 1,
                )
                .unwrap();
        }

        fn read_register(&self, offset: u64, width: AccessWidth) -> DeviceResult<u64> {
            self.binding.read_bar(self.register_bar + offset, width)
        }

        fn write_register(&self, offset: u64, value: u32) -> DeviceResult {
            self.binding.write_bar(
                self.register_bar + offset,
                AccessWidth::Dword,
                u64::from(value),
            )
        }

        fn write_msix(&self, offset: u64, value: u32) -> DeviceResult {
            self.binding
                .write_bar(self.msix_bar + offset, AccessWidth::Dword, u64::from(value))
        }

        fn read_msix(&self, offset: u64) -> DeviceResult<u64> {
            self.binding
                .read_bar(self.msix_bar + offset, AccessWidth::Dword)
        }

        // Message Control is an endpoint-owned config effect, so accesses
        // route through the binding's dispatching config API.
        fn read_msix_control(&self) -> u64 {
            self.binding
                .read_config(
                    self.bdf,
                    ConfigOffset::new(0x42).unwrap(),
                    AccessWidth::Word,
                )
                .unwrap()
        }

        fn write_msix_control(&self, value: u16) -> DeviceResult {
            self.binding.write_config(
                self.bdf,
                ConfigOffset::new(0x42).unwrap(),
                AccessWidth::Word,
                u64::from(value),
            )
        }

        fn program_msix_table(&self, address: u64, data: u32, masked: bool) {
            self.write_msix(0, address as u32).unwrap();
            self.write_msix(4, (address >> 32) as u32).unwrap();
            self.write_msix(8, data).unwrap();
            self.write_msix(0xc, u32::from(masked)).unwrap();
        }

        fn msi_deliveries(&self) -> Vec<TestMsiDelivery> {
            self.msi_sink.deliveries.lock().unwrap().clone()
        }
    }

    fn build_endpoint(
        node_id: &str,
        model: IvshmemPciModel,
        stage2: Arc<TestStage2Remap>,
    ) -> TestEndpoint {
        build_endpoint_with_aperture(
            node_id,
            model,
            stage2,
            APERTURE_BASE,
            APERTURE_SIZE,
            APERTURE_SIZE,
        )
    }

    fn build_endpoint_with_aperture(
        node_id: &str,
        model: IvshmemPciModel,
        stage2: Arc<TestStage2Remap>,
        aperture_base: u64,
        aperture_size: u64,
        aperture_alignment: u64,
    ) -> TestEndpoint {
        let root_slot = Arc::new(Mutex::new(None));
        let provider = PciHostProvider::new(
            test_host_key(),
            DeviceNodeSpec::virtual_device(
                id("pci-host"),
                Arc::new(HostModel {
                    root: root_slot.clone(),
                    aperture_size,
                    aperture_alignment,
                }),
            ),
            slot("pci-memory"),
        );
        let msi_sink = Arc::new(TestMessageSink::default());
        let controller_node = id("vgic");
        let mut builder = DeviceGraphBuilder::new();
        builder.register_pci_host(provider).unwrap();
        builder
            .add(DeviceNodeSpec::virtual_device(
                controller_node.clone(),
                Arc::new(TestInterruptControllerModel {
                    sink: msi_sink.clone(),
                }),
            ))
            .unwrap();
        builder
            .add(
                DeviceNodeSpec::virtual_device(id(node_id), Arc::new(model))
                    .with_dependency(controller_node),
            )
            .unwrap();
        let mut pools = ResourcePools::new();
        pools
            .add_auto_mmio(aperture_base..aperture_base + aperture_size)
            .unwrap();
        pools
            .add_auto_msi_domain(
                InterruptControllerId::new(0),
                ItsId::new(0),
                MsiDeviceId::new(0)..MsiDeviceId::new(16),
                MsiEventId::new(0)..MsiEventId::new(16),
                LpiId::new(8192)..LpiId::new(8208),
            )
            .unwrap();
        let graph = builder.declare().unwrap().resolve(pools).unwrap();
        let stage2_trait: Arc<dyn Stage2Remap> = Arc::clone(&stage2) as _;
        let mut runtime_builder =
            DeviceRuntimeBuilder::new(RuntimeAccessPorts::new()).with_stage2_remap(stage2_trait);
        for node in graph.nodes() {
            runtime_builder
                .build_graph_node(node, graph.resource_plan())
                .unwrap();
        }
        let runtime = runtime_builder.finish(graph.resource_plan()).unwrap();
        let binding = runtime
            .services()
            .all::<PciRootBindingKey>()
            .into_iter()
            .next()
            .unwrap();
        let root = root_slot.lock().unwrap().clone().unwrap();
        let resolved = graph.pci_topology(&test_host_key()).unwrap();
        let memory_aperture = resolved.memory_aperture().clone();
        let resolved_function = resolved.function(&id(node_id)).unwrap();
        let bdf = resolved_function.bdf();
        let bar = |index: u8| {
            resolved_function
                .bar(PciBarIndex::new(index).unwrap())
                .unwrap()
                .address()
        };
        let (register_bar, msix_bar, shared_bar) = (
            bar(REGISTER_BAR_INDEX),
            bar(MSIX_BAR_INDEX),
            bar(SHARED_MEMORY_BAR_INDEX),
        );
        TestEndpoint {
            _graph: graph,
            _runtime: runtime,
            binding,
            root,
            bdf,
            msi_sink,
            register_bar,
            msix_bar,
            shared_bar,
            memory_aperture,
            stage2,
        }
    }

    #[test]
    fn graph_routes_shared_backing_across_two_roots() {
        let registry = test_registry();
        let stage2_peer0 = Arc::new(TestStage2Remap::default());
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::clone(&stage2_peer0),
        );
        let stage2_peer1 = Arc::new(TestStage2Remap::default());
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::clone(&stage2_peer1),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Shared BAR2 bytes cross the two roots.
        peer0
            .binding
            .write_bar(
                peer0.shared_bar + TEST_OFFSET,
                AccessWidth::Qword,
                TEST_VALUE,
            )
            .unwrap();
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );

        // The register page exposes the link identity, not per-VM values.
        assert_eq!(
            peer0.read_register(ID_OFFSET, AccessWidth::Dword).unwrap(),
            0
        );
        assert_eq!(
            peer1.read_register(ID_OFFSET, AccessWidth::Dword).unwrap(),
            1
        );
        assert_eq!(
            peer0
                .read_register(MAXIMUM_PEERS_OFFSET, AccessWidth::Dword)
                .unwrap(),
            2
        );
        assert_eq!(
            peer0
                .read_register(COMMON_SIZE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            LinkProfile::baseline().common_size()
        );
        assert_eq!(
            peer0
                .read_register(OUTPUT_SIZE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            LinkProfile::baseline().output_size()
        );

        // State registers are endpoint-local.
        peer0.write_register(STATE_OFFSET, 0x1234).unwrap();
        assert_eq!(
            peer0
                .read_register(STATE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0x1234
        );
        assert_eq!(
            peer1
                .read_register(STATE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0
        );

        // BAR0 rejects widths other than Dword and unaligned offsets.
        assert!(matches!(
            peer0.read_register(ID_OFFSET, AccessWidth::Byte),
            Err(DeviceError::InvalidInput { .. })
        ));
        assert!(matches!(
            peer0.read_register(2, AccessWidth::Dword),
            Err(DeviceError::InvalidInput { .. })
        ));

        // A different link stays isolated from this one.
        let other = registry.reserve(2, 0).unwrap();
        other
            .link()
            .backing()
            .unwrap()
            .write(TEST_OFFSET, 8, 0xee)
            .unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );

        // Relocating BAR2 keeps the shared backing reachable through the new
        // route, while the peer keeps its own route to the same bytes.
        const RELOCATED_BAR2: u64 = 0x0ffe_0000;
        const PREFETCHABLE_BAR_FLAG: u64 = 1 << 3;
        peer0
            .binding
            .write_config(
                peer0.bdf,
                ConfigOffset::new(0x18).unwrap(),
                AccessWidth::Dword,
                RELOCATED_BAR2,
            )
            .unwrap();
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x18).unwrap(),
                    AccessWidth::Dword
                )
                .unwrap(),
            RELOCATED_BAR2 | PREFETCHABLE_BAR_FLAG
        );
        peer0
            .binding
            .write_bar(RELOCATED_BAR2 + TEST_OFFSET, AccessWidth::Qword, TEST_VALUE)
            .unwrap();
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );
        assert!(matches!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + TEST_OFFSET, AccessWidth::Qword),
            Err(DeviceError::NotFound)
        ));
    }

    #[test]
    fn bar0_exposes_large_geometry_and_routes_beyond_legacy_bar2() {
        const COMMON_SIZE: u64 = 0x1000;
        const OUTPUT_SIZE: u64 = 0x00c0_0000;
        const BAR2_SIZE: u64 = 0x0200_0000;
        const LEGACY_BAR2_SIZE: u64 = 0x1_0000;
        const PEER0_FIRST: u64 = 0x2000;
        const PEER0_LAST: u64 = PEER0_FIRST + OUTPUT_SIZE - 4;
        const PEER1_FIRST: u64 = PEER0_FIRST + OUTPUT_SIZE;
        const PEER1_LAST: u64 = PEER1_FIRST + OUTPUT_SIZE - 4;
        const RESERVED_START: u64 = PEER1_FIRST + OUTPUT_SIZE;

        let registry = test_registry();
        let profile = LinkProfile::new(2, COMMON_SIZE, OUTPUT_SIZE).unwrap();
        assert_eq!(profile.bar2_size(), BAR2_SIZE);
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for_profile(&registry, 1, 0, profile),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for_profile(&registry, 1, 1, profile),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        for endpoint in [&peer0, &peer1] {
            assert_eq!(
                endpoint
                    .read_register(MAXIMUM_PEERS_OFFSET, AccessWidth::Dword)
                    .unwrap(),
                2
            );
            assert_eq!(
                endpoint
                    .read_register(COMMON_SIZE_OFFSET, AccessWidth::Dword)
                    .unwrap(),
                COMMON_SIZE
            );
            assert_eq!(
                endpoint
                    .read_register(OUTPUT_SIZE_OFFSET, AccessWidth::Dword)
                    .unwrap(),
                OUTPUT_SIZE
            );
        }
        for (endpoint, node_id) in [(&peer0, "ivshmem0"), (&peer1, "ivshmem1")] {
            let resolved = endpoint._graph.pci_topology(&test_host_key()).unwrap();
            let bar2 = resolved
                .function(&id(node_id))
                .unwrap()
                .bar(PciBarIndex::new(SHARED_MEMORY_BAR_INDEX).unwrap())
                .unwrap();
            assert_eq!(bar2.address(), endpoint.shared_bar);
            assert_eq!(bar2.size(), BAR2_SIZE);
        }

        // Geometry fields are read-only.
        peer0.write_register(COMMON_SIZE_OFFSET, 0).unwrap();
        peer0.write_register(OUTPUT_SIZE_OFFSET, 0).unwrap();
        assert_eq!(
            peer0
                .read_register(COMMON_SIZE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            COMMON_SIZE
        );
        assert_eq!(
            peer0
                .read_register(OUTPUT_SIZE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            OUTPUT_SIZE
        );

        // The common section follows the state table. The first address past
        // the old 64 KiB window belongs to peer 0's output, and each owner's
        // last Dword is writable through the enlarged BAR.
        peer0
            .binding
            .write_bar(peer0.shared_bar + 0x1000, AccessWidth::Dword, 0x1111)
            .unwrap();
        peer0
            .binding
            .write_bar(
                peer0.shared_bar + LEGACY_BAR2_SIZE,
                AccessWidth::Dword,
                0xa55a_a55a,
            )
            .unwrap();
        peer0
            .binding
            .write_bar(peer0.shared_bar + PEER0_LAST, AccessWidth::Dword, 0x2222)
            .unwrap();
        peer1
            .binding
            .write_bar(peer1.shared_bar + PEER1_FIRST, AccessWidth::Dword, 0x3333)
            .unwrap();
        peer1
            .binding
            .write_bar(peer1.shared_bar + PEER1_LAST, AccessWidth::Dword, 0x4444)
            .unwrap();
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 0x1000, AccessWidth::Dword)
                .unwrap(),
            0x1111
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + LEGACY_BAR2_SIZE, AccessWidth::Dword)
                .unwrap(),
            0xa55a_a55a
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + PEER0_LAST, AccessWidth::Dword)
                .unwrap(),
            0x2222
        );
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + PEER1_FIRST, AccessWidth::Dword)
                .unwrap(),
            0x3333
        );
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + PEER1_LAST, AccessWidth::Dword)
                .unwrap(),
            0x4444
        );

        // Peer-owned ranges reject cross-writes. The page-rounded tail is
        // accepted as a no-op and remains zero.
        assert!(matches!(
            peer1.binding.write_bar(
                peer1.shared_bar + LEGACY_BAR2_SIZE,
                AccessWidth::Dword,
                0xdead
            ),
            Err(DeviceError::AccessDenied { .. })
        ));
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + LEGACY_BAR2_SIZE, AccessWidth::Dword)
                .unwrap(),
            0xa55a_a55a
        );
        assert!(matches!(
            peer0
                .binding
                .write_bar(peer0.shared_bar + PEER1_FIRST, AccessWidth::Dword, 0xbeef),
            Err(DeviceError::AccessDenied { .. })
        ));
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + PEER1_FIRST, AccessWidth::Dword)
                .unwrap(),
            0x3333
        );
        peer0
            .binding
            .write_bar(
                peer0.shared_bar + RESERVED_START,
                AccessWidth::Dword,
                0x5555,
            )
            .unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + RESERVED_START, AccessWidth::Dword)
                .unwrap(),
            0
        );
    }

    #[test]
    fn endpoint_reset_clears_registers_but_not_shared_backing() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        peer0
            .binding
            .write_bar(
                peer0.shared_bar + TEST_OFFSET,
                AccessWidth::Qword,
                TEST_VALUE,
            )
            .unwrap();
        peer0.write_register(STATE_OFFSET, 0x99).unwrap();

        peer0.binding.reset().unwrap();
        peer0.enable_memory();
        assert_eq!(
            peer0
                .read_register(STATE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0
        );
        // The peer keeps observing the shared backing after the reset.
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );
    }

    const fn doorbell(target: u32, vector: u32) -> u32 {
        (target << 16) | vector
    }

    fn event_status(endpoint: &TestEndpoint) -> u64 {
        endpoint
            .read_register(EVENT_STATUS_OFFSET, AccessWidth::Dword)
            .unwrap()
    }

    #[test]
    fn doorbell_sets_only_the_target_event_status() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Peer 0 writes `target << 16 | vector`; peer 1 observes the event.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(event_status(&peer1), 1);
        assert_eq!(event_status(&peer0), 0);

        // Repeated doorbells merge into the single pending bit.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(event_status(&peer1), 1);

        // W1C clear, then the next doorbell pends again.
        peer1.write_register(EVENT_STATUS_OFFSET, 1).unwrap();
        assert_eq!(event_status(&peer1), 0);
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(event_status(&peer1), 1);
    }

    #[test]
    fn doorbell_ignores_inactive_targets_and_unsupported_vectors() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Vector 1 is outside the current profile.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 1))
            .unwrap();
        // Target 9 is outside the two-peer profile.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(9, 0))
            .unwrap();
        assert_eq!(event_status(&peer1), 0);

        // A self-addressed doorbell must not deadlock: it proves the writing
        // endpoint does not hold its register lock while the sink re-locks
        // the very same registers.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        assert_eq!(event_status(&peer0), 1);
    }

    #[test]
    fn doorbell_leaves_other_registers_and_shared_bytes_untouched() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        peer0.write_register(STATE_OFFSET, 0x1234).unwrap();
        peer0
            .binding
            .write_bar(
                peer0.shared_bar + TEST_OFFSET,
                AccessWidth::Qword,
                TEST_VALUE,
            )
            .unwrap();

        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();

        assert_eq!(event_status(&peer1), 1);
        // The doorbell write value never leaks into the writer's registers.
        assert_eq!(
            peer0
                .read_register(STATE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0x1234
        );
        // The receiver's local registers and the shared bytes stay intact.
        assert_eq!(
            peer1
                .read_register(STATE_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );
    }

    #[test]
    fn config_space_exposes_msix_and_the_axvisor_transport_identity() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();

        // Status register bit 4 advertises the capability list.
        let status = peer0
            .root
            .read_config(peer0.bdf, ConfigOffset::new(6).unwrap(), AccessWidth::Word)
            .unwrap();
        assert_eq!(status & 0x10, 0x10);
        // The list starts at the frozen offset with the MSI-X capability ID.
        let pointer = peer0
            .root
            .read_config(
                peer0.bdf,
                ConfigOffset::new(0x34).unwrap(),
                AccessWidth::Byte,
            )
            .unwrap();
        assert_eq!(pointer, 0x40);
        let cap_id = peer0
            .root
            .read_config(
                peer0.bdf,
                ConfigOffset::new(0x40).unwrap(),
                AccessWidth::Byte,
            )
            .unwrap();
        assert_eq!(cap_id, 0x11);
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x08).unwrap(),
                    AccessWidth::Dword,
                )
                .unwrap(),
            0xff00_0003,
        );
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x41).unwrap(),
                    AccessWidth::Byte,
                )
                .unwrap(),
            0x4c,
        );
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x4c).unwrap(),
                    AccessWidth::Byte,
                )
                .unwrap(),
            u64::from(AXVISOR_TRANSPORT_CAPABILITY_ID),
        );
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x4e).unwrap(),
                    AccessWidth::Word,
                )
                .unwrap(),
            u64::from(AXVISOR_TRANSPORT_CAPABILITY_LENGTH)
                | (u64::from(AXVISOR_TRANSPORT_CAPABILITY_VERSION) << 8),
        );
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x50).unwrap(),
                    AccessWidth::Dword,
                )
                .unwrap(),
            u64::from(AXVISOR_TRANSPORT_CAPABILITY_MAGIC),
        );
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x54).unwrap(),
                    AccessWidth::Dword,
                )
                .unwrap(),
            u64::from(AXVISOR_TRANSPORT_PROTOCOL_NC),
        );
        // Features: the mandatory peer-epoch and doorbell-bitmap bits; this
        // raw profile carries no message lanes.
        assert_eq!(
            peer0
                .root
                .read_config(
                    peer0.bdf,
                    ConfigOffset::new(0x58).unwrap(),
                    AccessWidth::Dword,
                )
                .unwrap(),
            u64::from(
                AXVISOR_TRANSPORT_FEATURE_PEER_EPOCH | AXVISOR_TRANSPORT_FEATURE_DOORBELL_BITMAP
            ),
        );
        // Message Control: table size 0 (one vector), disabled by default.
        assert_eq!(peer0.read_msix_control(), 0);
        // Table BIR/offset and PBA BIR/offset are frozen to BAR 1.
        let table_bir = peer0
            .root
            .read_config(
                peer0.bdf,
                ConfigOffset::new(0x44).unwrap(),
                AccessWidth::Dword,
            )
            .unwrap();
        assert_eq!(table_bir & 0x7, 1);
        let pba_bir = peer0
            .root
            .read_config(
                peer0.bdf,
                ConfigOffset::new(0x48).unwrap(),
                AccessWidth::Dword,
            )
            .unwrap();
        assert_eq!(pba_bir & 0x7, 1);
        assert_eq!((pba_bir >> 3) * 8, 0x800);

        // The Message Control Enable bit is guest-writable; the read-only
        // table-size bits stay zero no matter what the guest writes.
        peer0.write_msix_control(0x8fff).unwrap();
        assert_eq!(peer0.read_msix_control(), 0x8000);
        peer0.write_msix_control(0).unwrap();
        assert_eq!(peer0.read_msix_control(), 0);
    }

    #[test]
    fn endpoint_fixes_one_revision_and_selects_the_protocol_by_cache_policy() {
        let registry = test_registry();
        let non_cacheable = LinkProfile::baseline();
        let write_back = non_cacheable
            .with_bar2_cache_policy(Bar2CachePolicy::WriteBack)
            .unwrap();
        for (node_id, link_id, profile, protocol) in [
            (
                "ivshmem-nc",
                7,
                non_cacheable,
                AXVISOR_TRANSPORT_PROTOCOL_NC,
            ),
            ("ivshmem-wb", 8, write_back, AXVISOR_TRANSPORT_PROTOCOL_WB),
        ] {
            let endpoint = build_endpoint(
                node_id,
                model_for_profile(&registry, link_id, 0, profile),
                Arc::new(TestStage2Remap::default()),
            );
            endpoint.enable_memory();

            let identity = endpoint
                .root
                .read_config(
                    endpoint.bdf,
                    ConfigOffset::new(0x08).unwrap(),
                    AccessWidth::Dword,
                )
                .unwrap();
            // One revision covers both cache policies; only the capability
            // protocol distinguishes them.
            assert_eq!(identity, 0xff00_0003);
            assert_eq!(identity & 0xff, u64::from(IVSHMEM_REVISION));
            assert_eq!(
                endpoint
                    .root
                    .read_config(
                        endpoint.bdf,
                        ConfigOffset::new(0x54).unwrap(),
                        AccessWidth::Dword,
                    )
                    .unwrap(),
                u64::from(protocol),
            );
        }
    }

    #[test]
    fn enabled_doorbell_uses_the_guest_programmed_msix_table() {
        let registry = test_registry();
        let peer = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        peer.enable_memory();
        peer.program_msix_table(0x0808_0040, 0, false);
        peer.write_register(INTERRUPT_CONTROL_OFFSET, 1).unwrap();
        peer.write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE)
            .unwrap();

        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();

        assert_eq!(
            peer.msi_deliveries(),
            [TestMsiDelivery {
                message: MsiMessage::new(
                    ItsId::new(0),
                    MsiDeviceId::new(0),
                    MsiEventId::new(0),
                    LpiId::new(8192),
                ),
                address: 0x0808_0040,
                data: 0,
            }]
        );
        assert_eq!(peer.read_msix(MSIX_PBA_OFFSET).unwrap(), 0);
        assert_eq!(event_status(&peer), 1);
    }

    #[test]
    fn blocked_doorbells_coalesce_and_redeliver_on_each_gate_transition() {
        let registry = test_registry();
        let peer = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        peer.enable_memory();
        peer.program_msix_table(0x0808_0040, 0, true);
        peer.write_register(INTERRUPT_CONTROL_OFFSET, 1).unwrap();
        peer.write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE)
            .unwrap();

        // Repeated events under vector mask coalesce into one PBA bit.
        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        assert!(peer.msi_deliveries().is_empty());
        assert_eq!(peer.read_msix(MSIX_PBA_OFFSET).unwrap(), 1);
        // PBA is device-owned; guest writes cannot discard pending state.
        peer.write_msix(MSIX_PBA_OFFSET, 1).unwrap();
        assert_eq!(peer.read_msix(MSIX_PBA_OFFSET).unwrap(), 1);
        peer.write_msix(0xc, 0).unwrap();
        assert_eq!(peer.msi_deliveries().len(), 1);
        assert_eq!(peer.read_msix(MSIX_PBA_OFFSET).unwrap(), 0);

        // Function Mask preserves pending until it is removed.
        peer.write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE | MSIX_MESSAGE_CONTROL_FUNCTION_MASK)
            .unwrap();
        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        assert_eq!(peer.msi_deliveries().len(), 1);
        peer.write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE)
            .unwrap();
        assert_eq!(peer.msi_deliveries().len(), 2);

        // Device interrupt control is the outer gate.
        peer.write_register(INTERRUPT_CONTROL_OFFSET, 0).unwrap();
        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        assert_eq!(peer.msi_deliveries().len(), 2);
        peer.write_register(INTERRUPT_CONTROL_OFFSET, 1).unwrap();
        assert_eq!(peer.msi_deliveries().len(), 3);

        // Enabling MSI-X is also a deliverable transition.
        peer.write_msix_control(0).unwrap();
        peer.write_register(DOORBELL_OFFSET, doorbell(0, 0))
            .unwrap();
        assert_eq!(peer.msi_deliveries().len(), 3);
        peer.write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE)
            .unwrap();
        assert_eq!(peer.msi_deliveries().len(), 4);
    }

    #[test]
    fn bar2_derives_direct_mappings_for_each_peer_view() {
        let registry = test_registry();
        let stage2_peer0 = Arc::new(TestStage2Remap::default());
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::clone(&stage2_peer0),
        );
        let stage2_peer1 = Arc::new(TestStage2Remap::default());
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::clone(&stage2_peer1),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Each endpoint committed three mappings: the read-only state table,
        // its own writable output, and the peer's read-only output.
        for (endpoint, own_peer) in [(&peer0, 0u16), (&peer1, 1u16)] {
            let committed = endpoint
                .stage2
                .committed
                .lock()
                .unwrap()
                .values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(committed.len(), 3);
            // The state table maps read-only at the resolved BAR2 address.
            assert_eq!(committed[0].gpa_base(), endpoint.shared_bar);
            assert!(!committed[0].writable());
            // The peer's own output maps read-write, the other read-only.
            assert_eq!(committed[1].writable(), own_peer == 0);
            assert_eq!(committed[2].writable(), own_peer == 1);
        }
        // Both peers map the same backing: identical HPA bases.
        let hpa0 = peer0
            .stage2
            .committed
            .lock()
            .unwrap()
            .values()
            .flatten()
            .next()
            .unwrap()
            .hpa_base();
        let hpa1 = peer1
            .stage2
            .committed
            .lock()
            .unwrap()
            .values()
            .flatten()
            .next()
            .unwrap()
            .hpa_base();
        assert_eq!(hpa0, hpa1);
    }

    #[test]
    fn memory_space_gate_installs_and_revokes_the_bar2_mapping() {
        let registry = test_registry();
        let stage2 = Arc::new(TestStage2Remap::default());
        let peer = build_endpoint("ivshmem0", model_for(&registry, 1, 0), Arc::clone(&stage2));

        // Bind happens with `Command == 0`, as in real PCI enumeration: the
        // plan is reserved for the address-space build but not mapped yet.
        assert!(stage2.updates().is_empty());
        assert!(peer._graph.pci_topology(&test_host_key()).is_some());

        // Enabling memory-space decoding installs every section.
        peer.enable_memory();
        let updates = stage2.updates();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].revoke.is_empty());
        assert_eq!(updates[0].commit.len(), 3);
        assert_eq!(updates[0].commit[0].gpa_base(), peer.shared_bar);

        // Clearing the bit revokes the mapping but keeps the BAR2 GPA, so the
        // guest can re-enable decoding without re-assigning the BAR.
        peer.set_memory_space(false);
        let updates = stage2.updates();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates[1].revoke,
            vec![GpaRange::new(peer.shared_bar, SHARED_MEMORY_SIZE)]
        );
        assert!(updates[1].commit.is_empty());
        // The BAR route is gone with decoding: BAR2 accesses no longer resolve.
        assert!(matches!(
            peer.binding
                .read_bar(peer.shared_bar + TEST_OFFSET, AccessWidth::Qword),
            Err(DeviceError::NotFound)
        ));

        // Re-enabling restores the same plan from the retained assignment.
        peer.enable_memory();
        let updates = stage2.updates();
        assert_eq!(updates.len(), 3);
        assert!(updates[2].revoke.is_empty());
        assert_eq!(updates[2].commit[0].gpa_base(), peer.shared_bar);
        assert_eq!(
            peer.binding
                .read_bar(peer.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            0
        );
    }

    #[test]
    fn doorbell_events_publish_the_source_bitmap_and_epoch_status() {
        let registry = test_registry();
        let profile = LinkProfile::new(3, 0, 0x2000).unwrap();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for_profile(&registry, 1, 0, profile),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for_profile(&registry, 1, 1, profile),
            Arc::new(TestStage2Remap::default()),
        );
        let peer2 = build_endpoint(
            "ivshmem2",
            model_for_profile(&registry, 1, 2, profile),
            Arc::new(TestStage2Remap::default()),
        );
        for endpoint in [&peer0, &peer1, &peer2] {
            endpoint.enable_memory();
        }

        // Peer 0 rings peer 1: word 0 bit 0 names source 0, and the shared
        // doorbell bit is set as well.
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(
            peer1
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET, AccessWidth::Dword)
                .unwrap(),
            1
        );
        assert_eq!(event_status(&peer1), u64::from(EVENT_STATUS_DOORBELL));
        // Unrelated peers and other bitmap words stay clear.
        assert_eq!(
            peer2
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0
        );
        assert_eq!(
            peer1
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET + 4, AccessWidth::Dword)
                .unwrap(),
            0
        );

        // Peer 2 rings peer 1: its own bit in the same word is added.
        peer2
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(
            peer1
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0b101
        );

        // W1C acknowledges one source without disturbing the other.
        peer1
            .write_register(DOORBELL_SOURCE_BITMAP_OFFSET, 0b1)
            .unwrap();
        assert_eq!(
            peer1
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0b100
        );
        assert_eq!(event_status(&peer1), u64::from(EVENT_STATUS_DOORBELL));

        // A peer epoch change raises its own status bit on the survivors.
        peer1
            .write_register(EVENT_STATUS_OFFSET, 0xffff_ffff)
            .unwrap();
        peer0.binding.reset().unwrap();
        peer0.enable_memory();
        assert_eq!(event_status(&peer1), u64::from(EVENT_STATUS_PEER_EPOCH));
        assert_eq!(event_status(&peer2), u64::from(EVENT_STATUS_PEER_EPOCH));
        // A doorbell never clears or fakes an epoch notification.
        assert_eq!(
            peer1
                .read_register(DOORBELL_SOURCE_BITMAP_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0b100
        );
    }

    #[test]
    fn failed_direct_plan_replacement_preserves_the_last_committed_plan() {
        const INITIAL: u64 = 0x0c00_0000;
        const FAILED: u64 = 0x0c20_0000;
        const REPLACEMENT: u64 = 0x0c40_0000;

        let profile = LinkProfile::baseline();
        let layout = IvshmemMemoryLayout::derive(profile.bar2_size(), profile).unwrap();
        let backing = Arc::new(
            SharedBarBacking::try_new(
                profile.shared_memory_request(),
                &TestBackingProvider::default(),
            )
            .unwrap(),
        );
        let stage2 = Arc::new(TestStage2Remap::default());
        let online = Arc::new(AtomicBool::new(true));
        let direct_plans = DirectPlanManager::new(
            id("ivshmem0"),
            Arc::clone(&stage2) as Arc<dyn Stage2Remap>,
            Arc::clone(&online),
        );
        let plan = |gpa| {
            IvshmemDirectPlan::derive(&layout, gpa, Arc::clone(&backing), PeerId::new(0)).unwrap()
        };

        // Bind happens with decoding disabled, as real PCI firmware enumerates
        // BARs; the plan is only reported, not installed.
        direct_plans.bind(plan(INITIAL)).unwrap();
        assert_eq!(direct_plans.bound_gpa(), Some(INITIAL));
        assert_eq!(direct_plans.mappings().len(), 3);
        assert!(stage2.updates().is_empty());

        direct_plans.open_memory_space_for_test();
        let updates = stage2.updates();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].revoke.is_empty());
        assert_eq!(updates[0].commit[0].gpa_base(), INITIAL);

        let failed_revision = PciBarRevision::initial().next().unwrap();
        let replacement_revision = failed_revision.next().unwrap();
        stage2.fail_next_update();
        assert!(
            direct_plans
                .replace_ordered(failed_revision, plan(FAILED))
                .is_err()
        );
        assert_eq!(direct_plans.bar2_gpa(), Some(INITIAL));

        direct_plans
            .replace_ordered(replacement_revision, plan(REPLACEMENT))
            .unwrap();
        assert_eq!(direct_plans.bar2_gpa(), Some(REPLACEMENT));
        assert_eq!(direct_plans.bound_gpa(), Some(INITIAL));
        let updates = stage2.updates();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[1].commit[0].gpa_base(), FAILED);
        assert_eq!(
            updates[2].revoke,
            vec![GpaRange::new(INITIAL, SHARED_MEMORY_SIZE)]
        );
        assert_eq!(updates[2].commit[0].gpa_base(), REPLACEMENT);
        direct_plans
            .replace_ordered(failed_revision, plan(FAILED))
            .unwrap();
        assert_eq!(direct_plans.bar2_gpa(), Some(REPLACEMENT));
        assert_eq!(stage2.updates().len(), 3);

        // A failed revoke leaves the owner available for retry, but the
        // endpoint must not admit another mapping while stop is pending.
        stage2.fail_next_update();
        assert!(direct_plans.close().is_err());
        assert!(!online.load(Ordering::Acquire));
        assert_eq!(direct_plans.bar2_gpa(), Some(REPLACEMENT));
        assert!(direct_plans.bind(plan(INITIAL)).is_err());
        assert_eq!(stage2.updates().len(), 4);

        direct_plans.close().unwrap();
        assert_eq!(direct_plans.bar2_gpa(), None);
        assert!(direct_plans.mappings().is_empty());
        let updates = stage2.updates();
        assert_eq!(updates.len(), 5);
        for update in &updates[3..] {
            assert_eq!(
                update.revoke,
                vec![GpaRange::new(REPLACEMENT, SHARED_MEMORY_SIZE)]
            );
            assert!(update.commit.is_empty());
        }

        direct_plans.close().unwrap();
        assert_eq!(stage2.updates().len(), 5);
        assert!(direct_plans.bind(plan(INITIAL)).is_err());
    }

    #[test]
    fn state_writes_propagate_into_the_shared_state_table() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // The BAR0 State write publishes into the state-table entry, which
        // is readable through every peer's BAR2 mapping.
        peer0.write_register(STATE_OFFSET, 0x0001_0002).unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar, AccessWidth::Dword)
                .unwrap(),
            0x0001_0002
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar, AccessWidth::Dword)
                .unwrap(),
            0x0001_0002
        );

        // Each peer owns its own entry: peer 1 writes its state and both
        // peers observe the same values at the same offsets.
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 4, AccessWidth::Dword)
                .unwrap(),
            0
        );
        peer1.write_register(STATE_OFFSET, 2).unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 4, AccessWidth::Dword)
                .unwrap(),
            2
        );

        // Reserved bytes inside the state-table page read zero.
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 8, AccessWidth::Dword)
                .unwrap(),
            0
        );
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 0xffc, AccessWidth::Dword)
                .unwrap(),
            0
        );
    }

    #[test]
    fn output_section_permissions_follow_the_owner_matrix() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Peer 0 writes its own output section (0x1000..0x8000); peer 1
        // reads the same bytes through its own BAR2.
        peer0
            .binding
            .write_bar(peer0.shared_bar + 0x1000, AccessWidth::Dword, 0x0aa0)
            .unwrap();
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 0x1000, AccessWidth::Dword)
                .unwrap(),
            0x0aa0
        );

        // Peer 1 may not write peer 0's output: the write is denied and the
        // owner's data stays intact.
        let denied =
            peer1
                .binding
                .write_bar(peer1.shared_bar + 0x1000, AccessWidth::Dword, 0x0bad_0bad);
        let Err(DeviceError::AccessDenied { detail, .. }) = denied else {
            panic!("cross-peer output write must be denied");
        };
        assert!(detail.contains("peer 1 may not write output section"));
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 0x1000, AccessWidth::Dword)
                .unwrap(),
            0x0aa0
        );

        // Peer 1's own output section starts at 0x8000 and is writable.
        peer1
            .binding
            .write_bar(peer1.shared_bar + 0x8000, AccessWidth::Dword, 0x0bb1)
            .unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 0x8000, AccessWidth::Dword)
                .unwrap(),
            0x0bb1
        );

        // The reserved tail is silently ignored: the write succeeds without
        // touching the backing, so reads still observe zeroes.
        peer0
            .binding
            .write_bar(peer0.shared_bar + 0xf000, AccessWidth::Dword, 0x0cc2)
            .unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + 0xf000, AccessWidth::Dword)
                .unwrap(),
            0
        );
    }

    #[test]
    fn state_table_writes_from_bar2_are_denied() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        // Entry 0 (peer 0) and the last word of the state-table page both
        // reject direct BAR2 writes.
        for offset in [0, 0xffc] {
            let denied =
                peer0
                    .binding
                    .write_bar(peer0.shared_bar + offset, AccessWidth::Dword, 0x1234);
            assert!(
                matches!(denied, Err(DeviceError::AccessDenied { .. })),
                "offset {offset:#x} must be rejected with AccessDenied"
            );
        }
        // The denied writes did not corrupt the entries.
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar, AccessWidth::Dword)
                .unwrap(),
            0
        );
        // Shared-region writes keep working past the state-table page.
        peer0
            .binding
            .write_bar(peer0.shared_bar + 0x1000, AccessWidth::Dword, 0xaa)
            .unwrap();
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 0x1000, AccessWidth::Dword)
                .unwrap(),
            0xaa
        );
    }

    #[test]
    fn endpoint_reset_clears_only_the_owning_state_entry() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        peer0.write_register(STATE_OFFSET, 0x11).unwrap();
        peer1.write_register(STATE_OFFSET, 0x22).unwrap();
        peer0
            .binding
            .write_bar(peer0.shared_bar + 0x1000, AccessWidth::Dword, 0x33)
            .unwrap();

        peer0.binding.reset().unwrap();
        peer0.enable_memory();

        // Peer 0's entry is zero; peer 1's entry and the shared bytes stay.
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar, AccessWidth::Dword)
                .unwrap(),
            0
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 4, AccessWidth::Dword)
                .unwrap(),
            0x22
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + 0x1000, AccessWidth::Dword)
                .unwrap(),
            0x33
        );
    }

    #[test]
    fn reset_advances_epoch_and_notifies_masked_and_live_survivors() {
        const OUTPUT_SIZE: u64 = 0x5000;
        // One fixed epoch base for every peer count.
        const EPOCH_OFFSET: u64 = PEER_EPOCH_OFFSET;

        let registry = test_registry();
        let profile = LinkProfile::new(3, 0, OUTPUT_SIZE).unwrap();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for_profile(&registry, 1, 0, profile),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for_profile(&registry, 1, 1, profile),
            Arc::new(TestStage2Remap::default()),
        );
        let peer2 = build_endpoint(
            "ivshmem2",
            model_for_profile(&registry, 1, 2, profile),
            Arc::new(TestStage2Remap::default()),
        );
        for endpoint in [&peer0, &peer1, &peer2] {
            endpoint.enable_memory();
        }
        peer1.program_msix_table(0x0808_0040, 0, true);
        peer2.program_msix_table(0x0808_0040, 0, false);
        for endpoint in [&peer1, &peer2] {
            endpoint
                .write_register(INTERRUPT_CONTROL_OFFSET, 1)
                .unwrap();
            endpoint
                .write_msix_control(MSIX_MESSAGE_CONTROL_ENABLE)
                .unwrap();
        }
        peer0
            .binding
            .write_bar(
                peer0.shared_bar + TEST_OFFSET,
                AccessWidth::Qword,
                TEST_VALUE,
            )
            .unwrap();
        peer0.write_register(STATE_OFFSET, 0x55).unwrap();
        let initial_epoch = peer1
            .binding
            .read_bar(peer1.shared_bar + EPOCH_OFFSET, AccessWidth::Qword)
            .unwrap();
        assert_ne!(initial_epoch, 0);

        peer0.binding.reset().unwrap();
        peer0.enable_memory();

        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + EPOCH_OFFSET, AccessWidth::Qword)
                .unwrap(),
            initial_epoch + 1
        );
        assert_eq!(
            peer1
                .binding
                .read_bar(peer1.shared_bar + TEST_OFFSET, AccessWidth::Qword)
                .unwrap(),
            TEST_VALUE
        );
        // A peer reset notifies survivors through the epoch status bit, not the
        // doorbell bit.
        assert_eq!(event_status(&peer1), u64::from(EVENT_STATUS_PEER_EPOCH));
        assert_eq!(event_status(&peer2), u64::from(EVENT_STATUS_PEER_EPOCH));
        assert!(peer1.msi_deliveries().is_empty());
        assert_eq!(peer1.read_msix(MSIX_PBA_OFFSET).unwrap(), 1);
        let live_deliveries = peer2.msi_deliveries();
        assert_eq!(live_deliveries.len(), 1);
        assert_eq!(live_deliveries[0].address, 0x0808_0040);
        assert_eq!(live_deliveries[0].data, 0);

        peer1.write_msix(0xc, 0).unwrap();
        let masked_now_live = peer1.msi_deliveries();
        assert_eq!(masked_now_live.len(), 1);
        assert_eq!(masked_now_live[0].address, 0x0808_0040);
        assert_eq!(masked_now_live[0].data, 0);
        assert_eq!(peer1.read_msix(MSIX_PBA_OFFSET).unwrap(), 0);
    }

    #[test]
    fn highest_message_lane_peer_uses_the_unified_epoch_table_and_large_bar_assignment() {
        const HIGHEST_PEER: u16 = 99;
        const REMOTE_PEERS: u64 = 99;
        const LANE_STRIDE: u64 = 16 * 1024;
        const OUTPUT_SIZE: u64 = REMOTE_PEERS * LANE_STRIDE;
        const BAR2_SIZE: u64 = 0x1000_0000;
        const LARGE_APERTURE_BASE: u64 = 0x1000_0000;
        const LARGE_APERTURE_SIZE: u64 = BAR2_SIZE + 0x5000;
        const EPOCH_BASE: u64 = PEER_EPOCH_OFFSET;
        const HIGHEST_STATE_OFFSET: u64 = HIGHEST_PEER as u64 * 4;
        const HIGHEST_EPOCH_OFFSET: u64 = EPOCH_BASE + HIGHEST_PEER as u64 * PEER_EPOCH_STRIDE;
        const LOCAL_EPOCH_OFFSET: u64 = EPOCH_BASE;

        let registry = test_registry();
        let profile =
            LinkProfile::new_message_lanes(MESSAGE_LANES_MAX_PEERS, 0, OUTPUT_SIZE).unwrap();
        assert_eq!(profile.bar2_size(), BAR2_SIZE);
        let layout = IvshmemMemoryLayout::derive(profile.bar2_size(), profile).unwrap();
        let capability = axvisor_transport_capability(
            profile,
            profile.shared_memory_request().memory_type(),
            layout.peer_epoch_base_offset(),
            layout.peer_epoch_stride(),
        )
        .unwrap();
        assert_eq!(&capability.body()[14..18], &0x200u32.to_le_bytes());
        assert_eq!(&capability.body()[18..22], &8u32.to_le_bytes());
        assert_eq!(&capability.body()[30..34], &100u32.to_le_bytes());
        let peer0 = build_endpoint_with_aperture(
            "ivshmem0",
            model_for_profile(&registry, 1, 0, profile),
            Arc::new(TestStage2Remap::default()),
            LARGE_APERTURE_BASE,
            LARGE_APERTURE_SIZE,
            BAR2_SIZE,
        );
        let highest = build_endpoint_with_aperture(
            "ivshmem99",
            model_for_profile(&registry, 1, HIGHEST_PEER, profile),
            Arc::new(TestStage2Remap::default()),
            LARGE_APERTURE_BASE,
            LARGE_APERTURE_SIZE,
            BAR2_SIZE,
        );
        peer0.enable_memory();
        highest.enable_memory();

        assert_eq!(highest.memory_aperture.start, LARGE_APERTURE_BASE);
        assert_eq!(
            highest.memory_aperture.end,
            LARGE_APERTURE_BASE + LARGE_APERTURE_SIZE
        );
        assert_eq!(highest.shared_bar, highest.memory_aperture.start);
        assert_eq!(highest.shared_bar % BAR2_SIZE, 0);
        assert!(highest.shared_bar + BAR2_SIZE <= highest.memory_aperture.end);
        for bar in [highest.register_bar, highest.msix_bar] {
            assert!(bar >= highest.memory_aperture.start);
            assert!(bar < highest.memory_aperture.end);
        }

        let initial_epoch = highest
            .binding
            .read_bar(
                highest.shared_bar + HIGHEST_EPOCH_OFFSET,
                AccessWidth::Qword,
            )
            .unwrap();
        assert_ne!(initial_epoch, 0);
        highest.write_register(STATE_OFFSET, 0x99).unwrap();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + HIGHEST_STATE_OFFSET, AccessWidth::Dword,)
                .unwrap(),
            0x99
        );

        peer0
            .write_register(DOORBELL_OFFSET, doorbell(u32::from(HIGHEST_PEER), 0))
            .unwrap();
        assert_eq!(event_status(&highest), 1);

        highest.binding.reset().unwrap();
        highest.enable_memory();
        assert_eq!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + HIGHEST_STATE_OFFSET, AccessWidth::Dword,)
                .unwrap(),
            0
        );
        assert_eq!(
            highest
                .binding
                .read_bar(
                    highest.shared_bar + HIGHEST_EPOCH_OFFSET,
                    AccessWidth::Qword,
                )
                .unwrap(),
            initial_epoch + 1
        );
        assert_ne!(
            peer0
                .binding
                .read_bar(peer0.shared_bar + LOCAL_EPOCH_OFFSET, AccessWidth::Qword)
                .unwrap(),
            0
        );
        assert_eq!(event_status(&highest), 0);
        assert_eq!(event_status(&peer0), u64::from(EVENT_STATUS_PEER_EPOCH));
    }

    #[test]
    fn doorbell_reads_stay_zero_and_reset_clears_pending_events() {
        let registry = test_registry();
        let peer0 = build_endpoint(
            "ivshmem0",
            model_for(&registry, 1, 0),
            Arc::new(TestStage2Remap::default()),
        );
        let peer1 = build_endpoint(
            "ivshmem1",
            model_for(&registry, 1, 1),
            Arc::new(TestStage2Remap::default()),
        );
        peer0.enable_memory();
        peer1.enable_memory();

        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        // The doorbell register is write-only by specification.
        assert_eq!(
            peer0
                .read_register(DOORBELL_OFFSET, AccessWidth::Dword)
                .unwrap(),
            0
        );

        // Endpoint reset clears the pending event; the link and the sink
        // keep working for the next doorbell.
        peer1.binding.reset().unwrap();
        peer1.enable_memory();
        assert_eq!(event_status(&peer1), 0);
        peer0
            .write_register(DOORBELL_OFFSET, doorbell(1, 0))
            .unwrap();
        assert_eq!(event_status(&peer1), 1);
    }
}
