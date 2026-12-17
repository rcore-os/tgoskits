//! Stable shared LPI records referenced by the prepared delivery slots.

use alloc::sync::Arc;

use ax_sync::RawSpinLock;

use crate::{GicVcpuId, IntId, InterruptRecord, LpiId, TriggerMode};

pub(crate) type LpiSlot = (LpiId, Arc<RawSpinLock<LpiRecord>>);

pub(crate) struct LpiRecord {
    pub(crate) interrupt: InterruptRecord,
    pub(crate) target: GicVcpuId,
    pub(crate) owner: Option<GicVcpuId>,
}

impl LpiRecord {
    pub(crate) fn new(lpi: LpiId, target: GicVcpuId) -> Self {
        let mut interrupt = InterruptRecord::new(IntId::Lpi(lpi), TriggerMode::Edge);
        // EnableLPIs is a Redistributor gate, independent of this record.
        interrupt.set_enabled(true);
        Self {
            interrupt,
            target,
            owner: None,
        }
    }
}
