//! Revision-bound guest copies and explicit backing ownership.

use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex, Weak},
    vec::Vec,
};

use axaddrspace::LinearMapping;
use axdevice::{
    DeviceNodeId, DirectMapping, HostDmaBinding, HostDmaCapability, HostDmaEvidence,
    IvshmemDirectPlan, ResolvedDeviceGraph,
};
use axdevice_base::{DeviceError, DeviceResult, GuestMemoryAccess};
use axvm_types::{GuestPhysAddr, GuestRamAccess, HostPhysAddr, HostVirtAddr, MappingFlags};

use crate::{
    AxVmError, AxVmResult, RunId,
    host::{
        HostMemory, default_host,
        traits::{HostRam, HostRamRequest},
    },
    layout::VmStage2Mapping,
    sync::MutexExt,
    vm::HostDmaBlocker,
};

/// The translation revision installed for one run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryRevision {
    pub(crate) run: RunId,
    pub(crate) sequence: u64,
}

/// A validated half-open guest range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuestRange {
    pub(crate) start: GuestPhysAddr,
    pub(crate) length: usize,
}

impl GuestRange {
    /// Creates a non-empty half-open guest physical range.
    ///
    /// The range covers `[start, start + length)`.
    ///
    /// # Errors
    ///
    /// Returns [`AxVmError::InvalidConfig`] when `length` is zero or
    /// `start + length` overflows the guest address width.
    pub fn new(start: GuestPhysAddr, length: usize) -> AxVmResult<Self> {
        if length == 0 || start.as_usize().checked_add(length).is_none() {
            return Err(AxVmError::invalid_config("invalid guest mapping range"));
        }
        Ok(Self { start, length })
    }
}

impl GuestRange {
    /// Returns the guest physical start of the validated range.
    pub const fn start(self) -> GuestPhysAddr {
        self.start
    }
    /// Returns the byte length of the validated range.
    pub const fn length(self) -> usize {
        self.length
    }
}

impl MemoryRevision {
    /// Returns the execution period whose mappings this revision identifies.
    pub const fn run(self) -> RunId {
        self.run
    }
    /// Returns the monotonically increasing mapping revision in that run.
    pub const fn sequence(self) -> u64 {
        self.sequence
    }
}

/// Published guest RAM and the host owner that keeps those bytes valid.
pub(crate) struct RamBacking {
    ram: HostRam,
    access: GuestRamAccess,
}

impl RamBacking {
    /// Allocates guest RAM through the host provider.
    ///
    /// The provider publishes the pages zeroed. The host lines of the published
    /// extent are released as well, because a guest can write this RAM with
    /// translation and caches off before any other cache maintenance runs.
    pub(crate) fn allocate(
        request: HostRamRequest,
        access: GuestRamAccess,
    ) -> AxVmResult<Arc<Self>> {
        let ram =
            default_host()
                .allocate_ram(request, access)
                .ok_or(AxVmError::GuestRamAllocation {
                    pages: request.pages().get(),
                    alignment: request.physical_alignment(),
                    range: request
                        .physical_range()
                        .map(|r| (r.start.as_usize(), r.end.as_usize())),
                })?;
        crate::arch::current::make_guest_memory_visible(ram.virtual_start(), ram.length());
        Ok(Arc::new(Self { ram, access }))
    }

    pub(crate) fn physical_start(&self) -> HostPhysAddr {
        self.ram.physical_start()
    }
    fn address(&self) -> HostVirtAddr {
        self.ram.virtual_start()
    }
    pub(crate) fn length(&self) -> usize {
        self.ram.length()
    }

    /// Physical start of `length` bytes at `offset` inside the published extent.
    ///
    /// The result is the served base plus a checked offset, never a translation
    /// of the virtual view, so it cannot authorize pages this lease does not own.
    pub(crate) fn physical_extent(&self, offset: usize, length: usize) -> Option<HostPhysAddr> {
        self.extent_start(self.physical_start().as_usize(), offset, length)
            .map(HostPhysAddr::from_usize)
    }

    /// Host virtual start of `length` bytes at `offset` inside the published extent.
    pub(crate) fn virtual_extent(&self, offset: usize, length: usize) -> Option<HostVirtAddr> {
        if self.access == GuestRamAccess::GuestExclusive && !self.ram.owner().host_accessible() {
            return None;
        }
        self.extent_start(self.address().as_usize(), offset, length)
            .map(HostVirtAddr::from_usize)
    }

    /// Start address of one extent inside the published bytes.
    ///
    /// The extent must stay inside the published length and may not wrap the
    /// address space, so a caller cannot derive a start outside this backing.
    fn extent_start(&self, base: usize, offset: usize, length: usize) -> Option<usize> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.length())
        {
            return None;
        }
        let start = base.checked_add(offset)?;
        let _end = start.checked_add(length)?;
        Some(start)
    }
}

/// A mapping and the ownership needed to keep its physical backing valid.
#[derive(Clone)]
pub(crate) struct MappingLease {
    pub(crate) range: GuestRange,
    /// Host physical start of this lease, derived from its backing base.
    pub(crate) host: HostPhysAddr,
    pub(crate) flags: MappingFlags,
    backing: Arc<RamBacking>,
    backing_offset: usize,
}

impl MappingLease {
    /// Allocates page-aligned RAM retained until the mapping and all accesses retire.
    ///
    /// This task-context constructor rejects unaligned ranges and device memory.
    pub fn allocate(range: GuestRange, flags: MappingFlags) -> AxVmResult<Self> {
        let page_size = ax_memory_addr::PAGE_SIZE_4K;
        if !range.start.as_usize().is_multiple_of(page_size)
            || !range.length.is_multiple_of(page_size)
            || flags.contains(MappingFlags::DEVICE)
        {
            return Err(AxVmError::invalid_input(
                "allocate guest mapping",
                "RAM range must be page-aligned",
            ));
        }
        let pages = NonZeroUsize::new(range.length / page_size).ok_or_else(|| {
            AxVmError::invalid_input("allocate guest mapping", "RAM range must not be empty")
        })?;
        let request = HostRamRequest::new(pages, page_size, page_size, None)?;
        let backing = RamBacking::allocate(request, GuestRamAccess::HostShared)?;
        Self::new(range, flags, backing, 0)
    }

    pub(crate) fn new(
        range: GuestRange,
        flags: MappingFlags,
        backing: Arc<RamBacking>,
        backing_offset: usize,
    ) -> AxVmResult<Self> {
        if flags.contains(MappingFlags::DEVICE) {
            return Err(AxVmError::invalid_config(
                "device memory is not retained RAM",
            ));
        }
        // The host physical start comes from the backing base the allocator
        // served plus this lease's checked offset; it is never translated from
        // the virtual view or accepted from the caller.
        let host = backing
            .physical_extent(backing_offset, range.length)
            .ok_or_else(|| AxVmError::invalid_config("mapping exceeds its RAM backing lease"))?;
        Ok(Self {
            range,
            host,
            flags,
            backing,
            backing_offset,
        })
    }

    pub(crate) fn exclusive(&self) -> bool {
        self.backing.access == GuestRamAccess::GuestExclusive
    }

    pub(crate) fn host_accessible(&self) -> bool {
        self.backing.ram.owner().host_accessible()
    }

