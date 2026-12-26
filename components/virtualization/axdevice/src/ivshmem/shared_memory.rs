//! Host-memory contract of one ivshmem link's shared BAR2.
//!
//! A link asks an injected [`SharedMemoryProvider`] for the host memory behind
//! its shared BAR2. The [`SharedMemoryRequest`] states the size, the alignment
//! and the memory type the link needs, and nothing more: it is a constraint on
//! what may be handed over, never evidence of what was. Only the
//! [`SharedMemory`] owner a provider returns describes the storage that really
//! exists, which cache attributes its bytes really carry, and who has to give
//! them back.
//!
//! [`SharedMemoryGrant`] is the read-only view a link and its stage-2 plans
//! keep: it is derived from that owner, checks the owner's real descriptors
//! against the request, and refuses storage that does not meet it instead of
//! repeating the request back as if it were a fact.
//!
//! Retirement is explicit and consuming. Dropping an owner without
//! [`SharedMemory::retire`] keeps its storage: a link may return memory only
//! after the control side proved that no guest mapping, no vCPU access and no
//! device transaction can reach the bytes any more, and no destructor or
//! reference count can make that proof on the caller's behalf.

use alloc::boxed::Box;

use super::error::IvshmemError;

/// Cache attributes requested for, and confirmed of, one shared BAR2.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SharedMemoryType {
    /// Normal non-cacheable storage: every CPU and device access reaches
    /// memory directly, so no cache line has to change ownership.
    NonCacheable,
    /// Ordinary write-back storage inside one cache-coherent shareability
    /// domain that every attached CPU and device participates in.
    WriteBack,
}

/// What one link asks a provider for.
///
/// The request is derived from the frozen link profile, so every peer of a
/// link asks for the same bytes. It deliberately carries no authority: a
/// provider may satisfy it with a larger allocation, and the grant publishes
/// only the requested extent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SharedMemoryRequest {
    size: u64,
    alignment: u64,
    memory_type: SharedMemoryType,
}

impl SharedMemoryRequest {
    /// Creates one request for `size` bytes aligned to `alignment` with the
    /// cache attributes named by `memory_type`.
    pub const fn new(size: u64, alignment: u64, memory_type: SharedMemoryType) -> Self {
        Self {
            size,
            alignment,
            memory_type,
        }
    }

    /// Returns the number of bytes the caller needs.
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Returns the required byte alignment of both allocation bases.
    pub const fn alignment(&self) -> u64 {
        self.alignment
    }

    /// Returns the requested cache attributes.
    pub const fn memory_type(&self) -> SharedMemoryType {
        self.memory_type
    }
}

/// OS-independent owner of the host memory behind one shared BAR2.
///
/// An owner is move-only: it is created by a provider, retained by every plan
/// that publishes its addresses, and consumed by [`Self::retire`]. It publishes
/// raw addresses only, because after the first peer maps these bytes a Rust
/// slice or reference would no longer describe them: other agents may write
/// them at any time.
///
/// # Safety
///
/// Every implementor must uphold all of the following.
///
/// * [`Self::hpa_base`] and [`Self::cpu_virtual_base`] are the bases of the
///   same allocation, they are aligned as the caller asked, and
///   [`Self::size`] bytes from either base are real, usable, initialized
///   (zeroed) storage this owner alone holds. The kernel base is a permanent
///   writable mapping of exactly those bytes, so a host-side access reaches the
///   frames a guest maps through the physical base.
/// * [`Self::memory_type`] reports the attributes every alias of those bytes
///   really carries. An owner never retypes its run and never reports a
///   favourable type it cannot prove.
/// * The owner hands out no `&[u8]`, `&mut [u8]` or other reference over the
///   bytes, and no method claims exclusive Rust access to them.
/// * Dropping the owner without calling [`Self::retire`] keeps its storage
///   instead of returning it, because a destructor cannot know that every guest
///   mapping and every device transaction has ended.
pub unsafe trait SharedMemory: Send + Sync {
    /// Returns the host-physical base of the allocation.
    fn hpa_base(&self) -> u64;

