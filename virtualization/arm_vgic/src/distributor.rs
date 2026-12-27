//! Shared GICv3 Distributor state.

use alloc::vec::Vec;
use core::{
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::{RawSpinLock, RawSpinLockIrqSaveGuard};
use axvm_types::AccessWidth;

use crate::{
    GicAffinity, GicV3SpiOwnership, GicVcpuId, IntId, InterruptRecord, InterruptState, Priority,
    RegisterRegion, SpiId, TriggerMode, VgicError, VgicResult,
    controller::{ControllerConfig as GicV3Config, SpiBacking},
    register::{
        GICD_CTLR, GICD_ICACTIVER, GICD_ICENABLER, GICD_ICFGR, GICD_ICPENDR, GICD_IGROUPR,
        GICD_IIDR, GICD_IPRIORITYR, GICD_IROUTER, GICD_ISACTIVER, GICD_ISENABLER, GICD_ISPENDR,
        GICD_TYPER, GicComponent, component_id,
    },
};

/// A shared SPI has one architectural record. Routing changes and LR fold
/// both use this record, even when its configured target and owner differ.
pub(crate) struct IrqRecord {
    interrupt: InterruptRecord,
    explicitly_owned: bool,
    fixed_route: bool,
    pub(crate) delivery_owner: Option<GicVcpuId>,
    pub(crate) backing: Option<SpiBacking>,
    pub(crate) releasing: bool,
}

impl Deref for IrqRecord {
    type Target = InterruptRecord;

    fn deref(&self) -> &Self::Target {
        &self.interrupt
    }
}

impl DerefMut for IrqRecord {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.interrupt
    }
}

pub(crate) struct DistributorState {
    enabled: AtomicBool,
    interrupts: Vec<RawSpinLock<IrqRecord>>,
}

impl DistributorState {
    pub(crate) fn new(spi_count: usize) -> VgicResult<Self> {
        let mut interrupts = Vec::with_capacity(spi_count);
        for index in 0..spi_count {
            let raw = 32 + index as u32;
            interrupts.push(RawSpinLock::new_initialized(IrqRecord {
                interrupt: InterruptRecord::new(IntId::Spi(SpiId::new(raw)?), TriggerMode::Level),
                explicitly_owned: false,
                fixed_route: false,
                delivery_owner: None,
                backing: None,
                releasing: false,
            }));
        }
        Ok(Self {
            enabled: AtomicBool::new(false),
            interrupts,
        })
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn set_enabled_for_rollback(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub(crate) fn interrupt(
        &self,
        spi: SpiId,
    ) -> VgicResult<RawSpinLockIrqSaveGuard<'_, IrqRecord>> {
        self.interrupts
            .get((spi.raw() - 32) as usize)
            .map(RawSpinLock::lock_irqsave)
            .ok_or(VgicError::InvalidIntId { raw: spi.raw() })
    }

    pub(crate) fn backing(&self, spi: SpiId) -> Option<SpiBacking> {
        self.interrupt(spi).ok().and_then(|record| record.backing)
    }

    /// Visits configured records in INTID order. Only control-plane callers
    /// enumerate all bindings. The data plane addresses a single SPI directly.
    pub(crate) fn bindings(&self) -> impl Iterator<Item = (SpiId, SpiBacking)> + '_ {
        self.interrupts.iter().filter_map(|slot| {
            let record = slot.lock_irqsave();
            let IntId::Spi(spi) = record.intid() else {
                unreachable!("Distributor slots always contain SPIs");
            };
            Some((spi, record.backing?))
        })
    }

    pub(crate) fn set_releasing(&self, spi: SpiId, releasing: bool) -> VgicResult<bool> {
        let mut record = self.interrupt(spi)?;
        let changed = record.releasing != releasing;
        record.releasing = releasing;
        Ok(changed)
    }

    pub(crate) fn set_trigger(&self, spi: SpiId, trigger: TriggerMode) -> VgicResult {
        self.interrupt(spi)?.set_trigger(trigger);
        Ok(())
    }

    pub(crate) fn set_cpu_target_mask(&self, spi: SpiId, mask: u8) -> VgicResult {
        let mut record = self.interrupt(spi)?;
        if !record.fixed_route {
            record.set_cpu_target_mask(mask);
        }
        Ok(())
    }