    /// # Safety
    /// The caller has retired all translations and DMA users. Only coherent
    /// write-back lines may remain in the host cache domain.
    pub(crate) unsafe fn restore_host_access(&self) -> AxVmResult {
        if self.exclusive() && !self.host_accessible() {
            // SAFETY: the lifecycle owner supplies the retirement proof.
            unsafe { self.backing.ram.owner().restore()? };
        }
        Ok(())
    }

    pub(crate) fn region(&self) -> crate::VMMemoryRegion {
        crate::VMMemoryRegion {
            access: self.backing.access,
            gpa: self.range.start,
            hpa: self.host,
            hva: self.backing.address() + self.backing_offset,
            size: self.range.length,
        }
    }

    pub(crate) fn subrange(&self, range: GuestRange) -> AxVmResult<Self> {
        let offset = range
            .start
            .as_usize()
            .checked_sub(self.range.start.as_usize())
            .ok_or_else(|| AxVmError::invalid_config("mapping subrange starts before backing"))?;
        if offset
            .checked_add(range.length)
            .is_none_or(|end| end > self.range.length)
        {
            return Err(AxVmError::invalid_config(
                "mapping subrange exceeds backing",
            ));
        }
        let backing_offset = self
            .backing_offset
            .checked_add(offset)
            .ok_or_else(|| AxVmError::invalid_config("mapping subrange exceeds backing"))?;
        // Permissions and backing are inherited unchanged: a derived subrange
        // never widens access or moves to another owner.
        Self::new(range, self.flags, self.backing.clone(), backing_offset)
    }

    /// Host virtual start of `length` bytes at `offset` inside this lease.
    ///
    /// A boot copy writes the bytes this lease owns instead of translating the
    /// guest address again, so `None` means the extent leaves the lease.
    pub(crate) fn host_virtual_extent(&self, offset: usize, length: usize) -> Option<HostVirtAddr> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.range.length)
        {
            return None;
        }
        self.backing
            .virtual_extent(self.backing_offset.checked_add(offset)?, length)
    }
}

/// A control-owner transaction that installs RAM or retires a guest range.
pub(crate) enum MemoryUpdate {
    /// Installs a mapping with an owned RAM lifetime lease.
    Map(MappingLease),
    /// Removes a range after access and architecture translation retirement.
    Unmap(GuestRange),
}

/// One RAM extent a run owns, exactly as the lease that keeps it alive states it.
///
/// A control transaction may install only grants: the guest range, the host
/// physical base, the stage-2 flags and the cache attribute all come from the
/// owning lease, so no caller can hand the VM a translation it does not own.
#[derive(Clone)]
pub(crate) struct OwnedRamGrant {
    lease: MappingLease,
}

/// Stage-2 attribute bits an owned-RAM grant may carry.
///
/// Write-back host RAM is readable and writable; `EXECUTE` and `USER` are the
/// remaining bits ordinary guest RAM carries. Every other bit names a different
/// kind of memory, so a grant refuses it by name instead of inferring write-back
/// from the absence of a cache-inhibited marker.
const OWNED_RAM_FLAGS: MappingFlags = MappingFlags::READ
    .union(MappingFlags::WRITE)
    .union(MappingFlags::EXECUTE)
    .union(MappingFlags::USER);

impl OwnedRamGrant {
    /// Derives one grant from a lease that really owns its pages.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty or misaligned
    /// guest range, a misaligned host base, or attributes outside readable
    /// writable write-back RAM.
    pub(crate) fn from_lease(lease: MappingLease) -> AxVmResult<Self> {
        let page_size = ax_memory_addr::PAGE_SIZE_4K;
        if lease.range.length == 0
            || !lease.range.start.as_usize().is_multiple_of(page_size)
            || !lease.range.length.is_multiple_of(page_size)
        {
            return Err(AxVmError::invalid_config(
                "committed RAM must be whole guest pages",
            ));
        }
        // The host base is stated, not derived from the guest range: a provider
        // that serves a misaligned block cannot make these pages an owned grant.
        if !lease.host.as_usize().is_multiple_of(page_size) {
            return Err(AxVmError::invalid_config(
                "committed RAM host base must be page-aligned",
            ));
        }
        if !lease.flags.contains(MappingFlags::READ)
            || !lease.flags.contains(MappingFlags::WRITE)
            || !OWNED_RAM_FLAGS.contains(lease.flags)
        {
            return Err(AxVmError::invalid_config(
                "committed RAM must be readable writable write-back host RAM",
            ));
        }
        Ok(Self { lease })
    }

    pub(crate) fn region(&self) -> crate::VMMemoryRegion {
        self.lease.region()
    }

    /// Returns the guest range this grant owns.
    pub(crate) const fn range(&self) -> GuestRange {
        self.lease.range
    }

    /// Returns the owned host physical base of that range.
    pub(crate) const fn host(&self) -> HostPhysAddr {
        self.lease.host
    }

    /// Returns the stage-2 flags, including the cache attribute, of the lease.
    pub(crate) const fn flags(&self) -> MappingFlags {
        self.lease.flags
    }

    /// Returns the lease that keeps these pages alive.
    pub(crate) fn into_lease(self) -> MappingLease {
        self.lease
    }

    fn guest_span(&self) -> core::ops::Range<usize> {
        let start = self.lease.range.start.as_usize();
        start..start + self.lease.range.length
    }

    fn host_span(&self) -> core::ops::Range<usize> {
        let start = self.lease.host.as_usize();
        start..start + self.lease.range.length
    }
}

