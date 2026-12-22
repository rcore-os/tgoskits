//! Host-wide native CPU DVFS ownership and generation-bound leases.
//!
//! The host policy and immutable platform manifest come from
//! `rdif-cpufreq::native`. This module owns the single host-wide live lease
//! shared by every [`crate::VmManager`] and validates the complete native grant
//! contract before guest firmware is materialized.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use rdif_cpufreq::native::{
    NativePowerError, NativePowerOwner, NativePowerResources, host_policy, is_delegated,
    require_native_power_resources, validate_manifest,
};

use crate::{AxVmError, AxVmResult, VmKey, config::AxVMConfig, sync::MutexExt};

/// Immutable grant attached to one authorized VM configuration.
#[derive(Clone, Debug)]
pub struct NativePowerGrant {
    owner_id: usize,
    token: u64,
    resources: NativePowerResources,
}

impl NativePowerGrant {
    /// Returns the authorized builtin VM id.
    pub const fn owner_id(&self) -> usize {
        self.owner_id
    }

    /// Returns the immutable native resource manifest.
    pub const fn resources(&self) -> &NativePowerResources {
        &self.resources
    }

    #[cfg(test)]
    pub(crate) const fn for_test(owner_id: usize, resources: NativePowerResources) -> Self {
        Self {
            owner_id,
            token: 0,
            resources,
        }
    }
}

struct LiveLease {
    token: u64,
    vm_id: usize,
    key: Option<VmKey>,
    resources: NativePowerResources,
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static LIVE_LEASE: Mutex<Option<LiveLease>> = Mutex::new(None);

/// A provisional, host-wide reservation acquired before VM firmware planning.
///
/// Dropping an unpromoted reservation releases the provisional ownership. Once
/// promoted, the returned [`NativePowerLease`] lives in the VM registry entry
/// and is released only after normal teardown removes that entry.
pub struct NativePowerReservation {
    token: u64,
    vm_id: usize,
}

impl NativePowerReservation {
    /// Returns the immutable VM id authorized for this reservation.
    pub const fn vm_id(&self) -> usize {
        self.vm_id
    }

