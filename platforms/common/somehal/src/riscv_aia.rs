//! Supervisor APLIC route ownership and source register transactions.
use alloc::{vec, vec::Vec};

use rdif_intc::Trigger;
use riscv_aia_driver::{Aplic, AplicSource, ImsicIdentity, MsiTarget, SourceMode};

use crate::irq::{HwIrq, IrqAffinity, IrqDomainId, IrqError, IrqId};

mod guest;
use guest::GuestSource;

pub(crate) struct ImsicTopology {
    pub(crate) num_ids: usize,
    pub(crate) target_by_cpu: crate::irq::endpoint::CpuEndpoints<u32>,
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

    pub(crate) fn reachable_cpus(&self, hwirq: HwIrq) -> Result<crate::irq::CpuMask, IrqError> {
        let source = self.checked_source(hwirq)?;
        crate::irq::CpuMask::try_from_cpus(
            self.topology
                .target_by_cpu
                .iter()
                .map(|(cpu, _)| crate::irq::CpuId(cpu))
                .filter(|&cpu| self.target(source, IrqAffinity::Fixed(cpu)).is_ok()),
        )
    }

    fn target(&self, source: AplicSource, affinity: IrqAffinity) -> Result<MsiTarget, IrqError> {
        let hart = self
            .topology
            .target_by_cpu
            .get(logical_cpu(affinity))
            .ok_or(IrqError::InvalidCpu)?;
        MsiTarget::new(*hart, self.identity_for(source)?).map_err(|_| IrqError::InvalidCpu)
    }
}

