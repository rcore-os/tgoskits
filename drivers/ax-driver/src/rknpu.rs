use alloc::{format, sync::Arc, vec::Vec};
use core::num::NonZeroUsize;

use ax_sync::Mutex;
use dma_api::{DeviceDma, DmaAccessError, DmaConstraints, DmaDomainId, DmaMapping};
use log::{info, warn};
use rdrive::{
    DriverGeneric,
    probe::{
        OnProbeError,
        fdt::{FdtInfo, ResourcePrepareConfig},
    },
    register::ProbeFdt,
};
pub use rockchip_npu::{
    RKNPU_CORE0_MASK, RKNPU_CORE1_MASK, RKNPU_CORE2_MASK, RknpuAction, RknpuError, RknpuTask,
    ioctrl::{RknpuMemCreate, RknpuMemDestroy, RknpuMemMap, RknpuMemSync, RknpuSubmit},
};
use rockchip_npu::{Rknpu, RknpuConfig, RknpuType};

use crate::{
    fdt_iommu::{IommuRoute, IommuRouteError, resolve_single_zero_cell},
    mmio::iomap,
    rockchip_iommu::{
        BankStatus, bind_shared_iommu, validate_provider_windows, verify_parent_banks_bypassed,
    },
};
mod session;
pub use session::RegisteredBuffer;
use session::Session;

const RK3588_NPU_CLOCK_NAME: &str = "clk_npu";
// Highest RK3588 NPU OPP that needs no more than the firmware-provided 750 mV.
const RK3588_NPU_FIXED_RATE_HZ: u64 = 800_000_000;
const RK3588_NPU_SUPPLY: &str = "rknpu-supply";
const RK3588_NPU_MEM_SUPPLY: &str = "mem-supply";
const RK3588_NPU_WINDOWS: [(u64, u64); 3] = [
    (0xfdab_0000, 0x10000),
    (0xfdac_0000, 0x10000),
    (0xfdad_0000, 0x10000),
];
const RK3588_NPU_MMU_BANKS: [(u64, u64); 4] = [
    (0xfdab_9000, 0x100),
    (0xfdab_a000, 0x100),
    (0xfdac_a000, 0x100),
    (0xfdad_a000, 0x100),
];
const RK3588_NPU_IOMMU_DOMAIN_ID: u64 = 1;

#[derive(Debug, thiserror::Error)]
/// Errors returned by the registered Rockchip NPU interface.
pub enum Error {
    #[error("Rockchip NPU is unavailable")]
    /// No NPU is registered.
    NotFound,
    #[error("Rockchip NPU is busy")]
    /// The device or a requested buffer is in use.
    Busy,
    #[error("Rockchip NPU request timed out")]
    /// A submitted task did not complete before the driver deadline.
    TimedOut,
    #[error("Rockchip NPU DMA completion is unconfirmed")]
    /// A previous submission's completion could not be confirmed, so the device
    /// is quarantined and remains unavailable.
    Quarantined,
    #[error("Rockchip NPU request contains invalid data")]
    /// The request failed validation or the hardware rejected its parameters.
    InvalidData,
    #[error("Rockchip NPU allocation failed")]
    /// An allocation failed.
    NoMemory,
    #[error("Rockchip NPU user task submission is not supported by this DMA setup")]
    /// The current DMA domain does not support user task submission.
    NotSupported,
    #[error(transparent)]
    /// A DMA constraint, identity, direction, generation or backend error.
    Dma(DmaAccessError),
}

crate::model_register!(
    name: "Rockchip NPU",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["rockchip,rk3588-rknpu"],
            on_probe: probe
        }
    ],
);

struct RknpuDevice {
    session: Arc<Mutex<Session>>,
}

impl DriverGeneric for RknpuDevice {
    fn name(&self) -> &str {
        "rockchip-npu"
    }
}

/// Returns whether a Rockchip NPU device is currently registered.
pub fn is_available() -> bool {
    rdrive::get_one::<RknpuDevice>().is_some()
}

/// Returns the verified DMA capability bound to this NPU.
pub fn dma() -> Result<DeviceDma, Error> {
    with_session(|session| Ok(session.dma.clone()))
}

/// Registers one complete, bidirectional device view. The returned reference
/// keeps its address registered. Reuse the live registration before binding a
/// duplicate mapping; a conflicting view is rejected as busy.
pub fn register_mapping(mapping: DmaMapping) -> Result<Arc<RegisteredBuffer>, Error> {
    // Keep temporary references and any rejected mapping outside the session
    // lock: the last reference can run the backing owner's destructor.
    let mut mapping = Some(mapping);
    let mut snapshot = Vec::new();
    with_session(|session| session.register(&mut mapping, &mut snapshot))
}