    /// Returns the permanent kernel-visible base of the same allocation.
    ///
    /// The pointer stays valid for [`Self::size`] bytes until this owner is
    /// retired. Consumers use it for bounded raw accesses only.
    fn cpu_virtual_base(&self) -> *mut u8;

    /// Returns the number of bytes this owner really holds from both bases.
    fn size(&self) -> u64;

    /// Returns the cache attributes every alias of these bytes carries.
    fn memory_type(&self) -> SharedMemoryType;

    /// Consumes the owner and gives its storage back.
    ///
    /// This is the only path that returns the storage. Implementations whose
    /// storage cannot be given back safely (a converted non-cacheable run whose
    /// attribute restoration failed, for example) keep it and report the
    /// refusal instead of handing out memory of unknown attributes.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that nothing reaches the bytes any more: no
    /// CPU executes an access to them on any core or through any alias, every
    /// mapping of them is unpublished with its TLB entries invalidated, and
    /// every device attachment is dropped with no in-flight transaction and no
    /// address of the run programmed anywhere.
    unsafe fn retire(self: Box<Self>) -> Result<(), IvshmemError>;
}

/// Host memory provider of ivshmem link backing, injected at registry creation.
///
/// # Safety
///
/// Every owner returned for a request must satisfy [`SharedMemory`]: its
/// descriptors describe the real allocation, its reported memory type is the
/// attribute the storage really carries, and it owns the only handle to the
/// storage. A provider that cannot offer the requested memory type reports
/// [`IvshmemError::UnsupportedSharedMemory`] instead of returning storage of
/// another type.
pub unsafe trait SharedMemoryProvider: Send + Sync {
    /// Acquires one owner that satisfies `request`.
    ///
    /// The returned owner may hold more bytes than requested; only the
    /// requested extent is published. The bytes are initialized before the
    /// owner leaves the provider, and their addresses are published to no other
    /// agent yet.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::AllocationFailed`] when the allocation cannot be
    /// served and [`IvshmemError::UnsupportedSharedMemory`] when this provider
    /// has no implementation of the requested memory type.
    fn acquire(&self, request: SharedMemoryRequest) -> Result<Box<dyn SharedMemory>, IvshmemError>;
}

/// Validated, read-only view of one provider-owned run.
///
/// The grant keeps the owner, so every address it reports stays valid while a
/// stage-2 plan, a trap-side accessor or a lifetime epoch still uses the bytes.
/// It reports the requested extent and the attributes the owner really
/// carries, never a value copied from the request alone.
pub struct SharedMemoryGrant {
    owner: Box<dyn SharedMemory>,
    hpa_base: u64,
    size: u64,
    alignment: u64,
    memory_type: SharedMemoryType,
}

impl SharedMemoryGrant {
    /// Derives the read-only view of `owner` for `request`.
    ///
    /// # Errors
    ///
    /// Returns [`IvshmemError::InvalidBacking`] when the request itself cannot
    /// describe a shared BAR2, or when the owner's real descriptors do not
    /// satisfy it: too few bytes, a misaligned or null base, an unrepresentable
    /// range, or cache attributes other than the requested ones. A rejected
    /// owner is retired before this call returns, because its addresses never
    /// left the constructor.
    pub fn new(
        owner: Box<dyn SharedMemory>,
        request: SharedMemoryRequest,
    ) -> Result<Self, IvshmemError> {
        if let Err(error) = validate(&*owner, request) {
            // The rejected owner never left this constructor: no page table, no
            // device and no peer received its addresses, so it is safe to give
            // the storage back instead of leaving a never-published run behind.
            // SAFETY: the owner was acquired by this call and its descriptors
            // were not published to any other agent.
            if let Err(retire_error) = unsafe { owner.retire() } {
                warn!("ivshmem could not retire a rejected shared backing: {retire_error}");
            }
            return Err(error);
        }
        Ok(Self {
            hpa_base: owner.hpa_base(),
            size: request.size(),
            alignment: request.alignment(),
            memory_type: owner.memory_type(),
            owner,
        })
    }