    pub(crate) fn cpu_target_mask(&self, spi: SpiId) -> VgicResult<u8> {
        Ok(self.interrupt(spi)?.cpu_target_mask().unwrap_or(1))
    }

    pub(crate) fn claim_software_spi(&self, spi: SpiId) -> VgicResult {
        self.claim_spi(spi, None)
    }

    pub(crate) fn claim_physical_spi(&self, spi: SpiId, route: GicAffinity) -> VgicResult {
        self.claim_spi(spi, Some(route))
    }

    fn claim_spi(&self, spi: SpiId, fixed_route: Option<GicAffinity>) -> VgicResult {
        let mut record = self.interrupt(spi)?;
        if record.explicitly_owned {
            return Err(VgicError::NativeState {
                operation: "claim GICv3 SPI",
                vcpu: None,
                intid: Some(IntId::Spi(spi)),
                reason: "the SPI is already guest-owned",
                kind: crate::StateErrorKind::ResourceBusy,
                detail: crate::NativeStateDetail::None,
            });
        }
        record.explicitly_owned = true;
        record.fixed_route = fixed_route.is_some();
        if let Some(route) = fixed_route {
            record.set_route(route);
        }
        Ok(())
    }

    pub(crate) fn release_spi_claim(&self, spi: SpiId) -> VgicResult {
        let mut record = self.interrupt(spi)?;
        record.explicitly_owned = false;
        record.fixed_route = false;
        record.delivery_owner = None;
        record.backing = None;
        record.releasing = false;
        record.clear_route();
        record.set_trigger(TriggerMode::Level);
        Ok(())
    }

    pub(crate) fn state(&self, spi: SpiId) -> VgicResult<InterruptState> {
        Ok(self.interrupt(spi)?.state())
    }