/// Submit a task snapshot for a producer authorized to issue raw DMA commands.
///
/// # Safety
/// The caller must check raw-I/O authority for the current process and keep
/// any storage not covered by the device's registrations pinned and DMA-safe
/// until confirmed stop, including after timeout. Direct DMA trusts the
/// producer with physical memory; a shared translation domain does not
/// isolate producers either.
pub unsafe fn submit_rawio(args: &mut RknpuSubmit, tasks: &mut [RknpuTask]) -> Result<(), Error> {
    let session = device_session()?;
    // Declare before the guard so even unwinding drops the guard first.
    let mut snapshot = Vec::new();
    let mut state = session.try_lock().ok_or(Error::Busy)?;
    state.check_admission()?;
    state.lend_snapshot_storage(&mut snapshot);
    // SAFETY: the caller authorizes raw access and accounts for unregistered
    // storage; the session retains all registered storage across publication.
    let result = unsafe { state.submit(&session, args, tasks, &mut snapshot) };
    drop(state);
    Session::recycle_snapshot(&session, snapshot);
    result
}

/// Resolves the core mask for task descriptor validation before submission.
pub fn normalize_core_mask(requested_mask: u32) -> Result<u32, Error> {
    with_session(|session| {
        session
            .core
            .normalize_core_mask(requested_mask)
            .map_err(|_| Error::InvalidData)
    })
}

/// Executes a hardware control action or reports the platform's bound DMA mode.
pub fn action(flags: RknpuAction) -> Result<u32, Error> {
    with_session(|session| match flags {
        RknpuAction::GetIommuEn => Ok(u32::from(matches!(
            session.dma.info().domain(),
            DmaDomainId::Translated(_)
        ))),
        _ => session.core.action(flags).map_err(|_| Error::InvalidData),
    })
}

fn with_session<R>(f: impl FnOnce(&mut Session) -> Result<R, Error>) -> Result<R, Error> {
    let session = device_session()?;
    let mut state = session.try_lock().ok_or(Error::Busy)?;
    state.check_admission()?;
    f(&mut state)
}

fn device_session() -> Result<Arc<Mutex<Session>>, Error> {
    let device = rdrive::get_one::<RknpuDevice>().ok_or(Error::NotFound)?;
    let guard = device.try_lock().map_err(|_| Error::Busy)?;
    Ok(guard.session.clone())
}

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    // Resolve `iommus` before powering or mapping hardware. Any malformed or
    // unsupported route fails hard instead of falling back to direct DMA.
    let iommu_route = match resolve_single_zero_cell(&info) {
        Ok(route) => route,
        Err(IommuRouteError::ConsumerDisabled) => return Err(OnProbeError::NotMatch),
        Err(error) => {
            return Err(OnProbeError::other(format!(
                "RK3588 NPU IOMMU route validation failed: {error}"
            )));
        }
    };
    prepare_resources(&info)?;
    configure_fixed_clock(&info)?;
    let regs = info.node.regs();

    let config = RknpuConfig {
        rknpu_type: RknpuType::Rk3588,
    };

    // RK3588 exposes four MMU banks inside the three NPU register
    // windows. Verify the exact window layout before mapping or touching MMUs.
    if regs.len() != RK3588_NPU_WINDOWS.len()
        || regs
            .iter()
            .zip(RK3588_NPU_WINDOWS.iter())
            .any(|(reg, &(addr, size))| reg.address != addr || reg.size != Some(size))
    {
        return Err(OnProbeError::other("unexpected RK3588 NPU register layout"));
    }
    let mut base_regs = Vec::with_capacity(RK3588_NPU_WINDOWS.len());
    for &(addr, size) in &RK3588_NPU_WINDOWS {
        // The three distinct, page-aligned RK3588 windows above
        // belong to this powered device and remain mapped while bound.
        base_regs.push(iomap(addr as usize, size as usize)?);
    }

    let (dma, iommu, translated) = match iommu_route {
        IommuRoute::Absent | IommuRoute::Disabled { .. } => {
            if let IommuRoute::Disabled { provider, phandle } = iommu_route {
                validate_provider_windows(provider, &RK3588_NPU_MMU_BANKS)?;
                info!(
                    "RK3588 NPU IOMMU `{}` (phandle {phandle:#x}) disabled",
                    provider.path()
                );
            }
            let statuses = verify_parent_banks_bypassed(
                &RK3588_NPU_WINDOWS,
                &base_regs,
                &RK3588_NPU_MMU_BANKS,
            )?;
            let dma = crate::platform_dma::fdt_direct_dma(&info)?
                .ok_or_else(|| OnProbeError::other("no verified RK3588 DMA window"))?;
            if dma.info().domain() != DmaDomainId::Direct {
                return Err(OnProbeError::other("expected RK3588 direct DMA capability"));
            }
            log_bank_readback("Direct", &statuses);
            (dma, None, None)
        }
        IommuRoute::EnabledZeroCell { provider, phandle } => {
            let (dma, domain) = bind_shared_iommu(
                provider,
                &RK3588_NPU_WINDOWS,
                &base_regs,
                &RK3588_NPU_MMU_BANKS,
                RK3588_NPU_IOMMU_DOMAIN_ID,
            )?;
            (dma, Some(domain), Some((provider.path(), phandle)))
        }
    };

    let dma = dma.with_constraints(
        DmaConstraints::new(u32::MAX.into())
            // The PC task-array address register encodes bits 4–31.
            .with_align(16)
            .with_max_segments(NonZeroUsize::MIN),
    );
    let dma_domain = dma.info().domain();
    let (session, statuses) = build_and_enable_session(
        || {
            // SAFETY: the checked windows are powered, exclusively mapped and
            // retained for this binding. The session serializes all PC accesses.
            let core = unsafe { Rknpu::new(&base_regs, config) }.map_err(|error| {
                OnProbeError::other(format!("failed to initialize RK3588 NPU: {error}"))
            })?;
            let session = Session::new(core, dma, iommu.clone()).map_err(|error| {
                OnProbeError::other(format!("failed to create RK3588 NPU session: {error}"))
            })?;
            Arc::try_new(Mutex::new_initialized(session))
                .map_err(|_| OnProbeError::other("failed to allocate RK3588 NPU session"))
        },
        || {
            let Some(domain) = &iommu else {
                return Ok(None);
            };
            domain.enable().map(Some).map_err(|error| {
                OnProbeError::other(format!("Rockchip IOMMU bank enable failed: {error}"))
            })
        },
    )?;
    if let (Some(statuses), Some((provider_path, phandle))) = (statuses, translated) {
        info!(
            "RK3588 NPU bound translated IOMMU `{provider_path}` (phandle {phandle:#x}, domain              {dma_domain:?})"
        );
        log_bank_readback("Translated", statuses.iter().flatten());
    }
    plat_dev.register(RknpuDevice { session });
    info!("NPU registered successfully");
    Ok(())
}