fn logical_cpu(affinity: IrqAffinity) -> usize {
    match affinity {
        IrqAffinity::Any => 0,
        IrqAffinity::Fixed(cpu) => cpu.0,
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
    // A rejected write invalidated a previously configured masked source.
    // Restoring its destination must also rebuild SOURCECFG before commit.
    RestorePending(SourceConfig),
    Configured(SourceConfig),
    Enabled(SourceConfig),
    // Masking cannot withdraw a message queued in the target IMSIC file.
    Masked(SourceConfig),
}

impl SourceState {
    fn config(self) -> SourceConfig {
        match self {
            Self::Unconfigured(config)
            | Self::RestorePending(config)
            | Self::Configured(config)
            | Self::Enabled(config)
            | Self::Masked(config) => config,
        }
    }
}

pub(crate) struct AplicState<'a> {
    registers: Aplic<'a>,
    sources: Vec<SourceState>,
    owners: Vec<GuestSource>,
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
            owners: vec![GuestSource::Free; usable_sources + 1],
        }
    }

    #[cfg(target_arch = "riscv64")]
    pub(crate) fn open_delivery(&mut self) {
        self.registers.enable_msi_domain();
    }

    pub(crate) fn reachable_cpus(
        &self,
        routes: &AplicMsiRoutes<'_>,
        hwirq: HwIrq,
    ) -> Result<crate::irq::CpuMask, IrqError> {
        let source = routes.checked_source(hwirq)?;
        self.check_host(source)?;
        match self.sources[source.get() as usize] {
            SourceState::Enabled(config) | SourceState::Masked(config) => {
                // Masking the APLIC cannot recall an outstanding IMSIC message.
                crate::irq::CpuMask::try_from_cpus([crate::irq::CpuId(logical_cpu(
                    config.affinity,
                ))])
            }
            SourceState::RestorePending(_) => Err(IrqError::Controller),
            _ => routes.reachable_cpus(hwirq),
        }
    }

    pub(crate) fn snapshot(&self, source: AplicSource) -> crate::irq::IrqLineState {
        let state = self.sources[source.get() as usize];
        crate::irq::IrqLineState {
            affinity: IrqAffinity::Fixed(crate::irq::CpuId(logical_cpu(state.config().affinity))),
            enabled: matches!(state, SourceState::Enabled(_)),
        }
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
        self.check_host(source)?;
        let index = source.get() as usize;
        let state = self.sources[index];
        let mut config = state.config();
        let mode = trigger.map(source_mode).transpose()?.unwrap_or(config.mode);
        let target = routes.target(source, config.affinity)?;
        match state {
            SourceState::Unconfigured(_) | SourceState::RestorePending(_) => {}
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
        self.check_host(source)?;
        let index = source.get() as usize;
        let state = self.sources[index];
        let target = routes.target(source, affinity)?;
        let mut config = state.config();
        if !matches!(state, SourceState::RestorePending(_))
            && logical_cpu(affinity) == logical_cpu(config.affinity)
        {
            return Ok(());
        }
        match state {
            SourceState::Unconfigured(_) => {
                config.affinity = affinity;
                self.sources[index] = SourceState::Unconfigured(config);
            }
            SourceState::RestorePending(_) => {
                config.affinity = affinity;
                self.write_config(source, config, target)?;
                self.sources[index] = SourceState::Configured(config);
            }
            SourceState::Configured(_) => {
                if self.registers.set_target(source, target).is_err() {
                    self.invalidate_config(source, config)?;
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
    ) -> Result<SourceMode, IrqError> {
        self.check_host(source)?;
        let index = source.get() as usize;
        let state = self.sources[index];
        let config = state.config();
        let target = routes.target(source, config.affinity)?;
        match state {
            SourceState::Enabled(_) => return Ok(config.mode),
            SourceState::Unconfigured(_) | SourceState::RestorePending(_) => {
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
        Ok(config.mode)
    }

    pub(crate) fn disable_host(&mut self, source: AplicSource) -> Result<(), IrqError> {
        self.check_host(source)?;
        self.disable(source);
        Ok(())
    }

    fn disable(&mut self, source: AplicSource) {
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
        if let Err(error) = self.program(source, config, target) {
            let retry = match self.sources[source.get() as usize] {
                SourceState::Unconfigured(_) => config,
                state => state.config(),
            };
            self.invalidate_config(source, retry)?;
            return Err(error);
        }
        Ok(())
    }

    fn program(
        &mut self,
        source: AplicSource,
        config: SourceConfig,
        target: MsiTarget,
    ) -> Result<(), IrqError> {
        // An inactive source ignores target writes (AIA 4.5.16). Verify
        // SOURCECFG while delivery for the source is still masked.
        self.registers
            .set_source_mode(source, config.mode)
            .and_then(|()| self.registers.set_target(source, target))
            .and_then(|()| self.resample_level(source, config.mode))
            .map_err(|error| match error {
                riscv_aia_driver::Error::SourceModeRejected => IrqError::Unsupported,
                _ => IrqError::Controller,
            })
    }

    fn invalidate_config(
        &mut self,
        source: AplicSource,
        retry: SourceConfig,
    ) -> Result<(), IrqError> {
        let reset = self.registers.set_source_mode(source, SourceMode::Inactive);
        let state = &mut self.sources[source.get() as usize];
        *state = match state {
            SourceState::Unconfigured(_) if reset.is_ok() => SourceState::Unconfigured(retry),
            _ => SourceState::RestorePending(retry),
        };
        reset.map_err(|_| IrqError::Controller)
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
        if matches!(
            self.owners[source.get() as usize],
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

pub(crate) fn source_mode(trigger: Trigger) -> Result<SourceMode, IrqError> {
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
    use crate::irq::CpuId;

    const WINDOW_WORDS: usize = 0x4000 / 4;
    const SETIENUM: usize = 0x1edc / 4;
    const CLRIENUM: usize = 0x1fdc / 4;
    const SETIPNUM: usize = 0x2000 / 4;
    const TARGET_1: usize = 0x3004 / 4;
    const MARKER: u32 = 0xfeed_beef;
    const CPU_1: IrqAffinity = IrqAffinity::Fixed(CpuId(1));

    fn files() -> ImsicTopology {
        ImsicTopology {
            num_ids: 63,
            target_by_cpu: crate::irq::build_cpu_endpoints(2, 0, [(0, 5), (1, 2)]).unwrap(),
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
        assert_eq!(
            routes.reachable_cpus(HwIrq(63)),
            Ok(crate::irq::CpuMask::first_n(2))
        );
        assert_eq!(routes.reachable_cpus(HwIrq(64)), Err(IrqError::InvalidIrq));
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

            assert_eq!(
                state.snapshot(source),
                crate::irq::IrqLineState {
                    affinity: CPU_1,
                    enabled: false,
                }
            );
            assert_eq!(
                state.reachable_cpus(&routes, HwIrq(1)),
                Ok(crate::irq::CpuMask::from_cpu(CpuId(1)))
            );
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
    fn guest_batch_retries_failed_deactivation_before_reuse() {
        use rdif_intc::IrqTranslation;

        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(5), 80, &files);
        let first = routes.checked_source(HwIrq(1)).unwrap();
        let second = routes.checked_source(HwIrq(2)).unwrap();
        let plan = routes
            .plan_guest(
                &[
                    IrqTranslation::with_trigger(routes.irq_id(first), Trigger::EdgeRising),
                    IrqTranslation::with_trigger(routes.irq_id(second), Trigger::LevelLow),
                ],
                1,
            )
            .unwrap();
        let mut failed = [MARKER; WINDOW_WORDS];
        let mut reset = [MARKER; WINDOW_WORDS];
        let mut armed = [MARKER; WINDOW_WORDS];
        let mut deferred = [MARKER; WINDOW_WORDS];
        let mut retired = [MARKER; WINDOW_WORDS];
        {
            let base = NonNull::from(&mut failed).cast();
            // SAFETY: this aligned array is the exclusive register window.
            // Its one-source capability rejects both programming and clearing
            // the second source of the otherwise valid two-source plan.
            let limited = unsafe { Aplic::new(base, 0x4000, 1) }.unwrap();
            let mut state = AplicState::new(limited, routes.usable_sources);
            assert_eq!(
                state.reserve_guest(first, || Err::<(), _>(IrqError::NoMemory)),
                Err(IrqError::NoMemory)
            );
            state.reserve_guest(first, || Ok(())).unwrap();
            state.reserve_guest(second, || Ok(())).unwrap();
            assert_eq!(state.activate_guest(&plan), Err(IrqError::Controller));
            assert_eq!(state.retire_guest(second), Err(IrqError::Controller));
            assert_eq!(state.release_guest(second, || Ok(())), Err(IrqError::Busy));
            assert_eq!(state.disable_host(second), Err(IrqError::Busy));
            state.retire_guest(first).unwrap();
            state.release_guest(first, || Ok(())).unwrap();

            state.registers = registers(&mut reset);
            state.retire_guest(second).unwrap();
            state.release_guest(second, || Ok(())).unwrap();
            state.registers = registers(&mut armed);
            state.reserve_guest(first, || Ok(())).unwrap();
            state.reserve_guest(second, || Ok(())).unwrap();
            state.activate_guest(&plan).unwrap();
            assert_eq!(state.disable_host(first), Err(IrqError::Busy));
            assert!(state.defer_guest(second));
            state.registers = registers(&mut deferred);
            assert!(state.finish_guest(second));
            assert!(!state.finish_guest(second));
            assert!(state.defer_guest(first));
            state.retire_guest(first).unwrap();
            state.registers = registers(&mut retired);
            assert!(state.consume_masked_msi(first));
            assert_eq!(
                state.release_guest(first, || panic!("claim still live")),
                Err(IrqError::Busy)
            );
            assert!(state.finish_guest(first));
            assert_eq!(
                state.release_guest(first, || Err(IrqError::Controller)),
                Err(IrqError::Controller)
            );
            state.release_guest(first, || Ok(())).unwrap();
            assert_eq!(state.check_guest(first), Err(IrqError::Busy));
            assert_eq!(state.enable(&routes, first), Err(IrqError::Busy));
            state.retire_guest(second).unwrap();
            state.release_guest(second, || Ok(())).unwrap();
        }
        assert_eq!(failed[1], SourceMode::Inactive as u32);
        assert_eq!(failed[SETIENUM], MARKER, "failed group exposed its prefix");
        assert_eq!(reset[2], SourceMode::Inactive as u32);
        assert_eq!(armed[2], SourceMode::LevelLow as u32);
        assert_eq!(armed[TARGET_1 + 1], (2 << 18) | 2);
        assert_eq!(deferred[SETIPNUM], 2, "EOI must resample the level");
        assert_eq!(deferred[SETIENUM], 2);
        assert_eq!(
            retired[SETIENUM], MARKER,
            "late EOI rearmed a retired source"
        );
    }

    #[test]
    fn enable_retries_the_intended_configuration_after_register_rejection() {
        let files = files();
        let routes = AplicMsiRoutes::new(IrqDomainId(5), 80, &files);
        let source = routes.checked_source(HwIrq(2)).unwrap();
        for previously_configured in [false, true] {
            let mut original = [0; WINDOW_WORDS];
            let mut rejected = [0; WINDOW_WORDS];
            let mut restored = [0; WINDOW_WORDS];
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
                if previously_configured {
                    // The failed target write invalidated SOURCECFG. A
                    // compensating write must rebuild this masked source now.
                    state.registers = registers(&mut restored);
                    state
                        .set_affinity(&routes, source, IrqAffinity::Any)
                        .unwrap();
                }
                state.registers = registers(&mut retried);
                state.enable(&routes, source).unwrap();
            }
            assert_eq!(rejected[SETIENUM], 0);
            let configuration = if previously_configured {
                &restored
            } else {
                &retried
            };
            assert_eq!(configuration[2], SourceMode::LevelLow as u32);
            assert_eq!(configuration[TARGET_1 + 1], (5 << 18) | 2);
            assert_eq!(restored[SETIENUM], 0);
            assert_eq!(retried[SETIENUM], 2);
        }
    }
}
