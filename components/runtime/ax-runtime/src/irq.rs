//! Fixed-worker doorbells carry hard-IRQ work into task context without
//! touching scheduler wait queues in IRQ mode.

#[cfg(feature = "net")]
use alloc::string::String;

#[cfg(any(
    target_arch = "loongarch64",
    target_arch = "riscv64",
    target_arch = "x86_64",
))]
use ax_irq::CPU_LOCAL_IRQ_DOMAIN;
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "riscv64",
    target_arch = "x86_64",
))]
use ax_irq::HwIrq;
#[cfg(feature = "net")]
use ax_irq::IrqHandle;
#[cfg(feature = "drivers")]
use ax_irq::IrqSource;
use ax_irq::{IrqError, IrqId};

/// Resolves an explicitly legacy numeric IRQ without truncating it.
pub fn resolve_legacy_irq(irq: usize) -> Result<IrqId, IrqError> {
    ax_irq::try_legacy_irq(irq)
}

/// Resolves a discovered device IRQ binding through the platform IRQ domain.
#[cfg(feature = "drivers")]
pub fn resolve_binding_irq(irq: ax_driver::BindingIrq) -> Result<IrqId, IrqError> {
    if let Some(id) = irq.irq_id() {
        return Ok(id);
    }

    match irq {
        ax_driver::BindingIrq::Id(id) => Ok(id),
        ax_driver::BindingIrq::Source(source) => resolve_binding_irq_source(source),
    }
}

#[cfg(feature = "drivers")]
fn resolve_binding_irq_source(source: ax_driver::BindingIrqSource) -> Result<IrqId, IrqError> {
    match source {
        ax_driver::BindingIrqSource::AcpiGsi(gsi) => {
            ax_irq::resolve_irq_source(IrqSource::AcpiGsi(gsi))
        }
        ax_driver::BindingIrqSource::AcpiGsiRoute(route) => {
            ax_irq::resolve_irq_source(IrqSource::AcpiGsiRoute(route))
        }
        ax_driver::BindingIrqSource::FdtInterrupt(spec) => resolve_fdt_irq_spec(spec),
    }
}

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "riscv64"
))]
#[cfg(feature = "drivers")]
fn resolve_fdt_irq_spec(spec: ax_driver::FdtIrqSpec) -> Result<IrqId, IrqError> {
    let mut intc = rdrive::get::<rdif_intc::Intc>(spec.controller)
        .map_err(|_| IrqError::Unsupported)?
        .lock()
        .map_err(|_| IrqError::Controller)?;
    let translation = intc.translate_fdt(&spec.cells)?;
    intc.configure(&translation)?;
    Ok(translation.id)
}

#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "riscv64"
)))]
#[cfg(feature = "drivers")]
fn resolve_fdt_irq_spec(_spec: ax_driver::FdtIrqSpec) -> Result<IrqId, IrqError> {
    Err(IrqError::Unsupported)
}

/// Resolves a per-CPU trap IRQ through the platform IRQ domain.
#[cfg(target_arch = "aarch64")]
pub fn resolve_percpu_irq(irq: usize) -> IrqId {
    let hwirq = HwIrq(u32::try_from(irq).expect("AArch64 per-CPU IRQ exceeds GIC INTID width"));
    ax_irq::resolve_percpu_irq(hwirq).expect("AArch64 per-CPU IRQ domain is not registered")
}

/// Resolves a per-CPU trap IRQ through the platform IRQ domain.
#[cfg(any(target_arch = "loongarch64", target_arch = "x86_64"))]
pub fn resolve_percpu_irq(irq: usize) -> IrqId {
    IrqId::new(CPU_LOCAL_IRQ_DOMAIN, HwIrq(irq as u32))
}

/// Resolves a per-CPU trap IRQ through the platform IRQ domain.
#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
pub fn resolve_percpu_irq(irq: usize) -> IrqId {
    #[cfg(target_arch = "riscv64")]
    {
        const RISCV_INTERRUPT_BIT: usize = 1usize << (usize::BITS as usize - 1);

        if irq & RISCV_INTERRUPT_BIT != 0 {
            return IrqId::new(
                CPU_LOCAL_IRQ_DOMAIN,
                HwIrq((irq & !RISCV_INTERRUPT_BIT) as u32),
            );
        }
    }

    resolve_legacy_irq(irq).expect("legacy per-CPU IRQ exceeds platform IRQ id width")
}

#[cfg(feature = "net")]
pub(crate) struct RuntimeNetIrqRegistrar;

#[cfg(feature = "net")]
pub(crate) static NET_IRQ_REGISTRAR: RuntimeNetIrqRegistrar = RuntimeNetIrqRegistrar;

#[cfg(feature = "net")]
struct RuntimeNetIrqRegistration {
    name: String,
    handle: IrqHandle,
    owner_cpu: usize,
}

#[cfg(feature = "net")]
impl ax_net_runtime::PinnedNetIrqRegistration for RuntimeNetIrqRegistration {
    fn owner_cpu(&self) -> usize {
        self.owner_cpu
    }

    fn enable(&self) -> Result<(), ax_net_runtime::PinnedNetIrqError> {
        ax_irq::enable_irq(self.handle).map_err(map_net_irq_error)
    }

