use alloc::boxed::Box;

/// An IRQ controller domain id.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct IrqDomainId(pub u16);

/// Hardware interrupt line number within an IRQ domain.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct HwIrq(pub u32);

/// A framework IRQ id, scoped by controller domain.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct IrqId {
    /// IRQ controller domain.
    pub domain: IrqDomainId,
    /// Hardware interrupt line within the domain.
    pub hwirq: HwIrq,
}

impl IrqId {
    /// Creates an IRQ id from a domain and hardware line.
    pub const fn new(domain: IrqDomainId, hwirq: HwIrq) -> Self {
        Self { domain, hwirq }
    }
}

/// CPU trap vector observed at the architecture trap boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TrapVector(pub usize);

/// A firmware or controller interrupt source that can be resolved to [`IrqId`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqSource {
    /// ACPI Global System Interrupt.
    AcpiGsi(u32),
    /// ACPI Global System Interrupt with explicit routing metadata.
    AcpiGsiRoute(AcpiGsiRoute),
    /// Explicit controller-domain line.
    ControllerLine {
        /// IRQ controller domain.
        domain: IrqDomainId,
        /// Hardware interrupt line within the domain.
        hwirq: HwIrq,
    },
}

/// Controller interrupt trigger configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqTrigger {
    /// Edge-triggered interrupt.
    Edge,
    /// Level-triggered interrupt.
    Level,
}

/// ACPI IRQ trigger configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcpiIrqTrigger {
    /// Edge-triggered interrupt.
    Edge,
    /// Level-triggered interrupt.
    Level,
}

/// ACPI IRQ polarity configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcpiIrqPolarity {
    /// Active-high interrupt.
    ActiveHigh,
    /// Active-low interrupt.
    ActiveLow,
}

/// ACPI GSI controller kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcpiGsiController {
    /// I/O APIC controller.
    IoApic,
    /// LoongArch PCH-PIC controller.
    PchPic,
    /// LoongArch LIOPIC controller.
    LioPic,
}

/// Fully described ACPI GSI routing metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcpiGsiRoute {
    /// Global System Interrupt number.
    pub gsi: u32,
    /// CPU trap vector programmed by the platform controller, if known.
    pub vector: usize,
    /// Controller kind.
    pub controller: AcpiGsiController,
    /// ACPI controller id.
    pub controller_id: u16,
    /// Controller MMIO base address.
    pub controller_address: u64,
    /// Controller-local input line.
    pub controller_input: u8,
    /// Trigger configuration.
    pub trigger: AcpiIrqTrigger,
    /// Polarity configuration.
    pub polarity: AcpiIrqPolarity,
}

/// A logical CPU id.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct CpuId(pub usize);

/// A compact CPU mask for low-level IRQ affinity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuMask {
    bits: u128,
}

impl CpuMask {
    /// Number of logical CPU indices representable by one mask.
    pub const CAPACITY: usize = u128::BITS as usize;

    /// Collects logical targets without truncating a sparse controller topology.
    pub fn try_from_cpus(cpus: impl IntoIterator<Item = CpuId>) -> Result<Self, IrqError> {
        let mut mask = Self::empty();
        for cpu in cpus {
            if cpu.0 >= Self::CAPACITY {
                return Err(IrqError::InvalidCpu);
            }
            mask.insert(cpu);
        }
        Ok(mask)
    }

    /// Creates an empty CPU mask.
    pub const fn empty() -> Self {
        Self { bits: 0 }
    }

    /// Creates a CPU mask containing a single CPU.
    pub fn from_cpu(cpu: CpuId) -> Self {
        let mut mask = Self::empty();
        mask.insert(cpu);
        mask
    }

    /// Creates a CPU mask containing CPUs in the range `0..cpu_count`.
    pub fn first_n(cpu_count: usize) -> Self {
        let mut mask = Self::empty();
        let end = cpu_count.min(u128::BITS as usize);
        for cpu in 0..end {
            mask.insert(CpuId(cpu));
        }
        mask
    }

    /// Adds a CPU to this mask.
    pub fn insert(&mut self, cpu: CpuId) {
        if cpu.0 < u128::BITS as usize {
            self.bits |= 1u128 << cpu.0;
        }
    }

    /// Removes a CPU from this mask.
    pub fn remove(&mut self, cpu: CpuId) {
        if cpu.0 < u128::BITS as usize {
            self.bits &= !(1u128 << cpu.0);
        }
    }

    /// Returns whether the CPU is present in this mask.
    pub const fn contains(self, cpu: CpuId) -> bool {
        cpu.0 < u128::BITS as usize && (self.bits & (1u128 << cpu.0)) != 0
    }