    /// Promotes this reservation to the instance generation lease.
    pub fn promote(mut self, key: VmKey) -> AxVmResult<NativePowerLease> {
        let token = self.token;
        let vm_id = self.vm_id;
        let mut state = LIVE_LEASE.lock_unpoisoned();
        let Some(entry) = state.as_mut() else {
            return Err(AxVmError::resource_unavailable(
                "native CPU DVFS",
                "provisional native power reservation disappeared",
            ));
        };
        if entry.token != token || entry.vm_id != vm_id || entry.key.is_some() {
            return Err(AxVmError::resource_unavailable(
                "native CPU DVFS",
                "provisional native power reservation does not match",
            ));
        }
        entry.key = Some(key);
        drop(state);
        self.token = 0;
        Ok(NativePowerLease { token, key })
    }
}

impl Drop for NativePowerReservation {
    fn drop(&mut self) {
        if self.token == 0 {
            return;
        }
        let mut state = LIVE_LEASE.lock_unpoisoned();
        if let Some(entry) = state.as_ref()
            && entry.token == self.token
            && entry.vm_id == self.vm_id
            && entry.key.is_none()
        {
            *state = None;
        }
    }
}

/// Host-wide generation lease held by one VM registry entry.
pub struct NativePowerLease {
    token: u64,
    key: VmKey,
}

impl NativePowerLease {
    /// Returns the owning VM key.
    pub const fn key(&self) -> VmKey {
        self.key
    }
}

impl Drop for NativePowerLease {
    fn drop(&mut self) {
        let mut state = LIVE_LEASE.lock_unpoisoned();
        let matches = state
            .as_ref()
            .is_some_and(|entry| entry.token == self.token && entry.key == Some(self.key));
        if matches {
            *state = None;
        }
    }
}

/// Result of planning native power authorization for one VM.
pub struct NativePowerPlan {
    /// Grant to attach to the VM configuration, if the VM is the authorized
    /// builtin owner.
    pub grant: Option<NativePowerGrant>,
    /// Host-wide provisional reservation for the authorized owner.
    pub reservation: Option<NativePowerReservation>,
}

fn map_native_error(error: NativePowerError) -> AxVmError {
    match error {
        NativePowerError::Unsupported(reason) => AxVmError::unsupported("native CPU DVFS", reason),
        NativePowerError::MissingManifest => AxVmError::unsupported(
            "native CPU DVFS",
            "native CPU DVFS resource manifest is unavailable",
        ),
        NativePowerError::InvalidRequest(reason) => {
            AxVmError::invalid_config(format!("native CPU DVFS: {reason}"))
        }
        NativePowerError::NotDelegated
        | NativePowerError::WrongVm { .. }
        | NativePowerError::NonBuiltin { .. }
        | NativePowerError::AlreadyOwned { .. }
        | NativePowerError::ResourceConflict(_) => {
            AxVmError::resource_conflict("native CPU DVFS", error.to_string())
        }
    }
}

fn has_virtual_cpufreq(config: &axvmconfig::GuestConfig) -> bool {
    config
        .devices
        .virtual_devices
        .iter()
        .any(|request| request.model == crate::VIRTUAL_CPUFREQ_MODEL)
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
fn hardware_cpu_matches_logical(hardware_id: usize, logical_cpu: usize) -> bool {
    (crate::boot::fdt::core::selected_guest_fdt_policy().resolve_cpu_index)(hardware_id)
        == Some(logical_cpu)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
fn hardware_cpu_matches_logical(_hardware_id: usize, _logical_cpu: usize) -> bool {
    true
}

fn validate_native_cpu_assignment(
    vm_config: &AxVMConfig,
    resources: &NativePowerResources,
) -> AxVmResult<()> {
    let cpu_num = vm_config.phys_cpu_ls().cpu_num();
    let Some(ids) = vm_config.phys_cpu_ls().phys_cpu_ids().as_deref() else {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: native grant requires explicit phys_cpu_ids",
        ));
    };
    if cpu_num == 0 || ids.len() != cpu_num {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: phys_cpu_ids must name exactly one hardware CPU per vCPU",
        ));
    }
    let mut seen = ids.to_vec();
    seen.sort_unstable();
    let before = seen.len();
    seen.dedup();
    if seen.len() != before {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: phys_cpu_ids contains duplicate CPUs",
        ));
    }
    let required = resources.all_hardware_cpu_ids();
    if seen != required {
        return Err(AxVmError::invalid_config(format!(
            "native CPU DVFS: assigned hardware CPUs {seen:x?} do not cover the complete native \
             frequency domains {required:x?}"
        )));
    }

    // Reuse the existing exclusive CPU placement contract: every vCPU in the
    // native control group must request an exclusive singleton CPU lease.
    let exclusive_vcpus = vm_config.phys_cpu_ls().exclusive_vcpus();
    let mut required_vcpus: Vec<usize> = (0..cpu_num).collect();
    required_vcpus.sort_unstable();
    let mut requested = exclusive_vcpus.to_vec();
    requested.sort_unstable();
    requested.dedup();
    if requested != required_vcpus {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: every native vCPU must request an exclusive CPU lease via \
             exclusive_vcpus",
        ));
    }
    let mappings = vm_config.phys_cpu_ls().get_vcpu_affinities_pcpu_ids();
    if mappings.len() != cpu_num {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: vCPU placement count does not match cpu_num",
        ));
    }
    let mut logical_cpus = Vec::with_capacity(cpu_num);
    for (vcpu, affinity, hardware_id) in mappings {
        if vcpu >= cpu_num || hardware_id != ids[vcpu] {
            return Err(AxVmError::invalid_config(format!(
                "native CPU DVFS: vCPU {vcpu} hardware CPU identity does not match phys_cpu_ids"
            )));
        }
        let Some(mask) = affinity else {
            return Err(AxVmError::invalid_config(format!(
                "native CPU DVFS: vCPU {vcpu} needs a singleton final host affinity for exclusive \
                 placement"
            )));
        };
        if mask == 0 || !mask.is_power_of_two() {
            return Err(AxVmError::invalid_config(format!(
                "native CPU DVFS: vCPU {vcpu} affinity {mask:#x} is not a singleton host CPU mask"
            )));
        }
        let logical = mask.trailing_zeros() as usize;
        if logical_cpus.contains(&logical) {
            return Err(AxVmError::invalid_config(format!(
                "native CPU DVFS: multiple vCPUs map to host logical CPU {logical}"
            )));
        }
        if !hardware_cpu_matches_logical(hardware_id, logical) {
            return Err(AxVmError::invalid_config(format!(
                "native CPU DVFS: vCPU {vcpu} hardware identity {hardware_id:#x} does not match \
                 logical CPU {logical}"
            )));
        }
        logical_cpus.push(logical);
    }
    Ok(())
}

