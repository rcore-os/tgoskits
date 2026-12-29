use alloc::{format, sync::Arc, vec::Vec};
use core::any::Any;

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
    GemBufferInfo, GemImport, GemMapped, GemOwner, GemReservation, RKNPU_CORE0_MASK,
    RKNPU_CORE1_MASK, RKNPU_CORE2_MASK, RknpuAction, RknpuError, RknpuTask,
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
pub use crate::{iommu_dma::ImportedRam, rockchip_iommu::GemMapper};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
/// Errors returned by the registered Rockchip NPU interface.
pub enum Error {
    #[error("Rockchip NPU is unavailable or the requested object was not found")]
    /// No NPU is registered or the requested GEM handle does not exist.
    NotFound,
    #[error("Rockchip NPU is busy")]
    /// The NPU device is currently borrowed by another caller.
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
    #[error("Rockchip NPU allocation or quota exhausted")]
    /// The allocation failed or exceeded the device or owner resource quota.
    NoMemory,
    #[error("Rockchip NPU user task submission is not supported by this DMA setup")]
    /// The current DMA domain does not support user task submission.
    NotSupported,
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
    core: Rknpu,
    iommu: Option<GemMapper>,
}

fn submission_error(error: RknpuError) -> Error {
    match error {
        RknpuError::DeviceBusy => Error::Busy,
        RknpuError::OutOfMemory => Error::NoMemory,
        RknpuError::Timeout => Error::TimedOut,
        RknpuError::TaskError => Error::Quarantined,
        _ => Error::InvalidData,
    }
}

impl DriverGeneric for RknpuDevice {
    fn name(&self) -> &str {
        self.core.name()
    }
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

    let (dma, iommu) = match iommu_route {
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
            log_bank_readback("Direct", &statuses);
            (dma, None)
        }
        IommuRoute::EnabledZeroCell { provider, phandle } => {
            let (dma, domain, statuses) = bind_shared_iommu(
                provider,
                &RK3588_NPU_WINDOWS,
                &base_regs,
                &RK3588_NPU_MMU_BANKS,
                RK3588_NPU_IOMMU_DOMAIN_ID,
            )?;
            info!(
                "RK3588 NPU bound translated IOMMU `{}` (phandle {phandle:#x}, domain {:?})",
                provider.path(),
                dma.info().domain()
            );
            log_bank_readback("Translated", &statuses);
            (dma, Some(domain))
        }
    };

    // SAFETY: the checked windows are powered, exclusively mapped and
    // retained for this binding. The device lock serializes submissions.
    // `Rknpu::new` derives its mode from `dma`; no external setter is called.
    let core = unsafe { Rknpu::new(&base_regs, config, dma) }.map_err(|error| {
        OnProbeError::other(format!("failed to initialize RK3588 NPU: {error}"))
    })?;
    let npu = RknpuDevice { core, iommu };
    plat_dev.register(npu);
    info!("NPU registered successfully");
    Ok(())
}

