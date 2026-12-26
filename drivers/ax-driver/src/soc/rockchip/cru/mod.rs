use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

use ax_sync::{RawSpinLock, RawSpinLockGuard};
use mmio_api::MmioRaw;
use rdrive::{DriverGeneric, KError, probe::OnProbeError};
use rockchip_soc::{
    ClkId, ClockAssignmentProtection, ClockMmioWriteProtection, ClockOp, Cru, ResetOp, RstId,
};

mod rk3568;
mod rk3576;
mod rk3588;

type SharedCru = Arc<RawSpinLock<Cru>>;

/// Maps the CRU window the driver keeps for its own bounded register access.
///
/// The returned handle carries the mapped physical base and size, so every
/// access can be checked against the extent this owner actually mapped.
fn iomap_window(addr: usize, size: usize) -> Result<MmioRaw, OnProbeError> {
    axklib::mmio::ioremap_raw(addr.into(), size)
        .map_err(|error| OnProbeError::Other(alloc::format!("{error:?}").into()))
}

/// Serializes every access to one CRU register block.
///
/// Probe-time and runtime callers share the same lock, including guest traps
/// that contend with `get_rate`/`set_rate`/reset, so the acquisition has to
/// keep the current CPU from being preempted while it spins rather than assume
/// discovery-time exclusion. No CRU caller runs in hard IRQ context: the clock
/// and reset users are probe or task paths, and the bounded PLL lock wait only
/// spins on a register, so a preemption-disabling guard is the narrowest one
/// that covers all of them.
fn lock_cru(cru: &SharedCru) -> RawSpinLockGuard<'_, Cru> {
    cru.lock()
}

/// Provider-owned register access to the CRU window the probe mapped.
///
/// The window is the probe's own `MmioRaw`, so its physical base and size are
/// the owner mapping itself instead of a description. Every access re-checks
/// that extent and the effective address alignment, then runs under the CRU
/// lock that also serializes the host clock operations.
struct CruWindowAccess {
    window: Arc<MmioRaw>,
    inner: SharedCru,
}

impl rdif_clk::OwnedMmioWindow for CruWindowAccess {
    fn base(&self) -> usize {
        self.window.phys_addr().as_usize()
    }

    fn length(&self) -> usize {
        self.window.size()
    }

    fn read(&self, offset: usize, width: rdif_clk::RegisterWidth) -> Result<u64, KError> {
        checked_window_access(&self.window, offset, width)?;
        let _cru = lock_cru(&self.inner);
        // One typed access per width, so the volatile dereference and the
        // checked width always describe the same transfer size.
        Ok(match width {
            rdif_clk::RegisterWidth::Byte => u64::from(self.window.read::<u8>(offset)),
            rdif_clk::RegisterWidth::Word => u64::from(self.window.read::<u16>(offset)),
            rdif_clk::RegisterWidth::Dword => u64::from(self.window.read::<u32>(offset)),
            rdif_clk::RegisterWidth::Qword => self.window.read::<u64>(offset),
        })
    }

    fn write(
        &self,
        offset: usize,
        width: rdif_clk::RegisterWidth,
        value: u64,
    ) -> Result<(), KError> {
        checked_window_access(&self.window, offset, width)?;
        let _cru = lock_cru(&self.inner);
        match width {
            rdif_clk::RegisterWidth::Byte => self.window.write(offset, value as u8),
            rdif_clk::RegisterWidth::Word => self.window.write(offset, value as u16),
            rdif_clk::RegisterWidth::Dword => self.window.write(offset, value as u32),
            rdif_clk::RegisterWidth::Qword => self.window.write(offset, value),
        }
        Ok(())
    }
}

fn checked_window_access(
    window: &MmioRaw,
    offset: usize,
    width: rdif_clk::RegisterWidth,
) -> Result<(), KError> {
    let size = width.size();
    let end = offset.checked_add(size).ok_or(KError::BadAddr(offset))?;
    if end > window.size() {
        return Err(KError::BadAddr(offset));
    }
    // `offset` alone is not enough: the mapped window base decides whether the
    // effective address is naturally aligned for this width.
    let effective = (window.as_ptr() as usize)
        .checked_add(offset)
        .ok_or(KError::BadAddr(offset))?;
    if !effective.is_multiple_of(size) {
        return Err(KError::BadAddr(offset));
    }
    Ok(())
}

