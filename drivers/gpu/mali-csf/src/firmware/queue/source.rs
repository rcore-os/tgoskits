//! Read a complete, tightly packed linear GBM front through the display
//! shader. Never scan out the application's pages, nor map them writable.

use alloc::vec::Vec;
use core::num::NonZeroUsize;

use dma_api::{DmaAccessId, DmaAccessPool, DmaError, DmaMapping};

use super::{
    BootError, ContiguousArray, DeviceDma, DmaDirection, PAGE,
    frame::{READ, SRC, TABLE_SPAN},
    table,
};

/// A second AS1 root. Its code, uniforms and outputs are the same immutable
/// mappings as the private root. Only the read-only source leaves differ.
pub(super) struct Source {
    tables: Vec<ContiguousArray<u64>>,
    access: DmaAccessPool,
    active: Option<DmaAccessId>,
    bytes: usize,
}

impl Source {
    pub(super) fn new(
        dma: &DeviceDma,
        original: &ContiguousArray<u64>,
        bytes: usize,
    ) -> Result<Self, BootError> {
        let count = bytes.div_ceil(TABLE_SPAN);
        let mut tables = Vec::new();
        tables
            .try_reserve_exact(3 + count)
            .map_err(|_| BootError::Dma(DmaError::NoMemory))?;
        for _ in 0..3 + count {
            tables.push(table(dma)?);
        }
        for level in 0..2 {
            let addr = tables[level + 1].dma_addr().as_u64();
            tables[level].set_cpu(0, addr | 0x403);
        }
        // The original L2 is still CPU-owned during boot. Do not read any
        // table back after making it visible to the running stream.
        for (i, entry) in original.as_slice_cpu().iter().copied().enumerate() {
            if entry != 0 {
                tables[2].set_cpu(i, entry);
            }
        }
        for i in 0..count {
            let addr = tables[i + 3].dma_addr().as_u64();
            tables[2].set_cpu(SRC / TABLE_SPAN + i, addr | 0x403);
        }
        for level in &tables[..3] {
            level.prepare_for_device(0..PAGE);
        }
        let access = DmaAccessPool::new(dma.clone(), NonZeroUsize::MIN).map_err(BootError::Dma)?;
        Ok(Self {
            tables,
            access,
            active: None,
            bytes,
        })
    }

    /// Called with AS1 on its private root and no outstanding display job.
    pub(super) fn prepare(&mut self, mapping: &DmaMapping) -> Result<u64, BootError> {
        if self.active.is_some() || mapping.len().get() < self.bytes {
            return Err(BootError::InvalidJob);
        }
        let id = self
            .access
            .begin_access(mapping, DmaDirection::ToDevice)
            .map_err(BootError::Source)?;
        let base = match self.access.segments(&id) {
            Ok([segment])
                if segment.len.get() >= self.bytes
                    && segment.addr.as_u64().is_multiple_of(PAGE as u64)
                    && segment
                        .addr
                        .checked_add(self.bytes as u64)
                        .is_some_and(|end| end <= 1u64 << 32) =>
            {
                segment.addr.as_u64()
            }
            _ => {
                // SAFETY: No page has been published for this lease.
                unsafe { self.access.retire_after_stop(&id) }.map_err(BootError::Source)?;
                return Err(BootError::InvalidJob);
            }
        };
        self.active = Some(id);
        for (i, leaf) in self.tables[3..].iter_mut().enumerate() {
            let offset = i * TABLE_SPAN;
            let pages = (self.bytes - offset).min(TABLE_SPAN) / PAGE;
            for page in 0..pages {
                leaf.set_cpu(page, (base + (offset + page * PAGE) as u64) | READ);
            }
            leaf.prepare_for_device(0..PAGE);
        }
        Ok(self.tables[0].dma_addr().as_u64())
    }

    /// # Safety
    /// AS1 has finished every read and returned to the private root, or
    /// the GPU has acknowledged a full reset and all walks are idle.
    pub(super) unsafe fn retire(&mut self) -> Result<(), BootError> {
        if let Some(id) = self.active.as_ref() {
            // SAFETY: The caller confirmed retirement of this one root and
            // this access is the sole lease ever published in its leaves.
            unsafe { self.access.retire_after_stop(id) }.map_err(BootError::Source)?;
            self.active = None;
            for leaf in &self.tables[3..] {
                leaf.complete_for_cpu(0..PAGE);
            }
        }
        Ok(())
    }
}