    pub(crate) fn read(
        &self,
        offset: u64,
        width: AccessWidth,
        config: &GicV3Config,
    ) -> VgicResult<u64> {
        validate_access(offset, width, config, "read")?;
        if let Some(value) = component_id(offset, GicComponent::Distributor) {
            require_width(offset, width, AccessWidth::Dword, "read")?;
            return Ok(value);
        }
        match offset {
            GICD_CTLR => {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                Ok((self.enabled() as u64) << 1 | 1 << 4)
            }
            GICD_TYPER => {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                let interrupt_lines = config.spi_limit().div_ceil(32);
                let lpi_support = u64::from(config.exposes_guest_lpis()) << 17;
                let largest_intid = config
                    .its()
                    .map_or(config.spi_limit() - 1, |_| config.lpi_limit());
                let interrupt_id_bits = (u32::BITS - largest_intid.leading_zeros()).max(16);
                Ok((interrupt_lines.saturating_sub(1) as u64)
                    | lpi_support
                    | (u64::from(interrupt_id_bits - 1) << 19)
                    | (u64::from(config.affinity_level_3()) << 24)
                    | (u64::from(config.range_selector()) << 26))
            }
            GICD_IIDR => {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                Ok(0x43b)
            }
            _ if word_index(offset, GICD_IGROUPR, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                self.read_owned_flags(offset, GICD_IGROUPR, config)
            }
            _ if word_index(offset, GICD_ISENABLER, 32).is_some()
                || word_index(offset, GICD_ICENABLER, 32).is_some() =>
            {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                self.read_flags(offset, GICD_ISENABLER, config, |interrupt| {
                    interrupt.enabled()
                })
            }
            _ if word_index(offset, GICD_ISPENDR, 32).is_some()
                || word_index(offset, GICD_ICPENDR, 32).is_some() =>
            {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                self.read_flags(offset, GICD_ISPENDR, config, |interrupt| {
                    interrupt.pending()
                })
            }
            _ if word_index(offset, GICD_ISACTIVER, 32).is_some()
                || word_index(offset, GICD_ICACTIVER, 32).is_some() =>
            {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                self.read_flags(offset, GICD_ISACTIVER, config, |interrupt| {
                    interrupt.active()
                })
            }
            _ if (GICD_IPRIORITYR..GICD_IPRIORITYR + 1020).contains(&offset) => {
                self.read_priorities(offset, width, config)
            }
            _ if word_index(offset, GICD_ICFGR, 64).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "read")?;
                self.read_configuration(offset, config)
            }
            _ if (GICD_IROUTER..GICD_IROUTER + 1020 * 8).contains(&offset) => {
                require_width(offset, width, AccessWidth::Qword, "read")?;
                let raw = ((offset - GICD_IROUTER) / 8) as u32;
                if raw < 32 || raw >= config.spi_limit() {
                    Ok(0)
                } else {
                    let spi = SpiId::new(raw)?;
                    if !self.guest_owns_spi(spi, config)? {
                        Ok(0)
                    } else {
                        Ok(self.interrupt(spi)?.route().map_or(0, GicAffinity::mpidr))
                    }
                }
            }
            _ => Ok(0),
        }
    }

    pub(crate) fn write(
        &self,
        offset: u64,
        width: AccessWidth,
        value: u64,
        config: &GicV3Config,
        candidates: &mut Vec<SpiId>,
    ) -> VgicResult<()> {
        candidates.clear();
        validate_access(offset, width, config, "write")?;
        if component_id(offset, GicComponent::Distributor).is_some() {
            require_width(offset, width, AccessWidth::Dword, "write")?;
            return Ok(());
        }
        match offset {
            GICD_CTLR => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                let enabled = value & (1 << 1) != 0;
                self.enabled.store(enabled, Ordering::Release);
                if enabled {
                    candidates.extend(self.interrupts.iter().filter_map(|record| {
                        let record = record.lock_irqsave();
                        if record.deliverable()
                            && let IntId::Spi(spi) = record.intid()
                        {
                            Some(spi)
                        } else {
                            None
                        }
                    }));
                }
            }
            _ if word_index(offset, GICD_ISENABLER, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ISENABLER,
                    value,
                    config,
                    candidates,
                    |interrupt| interrupt.set_enabled(true),
                )?;
            }
            _ if word_index(offset, GICD_ICENABLER, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ICENABLER,
                    value,
                    config,
                    candidates,
                    |interrupt| interrupt.set_enabled(false),
                )?;
            }
            _ if word_index(offset, GICD_ISPENDR, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ISPENDR,
                    value,
                    config,
                    candidates,
                    |interrupt| interrupt.set_pending(true),
                )?;
            }
            _ if word_index(offset, GICD_ICPENDR, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ICPENDR,
                    value,
                    config,
                    candidates,
                    |interrupt| interrupt.set_pending(false),
                )?;
            }
            _ if word_index(offset, GICD_ISACTIVER, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ISACTIVER,
                    value,
                    config,
                    candidates,
                    |interrupt| interrupt.set_active(true),
                )?;
            }
            _ if word_index(offset, GICD_ICACTIVER, 32).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_flags(
                    offset,
                    GICD_ICACTIVER,
                    value,
                    config,
                    candidates,
                    InterruptRecord::complete,
                )?;
            }
            _ if (GICD_IPRIORITYR..GICD_IPRIORITYR + 1020).contains(&offset) => {
                self.write_priorities(offset, width, value, config, candidates)?;
            }
            _ if word_index(offset, GICD_ICFGR, 64).is_some() => {
                require_width(offset, width, AccessWidth::Dword, "write")?;
                self.write_configuration(offset, value, config)?;
            }
            _ if (GICD_IROUTER..GICD_IROUTER + 1020 * 8).contains(&offset) => {
                require_width(offset, width, AccessWidth::Qword, "write")?;
                let raw = ((offset - GICD_IROUTER) / 8) as u32;
                if raw >= 32 && raw < config.spi_limit() {
                    let spi = SpiId::new(raw)?;
                    if !self.guest_owns_spi(spi, config)? {
                        return Ok(());
                    }
                    let mut record = self.interrupt(spi)?;
                    if !record.fixed_route {
                        record.set_route(GicAffinity::from_mpidr(value));
                        candidates.push(spi);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn read_flags(
        &self,
        offset: u64,
        canonical_base: u64,
        config: &GicV3Config,
        predicate: impl Fn(&InterruptRecord) -> bool,
    ) -> VgicResult<u64> {
        let index = ((offset - canonical_base) % 0x80) / 4;
        let mut value = 0u64;
        for bit in 0..32u32 {
            let raw = index as u32 * 32 + bit;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config).unwrap_or(false)
                && self.interrupt(spi).is_ok_and(|record| predicate(&record))
            {
                value |= 1 << bit;
            }
        }
        Ok(value)
    }

    fn write_flags(
        &self,
        offset: u64,
        canonical_base: u64,
        value: u64,
        config: &GicV3Config,
        candidates: &mut Vec<SpiId>,
        mut update: impl FnMut(&mut InterruptRecord),
    ) -> VgicResult<()> {
        let index = ((offset - canonical_base) % 0x80) / 4;
        for bit in 0..32u32 {
            if value & (1 << bit) == 0 {
                continue;
            }
            let raw = index as u32 * 32 + bit;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config)?
                && let Ok(mut interrupt) = self.interrupt(spi)
            {
                update(&mut interrupt);
                candidates.push(spi);
            }
        }
        Ok(())
    }

    fn read_priorities(
        &self,
        offset: u64,
        width: AccessWidth,
        config: &GicV3Config,
    ) -> VgicResult<u64> {
        let mut value = 0;
        for byte in 0..width.size() {
            let raw = (offset - GICD_IPRIORITYR) as u32 + byte as u32;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config)?
                && let Ok(interrupt) = self.interrupt(spi)
            {
                value |= (interrupt.priority().raw() as u64) << (byte * 8);
            }
        }
        Ok(value)
    }

    fn write_priorities(
        &self,
        offset: u64,
        width: AccessWidth,
        value: u64,
        config: &GicV3Config,
        candidates: &mut Vec<SpiId>,
    ) -> VgicResult {
        for byte in 0..width.size() {
            let raw = (offset - GICD_IPRIORITYR) as u32 + byte as u32;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config)?
                && let Ok(mut interrupt) = self.interrupt(spi)
            {
                interrupt.set_priority(Priority::new((value >> (byte * 8)) as u8));
                candidates.push(spi);
            }
        }
        Ok(())
    }

    fn read_configuration(&self, offset: u64, config: &GicV3Config) -> VgicResult<u64> {
        let index = (offset - GICD_ICFGR) / 4;
        let mut value = 0;
        for entry in 0..16u32 {
            let raw = index as u32 * 16 + entry;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config)?
                && self
                    .interrupt(spi)
                    .is_ok_and(|interrupt| interrupt.trigger() == TriggerMode::Edge)
            {
                value |= 0b10 << (entry * 2);
            }
        }
        Ok(value)
    }

    fn write_configuration(&self, offset: u64, value: u64, config: &GicV3Config) -> VgicResult {
        let index = (offset - GICD_ICFGR) / 4;
        for entry in 0..16u32 {
            let raw = index as u32 * 16 + entry;
            if raw >= 32
                && let Ok(spi) = SpiId::new(raw)
                && self.guest_owns_spi(spi, config)?
                && let Ok(mut interrupt) = self.interrupt(spi)
            {
                let trigger = if value & (0b10 << (entry * 2)) != 0 {
                    TriggerMode::Edge
                } else {
                    TriggerMode::Level
                };
                interrupt.set_trigger(trigger);
            }
        }
        Ok(())
    }

    fn read_owned_flags(
        &self,
        offset: u64,
        canonical_base: u64,
        config: &GicV3Config,
    ) -> VgicResult<u64> {
        self.read_flags(offset, canonical_base, config, |_| true)
    }

    fn guest_owns_spi(&self, spi: SpiId, config: &GicV3Config) -> VgicResult<bool> {
        if config.spi_ownership() == GicV3SpiOwnership::AllGuestOwned {
            return Ok(true);
        }
        Ok(self.interrupt(spi)?.explicitly_owned)
    }
}

fn word_index(offset: u64, base: u64, count: u64) -> Option<u64> {
    (offset >= base && offset < base + count * 4 && offset.is_multiple_of(4))
        .then_some((offset - base) / 4)
}

fn validate_access(
    offset: u64,
    width: AccessWidth,
    config: &GicV3Config,
    operation: &'static str,
) -> VgicResult {
    if offset
        .checked_add(width.size() as u64)
        .is_none_or(|end| end > config.distributor_size())
        || !offset.is_multiple_of(width.size() as u64)
    {
        return Err(VgicError::InvalidAccess {
            region: RegisterRegion::Distributor,
            operation,
            offset,
            width,
            reason: "access is unaligned or outside the Distributor frame",
        });
    }
    Ok(())
}

fn require_width(
    offset: u64,
    actual: AccessWidth,
    expected: AccessWidth,
    operation: &'static str,
) -> VgicResult {
    if actual != expected {
        return Err(VgicError::InvalidAccess {
            region: RegisterRegion::Distributor,
            operation,
            offset,
            width: actual,
            reason: crate::width_requirement(expected),
        });
    }
    Ok(())
}