    /// Returns whether no CPU is present in this mask.
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    pub(crate) const fn all() -> Self {
        Self { bits: u128::MAX }
    }

    pub(crate) const fn union(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
        }
    }

    pub(crate) const fn intersection(self, other: Self) -> Self {
        Self {
            bits: self.bits & other.bits,
        }
    }

    pub(crate) const fn without(self, other: Self) -> Self {
        Self {
            bits: self.bits & !other.bits,
        }
    }

    /// Iterates over the CPUs in this mask.
    pub fn iter(self) -> CpuMaskIter {
        CpuMaskIter { bits: self.bits }
    }
}

/// Iterator over [`CpuMask`].
pub struct CpuMaskIter {
    bits: u128,
}

impl Iterator for CpuMaskIter {
    type Item = CpuId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.bits == 0 {
            return None;
        }
        let cpu = self.bits.trailing_zeros() as usize;
        self.bits &= !(1u128 << cpu);
        Some(CpuId(cpu))
    }
}

/// IRQ registration scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqScope {
    /// The action is visible on every CPU.
    Global,
    /// The action is CPU-local and only visible to matching CPUs.
    /// Platforms must dispatch local sources on their receiving CPU.
    /// Counted threaded messages require [`Self::Global`].
    PerCpu {
        /// Target CPUs.
        cpus: CpuMask,
    },
}

impl IrqScope {
    pub(crate) fn lines(self) -> impl Iterator<Item = Option<CpuId>> {
        let (global, cpus) = match self {
            Self::Global => (Some(None), CpuMask::empty()),
            Self::PerCpu { cpus } => (None, cpus),
        };
        global.into_iter().chain(cpus.iter().map(Some))
    }
}

/// The routing constraint of one action on a global IRQ.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IrqPlacement {
    /// Keep the platform default, subject to housekeeping and existing owners.
    #[default]
    Default,
    /// Require a route to this CPU. Registration fails if it is unavailable.
    Fixed(CpuId),
    /// Prefer this CPU but accept another single eligible target.
    Prefer(CpuId),
}

/// Effective hardware routing of a global IRQ line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqAffinity {
    /// The platform may route the line to any CPU.
    Any,
    /// Route the line to one fixed logical CPU.
    Fixed(CpuId),
}

/// Recoverable controller state for one global source. A disabled source
/// still has a destination that must be restored after a failed change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqLineState {
    /// The destination the controller will use on enable.
    pub affinity: IrqAffinity,
    /// Whether the controller currently admits delivery.
    pub enabled: bool,
}

/// Persistent diagnostic for an isolated line. Recovery can only restore
/// the pre-change configuration, never select a different destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqFault {
    /// Failure that caused the attempted change to abort.
    pub cause: IrqError,
    /// Error encountered while trying to reach a safe state.
    pub recovery: IrqError,
    /// A failed mask leaves delivery unknown, even if the handler is detached.
    pub mask_error: Option<IrqError>,
}

/// Execution contract for an IRQ action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqExecution {
    /// The handler may run concurrently if the controller delivers it that way.
    Concurrent,
    /// The framework prevents nested/concurrent calls to this action.
    NonReentrant,
}

/// Whether an IRQ line is exclusive or shared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShareMode {
    /// No other action can share the IRQ.
    Exclusive,
    /// Multiple actions can share the IRQ.
    Shared,
}

/// Whether an IRQ action should be enabled after registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutoEnable {
    /// Register the action but leave it disabled.
    No,
    /// Enable the action after registration.
    Yes,
}

/// Return value from a raw IRQ handler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqReturn {
    /// This action did not handle the IRQ.
    Unhandled,
    /// This action handled the IRQ.
    Handled,
    /// This action handled the IRQ and asks the OS adapter to wake deferred work.
    Wake,
}

/// Aggregated dispatch result.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IrqOutcome {
    /// At least one action handled the IRQ.
    pub handled: bool,
    /// At least one action requested a wakeup.
    pub wake: bool,
    /// Number of handlers called by this dispatch.
    pub called: usize,
}

/// IRQ status snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqStatus {
    /// Whether this action is enabled in the framework.
    pub action_enabled: bool,
    /// Whether the platform line is enabled.
    pub line_enabled: bool,
    /// Whether the platform reports the IRQ pending.
    pub pending: bool,
    /// Whether the platform reports the IRQ in service.
    pub in_service: bool,
    /// Number of in-flight dispatches for this descriptor.
    pub in_flight: usize,
    /// Whether this action is currently running.
    pub action_running: bool,
}

