//! Host physical access and the resources retained without DMA retirement proof.

use std::{collections::BTreeMap, fmt, ops::Range, sync::Mutex, vec::Vec};

use axvm_types::{GuestPhysAddr, HostPortAssignment, MappingFlags};

use crate::{
    AxVmError, AxVmResult, VmKey,
    layout::{VmAddressLayout, VmStage2Mapping},
    sync::MutexExt,
};

/// The lease covers all direct host access, including ports without a mapping.
pub(crate) struct HostAccess {
    pending: Vec<VmStage2Mapping>,
    dma_blocker: Option<HostDmaBlocker>,
    _lease: Option<HostIoLease>,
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
            _lease: HostIoLease::reserve(owner, layout.mappings(), ports)?,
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

struct HostIoRanges {
    mmio: Vec<Range<usize>>,
    pio: Vec<Range<usize>>,
}

static HOST_IO: Mutex<BTreeMap<VmKey, HostIoRanges>> = Mutex::new(BTreeMap::new());

/// Publish and release both address spaces together for one VM instance.
struct HostIoLease(VmKey);

impl HostIoLease {
    fn reserve(
        owner: VmKey,
        mappings: &[VmStage2Mapping],
        ports: &[HostPortAssignment],
    ) -> AxVmResult<Option<Self>> {
        if mappings.is_empty() && ports.is_empty() {
            return Ok(None);
        }
        let mmio = mappings
            .iter()
            .map(|mapping| {
                let start = mapping.hpa.as_usize();
                start..start + mapping.size
            })
            .collect();
        // The exclusive end of a validated port range can be 0x10000.
        let pio = ports
            .iter()
            .map(|port| {
                let start = usize::from(port.base);
                start..start + usize::from(port.length)
            })
            .collect();
        let ranges = HostIoRanges { mmio, pio };
        let mut reservations = HOST_IO.lock_unpoisoned();
        if reservations.contains_key(&owner) {
            return Err(AxVmError::resource_conflict(
                "host passthrough I/O",
                "this VM instance already holds a reservation",
            ));
        }
        for (key, held) in reservations.iter() {
            for (resource, kind, requests, occupied) in [
                ("host passthrough MMIO", "HPA", &ranges.mmio, &held.mmio),
                ("host passthrough PIO", "port", &ranges.pio, &held.pio),
            ] {
                for existing in occupied {
                    let Some(requested) = requests.iter().find(|requested| {
                        requested.start < existing.end && existing.start < requested.end
                    }) else {
                        continue;
                    };
                    return Err(AxVmError::resource_conflict(
                        resource,
                        std::format!(
                            "VM[{}] {kind} {:#x}..{:#x} overlaps {:#x}..{:#x} held by VM[{}] \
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

impl Drop for HostIoLease {
    fn drop(&mut self) {
        HOST_IO.lock_unpoisoned().remove(&self.0);
    }
}

/// A resource whose ownership must survive guest execution shutdown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostDmaBlocker {
    /// The guest address space has no record of its physical mappings.
    UnpreparedAddressSpace,
    /// Direct guest access to a host memory range.
    HostMapping {
        /// Start of the guest physical range.
        guest_base: crate::GuestPhysAddr,
        /// Start of the host physical range.
        host_base: crate::HostPhysAddr,
        /// Length in bytes.
        length: usize,
    },
    /// Direct guest access to host I/O ports.
    Port {
        /// First host port.
        base: u16,
        /// Number of ports.
        length: u16,
    },
}

impl HostDmaBlocker {
    pub(crate) fn into_error(self, operation: &'static str) -> AxVmError {
        AxVmError::unsupported(operation, self)
    }
}

impl fmt::Display for HostDmaBlocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnpreparedAddressSpace => {
                f.write_str("guest address layout is unavailable; DMA retirement cannot be proven")
            }
            Self::HostMapping {
                guest_base,
                host_base,
                length,
            } => write!(
                f,
                "direct host mapping GPA={:#x} HPA={:#x} length={length:#x} has no DMA retirement \
                 capability",
                guest_base.as_usize(),
                host_base.as_usize(),
            ),
            Self::Port { base, length } => write!(
                f,
                "host I/O ports base={base:#x} length={length:#x} have no DMA retirement \
                 capability",
            ),
        }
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
    fn host_ports_and_mmio_are_reserved_together_in_separate_address_spaces() {
        let empty = VmAddressLayout::default();
        let page = build_address_layout(
            AddressSpacePolicy::Passthrough,
            0xf000,
            0x1000,
            &[],
            &[],
            &[],
            &[],
        )
        .unwrap();
        let ports = [
            HostPortAssignment {
                base: 0x300,
                length: 8,
            },
            HostPortAssignment {
                base: 0xffe8,
                length: 8,
            },
        ];
        let original = VmKey::new(30, 1);
        let replacement = VmKey::new(30, 2);
        let owner = HostAccess::reserve_mappings(original, &empty, &ports).unwrap();
        let overlap = [HostPortAssignment {
            base: 0xffe7,
            length: 2,
        }];
        assert!(matches!(
            HostAccess::reserve_mappings(VmKey::new(31, 1), &page, &overlap),
            Err(AxVmError::ResourceConflict {
                resource: "host passthrough PIO",
                ..
            })
        ));
        // A failed mixed request leaves the page free. The adjacent ports
        // and the identically numbered physical page are independent.
        let adjacent = [HostPortAssignment {
            base: 0xffe0,
            length: 8,
        }];
        let mut other = HostAccess::reserve_mappings(VmKey::new(31, 1), &page, &adjacent).unwrap();
        assert_eq!(
            other.dma_blocker(),
            Some(HostDmaBlocker::Port {
                base: adjacent[0].base,
                length: adjacent[0].length,
            })
        );
        assert_eq!(other.activate(), page.mappings());
        assert_eq!(
            other.dma_blocker(),
            Some(HostDmaBlocker::HostMapping {
                guest_base: 0xf000.into(),
                host_base: 0xf000.into(),
                length: 0x1000,
            })
        );
        assert!(matches!(
            HostAccess::reserve_mappings(replacement, &empty, &ports[..1]),
            Err(AxVmError::ResourceConflict { .. })
        ));
        drop(owner);
        assert!(HostAccess::reserve_mappings(replacement, &empty, &ports).is_ok());
        drop(other);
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