/// Plans native power ownership for one candidate VM without side effects.
///
/// The returned reservation is provisional until `VmManager::reserve_instance`
/// promotes it with the committed `VmKey`.
pub fn plan_for_vm(
    is_builtin: bool,
    vm_config: &AxVMConfig,
    guest_config: &axvmconfig::GuestConfig,
) -> AxVmResult<NativePowerPlan> {
    let policy = host_policy();
    if !policy.is_delegated() {
        return Ok(NativePowerPlan {
            grant: None,
            reservation: None,
        });
    }
    let owner_id = policy.delegated_id().expect("delegated policy has id");
    let vm_id = vm_config.id();

    if vm_id != owner_id {
        if has_virtual_cpufreq(guest_config) {
            return Err(AxVmError::resource_conflict(
                "native CPU DVFS",
                "host CPU frequency ownership is delegated; virtual-cpufreq is unavailable",
            ));
        }
        return Ok(NativePowerPlan {
            grant: None,
            reservation: None,
        });
    }

    if !is_builtin {
        return Err(map_native_error(NativePowerError::NonBuiltin {
            requested: vm_id,
        }));
    }
    if has_virtual_cpufreq(guest_config) {
        return Err(AxVmError::resource_conflict(
            "native CPU DVFS",
            "native CPU DVFS and virtual-cpufreq are mutually exclusive",
        ));
    }
    if guest_config.base.guest_type != axvmconfig::GuestType::Passthrough
        || !vm_config.uses_passthrough_address_space()
    {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: native grant requires a passthrough address space",
        ));
    }
    if guest_config.kernel.dtb_path.is_some()
        || guest_config.kernel.effective_boot_protocol() != axvmconfig::VMBootProtocol::Direct
    {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: native grant requires host-derived device-tree firmware",
        ));
    }
    let resources = require_native_power_resources().map_err(map_native_error)?;
    validate_manifest(&resources).map_err(map_native_error)?;
    validate_native_cpu_assignment(vm_config, &resources)?;

    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    if token == 0 {
        return Err(AxVmError::resource_unavailable(
            "native CPU DVFS",
            "native power lease token exhausted",
        ));
    }
    {
        let mut state = LIVE_LEASE.lock_unpoisoned();
        if let Some(owner) = state.as_ref() {
            return Err(map_native_error(NativePowerError::AlreadyOwned {
                owner_vm: owner.vm_id,
                owner_generation: owner.key.map_or(0, VmKey::generation),
            }));
        }
        *state = Some(LiveLease {
            token,
            vm_id,
            key: None,
            resources: resources.clone(),
        });
    }
    Ok(NativePowerPlan {
        grant: Some(NativePowerGrant {
            owner_id,
            token,
            resources: resources.clone(),
        }),
        reservation: Some(NativePowerReservation { token, vm_id }),
    })
}

/// Promotes a provisional reservation when reserving the VM instance.
pub fn promote_reservation(
    reservation: Option<NativePowerReservation>,
    key: VmKey,
) -> AxVmResult<Option<NativePowerLease>> {
    reservation
        .map(|reservation| reservation.promote(key))
        .transpose()
}