/// IRQ framework errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum IrqError {
    /// Invalid IRQ number.
    #[error("invalid IRQ number")]
    InvalidIrq,
    /// Invalid CPU id.
    #[error("invalid CPU id")]
    InvalidCpu,
    /// The target CPU is offline.
    #[error("target CPU is offline")]
    CpuOffline,
    /// A synchronous IRQ operation timed out.
    #[error("IRQ operation timed out")]
    Timeout,
    /// IRQ line/action sharing rules reject the operation.
    #[error("IRQ line is busy")]
    Busy,
    /// Allocation failed.
    #[error("IRQ allocation failed")]
    NoMemory,
    /// The requested descriptor or action does not exist.
    #[error("IRQ descriptor or action was not found")]
    NotFound,
    /// This operation is not legal from IRQ context.
    #[error("operation is not legal from IRQ context")]
    InIrqContext,
    /// The platform adapter does not support this operation.
    #[error("IRQ operation is not supported")]
    Unsupported,
    /// The line is isolated. Inspect the registry fault before retrying recovery.
    #[error("IRQ recovery failed and the line is quarantined")]
    Quarantined,
    /// The platform controller reported an error.
    #[error("interrupt controller failed")]
    Controller,
}

/// Context passed to IRQ handlers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqContext {
    /// IRQ number being dispatched.
    pub irq: IrqId,
    /// CPU handling the IRQ.
    pub cpu: CpuId,
    /// Privilege domain interrupted by this IRQ.
    pub origin: IrqOrigin,
}

/// Privilege domain interrupted by an IRQ.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IrqOrigin {
    /// The IRQ interrupted kernel execution.
    Kernel,
    /// The IRQ interrupted userspace execution.
    User,
}

/// Boxed IRQ handler ABI.
pub type BoxedIrqHandler = Box<dyn FnMut(IrqContext) -> IrqReturn + Send + 'static>;

/// Boxed IRQ handler ABI for callbacks that may run concurrently.
pub type ConcurrentBoxedIrqHandler = Box<dyn Fn(IrqContext) -> IrqReturn + Send + Sync + 'static>;

pub(crate) enum IrqHandler {
    NonReentrant(BoxedIrqHandler),
    Concurrent(ConcurrentBoxedIrqHandler),
}

/// External capabilities supplied by the OS/platform adapter.
pub trait IrqOps: Sync {
    /// Saved local IRQ state.
    type LocalIrqState: Copy;

    /// Returns the current CPU.
    fn current_cpu(&self) -> CpuId;

    /// Reports whether this CPU can hold a hardware claim. Must cover every
    /// index in the CPU mask, returning false for absent or not-yet-started
    /// CPUs. An offline CPU must have retired all earlier entries.
    fn cpu_online(&self, cpu: CpuId) -> bool;

    /// Returns whether the current execution context is an IRQ context.
    fn in_irq_context(&self) -> bool;

    /// Saves and disables local IRQs for metadata lock acquisition.
    fn local_irq_save(&self) -> Self::LocalIrqState;

    /// Restores local IRQ state saved by [`IrqOps::local_irq_save`].
    fn local_irq_restore(&self, state: Self::LocalIrqState);

    /// Runs a thunk synchronously on the target CPU, ordered after earlier
    /// non-reentrant interrupt entries. On either success or failure the
    /// thunk must no longer access the argument after this call returns.
    fn run_on_cpu_sync(
        &self,
        cpu: CpuId,
        f: unsafe fn(*mut ()),
        arg: *mut (),
    ) -> Result<(), IrqError>;

    /// Fences a masked global IRQ on a possible receiver before changing
    /// its route or owner. Earlier deliveries must have entered dispatch or
    /// retired. Return an error if this cannot be established.
    ///
    /// The default orders non-reentrant entries. Controllers that can hold
    /// an undelivered request behind the synchronization IPI must also check
    /// the specific line on the receiver.
    fn synchronize_entry(&self, _irq: IrqId, cpu: CpuId) -> Result<(), IrqError> {
        self.run_on_cpu_sync(cpu, |_| {}, core::ptr::null_mut())
    }

