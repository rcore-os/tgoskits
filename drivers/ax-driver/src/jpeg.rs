//! OS glue for the RK3588 hardware JPEG decoder (`jpegd@fdb90000`, VDPU720).
//!
//! Probes the device-tree node, maps its registers, brings the engine out of
//! reset (clocks + soft reset), puts the per-block IOMMU into
//! pass-through (bypass) so contiguous buffers reach the engine by physical
//! address, and registers a [`RockchipJpeg`] device.

use core::ptr::NonNull;

use log::info;
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{ClockLine, ResetLine},
    },
    register::ProbeFdt,
};
use rockchip_jpeg::RockchipJpeg;

use crate::mmio::iomap;

// The per-block Rockchip IOMMU v2 sits 0x480 into the same register page.
const IOMMU_OFFSET: usize = 0x480;
const RK_MMU_DTE_ADDR: usize = 0x00;
const RK_MMU_STATUS: usize = 0x04;
const RK_MMU_COMMAND: usize = 0x08;
const RK_MMU_INT_MASK: usize = 0x1c;
const RK_MMU_CMD_DISABLE_PAGING: u32 = 1;
const RK_MMU_CMD_FORCE_RESET: u32 = 6;
const RK_MMU_PAGING_ENABLED: u32 = 1;
const RK_MMU_TIMEOUT_NS: u64 = 100_000_000;

crate::model_register!(
    name: "Rockchip JPEG Decoder",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["rockchip,rkv-jpeg-decoder-v1"],
            on_probe: probe
        }
    ],
);

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other("jpegd node has no reg"))?;
    let start_raw = reg.address as usize;
    let size_raw = reg.size.unwrap_or(0x400) as usize;
    let (start, size, offset) = page_aligned_region(start_raw, size_raw);
    let base = unsafe { iomap(start, size)?.add(offset) };
    let clocks = info.clock_lines()?;
    let resets = info.reset_lines()?;

    bring_up_clocks_and_resets(&clocks, &resets);
    bypass_iommu(base)?;

    let dma = crate::platform_dma::fdt_direct_dma(&info)?
        .ok_or_else(|| OnProbeError::other("no verified RK3588 DMA window"))?;
    // SAFETY: `base` points into the exclusively mapped JPEG register window just
    // obtained from `iomap(start, size)?.add(offset)` and owned by this device.
    let jpeg = unsafe { RockchipJpeg::new(base, dma) };

    info!(
        "JPEG decoder probed: base={start_raw:#x} id={:#010x}",
        jpeg.read_id()
    );

    plat_dev.register(jpeg);
    info!("JPEG decoder registered");
    Ok(())
}

/// Bring the engine out of reset. All steps are best-effort and idempotent; the
/// shared VDPU root clocks are left enabled by the bootloader (as for RGA2), so
/// failures here are logged but not fatal.
fn bring_up_clocks_and_resets(clocks: &[ClockLine], resets: &[ResetLine]) {
    for clock in clocks {
        if let Err(e) = clock.enable() {
            info!(
                "JPEG: enable clock {:?} ({:#x}) failed (continuing): {e}",
                clock.name(),
                clock.id().raw()
            );
        }
    }
    for reset in resets {
        if let Err(e) = reset.reset() {
            info!(
                "JPEG: pulse reset {:?} ({:#x}) failed (continuing): {e}",
                reset.name(),
                reset.id().raw()
            );
        }
    }
}

/// Put the per-block IOMMU into pass-through: force-reset to clear any stale page
/// table a prior OS left, keep paging disabled, and mask its interrupts. The
/// engine then accesses contiguous buffers by physical address.
fn bypass_iommu(base: NonNull<u8>) -> Result<(), OnProbeError> {
    // SAFETY: the RK3588 decoder and its MMU share the mapped register
    // page. Probe owns the powered device before publishing it.
    unsafe {
        let mmu = base.as_ptr().add(IOMMU_OFFSET);
        let command = mmu.add(RK_MMU_COMMAND).cast::<u32>();
        let status = mmu.add(RK_MMU_STATUS).cast::<u32>();
        let directory = mmu.add(RK_MMU_DTE_ADDR).cast::<u32>();

        command.write_volatile(RK_MMU_CMD_DISABLE_PAGING);
        wait_mmu(|| status.read_volatile() & RK_MMU_PAGING_ENABLED == 0)?;
        // Linux rk_iommu_force_reset checks that reset clears a known
        // directory address. An idle MMU still has nonzero STATUS bits.
        // Use an aligned marker so both Rockchip address layouts preserve it.
        const DTE_MARKER: u32 = 0xcafe_b000;
        directory.write_volatile(DTE_MARKER);
        if directory.read_volatile() != DTE_MARKER {
            return Err(OnProbeError::other("JPEG MMU directory readback failed"));
        }
        command.write_volatile(RK_MMU_CMD_FORCE_RESET);
        wait_mmu(|| directory.read_volatile() == 0)?;
        mmu.add(RK_MMU_INT_MASK).cast::<u32>().write_volatile(0);
        if status.read_volatile() & RK_MMU_PAGING_ENABLED != 0 {
            return Err(OnProbeError::other("JPEG MMU paging remains enabled"));
        }
    }
    Ok(())
}