fn spans_overlap(left: &core::ops::Range<usize>, right: &core::ops::Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

/// A planned host assignment bound to the current execution generation.
pub(crate) struct BoundHostMappingOwner {
    name: Arc<str>,
    dma: HostDmaCapability,
}

impl BoundHostMappingOwner {
    /// Returns the device or raw assignment identity used in diagnostics.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Returns this assignment's physical DMA retirement capability for the run.
    pub(crate) const fn dma(&self) -> &HostDmaCapability {
        &self.dma
    }
}

/// Binds one assignment's evidence once per prepared generation.
///
/// Every range of an assignment resolves through the same binding source, so
/// the shared cache keeps one bound handle for all of its exposed windows.
fn bind_host_dma(
    bindings: &mut Vec<(Arc<dyn HostDmaBinding>, HostDmaCapability)>,
    evidence: &HostDmaEvidence,
) -> HostDmaCapability {
    match evidence {
        HostDmaEvidence::NoGuestDma => HostDmaCapability::NoGuestDma,
        HostDmaEvidence::Unmanaged => HostDmaCapability::Unmanaged,
        HostDmaEvidence::Managed(binding) => {
            if let Some((_, capability)) = bindings
                .iter()
                .find(|(known, _)| Arc::ptr_eq(known, binding))
            {
                return capability.clone();
            }
            let capability = binding.bind();
            bindings.push((binding.clone(), capability.clone()));
            capability
        }
    }
}

/// The committed mappings of one run, sorted by guest address and bound to the
/// exact revision they describe.
///
/// This is the only source a control transaction may translate from: the live
/// page table is compared against it, never used to authorize an install. It is
/// built from the run's leases, so replaying an old revision or installing a
/// range nobody owns is rejected instead of being derived from the current table.
#[derive(Clone)]
pub(crate) struct CommittedMappings {
    revision: MemoryRevision,
    grants: Arc<[OwnedRamGrant]>,
    /// BAR plans and their graph owners published by the control owner.
    bars: Arc<BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>>>,
    /// Reserved direct-mapping apertures, including BARs that are not enabled.
    apertures: Arc<[(DeviceNodeId, DirectMapping)]>,
    /// Reserved host MMIO stays in the snapshot even before first access.
    host_windows: Arc<[HostWindow]>,
    host_windows_active: bool,
    platform_mapping: Option<LinearMapping>,
}

struct HostWindow {
    mapping: VmStage2Mapping,
    owners: Vec<BoundHostMappingOwner>,
}

impl CommittedMappings {
    /// Collects the owned RAM of `revision`, sorted and free of overlap.
    ///
    /// # Errors
    ///
    /// Returns an error when a lease is not owned RAM or two grants overlap.
    pub(crate) fn from_leases(
        revision: MemoryRevision,
        leases: &[MappingLease],
    ) -> AxVmResult<Self> {
        let mut grants = leases
            .iter()
            .cloned()
            .map(OwnedRamGrant::from_lease)
            .collect::<AxVmResult<Vec<_>>>()?;
        grants.sort_by_key(|grant| grant.range().start.as_usize());
        for pair in grants.windows(2) {
            if spans_overlap(&pair[0].guest_span(), &pair[1].guest_span()) {
                return Err(AxVmError::invalid_state(
                    "commit owned guest RAM",
                    "two owned RAM leases cover the same guest pages",
                ));
            }
        }
        // Two grants may only share host pages when the design proves they are
        // the same attribute-identical view; nothing in a lease chain proves that,
        // so an overlap is rejected instead of being copied into a root.
        let mut host_spans = grants
            .iter()
            .map(OwnedRamGrant::host_span)
            .collect::<Vec<_>>();
        host_spans.sort_by_key(|span| span.start);
        for pair in host_spans.windows(2) {
            if spans_overlap(&pair[0], &pair[1]) {
                return Err(AxVmError::invalid_state(
                    "commit owned guest RAM",
                    "two owned RAM grants place different guest pages on the same host pages",
                ));
            }
        }
        Ok(Self {
            revision,
            grants: grants.into(),
            bars: Arc::new(BTreeMap::new()),
            apertures: Arc::from([]),
            host_windows: Arc::from([]),
            host_windows_active: false,
            platform_mapping: None,
        })
    }

    /// Returns the revision these grants describe.
    pub(crate) const fn revision(&self) -> MemoryRevision {
        self.revision
    }

    /// Returns the grants in guest-address order.
    pub(crate) fn grants(&self) -> &[OwnedRamGrant] {
        &self.grants
    }

    /// Returns the active shared BAR plans owned by this revision.
    pub(crate) fn bars(&self) -> &BTreeMap<DeviceNodeId, Arc<IvshmemDirectPlan>> {
        &self.bars
    }

    /// Records the device resources prepared for this run. Deferred host
    /// windows and bind-time BAR apertures reserve addresses without mapping them.
    pub(crate) fn with_device_windows(
        mut self,
        apertures: &[(DeviceNodeId, DirectMapping)],
        host_windows: &[VmStage2Mapping],
        graph: Option<&ResolvedDeviceGraph>,
        host_windows_active: bool,
        platform_mapping: Option<LinearMapping>,
    ) -> Self {
        self.apertures = Arc::from(apertures);
        // The frozen device plan outlives one generation, so every prepared
        // run binds its managed assignments again here.
        let mut bindings: Vec<(Arc<dyn HostDmaBinding>, HostDmaCapability)> = Vec::new();
        self.host_windows = host_windows
            .iter()
            .map(|&mapping| {
                // The layout merged, page-rounded or cut the graph's spans.
                // A surviving byte of an assignment carries its owner to the
                // whole exposed leaf. A removed page contributes no owner.
                let start = mapping.gpa.as_usize() as u64;
                let end = start + mapping.size as u64;
                let owners = graph
                    .into_iter()
                    .flat_map(ResolvedDeviceGraph::nodes)
                    .flat_map(|node| node.host_mapping_owners())
                    .filter_map(|owner| owner.clipped(start..end))
                    .map(|owner| BoundHostMappingOwner {
                        name: Arc::from(owner.name()),
                        dma: bind_host_dma(&mut bindings, owner.evidence()),
                    })
                    .collect();
                HostWindow { mapping, owners }
            })
            .collect();
        self.host_windows_active = host_windows_active;
        self.platform_mapping = platform_mapping;
        self
    }

    pub(crate) fn set_bar(
        &mut self,
        owner: &DeviceNodeId,
        plan: Option<&Arc<IvshmemDirectPlan>>,
    ) -> AxVmResult {
        if let Some(plan) = plan {
            if plan.mappings().iter().any(|mapping| {
                let start = mapping.gpa_base() as usize;
                let end = start + mapping.size() as usize;
                self.host_windows
                    .iter()
                    .map(|window| window.mapping)
                    .any(|window| {
                        start < window.gpa.as_usize() + window.size && window.gpa.as_usize() < end
                    })
            }) {
                return Err(AxVmError::resource_conflict(
                    "guest BAR",
                    "direct mapping overlaps a reserved host window",
                ));
            }
            Arc::make_mut(&mut self.bars).insert(owner.clone(), plan.clone());
        } else {
            Arc::make_mut(&mut self.bars).remove(owner);
        }
        Ok(())
    }

    pub(crate) fn overlaps_device_window(&self, range: GuestRange) -> bool {
        let overlaps = |start, size| {
            start < range.start.as_usize() + range.length && range.start.as_usize() < start + size
        };
        self.host_windows
            .iter()
            .map(|window| window.mapping)
            .any(|m| overlaps(m.gpa.as_usize(), m.size))
            || self
                .platform_mapping
                .iter()
                .any(|m| overlaps(m.guest.as_usize(), m.size))
            || self
                .apertures
                .iter()
                .map(|(_, mapping)| mapping)
                .chain(self.bars.values().flat_map(|plan| plan.mappings()))
                .any(|m| overlaps(m.gpa_base() as usize, m.size() as usize))
    }

    pub(crate) fn permits_host_fault(&self, addr: GuestPhysAddr, flags: MappingFlags) -> bool {
        !self.host_windows_active
            && !flags.is_empty()
            && (MappingFlags::READ | MappingFlags::WRITE).contains(flags)
            && self
                .host_windows
                .iter()
                .map(|window| window.mapping)
                .any(|m| m.gpa <= addr && addr < m.gpa + m.size && m.flags.contains(flags))
    }

    pub(crate) fn activate_host_windows(&mut self) {
        self.host_windows_active = true;
    }

    pub(crate) fn active_host_windows(
        &self,
    ) -> impl Iterator<Item = (HostDmaBlocker, &[BoundHostMappingOwner])> {
        self.host_windows
            .iter()
            .filter(|_| self.host_windows_active)
            .map(|window| {
                let mapping = window.mapping;
                (
                    HostDmaBlocker::HostMapping {
                        guest_base: mapping.gpa,
                        host_base: mapping.hpa,
                        length: mapping.size,
                    },
                    window.owners.as_slice(),
                )
            })
    }

    pub(crate) fn translations(&self) -> impl Iterator<Item = LinearMapping> + '_ {
        self.grants
            .iter()
            .map(|grant| LinearMapping {
                guest: grant.range().start,
                host: grant.host(),
                size: grant.range().length,
                flags: grant.flags(),
            })
            .chain(self.platform_mapping.iter().cloned())
            .chain(
                self.host_windows
                    .iter()
                    .filter(|_| self.host_windows_active)
                    .map(|window| window.mapping)
                    .map(|window| LinearMapping {
                        guest: window.gpa,
                        host: window.hpa,
                        size: window.size,
                        flags: window.flags,
                    }),
            )
            .chain(
                self.bars
                    .values()
                    .flat_map(|plan| plan.mappings())
                    .map(|mapping| {
                        let mut flags = MappingFlags::READ | MappingFlags::USER;
                        if mapping.writable() {
                            flags |= MappingFlags::WRITE;
                        }
                        if mapping.uncached() {
                            flags |= MappingFlags::UNCACHED;
                        }
                        LinearMapping {
                            guest: GuestPhysAddr::from(mapping.gpa_base() as usize),
                            host: HostPhysAddr::from(mapping.hpa_base() as usize),
                            size: mapping.size() as usize,
                            flags,
                        }
                    }),
            )
    }

    /// Only shared grants may reach a host copy or instruction decoder.
    pub(crate) fn host_leases(&self) -> Vec<MappingLease> {
        self.grants
            .iter()
            .filter(|grant| !grant.lease.exclusive())
            .cloned()
            .map(OwnedRamGrant::into_lease)
            .collect()
    }

    pub(crate) fn has_exclusive_ram(&self) -> bool {
        self.grants.iter().any(|grant| grant.lease.exclusive())
    }

    /// Withdraw boot RAM after loading images but before publishing the run.
    ///
    /// # Safety
    /// Each boot grant owns one complete allocation. No other aliases may
    /// exist and no guest or device may start until the entire batch succeeds.
    pub(crate) unsafe fn withdraw_boot_ram(&self) -> AxVmResult {
        for (index, grant) in self.grants.iter().enumerate() {
            if !grant.lease.exclusive() {
                continue;
            }
            // SAFETY: the caller excludes all access. Host ports never include
            // these grants, even if a later transaction rebuilds their views.
            if let Err(error) = unsafe { grant.lease.backing.ram.owner().withdraw() } {
                for previous in self.grants[..index]
                    .iter()
                    .rev()
                    .filter(|g| g.lease.exclusive())
                {
                    // SAFETY: admission is still closed. No guest translation
                    // was activated, and no device has observed the new run.
                    unsafe { previous.lease.restore_host_access()? };
                }
                return Err(error);
            }
            info!(
                "guest-exclusive RAM: GPA={:#x} HPA={:#x} bytes={:#x} host mapping withdrawn",
                grant.range().start().as_usize(),
                grant.host().as_usize(),
                grant.range().length()
            );
        }
        Ok(())
    }

    /// Advances the revision for a device-only translation change.
    pub(crate) fn with_revision(&self, revision: MemoryRevision) -> Self {
        Self {
            revision,
            ..self.clone()
        }
    }

    /// Applies one update and returns the exact snapshot it produces.
    ///
    /// # Errors
    ///
    /// Returns an error when the installed range is not owned RAM, overlaps a
    /// committed guest or host range, or when a removal is not fully covered by
    /// committed grants. The caller keeps its previous snapshot in every case.
    pub(crate) fn commit(&self, update: &MemoryUpdate, next: MemoryRevision) -> AxVmResult<Self> {
        let mut grants = self.grants.to_vec();
        match update {
            MemoryUpdate::Map(lease) => {
                let grant = OwnedRamGrant::from_lease(lease.clone())?;
                let guest = grant.guest_span();
                if grants
                    .iter()
                    .any(|existing| spans_overlap(&existing.guest_span(), &guest))
                {
                    return Err(AxVmError::resource_conflict(
                        "guest mapping",
                        "new owned RAM overlaps committed guest pages",
                    ));
                }
                let host = grant.host_span();
                if grants
                    .iter()
                    .any(|existing| spans_overlap(&existing.host_span(), &host))
                {
                    return Err(AxVmError::resource_conflict(
                        "host RAM placement",
                        "new owned RAM reuses host pages another grant owns",
                    ));
                }
                let index =
                    grants.partition_point(|existing| existing.guest_span().start < guest.start);
                grants.insert(index, grant);
            }
            MemoryUpdate::Unmap(range) => {
                let cut_start = range.start.as_usize();
                let cut_end = cut_start.checked_add(range.length).ok_or_else(|| {
                    AxVmError::invalid_input("unmap guest range", "range end wraps")
                })?;
                if cut_end <= cut_start {
                    return Err(AxVmError::invalid_input(
                        "unmap guest range",
                        "range must not be empty",
                    ));
                }
                let cut = cut_start..cut_end;
                let mut next_grants = Vec::with_capacity(grants.len() + 1);
                let mut covered = 0usize;
                for grant in grants {
                    let span = grant.guest_span();
                    if !spans_overlap(&span, &cut) {
                        next_grants.push(grant);
                        continue;
                    }
                    covered += span.end.min(cut.end) - span.start.max(cut.start);
                    let lease = grant.into_lease();
                    if span.start < cut.start {
                        next_grants.push(OwnedRamGrant::from_lease(lease.subrange(
                            GuestRange::new(span.start.into(), cut.start - span.start)?,
                        )?)?);
                    }
                    if span.end > cut.end {
                        next_grants.push(OwnedRamGrant::from_lease(
                            lease.subrange(GuestRange::new(cut.end.into(), span.end - cut.end)?)?,
                        )?);
                    }
                }
                if covered != cut_end - cut_start {
                    return Err(AxVmError::invalid_input(
                        "unmap guest range",
                        "range is not fully covered by owned RAM grants",
                    ));
                }
                grants = next_grants;
            }
        }
        Ok(Self {
            revision: next,
            grants: grants.into(),
            ..self.clone()
        })
    }
}