    /// Returns all logical CPUs individually addressable by this controller.
    ///
    /// This control-plane query must not program the route, enable delivery or
    /// change controller state. Online and housekeeping limits belong to the
    /// registry. Return `Unsupported` if single-target routing is not known.
    fn reachable_cpus(&self, _irq: IrqId) -> Result<CpuMask, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Reads the committed destination and enable state under one controller
    /// lock. The returned affinity must be usable for an actual restore.
    /// Unsupported snapshots cannot be used to reprogram an existing line.
    fn global_state(&self, _irq: IrqId) -> Result<IrqLineState, IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Routes a global IRQ line to the requested CPU affinity.
    fn set_affinity(&self, _irq: IrqId, _affinity: IrqAffinity) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Enables or disables an IRQ line.
    fn set_enabled(&self, irq: IrqId, cpu: Option<CpuId>, enabled: bool) -> Result<(), IrqError>;

    /// Returns whether the IRQ line is enabled.
    fn is_enabled(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError>;

    /// Returns whether the IRQ line is pending.
    fn is_pending(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError>;

    /// Returns whether the IRQ line is in service.
    fn is_in_service(&self, irq: IrqId, cpu: Option<CpuId>) -> Result<bool, IrqError>;

    /// Relaxes a spin wait.
    fn relax(&self);

    /// Gives a task-context dispatch owner an opportunity to complete.
    fn wait_for_dispatch(&self) {
        self.relax();
    }
}

/// Request parameters for an IRQ action.
pub struct IrqRequest {
    pub(crate) handler: Option<IrqHandler>,
    pub(crate) scope: IrqScope,
    pub(crate) placement: IrqPlacement,
    pub(crate) execution: IrqExecution,
    pub(crate) hard_handler: bool,
    pub(crate) share_mode: ShareMode,
    pub(crate) auto_enable: AutoEnable,
}

impl IrqRequest {
    /// Creates a new exclusive, global, auto-enabled IRQ request.
    pub fn new(handler: impl FnMut(IrqContext) -> IrqReturn + Send + 'static) -> Self {
        Self {
            handler: Some(IrqHandler::NonReentrant(Box::new(handler))),
            scope: IrqScope::Global,
            placement: IrqPlacement::Default,
            execution: IrqExecution::NonReentrant,
            hard_handler: false,
            share_mode: ShareMode::Exclusive,
            auto_enable: AutoEnable::Yes,
        }
    }

    /// Creates a new exclusive, global, auto-enabled concurrent IRQ request.
    pub fn new_concurrent(
        handler: impl Fn(IrqContext) -> IrqReturn + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Some(IrqHandler::Concurrent(Box::new(handler))),
            scope: IrqScope::Global,
            placement: IrqPlacement::Default,
            execution: IrqExecution::Concurrent,
            hard_handler: false,
            share_mode: ShareMode::Exclusive,
            auto_enable: AutoEnable::Yes,
        }
    }

    pub(crate) fn supports_concurrent(&self) -> bool {
        matches!(self.handler.as_ref(), Some(IrqHandler::Concurrent(_)))
    }

    /// Returns the requested scope for checking the platform IRQ identity.
    pub const fn requested_scope(&self) -> IrqScope {
        self.scope
    }

    /// Sets the IRQ scope.
    pub fn scope(mut self, scope: IrqScope) -> Self {
        self.scope = scope;
        self
    }

    /// Sets this action's placement policy. Per-CPU actions require `Default`.
    pub fn placement(mut self, policy: IrqPlacement) -> Self {
        self.placement = policy;
        self
    }

    /// Sets the action execution contract.
    pub fn execution(mut self, execution: IrqExecution) -> Self {
        self.execution = execution;
        self
    }

    /// Marks a bounded callback that must run before an interrupt return.
    ///
    /// A hard handler may only capture the local hardware event and publish
    /// preallocated work. It must not perform blocking operations or task I/O.
    pub fn hard_handler(mut self) -> Self {
        self.hard_handler = true;
        self
    }

    /// Sets the sharing mode.
    pub fn share_mode(mut self, share_mode: ShareMode) -> Self {
        self.share_mode = share_mode;
        self
    }

    /// Sets whether the action should be enabled after request.
    pub fn auto_enable(mut self, auto_enable: AutoEnable) -> Self {
        self.auto_enable = auto_enable;
        self
    }

    /// Returns whether the action should be enabled after request.
    pub const fn auto_enable_mode(&self) -> AutoEnable {
        self.auto_enable
    }
}

/// Token returned from request and used for later lifecycle operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IrqHandle {
    pub(crate) irq: IrqId,
    pub(crate) id: u64,
}

impl IrqHandle {
    /// Returns the IRQ number associated with this handle.
    pub const fn irq(self) -> IrqId {
        self.irq
    }

    /// Returns the framework-local action id.
    pub const fn id(self) -> u64 {
        self.id
    }
}