fn wait_mmu(mut ready: impl FnMut() -> bool) -> Result<(), OnProbeError> {
    let start = axklib::time::monotonic_nanos();
    while !ready() {
        if axklib::time::monotonic_nanos().saturating_sub(start) >= RK_MMU_TIMEOUT_NS {
            return Err(OnProbeError::other("JPEG MMU command timed out"));
        }
        core::hint::spin_loop();
    }
    Ok(())
}

fn page_aligned_region(start_raw: usize, size_raw: usize) -> (usize, usize, usize) {
    let page_size = 0x1000;
    let start = start_raw & !(page_size - 1);
    let offset = start_raw - start;
    let end = (start_raw + size_raw + page_size - 1) & !(page_size - 1);
    (start, end - start, offset)
}

// --- Kernel-facing accessors for the /dev/mpp_service node (mirror rknpu) ---

pub use rockchip_jpeg::{JpuError, mpp, mpp::ResolvedDmaBuf, registers};

/// Errors surfaced to the `/dev/mpp_service` node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No JPEG decoder device is registered.
    NotFound,
    /// The device is busy (locked by another caller).
    Busy,
    /// The decode timed out.
    Timeout,
    /// Reset completion was not observed. The command still owns its buffers.
    StopUnconfirmed,
    /// The hardware reported a decode error.
    Decode,
}

/// Whether a JPEG decoder device has been probed and registered.
pub fn is_available() -> bool {
    rdrive::get_one::<RockchipJpeg>().is_some()
}

/// Read the hardware id register (`prod_num` in the upper half).
pub fn read_id() -> Result<u32, Error> {
    let dev = rdrive::get_one::<RockchipJpeg>()
        .ok_or(Error::NotFound)?
        .try_lock()
        .map_err(|_| Error::Busy)?;
    Ok(dev.read_id())
}

/// Obtain the exact device binding used to translate MPP buffers.
pub fn dma() -> Result<dma_api::DeviceDma, Error> {
    let dev = rdrive::get_one::<RockchipJpeg>()
        .ok_or(Error::NotFound)?
        .try_lock()
        .map_err(|_| Error::Busy)?;
    Ok(dev.dma().clone())
}

/// Program a resolved MPP register array, run the decode, and copy the register
/// file back into `readback`. `timeout_ns` bounds the polled wait.
///
/// `before_start` runs after locking the device and verifying `dma`, immediately
/// before touching hardware. It is not called when the device is missing, busy,
/// or scoped differently. If `before_start` fails, hardware is not started and
/// that error is returned directly.
///
/// # Safety
///
/// All required DMA address slots in `regs` must be resolved against `dma` to
/// valid, mapped device ranges with matching permissions and full derived byte
/// coverage. When `before_start` returns `Ok(())`, the caller must retain the
/// corresponding access batch and backing storage until this call returns a
/// terminal outcome or [`confirm_stop`] succeeds.
pub unsafe fn run_raw(
    dma: &dma_api::DeviceDma,
    regs: &[u32; registers::REG_COUNT],
    readback: &mut [u32; registers::REG_COUNT],
    timeout_ns: u64,
    before_start: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let mut dev = rdrive::get_one::<RockchipJpeg>()
        .ok_or(Error::NotFound)?
        .try_lock()
        .map_err(|_| Error::Busy)?;
    if !dev.dma().same_scope(dma) {
        return Err(Error::NotFound);
    }
    before_start()?;
    let mut clock = axklib::time::monotonic_nanos;
    // SAFETY: caller guarantees `regs` carries fully resolved, leased ranges
    // scoped to `dma` and retained through completion or confirmed stop, and
    // `before_start` published the batch immediately before launch.
    let outcome = unsafe { dev.run_raw(regs, readback, &mut clock, timeout_ns) };
    match outcome {
        Ok(status) if status.is_success() => Ok(()),
        Err(JpuError::ResetTimeout) => Err(Error::StopUnconfirmed),
        Err(JpuError::DecodeTimeout) => Err(Error::Timeout),
        _ => Err(Error::Decode),
    }
}

/// Retry retirement of the command retained by the MPP session.
pub fn confirm_stop(dma: &dma_api::DeviceDma, timeout_ns: u64) -> Result<(), Error> {
    let mut dev = rdrive::get_one::<RockchipJpeg>()
        .ok_or(Error::NotFound)?
        .try_lock()
        .map_err(|_| Error::Busy)?;
    if !dev.dma().same_scope(dma) {
        return Err(Error::StopUnconfirmed);
    }
    dev.soft_reset(&mut axklib::time::monotonic_nanos, timeout_ns)
        .map_err(|_| Error::StopUnconfirmed)
}