/// Verifies that a grant attached to a VM configuration is the exact grant
/// produced by its live provisional plan reservation before it is promoted or
/// installed. Public configuration setters cannot fabricate this pairing.
pub(crate) fn validate_grant_reservation(
    config: &AxVMConfig,
    grant: &NativePowerGrant,
    reservation: &NativePowerReservation,
) -> AxVmResult<()> {
    let policy = host_policy();
    if !policy.is_delegated() {
        return Err(map_native_error(NativePowerError::NotDelegated));
    }
    let owner_id = policy.delegated_id().expect("delegated policy has id");
    let vm_id = config.id();
    if vm_id != owner_id || grant.owner_id != owner_id || reservation.vm_id != owner_id {
        return Err(map_native_error(NativePowerError::WrongVm {
            authorized: owner_id,
            requested: vm_id,
        }));
    }
    if reservation.token == 0 || grant.token != reservation.token {
        return Err(AxVmError::resource_unavailable(
            "native CPU DVFS",
            "native power grant does not match its provisional reservation",
        ));
    }
    {
        let state = LIVE_LEASE.lock_unpoisoned();
        if !state.as_ref().is_some_and(|entry| {
            entry.token == reservation.token
                && entry.vm_id == reservation.vm_id
                && entry.key.is_none()
        }) {
            return Err(AxVmError::resource_unavailable(
                "native CPU DVFS",
                "provisional native power reservation is not live",
            ));
        }
    }
    let resources = require_native_power_resources().map_err(map_native_error)?;
    validate_manifest(&resources).map_err(map_native_error)?;
    if resources != grant.resources {
        return Err(AxVmError::resource_conflict(
            "native CPU DVFS",
            "native power grant does not match the immutable platform manifest",
        ));
    }
    if !config.uses_passthrough_address_space() {
        return Err(AxVmError::invalid_config(
            "native CPU DVFS: native grant requires a passthrough address space",
        ));
    }
    validate_native_cpu_assignment(config, &resources)?;
    Ok(())
}

/// Ensures an explicit delegated host policy names a platform whose complete
/// manifest was validated before AxVisor continues starting. Unsupported or
/// missing manifests fail the boot explicitly instead of running with a
/// half-disabled host CPUFreq stack.
pub fn ensure_delegated_platform_supported() -> AxVmResult<()> {
    let policy = host_policy();
    if !policy.is_delegated() {
        return Ok(());
    }
    let resources = require_native_power_resources().map_err(map_native_error)?;
    validate_manifest(&resources).map_err(map_native_error)?;
    Ok(())
}

/// Returns whether host native power is delegated.
pub fn is_host_native_power_delegated() -> bool {
    is_delegated()
}

/// Returns the host policy for diagnostics.
pub fn host_native_power_policy() -> NativePowerOwner {
    host_policy()
}

/// Shared helper used by FDT validation and tests.
pub fn resources_for_grant(grant: &NativePowerGrant) -> Arc<NativePowerResources> {
    Arc::new(grant.resources.clone())
}

/// Returns the currently live native owner key, for diagnostics and tests.
pub fn live_owner_key() -> Option<VmKey> {
    LIVE_LEASE
        .lock_unpoisoned()
        .as_ref()
        .and_then(|entry| entry.key)
}

/// Returns whether the exact live generation owns the native control group.
pub fn owns_native_power_generation(vm_id: usize, generation: u64) -> bool {
    let state = LIVE_LEASE.lock_unpoisoned();
    state.as_ref().is_some_and(|entry| {
        entry.vm_id == vm_id
            && entry
                .key
                .is_some_and(|key| key.vm_id() == vm_id && key.generation() == generation)
    })
}

/// Returns whether the exact live owner generation may use `function_id` as
/// its exclusive firmware doorbell.
pub fn owns_firmware_channel(vm_id: usize, generation: u64, function_id: u64) -> bool {
    let state = LIVE_LEASE.lock_unpoisoned();
    state.as_ref().is_some_and(|entry| {
        entry.vm_id == vm_id
            && entry
                .key
                .is_some_and(|key| key.vm_id() == vm_id && key.generation() == generation)
            && entry.resources.firmware_channel(function_id).is_some()
    })
}