/// One sealed, move-only RAM change bound to the revision it replays.
///
/// The type is deliberately not `Clone`: a request is issued once for the
/// revision the owner published, cannot be replayed against another VM, and
/// cannot be re-submitted after it was consumed. Only the owner path constructs
/// it, so no caller can hand the VM a raw mapping table.
pub struct OwnedRamUpdate {
    expected: MemoryRevision,
    change: OwnedRamChange,
}

enum OwnedRamChange {
    Insert(OwnedRamGrant),
    Revoke(GuestRange),
}

impl OwnedRamUpdate {
    /// Allocates a fresh host-backed range and seals it as one insert.
    ///
    /// The request holds the only lease of the pages it asks for: this
    /// constructor allocates them through the host provider, so no caller can
    /// hand the same backing to a second request or replay one lease against two
    /// VMs. `flags` must describe readable, writable, write-back RAM; device and
    /// cache-inhibited attributes are refused rather than inferred.
    ///
    /// # Errors
    ///
    /// Returns an error when the range or flags cannot describe owned RAM.
    pub fn allocate(
        expected: MemoryRevision,
        range: GuestRange,
        flags: MappingFlags,
    ) -> AxVmResult<Self> {
        let lease = MappingLease::allocate(range, flags)?;
        Ok(Self {
            expected,
            change: OwnedRamChange::Insert(OwnedRamGrant::from_lease(lease)?),
        })
    }

    /// Claims one revocation of owned RAM for the revision it replays from.
    ///
    /// # Errors
    ///
    /// Returns an error unless the revocation covers whole guest pages.
    pub fn revoke(expected: MemoryRevision, range: GuestRange) -> AxVmResult<Self> {
        let page_size = ax_memory_addr::PAGE_SIZE_4K;
        if range.length == 0
            || !range.start.as_usize().is_multiple_of(page_size)
            || !range.length.is_multiple_of(page_size)
        {
            return Err(AxVmError::invalid_config(
                "owned RAM revocation must be whole guest pages",
            ));
        }
        Ok(Self {
            expected,
            change: OwnedRamChange::Revoke(range),
        })
    }

