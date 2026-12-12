//! Host physical access and the resources retained without DMA retirement proof.

use std::{collections::BTreeMap, ops::Range, sync::Mutex, vec::Vec};

use axvm_types::{GuestPhysAddr, HostPortAssignment, MappingFlags};

use crate::{
    AxVmError, AxVmResult, VmKey,
    layout::{VmAddressLayout, VmStage2Mapping},
    sync::MutexExt,
};

/// Reservation precedes the first translation and outlives the last one.
pub(crate) struct HostAccess {
    pending: Vec<VmStage2Mapping>,
    dma_blocker: Option<HostDmaBlocker>,
    _mmio_lease: Option<HostMmioLease>,
}

impl HostAccess {
    pub(super) fn reserve_mappings(
        owner: VmKey,
        layout: &VmAddressLayout,
        ports: &[HostPortAssignment],
    ) -> AxVmResult<Self> {
        Ok(Self {
            pending: layout.mappings().to_vec(),
            dma_blocker: ports.first().map(|port| HostDmaBlocker::Port {
                base: port.base,
                length: port.length,
            }),
            _mmio_lease: HostMmioLease::reserve(owner, layout.mappings().iter())?,
        })
    }

    pub(crate) fn overlaps_pending(&self, start: GuestPhysAddr, length: usize) -> bool {
        self.pending
            .iter()
            .any(|m| m.gpa < start + length && start < m.gpa + m.size)
    }

    pub(crate) fn permits_fault(&self, addr: GuestPhysAddr, flags: MappingFlags) -> bool {
        !flags.is_empty()
            && (MappingFlags::READ | MappingFlags::WRITE).contains(flags)
            && self
                .pending
                .iter()
                .any(|m| m.gpa <= addr && addr < m.gpa + m.size && m.flags.contains(flags))
    }

    /// A partially installed batch can expose hardware too. Record the blocker
    /// before the first page-table write and never clear it on a mapping error.
    pub(super) fn activate(&mut self) -> Vec<VmStage2Mapping> {
        if let Some(mapping) = self.pending.first() {
            self.dma_blocker = Some(HostDmaBlocker::HostMapping {
                guest_base: mapping.gpa,
                host_base: mapping.hpa,
                length: mapping.size,
            });
        }
        std::mem::take(&mut self.pending)
    }

    pub(super) const fn dma_blocker(&self) -> Option<HostDmaBlocker> {
        self.dma_blocker
    }
}

static HOST_MMIO: Mutex<BTreeMap<VmKey, Vec<Range<usize>>>> = Mutex::new(BTreeMap::new());

/// Exclusive access to the host pages mapped by one VM.
struct HostMmioLease(VmKey);

impl HostMmioLease {
    fn reserve<'a>(
        owner: VmKey,
        mappings: impl Iterator<Item = &'a VmStage2Mapping>,
    ) -> AxVmResult<Option<Self>> {
        let ranges = mappings
            .map(|mapping| {
                let start = mapping.hpa.as_usize();
                start..start + mapping.size
            })
            .collect::<Vec<_>>();
        if ranges.is_empty() {
            return Ok(None);
        }
        let mut reservations = HOST_MMIO.lock_unpoisoned();
        if reservations.contains_key(&owner) {
            return Err(AxVmError::resource_conflict(
                "host passthrough MMIO",
                "this VM instance already holds a reservation",
            ));
        }
        for (key, held) in reservations.iter() {
            for existing in held {
                if let Some(requested) = ranges.iter().find(|requested| {
                    requested.start < existing.end && existing.start < requested.end
                }) {
                    return Err(AxVmError::resource_conflict(
                        "host passthrough MMIO",
                        std::format!(
                            "VM[{}] HPA {:#x}..{:#x} overlaps {:#x}..{:#x} held by VM[{}] \
                             generation {}",
                            owner.vm_id(),
                            requested.start,
                            requested.end,
                            existing.start,
                            existing.end,
                            key.vm_id(),
                            key.generation(),
                        ),
                    ));
                }
            }
        }
        reservations.insert(owner, ranges);
        Ok(Some(Self(owner)))
    }
}