pub struct ClkDrv {
    name: &'static str,
    inner: SharedCru,
    /// The CRU window the probe mapped; `Cru` keeps the derived pointer.
    window: Arc<MmioRaw>,
}

impl ClkDrv {
    pub fn new(name: &'static str, cru: SharedCru, window: MmioRaw) -> Self {
        Self {
            name,
            inner: cru,
            window: Arc::new(window),
        }
    }
}

pub struct ResetDrv {
    name: &'static str,
    inner: SharedCru,
}

impl ResetDrv {
    pub fn new(name: &'static str, cru: SharedCru) -> Self {
        Self { name, inner: cru }
    }
}

impl DriverGeneric for ResetDrv {
    fn name(&self) -> &str {
        self.name
    }
}

unsafe impl Send for ClkDrv {}
unsafe impl Send for ResetDrv {}

impl DriverGeneric for ClkDrv {
    fn name(&self) -> &str {
        self.name
    }
}

impl rdif_clk::Interface for ClkDrv {
    fn perper_enable(&mut self) {}

    fn enable(&mut self, id: rdif_clk::ClockId) -> Result<(), KError> {
        lock_cru(&self.inner)
            .clk_enable(clock_id(id))
            .map_err(|_| KError::InvalidArg { name: "clock_id" })
    }

    fn get_rate(&self, id: rdif_clk::ClockId) -> Result<u64, KError> {
        lock_cru(&self.inner)
            .clk_get_rate(clock_id(id))
            .map_err(|_| KError::InvalidArg { name: "clock_id" })
    }

    fn set_rate(&mut self, id: rdif_clk::ClockId, rate: u64) -> Result<(), KError> {
        lock_cru(&self.inner)
            .clk_set_rate(clock_id(id), rate)
            .map_err(|_| KError::InvalidArg { name: "clock_id" })?;
        Ok(())
    }

    fn assignment_mmio_write_protection(
        &self,
        id: rdif_clk::ClockId,
    ) -> Option<Vec<rdif_clk::ClockMmioWriteProtection>> {
        lock_cru(&self.inner)
            .assignment_mmio_write_protection(clock_id(id))
            .map(|protections| {
                protections
                    .into_iter()
                    .map(clock_mmio_write_protection)
                    .collect()
            })
    }

    fn assignment_mmio_window(
        &self,
        ids: &[rdif_clk::ClockId],
        requested: Range<usize>,
    ) -> Option<rdif_clk::SharedWindowGrant> {
        let mut protections = Vec::new();
        {
            let cru = lock_cru(&self.inner);
            for id in ids {
                protections.extend(
                    cru.assignment_mmio_write_protection(clock_id(*id))?
                        .into_iter()
                        .map(clock_mmio_write_protection),
                );
            }
        }
        if protections.is_empty() {
            return Some(rdif_clk::SharedWindowGrant::Unmediated);
        }

        let window = Arc::new(CruWindowAccess {
            window: Arc::clone(&self.window),
            inner: Arc::clone(&self.inner),
        });
        rdif_clk::ClockMmioGrant::narrowed(window, requested, protections)
            .map(rdif_clk::SharedWindowGrant::Granted)
    }
}

impl rdif_reset::Interface for ResetDrv {
    fn assert(&mut self, id: rdif_reset::ResetId) -> Result<(), rdif_reset::ResetError> {
        lock_cru(&self.inner).reset_assert(reset_id(id));
        Ok(())
    }

    fn deassert(&mut self, id: rdif_reset::ResetId) -> Result<(), rdif_reset::ResetError> {
        lock_cru(&self.inner).reset_deassert(reset_id(id));
        Ok(())
    }
}

fn clock_id(id: rdif_clk::ClockId) -> ClkId {
    let id: usize = id.into();
    ClkId::from(id)
}

fn clock_mmio_write_protection(
    protection: ClockMmioWriteProtection,
) -> rdif_clk::ClockMmioWriteProtection {
    match protection {
        ClockMmioWriteProtection::Deny { offset, length } => {
            rdif_clk::ClockMmioWriteProtection::Deny { offset, length }
        }
        ClockMmioWriteProtection::MaskedWrite32 {
            offset,
            value_mask,
            write_enable_mask,
        } => rdif_clk::ClockMmioWriteProtection::MaskedWrite32 {
            offset,
            value_mask,
            write_enable_mask,
        },
    }
}

fn reset_id(id: rdif_reset::ResetId) -> RstId {
    RstId::from(id.raw())
}