    fn disable_and_synchronize(&self) -> Result<(), ax_net_runtime::PinnedNetIrqError> {
        match ax_irq::disable_irq(self.handle) {
            Ok(()) | Err(IrqError::NotFound) => {}
            Err(error) => return Err(map_net_irq_error(error)),
        }
        match ax_irq::synchronize_irq(self.handle) {
            Ok(()) | Err(IrqError::NotFound) => Ok(()),
            Err(error) => Err(map_net_irq_error(error)),
        }
    }
}

#[cfg(feature = "net")]
impl Drop for RuntimeNetIrqRegistration {
    fn drop(&mut self) {
        if let Err(error) = ax_irq::free_irq(self.handle) {
            warn!(
                "failed to free network IRQ registration {}: {error:?}",
                self.name
            );
        }
    }
}

#[cfg(feature = "net")]
fn map_net_irq_error(err: IrqError) -> ax_net_runtime::PinnedNetIrqError {
    match err {
        IrqError::InvalidIrq | IrqError::InvalidCpu => ax_net_runtime::PinnedNetIrqError::Invalid,
        IrqError::Busy => ax_net_runtime::PinnedNetIrqError::AffinityConflict,
        IrqError::Unsupported | IrqError::CpuOffline => {
            ax_net_runtime::PinnedNetIrqError::Unsupported
        }
        IrqError::NoMemory
        | IrqError::NotFound
        | IrqError::Timeout
        | IrqError::Controller
        | IrqError::InIrqContext => ax_net_runtime::PinnedNetIrqError::Other,
    }
}

#[cfg(feature = "net")]
impl ax_net_runtime::PinnedNetIrqRegistrar for RuntimeNetIrqRegistrar {
    fn register(
        &self,
        name: String,
        irq: IrqId,
        owner_cpu: usize,
        action: ax_net_runtime::PinnedNetIrqAction,
    ) -> Result<
        alloc::boxed::Box<dyn ax_net_runtime::PinnedNetIrqRegistration>,
        ax_net_runtime::PinnedNetIrqError,
    > {
        let mut action = action;
        let request = ax_irq::IrqRequest::new(move |_context| match action.run() {
            ax_net_runtime::PinnedNetIrqOutcome::Unhandled => ax_irq::IrqReturn::Unhandled,
            ax_net_runtime::PinnedNetIrqOutcome::Handled => ax_irq::IrqReturn::Handled,
            ax_net_runtime::PinnedNetIrqOutcome::Wake => ax_irq::IrqReturn::Wake,
        })
        .execution(ax_irq::IrqExecution::NonReentrant)
        .share_mode(ax_irq::ShareMode::Shared)
        .auto_enable(ax_irq::AutoEnable::No)
        .affinity(ax_irq::IrqAffinity::Fixed(ax_irq::CpuId(owner_cpu)));
        let handle = ax_irq::request_irq(irq, request).map_err(map_net_irq_error)?;
        info!("registered {name} IRQ {irq:?} on fixed CPU {owner_cpu}");
        Ok(alloc::boxed::Box::new(RuntimeNetIrqRegistration {
            name,
            handle,
            owner_cpu,
        }))
    }
}

/// Whether the target has an online, initialized notification endpoint.
/// This is an admission check only. Delivery can still fail after this check.
pub fn can_notify_cpu(cpu_id: usize) -> bool {
    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    {
        cpu_id < ax_percpu::cpu_num()
            && ax_irq::is_cpu_online(cpu_id)
            && ax_irq::ipi::is_cpu_ready(cpu_id)
    }
    #[cfg(not(any(feature = "ipi", feature = "wake-ipi")))]
    {
        let _ = cpu_id;
        false
    }
}

/// Arms the shared physical IPI delivery edge for one CPU.
///
/// Callers must publish their logical pending state before this doorbell. The
/// shared edge coalesces repeated notifications until the target CPU claims
/// the physical interrupt; logical owners remain responsible for draining
/// their own state.
pub fn notify_cpu(cpu_id: usize) -> Result<(), ax_irq::IrqError> {
    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    {
        if cpu_id >= ax_percpu::cpu_num() {
            return Err(ax_irq::IrqError::InvalidCpu);
        }
        ax_irq::ipi::notify_cpu(ax_irq::CpuId(cpu_id)).map(|_| ())
    }
    #[cfg(not(any(feature = "ipi", feature = "wake-ipi")))]
    {
        let _ = cpu_id;
        Err(ax_irq::IrqError::Unsupported)
    }
}

/// Require an armed IPI or a successful send to this CPU. Publish logical
/// work first. No caller may infer target completion from this result.
pub fn notify_cpu_armed(cpu_id: usize) -> Result<(), IrqError> {
    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    {
        ax_irq::ipi::notify_cpu_armed(ax_irq::CpuId(cpu_id)).map(|_| ())
    }
    #[cfg(not(any(feature = "ipi", feature = "wake-ipi")))]
    {
        let _ = cpu_id;
        Err(IrqError::Unsupported)
    }
}

mod worker;
pub use worker::FixedIrqWorkerSignal;

#[cfg(target_arch = "aarch64")]
mod threaded;
#[cfg(target_arch = "aarch64")]
pub use threaded::{publish_deferred_irq, start_threaded_irqs};
