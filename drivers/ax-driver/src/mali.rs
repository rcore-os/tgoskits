//! SE3588 boot-time GPU ownership, clock gates and power domain.
use core::sync::atomic::{AtomicBool, Ordering};

pub use mali_csf::{Access, BootError, ClientJob, ClientQueue, ClientRegion, TilerHeap};
use mali_csf::{Geometry, Gpu, Identity, Renderer, ResetIrq};
use rdrive::probe::OnProbeError;

use crate::BindingIrq;

static DMA: ax_lazyinit::OnceLock<dma_api::DeviceDma> = ax_lazyinit::OnceLock::new();

/// Firmware identity checked before this GPU is claimed.
pub const NODE_PATH: &str = "/gpu@fb000000";
/// Compatible string in the SE3588 firmware device tree.
pub const COMPATIBLE: &str = "arm,mali-bifrost";

crate::model_register!(
    name: "SE3588 Mali CSF",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt { compatibles: &["arm,mali-bifrost"], on_probe: bind }],
);

fn bind(probe: rdrive::register::ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, _) = probe.into_parts();
    if info.node.path() == NODE_PATH
        && let Some(device) = crate::platform_dma::fdt_direct_dma(&info)?
    {
        DMA.call_once(|| device);
    }
    Ok(())
}

/// Bus address capability established for this GPU by the platform.
pub fn dma() -> Option<&'static dma_api::DeviceDma> {
    DMA.get()
}

/// Claim the board's idle GPU once, before userspace or any render clients.
pub fn take() -> Result<(Gpu, ResetIrq, Identity, BindingIrq), OnProbeError> {
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    let fdt = rdrive::with_fdt(Clone::clone).ok_or_else(|| OnProbeError::other("no FDT"))?;
    let node = fdt
        .get_by_path(NODE_PATH)
        .ok_or_else(|| OnProbeError::other("no GPU"))?;
    let valid = || {
        let gpu = node.as_node();
        let supply = fdt.get_by_phandle(fdt_edit::Phandle::from(
            gpu.get_property("mali-supply")?.get_u32()?,
        ))?;
        Some(
            fdt.get_by_path("/")?
                .as_node()
                .get_property("model")?
                .as_str()?
                == "Rockchip RK3588 SE3588 Board"
                && gpu.get_property("compatible")?.as_str()? == COMPATIBLE
                && gpu.get_property("status")?.as_str()? == "okay"
                && gpu
                    .get_property("reg")?
                    .get_u32_iter()
                    .eq([0, 0xfb00_0000, 0, 0x20_0000])
                && supply.as_node().get_property("regulator-name")?.as_str()? == "vdd_gpu_s0"
                && supply.as_node().get_property("regulator-boot-on").is_some(),
        )
    };
    if valid() != Some(true) {
        return Err(OnProbeError::other("unsupported GPU or supply"));
    }
    let irq = crate::binding_irq_from_named_fdt_interrupt(&node, "GPU")?
        .ok_or_else(|| OnProbeError::other("no GPU IRQ"))?;
    let domains = rdrive::probe::fdt::power_domain_lines(node)?;
    let [domain] = domains.as_slice() else {
        return Err(OnProbeError::other("missing GPU domain"));
    };
    if domain.id().raw() != 12 || CLAIMED.swap(true, Ordering::AcqRel) {
        return Err(OnProbeError::other("unexpected or claimed GPU domain"));
    }
    let map = |addr: usize| {
        axklib::mmio::ioremap_raw(addr.into(), 0x1000)
            .map_err(|_| OnProbeError::other("GPU MMIO mapping failed"))
    };
    let cru = map(0xfd7c_0000)?;
    let pmu = map(0xfd8d_8000)?;
    // Include the firmware, display and application doorbell pages.
    let regs = axklib::mmio::ioremap_raw(0xfb00_0000usize.into(), Renderer::CONTROL_BYTES)
        .map_err(|_| OnProbeError::other("GPU control mapping failed"))?;
    // RK3588 CLKGATE_CON66: source, GPU, core group and stacks. Preserve
    // firmware SCMI rates and boot regulator settings. High bits are write enables.
    const GATES: u32 = (1 << 1) | (1 << 4) | (1 << 6) | (1 << 7);
    cru.write(0x908, GATES << 16);
    if cru.read::<u32>(0x908) & GATES != 0 {
        return Err(OnProbeError::other("GPU clocks gated"));
    }
    domain.power_on()?;
    // PMU2 repair status must be asserted and both bus-idle bits clear
    // before even reading GPU_ID, otherwise the CPU can take an abort.
    let repair = pmu.read::<u32>(0x290);
    let ack = pmu.read::<u32>(0x118);
    let idle = pmu.read::<u32>(0x120);
    log::info!(
        "SE3588 GPU gates={:#x} repair={repair:#x} ack={ack:#x} idle={idle:#x}",
        cru.read::<u32>(0x908)
    );
    if repair & 2 == 0 || (ack | idle) & 1 != 0 {
        return Err(OnProbeError::other("GPU bus unavailable"));
    }
    // SAFETY: The board-specific FDT checks and one-shot claim select the
    // exclusive, idle boot GPU. The mapped Device registers, clock gates and power
    // remain active across all CPUs for the lifetime of this kernel.
    let (gpu, endpoint, identity) = unsafe { Gpu::take(regs) }
        .map_err(|e| OnProbeError::Other(alloc::format!("GPU identification: {e:?}").into()))?;
    Ok((gpu, endpoint, identity, irq))
}

// Device operations are serialized in task context. The display retains
// exclusive ownership of its VOP plane. Never hold this mutex across a
// user copy, userspace wait or a callback into another graphics subsystem.
static DEVICE: ax_lazyinit::OnceLock<ax_sync::Mutex<Option<Renderer>>> =
    ax_lazyinit::OnceLock::new();

/// Execute a task-context operation on the only live device.
pub fn with_renderer<T>(operation: impl FnOnce(&mut Renderer) -> T) -> Option<T> {
    let mut guard = DEVICE.get()?.lock();
    guard.as_mut().map(operation)
}

/// Device properties for a verified, isolated render queue.
pub fn properties() -> Option<mali_csf::Properties> {
    with_renderer(|device| device.properties()).flatten()
}

#[cfg(feature = "se3588-hdmi")]
pub(crate) mod primary;

static MODE: ax_lazyinit::OnceLock<Geometry> = ax_lazyinit::OnceLock::new();

/// Selected by the display owner after validating the live primary.
pub fn geometry() -> Option<Geometry> {
    MODE.get().copied()
}

/// Publish the board's only tested stream for the next primary update.
pub fn publish(renderer: Renderer) {
    DEVICE.call_once(|| ax_sync::Mutex::new(Some(renderer)));
}

/// This GPU's user register page is distinct from all privileged MMIO.
/// Only map it read-only with Device attributes while the driver is active.
pub fn flush_page() -> Option<usize> {
    properties().map(|_| 0xfb01_0000)
}