    /// Returns the revision this request replays from.
    pub(crate) const fn expected(&self) -> MemoryRevision {
        self.expected
    }

    /// Returns the guest range this request touches.
    pub(crate) fn range(&self) -> GuestRange {
        match &self.change {
            OwnedRamChange::Insert(grant) => grant.range(),
            OwnedRamChange::Revoke(range) => *range,
        }
    }

    /// Returns the single ledger change this sealed request describes.
    pub(crate) fn into_memory_update(self) -> MemoryUpdate {
        match self.change {
            OwnedRamChange::Insert(grant) => MemoryUpdate::Map(grant.into_lease()),
            OwnedRamChange::Revoke(range) => MemoryUpdate::Unmap(range),
        }
    }
}

struct MemorySnapshot {
    revision: MemoryRevision,
    mappings: Vec<MappingLease>,
}

/// Immutable RAM view prepared before hardware binding for instruction decode.
///
/// This view owns its backing leases. It has no publication mutex or callback;
/// the control owner replaces it only after the corresponding vCPU parks.
pub(crate) struct DecodeMemory {
    #[cfg(any(test, target_arch = "x86_64"))]
    mappings: Vec<MappingLease>,
}

impl DecodeMemory {
    pub(crate) fn new(_mappings: Vec<MappingLease>) -> Self {
        Self {
            #[cfg(any(test, target_arch = "x86_64"))]
            mappings: _mappings,
        }
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn read_byte(&self, address: GuestPhysAddr) -> DeviceResult<u8> {
        let current = address.as_usize();
        let mapping = self
            .mappings
            .iter()
            .find(|mapping| {
                current >= mapping.range.start.as_usize()
                    && current - mapping.range.start.as_usize() < mapping.range.length
            })
            .ok_or(DeviceError::NotFound)?;
        if !mapping.flags.contains(MappingFlags::READ) {
            return Err(DeviceError::WriteOnly);
        }
        let offset = current - mapping.range.start.as_usize();
        let pointer = mapping
            .host_virtual_extent(offset, 1)
            .ok_or(DeviceError::NotFound)?
            .as_ptr();
        // SAFETY: MappingLease validated this RAM range against its backing;
        // this immutable view retains that backing through the byte load. No
        // guest Rust reference is constructed, including under concurrent guest
        // writes or DMA.
        Ok(unsafe { pointer.read_volatile() })
    }
}

struct Publication {
    snapshot: Arc<MemorySnapshot>,
    open: bool,
    accesses: usize,
}

/// One boot mapping a device callback may keep reaching.
///
/// The authority is the real backing identity plus the exact offset and
/// attributes that mapping had at boot, never the guest address alone: pages
/// that a revoked range released cannot be re-authorized by re-using their GPA.
struct OwnedDmaRoot {
    range: GuestRange,
    /// Weak identity of the boot backing, so a recycled allocation at the same
    /// guest address can never be mistaken for the approved one.
    backing: Weak<RamBacking>,
    backing_offset: usize,
    flags: MappingFlags,
}

impl OwnedDmaRoot {
    /// Reports whether this root authorizes one segment of a served mapping.
    fn serves(
        &self,
        mapping: &MappingLease,
        guest_start: usize,
        count: usize,
        offset: usize,
    ) -> bool {
        let root_start = self.range.start.as_usize();
        let Some(root_end) = root_start.checked_add(self.range.length) else {
            return false;
        };
        if guest_start < root_start
            || guest_start
                .checked_add(count)
                .is_none_or(|end| end > root_end)
        {
            return false;
        }
        // The served bytes must be the same bytes of the same backing this root
        // was minted from; a different owner at the same address is not serviced.
        let delta = guest_start - root_start;
        if self.backing_offset + delta != mapping.backing_offset + offset {
            return false;
        }
        // Attributes are compared exactly: a runtime attribute change is a new
        // mapping decision and needs its own authorization.
        if self.flags != mapping.flags {
            return false;
        }
        self.backing
            .upgrade()
            .is_some_and(|approved| Arc::ptr_eq(&approved, &mapping.backing))
    }
}

struct MemoryState {
    publication: Mutex<Publication>,
    /// Device DMA authority minted from the boot mappings; never widened later.
    device_roots: Box<[OwnedDmaRoot]>,
    notify_idle: Box<dyn Fn() + Send + Sync>,
}

/// Copies guest bytes while retaining one complete mapping revision.
#[derive(Clone)]
pub struct GuestMemoryPort {
    state: Arc<MemoryState>,
}

impl GuestMemoryPort {
    /// Returns the translation revision this port currently serves.
    ///
    /// The publication mutex is held only long enough to copy the revision; the
    /// caller keeps the port (and therefore the backing) alive without it.
    #[cfg(feature = "ram-aperture-test")]
    pub fn revision(&self) -> MemoryRevision {
        self.state.publication.lock_unpoisoned().snapshot.revision
    }

    /// Copies from one revision while retaining its backing for the whole call.
    /// This task-context operation returns an error while access is closed.
    pub fn read_bytes(&self, address: GuestPhysAddr, output: &mut [u8]) -> AxVmResult {
        self.with_access(|access| access.read(address, output))
            .map_err(|error| AxVmError::device("admit guest memory read", error))?
            .map_err(|error| AxVmError::device("copy guest memory read", error))
    }

    /// Copies into guest RAM without returning a guest reference. Access may
    /// block in task context; it is refused during translation publication.
    pub fn write_bytes(&self, address: GuestPhysAddr, input: &[u8]) -> AxVmResult {
        self.with_access(|access| access.write(address, input))
            .map_err(|error| AxVmError::device("admit guest memory write", error))?
            .map_err(|error| AxVmError::device("copy guest memory write", error))
    }

    pub(crate) fn new(
        boot: &CommittedMappings,
        notify_idle: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        // The verified boot snapshot alone grants DMA access. A later
        // publication can change the served mappings but never these roots.
        let revision = boot.revision();
        let mappings = boot.host_leases();
        let device_roots = mappings
            .iter()
            .map(|mapping| OwnedDmaRoot {
                range: mapping.range,
                backing: Arc::downgrade(&mapping.backing),
                backing_offset: mapping.backing_offset,
                flags: mapping.flags,
            })
            .collect();
        Self {
            state: Arc::new(MemoryState {
                publication: Mutex::new(Publication {
                    snapshot: Arc::new(MemorySnapshot { revision, mappings }),
                    open: true,
                    accesses: 0,
                }),
                device_roots,
                notify_idle: Box::new(notify_idle),
            }),
        }
    }

    pub(crate) fn close(&self) {
        self.state.publication.lock_unpoisoned().open = false;
    }

    /// Holds one revision and access admission for an entire scoped DMA call.
    pub(crate) fn with_access<T>(
        &self,
        operation: impl FnOnce(&mut dyn GuestMemoryAccess) -> T,
    ) -> DeviceResult<T> {
        let mut access = self.acquire()?;
        Ok(operation(&mut access))
    }

    /// Holds one revision for an entire device DMA callback and admits only the
    /// boot mappings whose backing and attributes this run really owned.
    ///
    /// The decision and the copied bytes come from the same access lease, so one
    /// callback never observes two revisions. A revision installed later stays
    /// reachable for task-context copies yet adds no device authority, not even
    /// when it re-uses the guest address of a revoked range.
    pub(crate) fn with_device_access<T>(
        &self,
        operation: impl FnOnce(&mut dyn GuestMemoryAccess) -> T,
    ) -> DeviceResult<T> {
        let mut access = self.acquire()?;
        let mut scoped = DeviceScopedMemory {
            access: &mut access,
            roots: &self.state.device_roots,
        };
        Ok(operation(&mut scoped))
    }