/// Builds the session and completes all fallible preparation before enabling
/// IOMMU paging.
///
/// If preparation fails, paging is never enabled and dropping the un-enabled
/// domain frees its root table without touching hardware. If enabling fails,
/// the controller rolls back touched banks and retains tables only if stop
/// could not be confirmed.
fn build_and_enable_session<S, B>(
    build_session: impl FnOnce() -> Result<S, OnProbeError>,
    enable_iommu: impl FnOnce() -> Result<B, OnProbeError>,
) -> Result<(S, B), OnProbeError> {
    let session = build_session()?;
    let enabled = enable_iommu()?;
    Ok((session, enabled))
}

fn log_bank_readback<'a>(mode: &str, statuses: impl IntoIterator<Item = &'a BankStatus>) {
    for status in statuses {
        info!(
            "RK3588 NPU DMA mode={mode} mmu_bank={} paging={} status={:#010x} rawstat={:#x}",
            status.index,
            status.paging_enabled(),
            status.status,
            status.int_rawstat
        );
    }
}

/// Powers the NPU on before the first register access.
///
/// The OrangePi-5-Plus node declares three NPU power domains, eight clocks, six CRU
/// resets, and the `rknpu-supply`/`mem-supply` rails. `clk_npu` is the NPU root clock
/// owned by the SoC firmware through SCMI, so builds without an SCMI clock driver
/// still prepare every resource the OS owns instead of failing the probe.
fn prepare_resources(info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    info.prepare_resources(
        ResourcePrepareConfig::default()
            .with_assigned_clocks()
            .with_power_domains()
            .with_optional_clock_providers()
            .with_supply(RK3588_NPU_SUPPLY)
            .with_supply(RK3588_NPU_MEM_SUPPLY),
    )?;
    Ok(())
}

fn configure_fixed_clock(info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    // The firmware-owned SCMI clock cannot be retuned without its driver, so keep the
    // rate the firmware set before handoff instead of failing the whole probe.
    let Some(clock) = info.find_optional_clock_line_by_name(RK3588_NPU_CLOCK_NAME)? else {
        warn!(
            "RK3588 NPU {RK3588_NPU_CLOCK_NAME} has no rdrive clock provider; keeping the rate \
             configured before handoff"
        );
        return Ok(());
    };
    clock.set_rate(RK3588_NPU_FIXED_RATE_HZ)?;
    let actual_rate = clock.rate()?;
    if actual_rate != RK3588_NPU_FIXED_RATE_HZ {
        return Err(OnProbeError::other(format!(
            "RK3588 NPU clock rate mismatch: requested {} Hz, got {actual_rate} Hz",
            RK3588_NPU_FIXED_RATE_HZ
        )));
    }
    info!("RK3588 NPU fixed clock rate: {actual_rate} Hz");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_resource_failure_never_enables_paging() {
        let events = core::cell::RefCell::new(Vec::new());
        let err = build_and_enable_session(
            || {
                events.borrow_mut().push("prepare");
                Err::<(), _>(OnProbeError::other("injected resource failure"))
            },
            || {
                events.borrow_mut().push("enable");
                Ok::<(), _>(())
            },
        );
        assert!(err.is_err());
        assert_eq!(&*events.borrow(), &["prepare"]);

        let events = core::cell::RefCell::new(Vec::new());
        let ok = build_and_enable_session(
            || {
                events.borrow_mut().push("prepare");
                Ok::<_, OnProbeError>(42usize)
            },
            || {
                events.borrow_mut().push("enable");
                Ok::<_, OnProbeError>(true)
            },
        );
        assert_eq!(ok.unwrap(), (42, true));
        assert_eq!(&*events.borrow(), &["prepare", "enable"]);
    }
}