fn log_bank_readback(mode: &str, statuses: &[BankStatus]) {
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

fn log_mmu_faults(context: &str, error: Error) {
    let Some(device) = rdrive::get_one::<RknpuDevice>() else {
        return;
    };
    let Ok(guard) = device.try_lock() else {
        return;
    };
    let Some(domain) = &guard.iommu else {
        return;
    };
    let domain = &domain.domain;
    let quarantined = domain.is_quarantined();
    for status in domain.bank_statuses() {
        if status.has_fault() || quarantined {
            warn!(
                "RK3588 NPU {context} error={error:?} quarantined={quarantined} mmu_bank={} \
                 paging={} fault_active={} is_write={} bus_error={} fault_addr={:#010x} \
                 status={:#010x} rawstat={:#x}",
                status.index,
                status.paging_enabled(),
                status.page_fault_active(),
                status.fault_is_write(),
                status.bus_error(),
                status.fault_addr,
                status.status,
                status.int_rawstat
            );
        }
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

/// Returns whether a Rockchip NPU device is currently registered.
pub fn is_available() -> bool {
    rdrive::get_one::<RknpuDevice>().is_some()
}

/// Returns the CPU-visible address and byte size of a GEM object.
///
/// # Errors
///
/// Returns [`Error::NotFound`] when no NPU or handle exists, [`Error::Busy`]
/// when the device is locked, or [`Error::Quarantined`] after failed timeout
/// recovery.
pub fn obj_addr_and_size(handle: u32) -> Result<(usize, usize), Error> {
    with_npu(|npu| npu.get_obj_addr_and_size(handle).ok_or(Error::NotFound))
}

/// Returns the DMA address, CPU address, size, flags, and cache policy of a GEM
/// object.
///
/// # Errors
///
/// Returns [`Error::NotFound`] when no NPU or handle exists, [`Error::Busy`]
/// when the device is locked, or [`Error::Quarantined`] after failed timeout
/// recovery.
pub fn buffer_info(handle: u32) -> Result<GemBufferInfo, Error> {
    with_npu(|npu| npu.get_buffer_info(handle).ok_or(Error::NotFound))
}

/// A lifetime retainer for the buffer backing `handle`. Holding the returned
/// `Arc` keeps the backing allocation alive independent of the GEM pool, so a
/// mapping can outlive a `MemDestroy` without dangling.
pub fn buffer_retainer(handle: u32) -> Result<Arc<dyn Any + Send + Sync>, Error> {
    with_npu(|npu| npu.buffer_retainer(handle).ok_or(Error::NotFound))
}

/// Submits a batch of user tasks to the Rockchip NPU.
///
/// The whole submission is serialized against other NPU operations. A hardware
/// timeout retains all submitted buffers until late completion is observed.
/// A fault or unconfirmed stop prevents new work on this device.
///
/// # Errors
///
/// Returns [`Error::NotSupported`] when the DMA domain cannot run user tasks,
/// and may return [`Error::NotFound`], [`Error::Busy`], [`Error::Quarantined`],
/// or [`Error::InvalidData`] for driver and request failures.
pub fn submit(args: &mut RknpuSubmit, tasks: &mut [RknpuTask]) -> Result<(), Error> {
    let result = with_npu(|npu| {
        if !npu.user_submit_supported() {
            return Err(Error::NotSupported);
        }
        npu.submit_ioctrl(args, tasks, &mut axklib::time::monotonic_nanos)
            .map_err(submission_error)
    });
    if let Err(error @ (Error::TimedOut | Error::Quarantined | Error::InvalidData)) = result {
        log_mmu_faults("submit", error);
    }
    result
}

/// Submit a task snapshot for a producer authorized to issue raw DMA commands.
///
/// # Safety
/// The caller must check raw-I/O authority for the current submitting process
/// and keep any storage outside the GEM pool pinned until DMA has stopped,
/// including after a timeout. Direct DMA trusts the producer with physical memory.
pub unsafe fn submit_rawio(args: &mut RknpuSubmit, tasks: &mut [RknpuTask]) -> Result<(), Error> {
    let result = with_npu(|npu| {
        // SAFETY: the caller authorizes this producer. The core reserves
        // imported buffers until all published chunks have completed.
        unsafe { npu.submit_rawio(args, tasks, &mut axklib::time::monotonic_nanos) }
            .map_err(submission_error)
    });
    if let Err(error @ (Error::TimedOut | Error::Quarantined | Error::InvalidData)) = result {
        log_mmu_faults("submit_rawio", error);
    }
    result
}

/// Reports whether the current RKNPU instance can safely accept user tasks.
///
/// Neither direct DMA nor a shared device domain isolates user command streams.
pub fn submit_available() -> Result<bool, Error> {
    with_npu(|npu| Ok(npu.user_submit_supported()))
}

/// Resolve the core mask using the same device state as a later submission.
///
/// Card-specific validation uses this result to select only task descriptors
/// that the portable RKNPU submit path will consume.
pub fn normalize_core_mask(requested_mask: u32) -> Result<u32, Error> {
    with_npu(|npu| {
        npu.normalize_core_mask(requested_mask)
            .map_err(|_| Error::InvalidData)
    })
}

/// Reserves GEM quota for `owner` and returns the reservation charged against it.
///
/// # Errors
///
/// Returns [`Error::NoMemory`] when the owner or device quota is exhausted, and
/// [`Error::InvalidData`] for invalid parameters or driver failures. Device
/// lookup, locking, and quarantine errors are also returned.
pub fn reserve_gem(owner: &GemOwner, size: usize) -> Result<GemReservation, Error> {
    with_npu(|npu| {
        npu.reserve(owner, size).map_err(|error| match error {
            rockchip_npu::RknpuError::OutOfMemory => Error::NoMemory,
            _ => Error::InvalidData,
        })
    })
}

/// Retain the same dma-buf owner through GEM import, mappings and submission.
pub fn mem_import(owner: Arc<dyn GemImport<GemMapper>>) -> Result<(u32, GemBufferInfo), Error> {
    with_device(|device| {
        device
            .core
            .import_gem(owner, device.iommu.as_ref())
            .map_err(submission_error)
    })
}

impl GemMapper {
    /// Maps contiguous shared RAM in this NPU's address domain.
    ///
    /// # Safety
    ///
    /// `owner` must pin the full initialized, page-aligned range and its CPU
    /// attributes. Retain the result across each access until confirmed stop
    /// and synchronize CPU/device ownership through the shared-buffer gate.
    pub unsafe fn map(
        &self,
        pa: u64,
        size: usize,
        owner: Arc<dyn Send + Sync>,
    ) -> Result<ImportedRam, RknpuError> {
        // SAFETY: caller pins and synchronizes this range. The Rockchip
        // backend validates and allocates all tables before publishing PTEs.
        unsafe { self.backend.import_ram(pa, size, owner) }.map_err(|error| match error {
            dma_api::DmaError::NoMemory | dma_api::DmaError::NoIova => RknpuError::OutOfMemory,
            _ => RknpuError::IommuError,
        })
    }
}

/// Synchronizes a GEM buffer range between CPU and NPU caches.
///
/// The range is described by `args.obj_addr`, `args.offset`, `args.size`, and
/// the direction flags in `args.flags`.
///
/// # Errors
///
/// Returns [`Error::InvalidData`] when the range is invalid or the driver
/// rejects the synchronization request; device access errors are propagated.
pub fn mem_sync(args: &mut RknpuMemSync) -> Result<(), Error> {
    with_npu(|npu| npu.mem_sync(args).map_err(submission_error))
}

/// Release a GEM handle, freeing an owned allocation or dropping the retainer of
/// an imported buffer. A missing handle is a no-op. If the device is quarantined,
/// this returns [`Error::Quarantined`] and keeps the handle because the device may
/// still be accessing its backing allocation.
pub fn mem_destroy(handle: u32) -> Result<(), Error> {
    // Serialize the last unmap with submissions: the NPU has one shared
    // hardware domain. Retiring the pin does not acquire the NPU lock.
    with_npu(|npu| npu.destroy_gem(handle).map(drop).map_err(submission_error))
}

/// Returns the 4 KiB-aligned mmap byte offset for a GEM handle.
///
/// The handle is validated before the offset is derived.
///
/// # Errors
///
/// Returns [`Error::InvalidData`] when the handle does not exist; device
/// lookup, locking, and quarantine errors are also returned.
pub fn mem_map_offset(handle: u32) -> Result<u64, Error> {
    with_npu(|npu| {
        npu.get_dma_addr_and_size(handle)
            .map(|_| (handle as u64) << 12)
            .ok_or(Error::InvalidData)
    })
}

/// Executes a general RKNPU control action.
///
/// `flags` selects the action, such as querying hardware or driver version,
/// frequency, voltage, or reset state. The action's numeric result is returned.
///
/// # Errors
///
/// Returns [`Error::InvalidData`] when the action is rejected or unsupported,
/// and propagates device lookup, locking, and quarantine errors.
pub fn action(flags: RknpuAction) -> Result<u32, Error> {
    with_npu(|npu| npu.action(flags).map_err(|_| Error::InvalidData))
}

fn with_npu<F, R>(f: F) -> Result<R, Error>
where
    F: FnOnce(&mut Rknpu) -> Result<R, Error>,
{
    with_device(|device| f(&mut device.core))
}

fn with_device<R>(f: impl FnOnce(&mut RknpuDevice) -> Result<R, Error>) -> Result<R, Error> {
    let mut npu = rdrive::get_one::<RknpuDevice>()
        .ok_or(Error::NotFound)?
        .try_lock()
        .map_err(|_| Error::Busy)?;
    npu.core.reap_submission().map_err(|_| Error::Quarantined)?;
    if let Some(mapper) = &npu.iommu {
        mapper
            .domain
            .check_active()
            .map_err(|_| Error::Quarantined)?;
    }
    let result = f(&mut npu);
    if let Some(mapper) = &npu.iommu {
        mapper
            .domain
            .check_active()
            .map_err(|_| Error::Quarantined)?;
    }
    result
}