    /// Validates an entire RAM buffer before an external operation consumes it.
    /// The access lease retains this exact revision through the operation.
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn with_access_range<T>(
        &self,
        address: GuestPhysAddr,
        length: usize,
        required: MappingFlags,
        operation: impl FnOnce(&mut dyn GuestMemoryAccess) -> T,
    ) -> DeviceResult<T> {
        let mut access = self.acquire()?;
        access.validate_range(address, length, required)?;
        Ok(operation(&mut access))
    }

    pub(crate) fn quiescent(&self) -> bool {
        self.state.publication.lock_unpoisoned().accesses == 0
    }

    pub(crate) fn publish(
        &self,
        revision: MemoryRevision,
        mappings: Vec<MappingLease>,
    ) -> AxVmResult<()> {
        self.publish_after(revision, mappings, || Ok(()))
    }

    /// The owner alone changes admission and keeps it closed through `confirm`.
    /// Check publication before confirming PCI configuration, and run endpoint
    /// callbacks without a guest-memory lock.
    pub(crate) fn publish_after(
        &self,
        revision: MemoryRevision,
        mappings: Vec<MappingLease>,
        confirm: impl FnOnce() -> AxVmResult,
    ) -> AxVmResult {
        {
            let state = self.state.publication.lock_unpoisoned();
            if state.open || state.accesses != 0 {
                return Err(AxVmError::resource_unavailable(
                    "publish guest memory",
                    "access admission is not quiescent",
                ));
            }
        }
        let snapshot = Arc::new(MemorySnapshot { revision, mappings });
        confirm()?;
        let retired = {
            let mut state = self.state.publication.lock_unpoisoned();
            debug_assert!(!state.open && state.accesses == 0);
            std::mem::replace(&mut state.snapshot, snapshot)
        };
        drop(retired);
        Ok(())
    }

    /// Withdraws backing ownership from closed ports after hardware retirement.
    pub(crate) fn retire(&self) -> AxVmResult {
        let revision = self.state.publication.lock_unpoisoned().snapshot.revision;
        self.publish(revision, Vec::new())
    }

    pub(crate) fn reopen(&self, expected: MemoryRevision) -> AxVmResult<()> {
        let mut state = self.state.publication.lock_unpoisoned();
        if state.snapshot.revision != expected {
            return Err(AxVmError::resource_unavailable(
                "open guest memory",
                "unexpected memory revision",
            ));
        }
        state.open = true;
        Ok(())
    }

    fn acquire(&self) -> DeviceResult<AccessLease> {
        let mut publication = self.state.publication.lock_unpoisoned();
        if !publication.open {
            return Err(memory_closed());
        }
        publication.accesses = publication
            .accesses
            .checked_add(1)
            .ok_or_else(memory_closed)?;
        Ok(AccessLease {
            state: self.state.clone(),
            snapshot: publication.snapshot.clone(),
        })
    }
}

struct AccessLease {
    state: Arc<MemoryState>,
    snapshot: Arc<MemorySnapshot>,
}

impl AccessLease {
    #[cfg(target_arch = "riscv64")]
    fn validate_range(
        &self,
        start: GuestPhysAddr,
        length: usize,
        required: MappingFlags,
    ) -> DeviceResult {
        let end = start
            .as_usize()
            .checked_add(length)
            .ok_or(DeviceError::OutOfRange {
                addr: start.as_usize() as u64,
            })?;
        let mut current = start.as_usize();
        while current < end {
            let mapping = self
                .snapshot
                .mappings
                .iter()
                .find(|mapping| {
                    let begin = mapping.range.start.as_usize();
                    current >= begin && current - begin < mapping.range.length
                })
                .ok_or(DeviceError::NotFound)?;
            if !mapping.flags.contains(required) {
                return Err(if required.contains(MappingFlags::WRITE) {
                    DeviceError::ReadOnly
                } else {
                    DeviceError::WriteOnly
                });
            }
            current += (mapping.range.length - (current - mapping.range.start.as_usize()))
                .min(end - current);
        }
        Ok(())
    }

    /// Splits one access into the mapping segments that serve it.
    ///
    /// Coverage, permission and order live here once, so the copy path, the
    /// validation path and any caller that needs to inspect segments all agree on
    /// where a segment starts, how far it reaches and what it is allowed to do.
    fn for_each_segment(
        &self,
        start: GuestPhysAddr,
        length: usize,
        write: bool,
        mut visit: impl FnMut(&MappingLease, usize, usize) -> DeviceResult<()>,
    ) -> DeviceResult<()> {
        let end = start
            .as_usize()
            .checked_add(length)
            .ok_or(DeviceError::OutOfRange {
                addr: start.as_usize() as u64,
            })?;
        let mut served = 0;
        while served < length {
            let current = start.as_usize() + served;
            let mapping = self
                .snapshot
                .mappings
                .iter()
                .find(|mapping| {
                    let begin = mapping.range.start.as_usize();
                    current >= begin && current - begin < mapping.range.length
                })
                .ok_or(DeviceError::NotFound)?;
            let required = if write {
                MappingFlags::WRITE
            } else {
                MappingFlags::READ
            };
            if !mapping.flags.contains(required) {
                return Err(if write {
                    DeviceError::ReadOnly
                } else {
                    DeviceError::WriteOnly
                });
            }
            let offset = current - mapping.range.start.as_usize();
            let count = (mapping.range.length - offset).min(end - current);
            visit(mapping, offset, count)?;
            served += count;
        }
        Ok(())
    }

    fn copy(
        &self,
        start: GuestPhysAddr,
        length: usize,
        write: bool,
        mut byte: impl FnMut(usize, *mut u8),
    ) -> DeviceResult {
        let mut copied = 0;
        self.for_each_segment(start, length, write, |mapping, offset, count| {
            let address = mapping
                .host_virtual_extent(offset, count)
                .ok_or(DeviceError::NotFound)?
                .as_usize();
            for index in 0..count {
                byte(copied + index, (address + index) as *mut u8);
            }
            if write {
                crate::arch::current::make_guest_memory_visible(address.into(), count);
            }
            copied += count;
            Ok(())
        })
    }

    /// Validates every segment a device callback would copy before any byte moves.
    ///
    /// A transfer that spans several adjacent boot mappings stays one accepted
    /// access because each segment is checked against its own root; a segment
    /// whose backing or attributes changed is refused as a whole.
    fn admit_device(
        &self,
        start: GuestPhysAddr,
        length: usize,
        write: bool,
        roots: &[OwnedDmaRoot],
    ) -> DeviceResult<()> {
        self.for_each_segment(start, length, write, |mapping, offset, count| {
            let guest_start = mapping.range.start.as_usize() + offset;
            if roots
                .iter()
                .any(|root| root.serves(mapping, guest_start, count, offset))
            {
                return Ok(());
            }
            Err(DeviceError::AccessDenied {
                operation: "access guest memory for device DMA",
                detail: format!(
                    "guest range {guest_start:#x}..{:#x} is not RAM this run owned at boot",
                    guest_start + count
                ),
            })
        })
    }
}

impl Drop for AccessLease {
    fn drop(&mut self) {
        let idle = {
            let mut publication = self.state.publication.lock_unpoisoned();
            publication.accesses -= 1;
            publication.accesses == 0 && !publication.open
        };
        if idle {
            (self.state.notify_idle)();
        }
    }
}

impl GuestMemoryAccess for AccessLease {
    fn read(&mut self, addr: GuestPhysAddr, out: &mut [u8]) -> DeviceResult {
        self.copy(addr, out.len(), false, |index, pointer| {
            // SAFETY: the access lease validated this RAM byte and retains its
            // backing. Volatile loads expose no Rust reference to guest bytes.
            out[index] = unsafe { pointer.read_volatile() };
        })
    }