#[cfg(test)]
pub(crate) fn test_serial_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use axvmconfig::GuestConfig;
    use rdif_cpufreq::native::{
        DomainId, NativeCpuResource, NativeDomainResource, NativeFirmwareChannel, NativeMmioRange,
        NativePowerResources, NativeProviderRef, NativeProviderResource, install_host_policy,
        publish_native_power_resources, reset_host_state_for_test,
    };

    use super::*;

    fn manifest() -> NativePowerResources {
        let domain = NativeDomainResource {
            id: DomainId::new(0),
            hardware_cpu_ids: vec![0],
            opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
            provider_refs: vec![NativeProviderRef::new("clocks", 10, vec![1])],
        };
        let channel = NativeFirmwareChannel {
            node_path: "/scmi".into(),
            compatible: "arm,scmi-smc".into(),
            function_id: 0x82000010,
            shmem: NativeMmioRange::new(0x1000, 0x100),
        };
        NativePowerResources {
            domains: vec![domain],
            cpus: vec![NativeCpuResource {
                hardware_id: 0,
                domain_index: 0,
                provider_refs: vec![NativeProviderRef::new("clocks", 10, vec![1])],
                opp_frequencies_hz: vec![1_000_000_000, 2_000_000_000],
            }],
            providers: vec![NativeProviderResource {
                phandle: 10,
                path: "/scmi/protocol@14".into(),
                mutable: true,
                mmio: vec![],
                specifiers: vec![vec![1]],
                firmware_channel: Some(0),
            }],
            firmware_channels: vec![channel],
            ..Default::default()
        }
    }

    fn config(id: usize) -> AxVMConfig {
        use crate::config::{AxVMConfigParams, PhysCpuList};
        AxVMConfig::new(AxVMConfigParams {
            id,
            phys_cpu_ls: PhysCpuList::new(1, Some(vec![0]), Some(vec![1]))
                .with_exclusive_vcpus(vec![0]),
            address_space_policy: crate::config::AddressSpacePolicy::Passthrough,
            ..Default::default()
        })
    }

    fn guest() -> GuestConfig {
        let mut guest = GuestConfig::default();
        guest.base.id = 1;
        guest.base.guest_type = axvmconfig::GuestType::Passthrough;
        guest.base.cpu_num = 1;
        guest.base.phys_cpu_ids = Some(vec![0]);
        guest
    }

    fn install_delegated_and_manifest() {
        reset_host_state_for_test();
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        publish_native_power_resources(manifest()).unwrap();
    }

    #[test]
    fn explicit_owner_grant_and_host_wide_exclusion() {
        let _guard = test_serial_guard();
        install_delegated_and_manifest();

        let plan = plan_for_vm(true, &config(1), &guest()).unwrap();
        assert!(plan.grant.is_some());
        let reservation = plan.reservation.unwrap();
        let key = VmKey::new(1, 7);
        let lease = reservation.promote(key).unwrap();
        assert_eq!(live_owner_key(), Some(key));
        assert!(owns_native_power_generation(1, 7));
        assert!(owns_firmware_channel(1, 7, 0x82000010));
        assert!(!owns_firmware_channel(1, 7, 0x82000011));
        assert!(matches!(
            plan_for_vm(true, &config(1), &guest()),
            Err(AxVmError::ResourceConflict { .. })
        ));
        drop(lease);
        assert_eq!(live_owner_key(), None);
        reset_host_state_for_test();
    }

    #[test]
    fn delegated_policy_rejects_missing_or_unsupported_platform_manifest() {
        let _guard = test_serial_guard();
        reset_host_state_for_test();
        assert!(ensure_delegated_platform_supported().is_ok());
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        assert!(matches!(
            ensure_delegated_platform_supported(),
            Err(AxVmError::Unsupported { .. })
        ));
        publish_native_power_resources(NativePowerResources::unsupported("shared channel"))
            .unwrap();
        assert!(matches!(
            ensure_delegated_platform_supported(),
            Err(AxVmError::Unsupported { .. })
        ));
        reset_host_state_for_test();
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        publish_native_power_resources(manifest()).unwrap();
        ensure_delegated_platform_supported().unwrap();
        reset_host_state_for_test();
    }

    #[test]
    fn grant_and_reservation_must_carry_the_same_plan_token() {
        let _guard = test_serial_guard();
        install_delegated_and_manifest();
        let plan = plan_for_vm(true, &config(1), &guest()).unwrap();
        let grant = plan.grant.unwrap();
        let reservation = plan.reservation.unwrap();
        validate_grant_reservation(&config(1), &grant, &reservation).unwrap();
        let mut forged = grant.clone();
        forged.token = forged.token.wrapping_add(1);
        assert!(validate_grant_reservation(&config(1), &forged, &reservation).is_err());
        let mut wrong_config = config(2);
        wrong_config.set_native_power_grant(Some(grant));
        // A cloned grant cannot be reattached to another VM configuration;
        // the validation uses the configuration id and owner policy.
        let reservation = reservation;
        assert!(
            validate_grant_reservation(
                &wrong_config,
                wrong_config.native_power_grant().unwrap(),
                &reservation
            )
            .is_err()
        );
        reset_host_state_for_test();
    }

    #[test]
    fn dynamic_impersonation_other_owner_and_virtual_interference_fail() {
        let _guard = test_serial_guard();
        install_delegated_and_manifest();
        assert!(matches!(
            plan_for_vm(false, &config(1), &guest()),
            Err(AxVmError::ResourceConflict { .. })
        ));
        assert!(
            plan_for_vm(true, &config(2), &guest())
                .unwrap()
                .grant
                .is_none()
        );
        let mut virtual_guest = guest();
        virtual_guest
            .devices
            .virtual_devices
            .push(axvmconfig::VirtualDeviceRequest {
                id: "cpu".into(),
                model: crate::VIRTUAL_CPUFREQ_MODEL.into(),
                options: Default::default(),
            });
        assert!(matches!(
            plan_for_vm(true, &config(2), &virtual_guest),
            Err(AxVmError::ResourceConflict { .. })
        ));
        assert!(matches!(
            plan_for_vm(true, &config(1), &virtual_guest),
            Err(AxVmError::ResourceConflict { .. })
        ));
        reset_host_state_for_test();
    }

    #[test]
    fn host_policy_never_grants_native_power() {
        let _guard = test_serial_guard();
        reset_host_state_for_test();
        assert!(
            plan_for_vm(true, &config(1), &guest())
                .unwrap()
                .grant
                .is_none()
        );
        reset_host_state_for_test();
    }

    #[test]
    fn missing_or_unsupported_manifest_fails_closed_for_authorized_vm() {
        let _guard = test_serial_guard();
        reset_host_state_for_test();
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        assert!(matches!(
            plan_for_vm(true, &config(1), &guest()),
            Err(AxVmError::Unsupported { .. })
        ));
        publish_native_power_resources(NativePowerResources::unsupported("shared channel"))
            .unwrap();
        assert!(matches!(
            plan_for_vm(true, &config(1), &guest()),
            Err(AxVmError::Unsupported { .. })
        ));
        reset_host_state_for_test();
    }

    #[test]
    fn native_grant_requires_passthrough_placement_identity_and_exclusive_lease() {
        let _guard = test_serial_guard();
        install_delegated_and_manifest();
        let mut non_passthrough = guest();
        non_passthrough.base.guest_type = axvmconfig::GuestType::Virtualized;
        assert!(matches!(
            plan_for_vm(true, &config(1), &non_passthrough),
            Err(AxVmError::InvalidConfig { .. })
        ));
        let mut supplied_dtb = guest();
        supplied_dtb.kernel.dtb_path = Some("/guest.dtb".into());
        assert!(matches!(
            plan_for_vm(true, &config(1), &supplied_dtb),
            Err(AxVmError::InvalidConfig { .. })
        ));
        let plain = crate::config::AxVMConfig::new(crate::config::AxVMConfigParams {
            id: 1,
            phys_cpu_ls: crate::config::PhysCpuList::new(1, Some(vec![0]), Some(vec![1])),
            address_space_policy: crate::config::AddressSpacePolicy::Passthrough,
            ..Default::default()
        });
        assert!(matches!(
            plan_for_vm(true, &plain, &guest()),
            Err(AxVmError::InvalidConfig { .. })
        ));
        let wrong_identity = crate::config::AxVMConfig::new(crate::config::AxVMConfigParams {
            id: 1,
            phys_cpu_ls: crate::config::PhysCpuList::new(1, Some(vec![1]), Some(vec![1]))
                .with_exclusive_vcpus(vec![0]),
            address_space_policy: crate::config::AddressSpacePolicy::Passthrough,
            ..Default::default()
        });
        assert!(matches!(
            plan_for_vm(true, &wrong_identity, &guest()),
            Err(AxVmError::InvalidConfig { .. })
        ));
        reset_host_state_for_test();
    }

    #[test]
    fn manifest_provider_mismatch_rejects_native_grant() {
        let _guard = test_serial_guard();
        reset_host_state_for_test();
        install_host_policy(NativePowerOwner::DelegatedTo { builtin_vm_id: 1 }).unwrap();
        let mut bad = manifest();
        bad.providers[0].specifiers = vec![vec![9]];
        publish_native_power_resources(bad).unwrap();
        assert!(matches!(
            plan_for_vm(true, &config(1), &guest()),
            Err(AxVmError::Unsupported { .. })
        ));
        reset_host_state_for_test();
    }
}
