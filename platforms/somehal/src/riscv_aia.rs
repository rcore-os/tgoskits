//! Supervisor APLIC route ownership and source register transactions.
use alloc::{vec, vec::Vec};

use rdif_intc::Trigger;
use riscv_aia_driver::{Aplic, AplicSource, ImsicIdentity, MsiTarget, SourceMode};

use crate::irq::{HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId};

pub(crate) struct ImsicTopology {
    pub(crate) num_ids: usize,
    pub(crate) target_by_cpu: Vec<u32>,
}

/// Owns EIID 1..=usable_sources on every selected supervisor IMSIC file.
/// Each fixed reservation keeps its identity even while delivery is masked.
pub(crate) struct AplicMsiRoutes<'a> {
    pub(crate) domain: IrqDomainId,
    pub(crate) usable_sources: usize,
    pub(crate) topology: &'a ImsicTopology,
}

impl<'a> AplicMsiRoutes<'a> {
    pub(crate) fn new(domain: IrqDomainId, sources: usize, topology: &'a ImsicTopology) -> Self {
        Self {
            domain,
            usable_sources: sources.min(topology.num_ids),
            topology,
        }
    }

    fn identity_for(&self, source: AplicSource) -> Result<ImsicIdentity, IrqError> {
        let number = source.get();
        if number as usize > self.usable_sources {
            return Err(IrqError::InvalidIrq);
        }
        ImsicIdentity::new(number).ok_or(IrqError::InvalidIrq)
    }

    pub(crate) fn source_for(&self, identity: ImsicIdentity) -> Option<AplicSource> {
        self.checked_source(HwIrq(identity.get())).ok()
    }

    pub(crate) fn checked_source(&self, hwirq: HwIrq) -> Result<AplicSource, IrqError> {
        let source = AplicSource::new(hwirq.0).ok_or(IrqError::InvalidIrq)?;
        self.identity_for(source)?;
        Ok(source)
    }

    pub(crate) fn irq_id(&self, source: AplicSource) -> IrqId {
        IrqId::new(self.domain, HwIrq(source.get()))
    }

    fn target(&self, source: AplicSource, affinity: IrqAffinity) -> Result<MsiTarget, IrqError> {
        let hart = self
            .topology
            .target_by_cpu
            .get(logical_cpu(affinity))
            .ok_or(IrqError::InvalidCpu)?;
        MsiTarget::new(*hart, self.identity_for(source)?).map_err(|_| IrqError::InvalidCpu)
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn plan_guest(
        &self,
        sources: &[(u32, Option<Trigger>)],
        target_cpu: usize,
    ) -> Result<GuestRoutePlan, IrqError> {
        if sources.len() > self.usable_sources {
            return Err(IrqError::InvalidIrq);
        }
        let affinity = IrqAffinity::Fixed { cpu_id: target_cpu };
        let mut routes = Vec::new();
        routes
            .try_reserve_exact(sources.len())
            .map_err(|_| IrqError::NoMemory)?;
        for &(source, trigger) in sources {
            let source = self.checked_source(HwIrq(source))?;
            let mode = source_mode(trigger.ok_or(IrqError::Unsupported)?)?;
            routes.push((
                source,
                SourceConfig { mode, affinity },
                self.target(source, affinity)?,
            ));
        }
        routes.sort_unstable_by_key(|(source, ..)| source.get());
        if routes.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(IrqError::InvalidIrq);
        }
        Ok(GuestRoutePlan(routes))
    }
}

fn logical_cpu(affinity: IrqAffinity) -> usize {
    match affinity {
        IrqAffinity::Any => 0,
        IrqAffinity::Fixed { cpu_id } => cpu_id,
    }
}

#[derive(Clone, Copy)]
struct SourceConfig {
    mode: SourceMode,
    affinity: IrqAffinity,
}

#[derive(Clone, Copy)]
enum SourceState {
    Unconfigured(SourceConfig),
    Configured(SourceConfig),
    Enabled(SourceConfig),
    // Masking cannot withdraw a message queued in the target IMSIC file.
    Masked(SourceConfig),
}