    fn write(&mut self, addr: GuestPhysAddr, data: &[u8]) -> DeviceResult {
        self.copy(addr, data.len(), true, |index, pointer| {
            // SAFETY: the access lease validated write permission and retains
            // the backing. The only Rust slice is the caller-owned input.
            unsafe { pointer.write_volatile(data[index]) };
        })
    }
}

impl GuestMemoryAccess for GuestMemoryPort {
    fn read(&mut self, addr: GuestPhysAddr, output: &mut [u8]) -> DeviceResult {
        self.with_access(|access| access.read(addr, output))?
    }

    fn write(&mut self, addr: GuestPhysAddr, input: &[u8]) -> DeviceResult {
        self.with_access(|access| access.write(addr, input))?
    }
}

/// Device-visible view of one admitted revision, bounded by the boot authority.
///
/// Each access is validated against the same lease that serves its bytes, so the
/// decision cannot pass on one revision while the copy reads another.
struct DeviceScopedMemory<'a> {
    access: &'a mut AccessLease,
    roots: &'a [OwnedDmaRoot],
}

impl GuestMemoryAccess for DeviceScopedMemory<'_> {
    fn read(&mut self, addr: GuestPhysAddr, output: &mut [u8]) -> DeviceResult {
        self.access
            .admit_device(addr, output.len(), false, self.roots)?;
        self.access.read(addr, output)
    }

    fn write(&mut self, addr: GuestPhysAddr, input: &[u8]) -> DeviceResult {
        self.access
            .admit_device(addr, input.len(), true, self.roots)?;
        self.access.write(addr, input)
    }
}

fn memory_closed() -> DeviceError {
    DeviceError::InvalidState {
        operation: "access guest memory",
        detail: "memory access admission is closed".into(),
    }
}

// Owned-grant validity is only provable with the host provider's real pages.
#[cfg(all(test, feature = "host-test", not(target_os = "none")))]
mod tests {
    use super::*;

    const PAGE: usize = ax_memory_addr::PAGE_SIZE_4K;
    const BASE: usize = 0x2000_0000;

    fn revision(sequence: u64) -> MemoryRevision {
        MemoryRevision {
            run: crate::RunId::new(crate::VmKey::new(1, 1), 1),
            sequence,
        }
    }

    fn allocated(gpa: usize, flags: MappingFlags) -> MappingLease {
        MappingLease::allocate(
            GuestRange::new(GuestPhysAddr::from(gpa), PAGE).expect("page range"),
            flags,
        )
        .expect("host-provided guest RAM")
    }

    #[test]
    fn a_sealed_insert_allocates_its_own_owned_ram_and_refuses_other_attributes() {
        let writable = MappingFlags::READ | MappingFlags::WRITE;
        let range = GuestRange::new(GuestPhysAddr::from(BASE), PAGE).expect("page range");
        // The request allocates the pages itself, so the caller never holds a
        // lease it could clone into a second request or replay against a second VM.
        let request = OwnedRamUpdate::allocate(revision(1), range, writable)
            .expect("host-provided write-back page");
        assert_eq!(request.expected(), revision(1));
        assert_eq!(request.range(), range);
        // Device memory, cache-inhibited memory and read-only host backing are
        // refused by name instead of being inferred from the flags a caller passes.
        for flags in [
            writable | MappingFlags::DEVICE,
            writable | MappingFlags::UNCACHED,
            MappingFlags::READ,
        ] {
            assert!(
                OwnedRamUpdate::allocate(revision(1), range, flags).is_err(),
                "flags {flags:?} must not become an owned RAM grant"
            );
        }
    }

    #[test]
    fn an_owned_grant_rejects_attributes_host_backing_never_has() {
        let writable = MappingFlags::READ | MappingFlags::WRITE;
        // Allocated host backing is write-back; an uncached or read-only claim is
        // not the attribute this grant would install, so it is refused instead of
        // being recorded as if the caller had proven it.
        assert!(
            CommittedMappings::from_leases(
                revision(1),
                &[allocated(BASE, writable | MappingFlags::UNCACHED)]
            )
            .is_err()
        );
        assert!(
            CommittedMappings::from_leases(revision(1), &[allocated(BASE, MappingFlags::READ)])
                .is_err()
        );
        assert!(CommittedMappings::from_leases(revision(1), &[allocated(BASE, writable)]).is_ok());
    }

    #[test]
    fn an_owned_grant_rejects_a_second_guest_view_of_the_same_host_pages() {
        let owner = allocated(BASE, MappingFlags::READ | MappingFlags::WRITE);
        // A second lease over the same backing places other guest pages on host
        // pages the first grant already owns; no lease chain proves that is the
        // same attribute-identical view, so the snapshot refuses it.
        let alias = MappingLease::new(
            GuestRange::new(GuestPhysAddr::from(BASE + PAGE), PAGE).expect("page range"),
            MappingFlags::READ | MappingFlags::WRITE,
            owner.backing.clone(),
            0,
        )
        .expect("lease over the same backing");
        assert!(CommittedMappings::from_leases(revision(1), &[owner, alias]).is_err());
    }

    #[test]
    fn deferred_host_windows_survive_ram_revisions_without_becoming_ram() {
        let rw = MappingFlags::READ | MappingFlags::WRITE;
        let mmio = VmStage2Mapping {
            gpa: (BASE + 4 * PAGE).into(),
            hpa: (BASE + 8 * PAGE).into(),
            size: PAGE,
            flags: MappingFlags::DEVICE | rw,
            kind: crate::layout::VmRegionKind::Passthrough,
        };
        let initial = CommittedMappings::from_leases(revision(1), &[allocated(BASE, rw)])
            .unwrap()
            .with_device_windows(&[], &[mmio], None, false, None);
        let window = GuestRange::new(mmio.gpa, PAGE).unwrap();
        assert!(initial.overlaps_device_window(window));
        assert!(initial.permits_host_fault(mmio.gpa, MappingFlags::READ));
        assert!(!initial.permits_host_fault(mmio.gpa, MappingFlags::EXECUTE));

        let grant = allocated(BASE + PAGE, rw);
        let grant_range = grant.range;
        let next = initial
            .commit(&MemoryUpdate::Map(grant), revision(2))
            .unwrap();
        assert!(next.overlaps_device_window(window));
        let ram: Vec<_> = next.translations().collect();
        assert_eq!(ram.len(), 2);
        assert!(
            ram.iter()
                .all(|mapping| !mapping.flags.contains(MappingFlags::DEVICE))
        );

        let mut next = next.with_revision(revision(3));
        next.activate_host_windows();
        assert!(!next.permits_host_fault(mmio.gpa, MappingFlags::READ));
        assert!(matches!(
            next.active_host_windows().next(),
            Some((HostDmaBlocker::HostMapping { .. }, []))
        ));
        let revoked = next
            .commit(&MemoryUpdate::Unmap(grant_range), revision(4))
            .unwrap();
        assert!(revoked.translations().any(|mapping| {
            mapping.guest == mmio.gpa && mapping.host == mmio.hpa && mapping.flags == mmio.flags
        }));
        assert!(
            revoked
                .translations()
                .all(|mapping| mapping.guest != grant_range.start())
        );
        assert_eq!(revoked.host_leases().len(), 1);
    }

