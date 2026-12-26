use alloc::{sync::Arc, vec, vec::Vec};

use crate::{StarryError, StarryResult};

const MAX_EXTENTS: usize = 340;

/// One extent supplied to, or reported by, a user namespace ID map.
#[derive(Clone, Copy)]
pub(crate) struct IdMapExtent {
    pub(crate) inside: u32,
    pub(crate) outside: u32,
    pub(crate) count: u32,
}

impl IdMapExtent {
    pub(crate) fn validate(extents: &[Self]) -> StarryResult<()> {
        if extents.is_empty() || extents.len() > MAX_EXTENTS {
            return Err(StarryError::InvalidInput);
        }
        for (index, extent) in extents.iter().enumerate() {
            let inside_end = extent.inside.checked_add(extent.count);
            let outside_end = extent.outside.checked_add(extent.count);
            let (Some(inside_end), Some(outside_end)) = (inside_end, outside_end) else {
                return Err(StarryError::InvalidInput);
            };
            if extent.count == 0 {
                return Err(StarryError::InvalidInput);
            }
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

#[derive(Debug)]
struct IdMapEntry {
    inside: u32,
    kernel_start: u32,
    count: u32,
}

#[derive(Clone, Debug)]
enum MapStorage {
    Identity,
    Unmapped,
    Mapped(Arc<[IdMapEntry]>),
}

/// Immutable ID-map snapshot. Cloning under the namespace lock never allocates.
#[derive(Clone, Debug)]
pub(crate) struct UserIdMap(MapStorage);

impl UserIdMap {
    pub(super) fn new(identity: bool) -> Self {
        Self(if identity {
            MapStorage::Identity
        } else {
            MapStorage::Unmapped
        })
    }

    pub(super) fn is_set(&self) -> bool {
        !matches!(self.0, MapStorage::Unmapped)
    }

    pub(crate) fn to_kernel(&self, id: u32) -> Option<u32> {
        self.kernel_range(id, 1)
    }

    pub(crate) fn project_kernel(&self, id: u32) -> Option<u32> {
        if id == u32::MAX {
            return None;
        }
        match &self.0 {
            MapStorage::Identity => Some(id),
            MapStorage::Unmapped => None,
            MapStorage::Mapped(entries) => entries.iter().find_map(|entry| {
                let offset = id.checked_sub(entry.kernel_start)?;
                (offset < entry.count).then(|| entry.inside + offset)
            }),
        }
    }

    fn kernel_range(&self, start: u32, count: u32) -> Option<u32> {
        let end = start.checked_add(count)?;
        match &self.0 {
            MapStorage::Identity => Some(start),
            MapStorage::Unmapped => None,
            MapStorage::Mapped(entries) => entries.iter().find_map(|entry| {
                let offset = start.checked_sub(entry.inside)?;
                (end <= entry.inside + entry.count).then(|| entry.kernel_start + offset)
            }),
        }
    }

    /// Prepare translations and allocation before taking the publication lock.
    pub(crate) fn prepare(extents: &[IdMapExtent], parent: &Self) -> StarryResult<Self> {
        IdMapExtent::validate(extents)?;
        let mut entries = extents
            .iter()
            .map(|extent| {
                Ok(IdMapEntry {
                    inside: extent.inside,
                    kernel_start: parent
                        .kernel_range(extent.outside, extent.count)
                        .ok_or(StarryError::OperationNotPermitted)?,
                    count: extent.count,
                })
            })
            .collect::<StarryResult<Vec<_>>>()?;
        // Linux preserves the inline (up to five) order, then uses sorted extents.
        if entries.len() > 5 {
            entries.sort_unstable_by_key(|entry| entry.inside);
        }
        Ok(Self(MapStorage::Mapped(entries.into())))
    }

    pub(super) fn install(&mut self, prepared: &mut Option<Self>) -> StarryResult<()> {
        if self.is_set() {
            return Err(StarryError::OperationNotPermitted);
        }
        *self = prepared.take().ok_or(StarryError::BadState)?;
        Ok(())
    }

    /// Project extent starts, retaining the target's original extent lengths.
    pub(crate) fn projected_extents(&self, observer: &Self) -> Vec<IdMapExtent> {
        match &self.0 {
            MapStorage::Identity => vec![IdMapExtent {
                inside: 0,
                outside: observer.project_kernel(0).unwrap_or(u32::MAX),
                count: u32::MAX,
            }],
            MapStorage::Unmapped => Vec::new(),
            MapStorage::Mapped(entries) => entries
                .iter()
                .map(|entry| IdMapExtent {
                    inside: entry.inside,
                    outside: observer
                        .project_kernel(entry.kernel_start)
                        .unwrap_or(u32::MAX),
                    count: entry.count,
                })
                .collect(),
        }
    }
}