    /// Returns the host-physical base the plan derives stage-2 mappings from.
    pub const fn hpa_base(&self) -> u64 {
        self.hpa_base
    }

    /// Returns the published byte extent, which is the requested extent.
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Returns the alignment both published bases were checked against.
    pub const fn alignment(&self) -> u64 {
        self.alignment
    }

    /// Returns the cache attributes the storage really carries.
    pub const fn memory_type(&self) -> SharedMemoryType {
        self.memory_type
    }

    /// Returns the permanent kernel-visible base of the retained storage.
    ///
    /// Only bounded raw accesses are allowed through it: the bytes stay shared
    /// with guests and devices after this call, so no Rust reference or slice
    /// may describe them.
    pub(crate) fn cpu_virtual_base(&self) -> *mut u8 {
        self.owner.cpu_virtual_base()
    }

    /// Consumes the grant and gives the storage back to its provider.
    ///
    /// # Safety
    ///
    /// The caller must prove that nothing reaches the bytes any more, exactly
    /// as [`SharedMemory::retire`] requires.
    pub unsafe fn retire(self) -> Result<(), IvshmemError> {
        // SAFETY: the caller passed the retirement proof through this call.
        unsafe { self.owner.retire() }
    }
}

/// Checks one owner against the request it was acquired for.
///
/// The checks only compare what the owner reports with what the link needs;
/// the request is never used as proof of the storage.
fn validate(owner: &dyn SharedMemory, request: SharedMemoryRequest) -> Result<(), IvshmemError> {
    const PAGE_SIZE: u64 = 0x1000;
    let reject = |detail: alloc::string::String| IvshmemError::InvalidBacking { detail };
    let size = request.size();
    let alignment = request.alignment();
    if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
        return Err(reject(alloc::format!(
            "requested size {size:#x} is not a non-zero {PAGE_SIZE:#x} multiple"
        )));
    }
    if alignment < PAGE_SIZE || !alignment.is_power_of_two() {
        return Err(reject(alloc::format!(
            "requested alignment {alignment:#x} is not a power of two of at least {PAGE_SIZE:#x}"
        )));
    }
    let (Ok(size), Ok(alignment)) = (usize::try_from(size), usize::try_from(alignment)) else {
        return Err(reject(alloc::format!(
            "requested size {size:#x} or alignment {alignment:#x} does not fit this host"
        )));
    };
    let real_size = owner.size();
    if real_size < size as u64 {
        return Err(reject(alloc::format!(
            "the provider owns {real_size:#x} bytes, less than the requested {size:#x}"
        )));
    }
    let hpa = owner.hpa_base();
    if !hpa.is_multiple_of(alignment as u64) || hpa.checked_add(size as u64).is_none() {
        return Err(reject(alloc::format!(
            "the provider's host-physical base {hpa:#x} is not a {alignment:#x}-aligned, \
             representable start of {size:#x} bytes"
        )));
    }
    let cpu = owner.cpu_virtual_base();
    let cpu_address = cpu as usize;
    if cpu.is_null()
        || !cpu_address.is_multiple_of(alignment)
        || cpu_address.checked_add(size).is_none()
    {
        return Err(reject(alloc::format!(
            "the provider's kernel base is not a {alignment:#x}-aligned, representable start of \
             {size:#x} bytes"
        )));
    }
    let real_type = owner.memory_type();
    if real_type != request.memory_type() {
        return Err(reject(alloc::format!(
            "the provider owns {real_type:?} storage but the link requested {:?}",
            request.memory_type()
        )));
    }
    Ok(())
}