    #[test]
    fn exclusive_boot_grants_never_enter_host_views() {
        let flags = MappingFlags::READ | MappingFlags::WRITE;
        let shared = allocated(BASE, flags);
        let private = GuestPhysAddr::from(BASE + PAGE);
        let request = HostRamRequest::new(NonZeroUsize::MIN, PAGE, PAGE, None).unwrap();
        let backing = RamBacking::allocate(request, GuestRamAccess::GuestExclusive).unwrap();
        let exclusive =
            MappingLease::new(GuestRange::new(private, PAGE).unwrap(), flags, backing, 0).unwrap();
        let boot = CommittedMappings::from_leases(revision(1), &[shared, exclusive]).unwrap();
        assert_eq!(boot.grants().len(), 2);
        let port = GuestMemoryPort::new(&boot, || {});
        for sequence in 1..=2 {
            if sequence == 2 {
                port.close();
                let next = boot.with_revision(revision(sequence));
                port.publish(next.revision(), next.host_leases()).unwrap();
                port.reopen(next.revision()).unwrap();
            }
            port.write_bytes(GuestPhysAddr::from(BASE), &[1]).unwrap();
            assert!(port.read_bytes(private, &mut [0]).is_err());
            assert!(port.write_bytes(private, &[2]).is_err());
            assert!(
                port.with_device_access(|access| access.read(private, &mut [0]))
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn a_device_callback_reaches_only_ram_this_run_owned_at_boot() {
        let writable = MappingFlags::READ | MappingFlags::WRITE;
        // Two adjacent boot mappings, so one transfer can span both of them.
        let boot = MappingLease::allocate(
            GuestRange::new(GuestPhysAddr::from(BASE), 2 * PAGE).expect("page range"),
            writable,
        )
        .expect("host-provided guest RAM");
        let tail = allocated(BASE + 2 * PAGE, writable);
        let tail_range = tail.range;
        let initial =
            CommittedMappings::from_leases(revision(1), &[boot.clone(), tail.clone()]).unwrap();
        let port = GuestMemoryPort::new(&initial, || {});

        // The shared segment walker splits this transfer at the mapping edge and
        // each segment is authorized by its own boot root, so one device access
        // still covers both adjacent mappings.
        let mut across = [0u8; 3 * PAGE];
        across[0] = 0x5a;
        across[3 * PAGE - 1] = 0xa5;
        port.with_device_access(|memory| memory.write(GuestPhysAddr::from(BASE), &across))
            .expect("admit device write")
            .expect("a transfer across adjacent boot mappings stays one access");
        let mut readback = [0u8; 3 * PAGE];
        port.read_bytes(GuestPhysAddr::from(BASE), &mut readback)
            .expect("task-context read");
        assert_eq!(readback[0], 0x5a);
        assert_eq!(readback[3 * PAGE - 1], 0xa5);

        // Revoke the second mapping and install another owner's pages at the same
        // guest address. Task context reaches the new bytes; the old authority
        // named the released backing, not this address.
        let replacement = allocated(tail_range.start().as_usize(), writable);
        port.close();
        port.publish(revision(2), std::vec![boot.clone(), replacement.clone()])
            .expect("publish the re-used guest address");
        port.reopen(revision(2))
            .expect("reopen the re-used guest address");
        port.write_bytes(tail_range.start(), &[0x11; 4])
            .expect("task-context write into the replacement pages");
        let mut probe = [0u8; 4];
        let refused = port
            .with_device_access(|memory| memory.write(tail_range.start(), &[0x22; 4]))
            .expect("admit device write")
            .expect_err("a revoked address with a different owner is not authorized");
        assert!(matches!(refused, DeviceError::AccessDenied { .. }));
        port.with_device_access(|memory| memory.write(GuestPhysAddr::from(BASE), &[0x33; 4]))
            .expect("admit device write")
            .expect("the surviving boot mapping stays authorized");

        // RAM installed at a fresh address grants no device authority either.
        let inserted = allocated(BASE + 8 * PAGE, writable);
        let inserted_range = inserted.range;
        port.close();
        port.publish(revision(3), std::vec![boot, replacement, inserted])
            .expect("publish the inserted revision");
        port.reopen(revision(3))
            .expect("reopen the inserted revision");
        port.write_bytes(inserted_range.start(), &[0x44; 2])
            .expect("task-context write into inserted RAM");
        let refused = port
            .with_device_access(|memory| memory.read(inserted_range.start(), &mut probe))
            .expect("admit device read")
            .expect_err("a runtime insert grants no device authority");
        assert!(matches!(refused, DeviceError::AccessDenied { .. }));

        // A retired root answers no device callback at all.
        port.close();
        assert!(
            port.with_device_access(|memory| memory.read(GuestPhysAddr::from(BASE), &mut probe))
                .is_err()
        );
        port.retire().expect("retire the served snapshot");
        port.reopen(revision(3))
            .expect("reopen the retired revision");
        let retired = port
            .with_device_access(|memory| memory.read(GuestPhysAddr::from(BASE), &mut probe))
            .expect("admit device read");
        assert!(
            retired.is_err(),
            "a retired root serves no device bytes even after reopen"
        );
    }

    #[test]
    fn a_run_without_boot_owned_ram_grants_no_device_authority() {
        let initial = CommittedMappings::from_leases(revision(1), &[]).unwrap();
        let port = GuestMemoryPort::new(&initial, || {});
        let mut probe = [0u8; 4];
        let refused = port
            .with_device_access(|memory| memory.read(GuestPhysAddr::from(BASE), &mut probe))
            .expect("admit device read")
            .expect_err("a run with no boot-owned pages authorizes nothing");
        // Nothing serves the address either, so the walk refuses it before any
        // root could match; the point is that no device bytes are produced.
        assert!(matches!(
            refused,
            DeviceError::AccessDenied { .. } | DeviceError::NotFound
        ));
    }
    #[test]
    fn closing_memory_keeps_backing_until_access_and_decode_leases_retire() {
        let address = GuestPhysAddr::from(BASE);
        let mapping = allocated(BASE, MappingFlags::READ | MappingFlags::WRITE);
        let backing = Arc::downgrade(&mapping.backing);
        let decode = DecodeMemory::new(vec![mapping.clone()]);
        let boot = CommittedMappings::from_leases(revision(1), &[mapping]).unwrap();
        let port = GuestMemoryPort::new(&boot, || {});
        drop(boot);
        port.write_bytes(address, &[0x5a]).unwrap();

        port.with_access(|reader| {
            port.close();
            assert!(port.write_bytes(address, &[0xff]).is_err());
            assert!(port.retire().is_err());
            let mut byte = [0];
            reader.read(address, &mut byte).unwrap();
            assert_eq!(byte, [0x5a]);
        })
        .unwrap();

        // Retiring the port must not invalidate a separately held decode view.
        port.retire().unwrap();
        assert_eq!(decode.read_byte(address).unwrap(), 0x5a);
        drop(decode);
        assert!(backing.upgrade().is_none());
    }
}
