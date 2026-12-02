use alloc::vec::Vec;

use crate::{StarryError, StarryResult};

const MAX_EXTENTS: usize = 340;

/// One extent from an ID-map write transaction or a procfs report.
#[derive(Clone, Copy)]
pub(crate) struct IdMapExtent {
    pub(crate) inside: u32,
    pub(crate) outside: u32,
    pub(crate) count: u32,
}

impl IdMapExtent {
    fn end(start: u32, count: u32) -> StarryResult<u32> {
        if count == 0 {
            return Err(StarryError::InvalidInput);
        }
        start.checked_add(count).ok_or(StarryError::InvalidInput)
    }
    pub(crate) fn validate(extents: &[Self]) -> StarryResult<()> {
        if extents.is_empty() || extents.len() > MAX_EXTENTS {
            return Err(StarryError::InvalidInput);
        }
        for (index, extent) in extents.iter().enumerate() {
            let inside_end = Self::end(extent.inside, extent.count)?;
            let outside_end = Self::end(extent.outside, extent.count)?;
            for previous in &extents[..index] {
                if (extent.inside < previous.inside + previous.count
                    && previous.inside < inside_end)
                    || (extent.outside < previous.outside + previous.count
                        && previous.outside < outside_end)
                {
                    return Err(StarryError::InvalidInput);
                }
            }
        }
        Ok(())
    }
}

/// IDs are stored against the initial namespace, so lookups never nest locks.
#[derive(Clone)]
pub(super) struct IdMap {
    identity: bool,
    extents: Vec<IdMapExtent>,
    kernel_starts: Vec<u32>,
}

impl IdMap {
    pub(super) fn new(identity: bool) -> Self {
        Self {
            identity,
            extents: Vec::new(),
            kernel_starts: Vec::new(),
        }
    }

    pub(super) fn to_kernel(&self, id: u32) -> Option<u32> {
        if id == u32::MAX {
            return None;
        }
        if self.identity {
            return Some(id);
        }
        self.extents
            .iter()
            .zip(&self.kernel_starts)
            .find_map(|(extent, kernel)| {
                let offset = id.checked_sub(extent.inside)?;
                (offset < extent.count).then(|| kernel + offset)
            })
    }

    pub(super) fn project_kernel(&self, id: u32) -> Option<u32> {
        if id == u32::MAX {
            return None;
        }
        if self.identity {
            return Some(id);
        }
        self.extents
            .iter()
            .zip(&self.kernel_starts)
            .find_map(|(extent, kernel)| {
                let offset = id.checked_sub(*kernel)?;
                (offset < extent.count).then(|| extent.inside + offset)
            })
    }

    fn kernel_range(&self, start: u32, count: u32) -> Option<u32> {
        let end = start.checked_add(count)?;
        if self.identity {
            return Some(start);
        }
        self.extents
            .iter()
            .zip(&self.kernel_starts)
            .find_map(|(extent, kernel)| {
                let offset = start.checked_sub(extent.inside)?;
                (end <= extent.inside + extent.count).then(|| kernel + offset)
            })
    }

    pub(super) fn install(&mut self, extents: Vec<IdMapExtent>, parent: &Self) -> StarryResult<()> {
        if self.identity || !self.extents.is_empty() {
            return Err(StarryError::OperationNotPermitted);
        }
        IdMapExtent::validate(&extents)?;
        let mut kernel_starts = Vec::with_capacity(extents.len());
        for extent in &extents {
            kernel_starts.push(
                parent
                    .kernel_range(extent.outside, extent.count)
                    .ok_or(StarryError::OperationNotPermitted)?,
            );
        }
        self.extents = extents;
        self.kernel_starts = kernel_starts;
        Ok(())
    }

    /// Reports each outside start in the observer's space without changing
    /// counts, which still describe the target namespace's original extents.
    pub(super) fn projected_extents(&self, observer: &Self) -> Vec<IdMapExtent> {
        self.extents()
            .iter()
            .enumerate()
            .map(|(index, extent)| {
                let kernel_start = if self.identity {
                    0
                } else {
                    self.kernel_starts[index]
                };
                IdMapExtent {
                    inside: extent.inside,
                    outside: observer.project_kernel(kernel_start).unwrap_or(u32::MAX),
                    count: extent.count,
                }
            })
            .collect()
    }

    pub(super) fn extents(&self) -> &[IdMapExtent] {
        const IDENTITY: [IdMapExtent; 1] = [IdMapExtent {
            inside: 0,
            outside: 0,
            count: u32::MAX,
        }];
        if self.identity {
            &IDENTITY
        } else {
            &self.extents
        }
    }
}