impl SourceState {
    fn config(self) -> SourceConfig {
        match self {
            Self::Unconfigured(config)
            | Self::Configured(config)
            | Self::Enabled(config)
            | Self::Masked(config) => config,
        }
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) struct GuestRoutePlan(Vec<(AplicSource, SourceConfig, MsiTarget)>);

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum GuestSource {
    #[default]
    Free,
    Active,
    Deferred,
    Retired {
        deferred: bool,
    },
}

#[cfg(target_arch = "riscv64")]
#[derive(Clone, Copy, Default)]
struct SourceOwner {
    host_actions: usize,
    guest: GuestSource,
}

pub(crate) struct AplicState<'a> {
    registers: Aplic<'a>,
    sources: Vec<SourceState>,
    #[cfg(target_arch = "riscv64")]
    owners: Vec<SourceOwner>,
}

impl<'a> AplicState<'a> {
    pub(crate) fn new(registers: Aplic<'a>, usable_sources: usize) -> Self {
        let default = SourceConfig {
            mode: SourceMode::LevelHigh,
            affinity: IrqAffinity::Any,
        };
        Self {
            registers,
            sources: vec![SourceState::Unconfigured(default); usable_sources + 1],
            #[cfg(target_arch = "riscv64")]
            owners: vec![SourceOwner::default(); usable_sources + 1],
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn open_delivery(&mut self) {
        self.registers.enable_msi_domain();
    }

    pub(crate) fn enable_target_cpu(&self, source: AplicSource) -> Option<usize> {
        let state = self.sources[source.get() as usize];
        if matches!(state, SourceState::Enabled(_)) {
            return None;
        }
        Some(logical_cpu(state.config().affinity))
    }

    pub(crate) fn configure(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
        trigger: Option<Trigger>,
    ) -> Result<(), IrqError> {
        let index = source.get() as usize;
        let state = self.sources[index];
        let mut config = state.config();
        let mode = trigger.map(source_mode).transpose()?.unwrap_or(config.mode);
        let target = routes.target(source, config.affinity)?;
        match state {
            SourceState::Unconfigured(_) => {}
            _ if mode == config.mode => return Ok(()),
            SourceState::Enabled(_) | SourceState::Masked(_) => return Err(IrqError::Busy),
            SourceState::Configured(_) => {}
        }
        config.mode = mode;
        self.write_config(source, config, target)?;
        self.sources[index] = SourceState::Configured(config);
        Ok(())
    }

    pub(crate) fn set_affinity(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        let index = source.get() as usize;
        let state = self.sources[index];
        let target = routes.target(source, affinity)?;
        let mut config = state.config();
        if logical_cpu(affinity) == logical_cpu(config.affinity) {
            return Ok(());
        }
        match state {
            SourceState::Unconfigured(_) => {
                config.affinity = affinity;
                self.sources[index] = SourceState::Unconfigured(config);
            }
            SourceState::Configured(_) => {
                if self.registers.set_target(source, target).is_err() {
                    self.invalidate_config(source, config);
                    return Err(IrqError::Controller);
                }
                config.affinity = affinity;
                self.sources[index] = SourceState::Configured(config);
            }
            SourceState::Enabled(_) | SourceState::Masked(_) => return Err(IrqError::Busy),
        }
        Ok(())
    }

    pub(crate) fn enable(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
    ) -> Result<(), IrqError> {
        let index = source.get() as usize;
        let state = self.sources[index];
        let config = state.config();
        let target = routes.target(source, config.affinity)?;
        match state {
            SourceState::Enabled(_) => return Ok(()),
            SourceState::Unconfigured(_) => {
                self.write_config(source, config, target)?;
                self.sources[index] = SourceState::Configured(config);
            }
            SourceState::Configured(_) | SourceState::Masked(_) => {
                self.resample_level(source, config.mode)
                    .map_err(|_| IrqError::Controller)?;
            }
        }
        self.registers
            .set_enabled(source, true)
            .map_err(|_| IrqError::Controller)?;
        self.sources[index] = SourceState::Enabled(config);
        Ok(())
    }

    pub(crate) fn disable(&mut self, source: AplicSource) {
        let index = source.get() as usize;
        if let SourceState::Enabled(config) = self.sources[index] {
            self.registers
                .set_enabled(source, false)
                .expect("validated source");
            self.sources[index] = SourceState::Masked(config);
        }
    }

    fn write_config(
        &mut self,
        source: AplicSource,
        config: SourceConfig,
        target: MsiTarget,
    ) -> Result<(), IrqError> {
        // An inactive source ignores target writes (AIA 4.5.16). Verify
        // SOURCECFG while delivery for the source is still masked.
        let result = self
            .registers
            .set_source_mode(source, config.mode)
            .and_then(|()| self.registers.set_target(source, target))
            .and_then(|()| self.resample_level(source, config.mode));
        if let Err(error) = result {
            let retry = match self.sources[source.get() as usize] {
                SourceState::Unconfigured(_) => config,
                state => state.config(),
            };
            self.invalidate_config(source, retry);
            return Err(match error {
                riscv_aia_driver::Error::SourceModeRejected => IrqError::Unsupported,
                _ => IrqError::Controller,
            });
        }
        Ok(())
    }

    fn invalidate_config(&mut self, source: AplicSource, retry: SourceConfig) {
        // The source is masked and Inactive is supported by every source.
        // Keep the requested or last accepted configuration for the next enable.
        let _ = self.registers.set_source_mode(source, SourceMode::Inactive);
        self.sources[source.get() as usize] = SourceState::Unconfigured(retry);
    }

    fn resample_level(
        &mut self,
        source: AplicSource,
        mode: SourceMode,
    ) -> Result<(), riscv_aia_driver::Error> {
        if mode.is_level() {
            // SETIPNUM_LE samples the rectified level input (AIA 4.9.2).
            self.registers.set_pending(source)?;
        }
        Ok(())
    }

    pub(crate) fn complete(&mut self, source: AplicSource) {
        #[cfg(target_arch = "riscv64")]
        if matches!(
            self.owners[source.get() as usize].guest,
            GuestSource::Deferred | GuestSource::Retired { .. }
        ) {
            return;
        }
        if let SourceState::Enabled(config) | SourceState::Masked(config) =
            self.sources[source.get() as usize]
        {
            self.resample_level(source, config.mode)
                .expect("enabled source already passed hardware configuration");
        }
    }
}

#[cfg(target_arch = "riscv64")]
fn guest_mmio_fence() {
    // SAFETY: orders software ownership publication and device accesses
    // without touching registers or changing privilege.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

#[cfg(target_arch = "riscv64")]
impl AplicState<'_> {
    fn check_host(&self, source: AplicSource) -> Result<(), IrqError> {
        if self.owners[source.get() as usize].guest != GuestSource::Free {
            return Err(IrqError::Busy);
        }
        Ok(())
    }

    pub(crate) fn claim_host(&mut self, source: AplicSource) -> Result<(), IrqError> {
        self.check_host(source)?;
        let actions = &mut self.owners[source.get() as usize].host_actions;
        *actions = actions.checked_add(1).ok_or(IrqError::Busy)?;
        Ok(())
    }

    pub(crate) fn release_host(&mut self, source: AplicSource) {
        let actions = &mut self.owners[source.get() as usize].host_actions;
        *actions = actions.checked_sub(1).expect("reserved host APLIC source");
    }

    pub(crate) fn configure_host(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
        trigger: Option<Trigger>,
    ) -> Result<(), IrqError> {
        self.check_host(source)?;
        self.configure(routes, source, trigger)
    }

    pub(crate) fn set_host_affinity(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        self.check_host(source)?;
        self.set_affinity(routes, source, affinity)
    }

    pub(crate) fn enable_host_target_cpu(
        &self,
        source: AplicSource,
    ) -> Result<Option<usize>, IrqError> {
        self.check_host(source)?;
        Ok(self.enable_target_cpu(source))
    }

    pub(crate) fn enable_host(
        &mut self,
        routes: &AplicMsiRoutes<'_>,
        source: AplicSource,
    ) -> Result<(), IrqError> {
        self.check_host(source)?;
        self.enable(routes, source)
    }

    pub(crate) fn disable_host(&mut self, source: AplicSource) -> Result<(), IrqError> {
        self.check_host(source)?;
        self.disable(source);
        Ok(())
    }

    pub(crate) fn activate_guest(&mut self, plan: &GuestRoutePlan) -> Result<(), IrqError> {
        for &(source, ..) in &plan.0 {
            let index = source.get() as usize;
            self.check_host(source)?;
            if self.owners[index].host_actions != 0
                || !matches!(self.sources[index], SourceState::Unconfigured(_))
            {
                return Err(IrqError::Busy);
            }
        }
        // Check all WARL writes while delivery remains masked. Keep the old
        // software configuration until the entire batch has been accepted.
        for (position, &(source, config, target)) in plan.0.iter().enumerate() {
            let original = self.sources[source.get() as usize].config();
            if let Err(error) = self.write_config(source, config, target) {
                self.sources[source.get() as usize] = SourceState::Unconfigured(original);
                for &(source, ..) in &plan.0[..position] {
                    self.invalidate_config(source, self.sources[source.get() as usize].config());
                }
                return Err(error);
            }
        }
        for &(source, config, _) in &plan.0 {
            let index = source.get() as usize;
            self.owners[index].guest = GuestSource::Active;
            self.sources[index] = SourceState::Enabled(config);
        }
        guest_mmio_fence();
        for &(source, ..) in &plan.0 {
            self.registers
                .set_enabled(source, true)
                .expect("configured APLIC source");
        }
        guest_mmio_fence();
        Ok(())
    }

    /// Consume an MSI already in flight when the guest source was masked.
    pub(crate) fn consume_masked_msi(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        match self.owners[index].guest {
            GuestSource::Deferred => {
                // A claimed edge cannot be resampled. Restore the APLIC pending
                // bit while masked, coalescing with edges already latched there.
                // The same lock serializes this write with EOI and retirement.
                if !self.sources[index].config().mode.is_level() {
                    self.registers
                        .set_pending(source)
                        .expect("configured APLIC source");
                    guest_mmio_fence();
                }
                true
            }
            GuestSource::Retired { .. } => true,
            GuestSource::Free | GuestSource::Active => false,
        }
    }

    pub(crate) fn defer_guest(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        // claim_current filters MSIs received after retirement. A claim here
        // may already have left the IMSIC before stop acquired the lock.
        if let GuestSource::Retired { deferred } = &mut self.owners[index].guest {
            return !core::mem::replace(deferred, true);
        }
        if self.owners[index].guest != GuestSource::Active {
            return false;
        }
        self.disable(source);
        guest_mmio_fence();
        self.owners[index].guest = GuestSource::Deferred;
        true
    }

    pub(crate) fn finish_guest(&mut self, source: AplicSource) -> bool {
        let index = source.get() as usize;
        match self.owners[index].guest {
            GuestSource::Retired { deferred: true } => {
                self.owners[index].guest = GuestSource::Retired { deferred: false };
            }
            GuestSource::Deferred => {
                let config = self.sources[index].config();
                self.resample_level(source, config.mode)
                    .expect("configured APLIC source");
                self.owners[index].guest = GuestSource::Active;
                self.sources[index] = SourceState::Enabled(config);
                guest_mmio_fence();
                self.registers
                    .set_enabled(source, true)
                    .expect("configured APLIC source");
                guest_mmio_fence();
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn retire_guest(&mut self, source: AplicSource) -> Result<(), IrqError> {
        let index = source.get() as usize;
        let deferred = match self.owners[index].guest {
            GuestSource::Active => false,
            GuestSource::Deferred => true,
            GuestSource::Retired { .. } => return Ok(()),
            GuestSource::Free => return Err(IrqError::Busy),
        };
        self.disable(source);
        guest_mmio_fence();
        self.owners[index].guest = GuestSource::Retired { deferred };
        Ok(())
    }
}

fn source_mode(trigger: Trigger) -> Result<SourceMode, IrqError> {
    match trigger {
        Trigger::EdgeRising => Ok(SourceMode::EdgeRising),
        Trigger::EdgeFailling => Ok(SourceMode::EdgeFalling),
        Trigger::LevelHigh => Ok(SourceMode::LevelHigh),
        Trigger::LevelLow => Ok(SourceMode::LevelLow),
        Trigger::EdgeBoth => Err(IrqError::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use super::*;

    const WINDOW_WORDS: usize = 0x4000 / 4;
    const SETIENUM: usize = 0x1edc / 4;
    const CLRIENUM: usize = 0x1fdc / 4;
    const SETIPNUM: usize = 0x2000 / 4;
    const TARGET_1: usize = 0x3004 / 4;
    const MARKER: u32 = 0xfeed_beef;
    const CPU_1: IrqAffinity = IrqAffinity::Fixed { cpu_id: 1 };

    fn files() -> ImsicTopology {
        ImsicTopology {
            num_ids: 63,
            target_by_cpu: vec![5, 2],
        }
    }

    fn registers(window: &mut [u32; WINDOW_WORDS]) -> Aplic<'_> {
        let base = NonNull::from(window).cast();
        // SAFETY: the backing array is aligned and exclusively borrowed for
        // the full lifetime of the register capability.
        unsafe { Aplic::new(base, 0x4000, 80) }.unwrap()
    }

    #[test]
    fn reserves_only_the_common_aplic_and_imsic_range() {
        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(7), 80, &files);
        let last = routes.checked_source(HwIrq(63)).unwrap();
        let identity = ImsicIdentity::new(63).unwrap();
        assert_eq!(routes.identity_for(last), Ok(identity));
        assert_eq!(routes.source_for(identity), Some(last));
        assert_eq!(routes.irq_id(last), IrqId::new(IrqDomainId(7), HwIrq(63)));
        assert_ne!(routes.irq_id(last), IrqId::new(IrqDomainId(8), HwIrq(63)));
        assert_eq!(routes.checked_source(HwIrq(0)), Err(IrqError::InvalidIrq));
        assert_eq!(routes.checked_source(HwIrq(64)), Err(IrqError::InvalidIrq));
        assert_eq!(routes.source_for(ImsicIdentity::new(64).unwrap()), None);
    }

    #[test]
    fn edge_configuration_and_target_stay_fixed_after_first_enable() {
        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(7), 80, &files);
        let source = routes.checked_source(HwIrq(1)).unwrap();
        let mut configured = [MARKER; WINDOW_WORDS];
        let mut already_enabled = [MARKER; WINDOW_WORDS];
        let mut masked = [MARKER; WINDOW_WORDS];
        let mut rearmed = [MARKER; WINDOW_WORDS];
        {
            let mut state = AplicState::new(registers(&mut configured), routes.usable_sources);
            state.disable(source);
            state
                .configure(&routes, source, Some(Trigger::EdgeRising))
                .unwrap();
            state.set_affinity(&routes, source, CPU_1).unwrap();
            assert_eq!(state.enable_target_cpu(source), Some(1));
            state.enable(&routes, source).unwrap();
            // Swap the exclusive test window so each subsequent group of
            // operations leaves a distinct register-write witness.
            state.registers = registers(&mut already_enabled);
            assert_eq!(state.enable_target_cpu(source), None);
            state.enable(&routes, source).unwrap();
            state.configure(&routes, source, None).unwrap();
            assert_eq!(
                state.set_affinity(&routes, source, IrqAffinity::Any),
                Err(IrqError::Busy)
            );
            assert_eq!(
                state.configure(&routes, source, Some(Trigger::LevelHigh)),
                Err(IrqError::Busy)
            );
            state.complete(source);
            state.disable(source);

            state.registers = registers(&mut masked);
            state.disable(source);
            state.complete(source);
            state
                .configure(&routes, source, Some(Trigger::EdgeRising))
                .unwrap();
            state.set_affinity(&routes, source, CPU_1).unwrap();
            assert_eq!(
                state.set_affinity(&routes, source, IrqAffinity::Any),
                Err(IrqError::Busy)
            );
            assert_eq!(
                state.configure(&routes, source, Some(Trigger::EdgeFailling)),
                Err(IrqError::Busy)
            );

            state.registers = registers(&mut rearmed);
            state.enable(&routes, source).unwrap();
        }
        assert_eq!(configured[1], SourceMode::EdgeRising as u32);
        assert_eq!(configured[TARGET_1], (2 << 18) | 1);
        assert_eq!(configured[SETIENUM], 1);
        assert_eq!(configured[CLRIENUM], MARKER);
        assert_eq!(configured[SETIPNUM], MARKER);
        assert_eq!(already_enabled[CLRIENUM], 1);
        already_enabled[CLRIENUM] = MARKER;
        assert_eq!(already_enabled, [MARKER; WINDOW_WORDS]);
        assert_eq!(masked, [MARKER; WINDOW_WORDS]);
        assert_eq!(rearmed[SETIENUM], 1);
        rearmed[SETIENUM] = MARKER;
        assert_eq!(rearmed, [MARKER; WINDOW_WORDS]);
    }

    #[test]
    fn completion_resamples_a_masked_level_without_reenabling_it() {
        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(7), 80, &files);
        let source = routes.checked_source(HwIrq(1)).unwrap();
        let mut configured = [MARKER; WINDOW_WORDS];
        let mut completed = [MARKER; WINDOW_WORDS];
        {
            let mut state = AplicState::new(registers(&mut configured), routes.usable_sources);
            state.configure(&routes, source, None).unwrap();
            state.enable(&routes, source).unwrap();
            state.disable(source);
            state.registers = registers(&mut completed);
            state.complete(source);
        }
        assert_eq!(configured[1], SourceMode::LevelHigh as u32);
        assert_eq!(configured[TARGET_1], (5 << 18) | 1);
        assert_eq!(configured[CLRIENUM], 1);
        assert_eq!(completed[SETIPNUM], 1);
        completed[SETIPNUM] = MARKER;
        assert_eq!(completed, [MARKER; WINDOW_WORDS]);
    }

    #[test]
    fn enable_retries_the_intended_configuration_after_register_rejection() {
        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(5), 80, &files);
        let source = routes.checked_source(HwIrq(2)).unwrap();
        for previously_configured in [false, true] {
            let mut original = [0; WINDOW_WORDS];
            let mut rejected = [0; WINDOW_WORDS];
            let mut retried = [0; WINDOW_WORDS];
            {
                let mut state = AplicState::new(registers(&mut original), routes.usable_sources);
                if previously_configured {
                    state
                        .configure(&routes, source, Some(Trigger::LevelLow))
                        .unwrap();
                }
                let base = NonNull::from(&mut rejected).cast();
                // SAFETY: the aligned array exclusively backs the test registers.
                state.registers = unsafe { Aplic::new(base, 0x4000, 1) }.unwrap();
                // The route encodes EIID 2, but this register capability has one source.
                let result = if previously_configured {
                    state.set_affinity(&routes, source, CPU_1)
                } else {
                    state.configure(&routes, source, Some(Trigger::LevelLow))
                };
                assert_eq!(result, Err(IrqError::Controller));
                assert_eq!(state.enable(&routes, source), Err(IrqError::Controller));
                state.registers = registers(&mut retried);
                state.enable(&routes, source).unwrap();
            }
            assert_eq!(rejected[SETIENUM], 0);
            assert_eq!(retried[2], SourceMode::LevelLow as u32);
            assert_eq!(retried[TARGET_1 + 1], (5 << 18) | 2);
            assert_eq!(retried[SETIENUM], 2);
        }
    }
}
