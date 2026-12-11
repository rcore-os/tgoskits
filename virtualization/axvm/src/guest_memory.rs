//! Revision-bound guest copies and explicit backing ownership.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    vec::Vec,
};

use axdevice_base::{DeviceError, DeviceResult, GuestMemoryAccess};
use axvm_types::{GuestPhysAddr, HostPhysAddr, HostVirtAddr, MappingFlags};

use crate::{
    AxVmError, AxVmResult, RunId,
    host::{
        HostMemory, default_host,
        traits::{HostRam, HostRamRequest},
    },
    sync::MutexExt,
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
///
/// The allocated variant keeps the provider's [`HostRam`] as the only record of
/// the placement and the owner, so no value is copied into a second one.
pub(crate) enum RamBacking {
    /// RAM the host provider allocated for this lease chain.
    Allocated(HostRam),
    /// Legacy reserved-mapping claim pinned by the caller of the unsafe
    /// constructor. It is not authorization evidence for guest RAM and proves
    /// nothing about the configured range; the named RAM schema and platform
    /// grant removes this variant.
    LegacyReserved {
        physical_start: HostPhysAddr,
        virtual_start: HostVirtAddr,
        length: usize,
        /// Lifetime pin supplied by that caller; retained only for its release.
        _owner: Box<dyn Send + Sync>,
    },
}

impl RamBacking {
    /// Allocates guest RAM through the host provider.
    ///
    /// The provider publishes the pages zeroed. The host lines of the published
    /// extent are released as well, because a guest can write this RAM with
    /// translation and caches off before any other cache maintenance runs.
    pub(crate) fn allocate(request: HostRamRequest) -> AxVmResult<Arc<Self>> {
        let ram = default_host()
            .allocate_ram(request)
            .ok_or(AxVmError::OutOfMemory {
                operation: "allocate guest RAM",
            })?;
        crate::arch::current::make_guest_memory_visible(ram.virtual_start(), ram.length());
        Ok(Arc::new(Self::Allocated(ram)))
    }

    /// Retains the legacy reserved-mapping claim of one configured range.
    ///
    /// This branch is kept only until the named RAM schema and platform grant
    /// replaces it. It records what the configuration claimed; it does not make
    /// that claim trustworthy and never widens the claimed range.
    ///
    /// # Safety
    ///
    /// `owner` must keep both host starts reachable with CPU access permission
    /// for `length` bytes until its final strong reference ends, and `length`
    /// must be exactly the claimed range. This constructor must not be used for
    /// MMIO or an unreserved host page.
    pub(crate) unsafe fn legacy_reserved(
        physical_start: HostPhysAddr,
        virtual_start: HostVirtAddr,
        length: usize,
        owner: Arc<dyn Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self::LegacyReserved {
            physical_start,
            virtual_start,
            length,
            _owner: Box::new(owner),
        })
    }

    /// Host physical start of the published bytes.
    pub(crate) fn physical_start(&self) -> HostPhysAddr {
        match self {
            Self::Allocated(ram) => ram.physical_start(),
            Self::LegacyReserved { physical_start, .. } => *physical_start,
        }
    }

    /// Host virtual start of the published bytes.
    pub(crate) fn address(&self) -> HostVirtAddr {
        match self {
            Self::Allocated(ram) => ram.virtual_start(),
            Self::LegacyReserved { virtual_start, .. } => *virtual_start,
        }
    }

    /// Published byte length; allocator rounding is not included.
    pub(crate) fn length(&self) -> usize {
        match self {
            Self::Allocated(ram) => ram.length(),
            Self::LegacyReserved { length, .. } => *length,
        }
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
pub struct MappingLease {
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
        let backing = RamBacking::allocate(request)?;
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
pub enum MemoryUpdate {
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
    /// Returns an error for a reserved-mapping claim, an empty or misaligned
    /// guest range, a misaligned host base, or attributes outside readable
    /// writable write-back RAM.
    pub(crate) fn from_lease(lease: MappingLease) -> AxVmResult<Self> {
        if !matches!(lease.backing.as_ref(), RamBacking::Allocated(_)) {
            return Err(AxVmError::unsupported(
                "commit owned guest RAM",
                "a reserved-mapping claim is not owned RAM",
            ));
        }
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

/// The committed RAM of one run, sorted by guest address and bound to the exact
/// revision it describes.
///
/// This is the only source a control transaction may translate from: the live
/// page table is compared against it, never used to authorize an install. It is
/// built from the run's leases, so replaying an old revision or installing a
/// range nobody owns is rejected instead of being derived from the current table.
#[derive(Clone)]
pub(crate) struct CommittedRam {
    revision: MemoryRevision,
    grants: Vec<OwnedRamGrant>,
}

impl CommittedRam {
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
        Ok(Self { revision, grants })
    }

    /// Returns the revision these grants describe.
    pub(crate) const fn revision(&self) -> MemoryRevision {
        self.revision
    }

    /// Returns the grants in guest-address order.
    pub(crate) fn grants(&self) -> &[OwnedRamGrant] {
        &self.grants
    }

    /// Returns the leases that keep these grants alive.
    pub(crate) fn leases(&self) -> Vec<MappingLease> {
        self.grants
            .iter()
            .cloned()
            .map(OwnedRamGrant::into_lease)
            .collect()
    }

    /// Applies one update and returns the exact snapshot it produces.
    ///
    /// # Errors
    ///
    /// Returns an error when the installed range is not owned RAM, overlaps a
    /// committed guest or host range, or when a removal is not fully covered by
    /// committed grants. The caller keeps its previous snapshot in every case.
    pub(crate) fn commit(&self, update: &MemoryUpdate, next: MemoryRevision) -> AxVmResult<Self> {
        let mut grants = self.grants.clone();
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
            grants,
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

struct MemoryState {
    publication: Mutex<Publication>,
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
        revision: MemoryRevision,
        mappings: Vec<MappingLease>,
        notify_idle: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Arc::new(MemoryState {
                publication: Mutex::new(Publication {
                    snapshot: Arc::new(MemorySnapshot { revision, mappings }),
                    open: true,
                    accesses: 0,
                }),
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
        let retired = {
            let mut state = self.state.publication.lock_unpoisoned();
            if state.open || state.accesses != 0 {
                return Err(AxVmError::resource_unavailable(
                    "publish guest memory",
                    "access admission is not quiescent",
                ));
            }
            std::mem::replace(
                &mut state.snapshot,
                Arc::new(MemorySnapshot { revision, mappings }),
            )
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

    fn copy(
        &self,
        start: GuestPhysAddr,
        length: usize,
        write: bool,
        mut byte: impl FnMut(usize, *mut u8),
    ) -> DeviceResult {
        start
            .as_usize()
            .checked_add(length)
            .ok_or(DeviceError::OutOfRange {
                addr: start.as_usize() as u64,
            })?;
        let mut copied = 0;
        while copied < length {
            let current = start.as_usize() + copied;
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
            let count = (mapping.range.length - offset).min(length - copied);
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
        }
        Ok(())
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
            CommittedRam::from_leases(
                revision(1),
                &[allocated(BASE, writable | MappingFlags::UNCACHED)]
            )
            .is_err()
        );
        assert!(
            CommittedRam::from_leases(revision(1), &[allocated(BASE, MappingFlags::READ)]).is_err()
        );
        assert!(CommittedRam::from_leases(revision(1), &[allocated(BASE, writable)]).is_ok());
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
        assert!(CommittedRam::from_leases(revision(1), &[owner, alias]).is_err());
    }
}