impl Drop for HostMmioLease {
    fn drop(&mut self) {
        HOST_MMIO.lock_unpoisoned().remove(&self.0);
    }
}

/// A resource whose ownership must survive guest execution shutdown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostDmaBlocker {
    UnpreparedAddressSpace,
    HostMapping {
        guest_base: crate::GuestPhysAddr,
        host_base: crate::HostPhysAddr,
        length: usize,
    },
    Port {
        base: u16,
        length: u16,
    },
}

impl HostDmaBlocker {
    pub(crate) fn into_error(self, operation: &'static str) -> AxVmError {
        let detail = match self {
            Self::UnpreparedAddressSpace => {
                "guest address layout is unavailable; DMA retirement cannot be proven".into()
            }
            Self::HostMapping {
                guest_base,
                host_base,
                length,
            } => std::format!(
                "direct host mapping GPA={:#x} HPA={:#x} length={length:#x} has no DMA retirement \
                 capability",
                guest_base.as_usize(),
                host_base.as_usize(),
            ),
            Self::Port { base, length } => std::format!(
                "host I/O ports base={base:#x} length={length:#x} have no DMA retirement \
                 capability"
            ),
        };
        AxVmError::unsupported(operation, detail)
    }
}

#[cfg(all(test, feature = "host-test"))]
mod tests {
    use axvm_types::{AddressSpacePolicy, HostDeviceAssignment};

    use super::*;
    use crate::layout::build_address_layout;

    #[test]
    fn implicit_windows_exclude_other_owners_before_the_first_access() {
        let layout = build_address_layout(
            AddressSpacePolicy::Passthrough,
            0x4000_0000,
            0x2000,
            &[],
            &[],
            &[],
            &[],
        )
        .unwrap();
        let reserve =
            |generation| HostAccess::reserve_mappings(VmKey::new(28, generation), &layout, &[]);
        let mut owner = reserve(1).unwrap();
        let page = GuestPhysAddr::from(0x4000_0000);
        assert!(!owner.permits_fault(page, MappingFlags::EXECUTE));
        assert!(!owner.permits_fault(page + 0x2000, MappingFlags::READ));
        assert!(owner.permits_fault(page, MappingFlags::READ));
        assert!(owner.overlaps_pending(page + 0x1000, 0x2000));
        assert_eq!(owner.dma_blocker(), None);
        assert!(matches!(
            reserve(2),
            Err(AxVmError::ResourceConflict { .. })
        ));
        assert_eq!(owner.activate(), layout.mappings());
        assert!(matches!(
            owner.dma_blocker(),
            Some(HostDmaBlocker::HostMapping { .. })
        ));
        assert!(!owner.permits_fault(page, MappingFlags::WRITE));
        drop(owner);
        assert!(reserve(2).is_ok());
    }

    #[test]
    fn host_mmio_reserves_page_ranges_atomically_for_each_vm_instance() {
        let layout = |ranges: &[(usize, usize)]| {
            let devices = ranges
                .iter()
                .map(|&(gpa, hpa)| HostDeviceAssignment {
                    base_gpa: gpa,
                    base_hpa: hpa,
                    length: 0x100,
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            build_address_layout(
                AddressSpacePolicy::Virtualized,
                0,
                0x1_0000,
                &devices,
                &[],
                &[],
                &[],
            )
            .unwrap()
        };
        let first = layout(&[(0x1000, 0x1000_0000)]);
        // Different GPAs and disjoint byte ranges still expose the same HPA page.
        let both = layout(&[(0x2000, 0x1000_1000), (0x3800, 0x1000_0800)]);
        let disjoint = layout(&[(0x4000, 0x1000_1000)]);
        let original = VmKey::new(7, 1);
        let replacement = VmKey::new(7, 2);

        let reserve =
            |owner, layout: &VmAddressLayout| HostAccess::reserve_mappings(owner, layout, &[]);
        let lease = reserve(original, &first).unwrap();
        assert!(matches!(
            reserve(replacement, &both),
            Err(AxVmError::ResourceConflict { .. })
        ));
        let other = reserve(VmKey::new(8, 3), &disjoint).unwrap();
        drop(other);
        drop(lease);
        assert!(reserve(replacement, &both).is_ok());
    }
}
