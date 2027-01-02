//! The MM authorizes host pages. Only axaddrspace builds guest translations.

use alloc::{boxed::Box, vec::Vec};

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr, VirtAddr};
use ax_mm::paging::MappingFlags as UserFlags;
use ax_plat::arch::trap::PageFaultFlags;
use axaddrspace::{
    AddrSpaceError, LinearMapping, MappingOwner, NestedPageTableOps, Stage2Root, guest_ram_flags,
};
use axvm_types::GuestPhysAddr;

use crate::{
    Errno, MmPin, StarryError, StarryResult,
    mm::{
        AddrSpace, FaultResult, MappingGuard, SecondaryMappings, SecondaryPage, SecondaryRetired,
        SecondarySource, TlbRequest, check_access,
    },
    sync::Mutex,
};

/// A trusted backend's factory for fresh second-stage roots.
///
/// # Safety
///
/// Each root must be empty, private and inactive until installed. It must
/// represent exactly the granted pages and permissions, reject unsupported
/// GPAs without truncation, and never free the borrowed user frames. Clearing
/// a successfully installed linear mapping must not fail, sleep or enter MM.
pub unsafe trait GuestTable: NestedPageTableOps + Sized + Send + 'static {
    /// Allocate a new inactive table or return an allocation/backend error.
    fn empty() -> StarryResult<Self>;
}

/// A page-aligned host user range, with a separate guest address per alias.
#[derive(Clone, Copy)]
pub struct UserRegion {
    /// First guest physical address.
    pub guest: GuestPhysAddr,
    /// First virtual address in the owning MM.
    pub user: VirtAddr,
    /// Nonzero length in bytes.
    pub len: usize,
    /// Require writable backing, resolving copy-on-write before publication.
    pub writable: bool,
}

pub(super) struct Memory<T: GuestTable> {
    limit: usize,
    active: Option<Stage2Root<T, Grants>>,
}

impl<T: GuestTable> Memory<T> {
    pub(super) fn new(limit: usize) -> StarryResult<Self> {
        if limit == 0 || !limit.is_multiple_of(PAGE) {
            return Err(Errno::EINVAL.into());
        }
        Ok(Self {
            limit,
            active: None,
        })
    }

    pub(super) fn root(&self) -> StarryResult<PhysAddr> {
        let active = self.active.as_ref().ok_or(Errno::EAGAIN)?;
        Ok(active.root_paddr())
    }
}

struct Grants(Vec<(GuestPhysAddr, Box<SecondaryPage>)>);

// SAFETY: the MM supplies each page after checking the user PTE,
// slot identity and write authorization under the publication lock. Every
// alias holds its own lease. Writers retire the whole root before dropping
// any lease and cannot run concurrently with a loaded CPU.
unsafe impl MappingOwner for Grants {
    fn mappings(&self) -> impl Iterator<Item = LinearMapping> {
        self.0.iter().map(|(guest, page)| LinearMapping {
            guest: *guest,
            host: page.physical(),
            size: PAGE,
            flags: guest_ram_flags(page.writable()),
        })
    }
}

pub(super) fn replace<T: GuestTable>(
    memory: &Mutex<Memory<T>>,
    pin: &MmPin,
    regions: &[UserRegion],
) -> StarryResult {
    let limit = memory.lock().limit;
    let mut previous = Vec::new();
    let result = install(memory, pin, regions, limit, &mut previous);
    if result.is_err() && !previous.is_empty() && memory.lock().active.is_none() {
        // A COW fault may have revoked the old root before staging failed.
        // Only restore a still-authorized layout in the same live MM.
        restore(memory, pin, limit, previous).map_err(|_| Errno::EAGAIN)?;
    }
    result
}

type Layout = Vec<(GuestPhysAddr, SecondarySource)>;

fn install<T: GuestTable>(
    memory: &Mutex<Memory<T>>,
    pin: &MmPin,
    regions: &[UserRegion],
    limit: usize,
    previous: &mut Layout,
) -> StarryResult {
    let count = validate(regions, limit)?;
    let mm = pin.lock_secondary()?;
    if !regions
        .iter()
        .all(|region| mm.can_access_range(region.user, region.len, region.required()))
    {
        return Err(Errno::EFAULT.into());
    }
    let mut grants = Grants::reserve(count)?;
    let mm = prefault(memory, pin, mm, regions, previous)?;
    // Prefaulting can sleep or change PTEs. Recheck all grants under the
    // final MM guard and keep that guard through publication.
    grants.authorize(&mm, regions)?;
    let next = grants.stage(limit)?;
    let old = core::mem::replace(&mut memory.lock().active, next);
    drop(mm);
    drop(old);
    Ok(())
}

fn prefault<'a, T: GuestTable>(
    memory: &Mutex<Memory<T>>,
    pin: &'a MmPin,
    mut mm: MappingGuard<'a>,
    regions: &[UserRegion],
    previous: &mut Layout,
) -> StarryResult<MappingGuard<'a>> {
    for region in regions {
        let mut user = region.user;
        let end = user + region.len;
        while user < end {
            if let Some(next) = mm.secondary_prefault_end(user, region.required()) {
                user = next.min(end);
                continue;
            }
            // Preserve only the identities, and only if we must drop MM.
            if previous.is_empty()
                && let Some(active) = &memory.lock().active
            {
                active.owner().save(previous)?;
            }
            drop(mm);
            region.fault(pin, user)?;
            mm = pin.lock_secondary()?;
            user += PAGE;
        }
    }
    Ok(mm)
}

impl Grants {
    fn reserve(count: usize) -> StarryResult<Self> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(count).map_err(|_| Errno::ENOMEM)?;
        Ok(Self(pages))
    }

    fn authorize(&mut self, mm: &AddrSpace, regions: &[UserRegion]) -> StarryResult {
        for region in regions {
            let mut resolve = mm.secondary_page_resolver(region.writable);
            for offset in (0..region.len).step_by(PAGE) {
                let page = resolve(region.user + offset)?;
                self.0.push((region.guest + offset, page));
            }
        }
        Ok(())
    }

    fn stage<T: GuestTable>(self, limit: usize) -> StarryResult<Option<Stage2Root<T, Self>>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        Stage2Root::prepare(T::empty()?, GuestPhysAddr::from(0), limit, self)
            .map(Some)
            .map_err(mapping_error)
    }

    fn save(&self, previous: &mut Layout) -> StarryResult {
        previous
            .try_reserve_exact(self.0.len())
            .map_err(|_| Errno::ENOMEM)?;
        previous.extend(self.0.iter().map(|(guest, page)| (*guest, page.source())));
        Ok(())
    }
}

fn restore<T: GuestTable>(
    memory: &Mutex<Memory<T>>,
    pin: &MmPin,
    limit: usize,
    previous: Layout,
) -> StarryResult {
    let mut grants = Grants::reserve(previous.len())?;
    let mm = pin.lock_secondary()?;
    for (guest, source) in previous {
        grants.0.push((guest, source.reauthorize(&mm)?));
    }
    let restored = grants.stage(limit)?;
    memory.lock().active = restored;
    Ok(())
}

fn mapping_error(error: AddrSpaceError) -> StarryError {
    match error {
        AddrSpaceError::MappingConflict => Errno::EEXIST.into(),
        AddrSpaceError::MappingState | AddrSpaceError::NeedsRepair => Errno::EIO.into(),
        _ => Errno::EINVAL.into(),
    }
}

impl<T: GuestTable> SecondaryMappings for Mutex<Memory<T>> {
    fn revoke(&self, change: &TlbRequest, retired: &mut SecondaryRetired) {
        let mut memory = self.lock();
        let Some(active) = &memory.active else { return };
        if !active
            .owner()
            .0
            .iter()
            .any(|(_, page)| page.revoked_by(change))
        {
            return;
        }
        // Do not allocate an unmap transaction in an MM callback. Removing
        // the entire snapshot also covers every alias. Reentry now requires
        // an explicit replacement, with a fresh validation of permissions.
        if let Some(root) = memory.active.take() {
            for (_, page) in root.into_owner().0 {
                retired.push(page);
            }
        }
    }
}

fn validate(regions: &[UserRegion], limit: usize) -> StarryResult<usize> {
    let mut pages = 0;
    for (index, region) in regions.iter().enumerate() {
        let start = region.guest.as_usize();
        let end = start.checked_add(region.len).ok_or(Errno::EINVAL)?;
        if region.len == 0
            || end > limit
            || !(start | region.user.as_usize() | region.len).is_multiple_of(PAGE)
            || check_access(region.user.as_usize(), region.len).is_err()
        {
            return Err(Errno::EINVAL.into());
        }
        if regions[..index]
            .iter()
            .any(|other| start < other.guest.as_usize() + other.len && other.guest.as_usize() < end)
        {
            return Err(Errno::EEXIST.into());
        }
        // Disjoint ranges are bounded by the guest address-space size.
        pages += region.len / PAGE;
    }
    Ok(pages)
}

impl UserRegion {
    fn fault(&self, pin: &MmPin, user: VirtAddr) -> StarryResult {
        let access = if self.writable {
            PageFaultFlags::WRITE
        } else {
            PageFaultFlags::READ
        };
        match pin.handle_page_fault_result(user, PageFaultFlags::USER | access) {
            FaultResult::Handled => Ok(()),
            FaultResult::Retry => Err(Errno::EAGAIN.into()),
            FaultResult::NoMemory => Err(Errno::ENOMEM.into()),
            FaultResult::Unmapped | FaultResult::PermissionDenied | FaultResult::Sigbus(_) => {
                Err(Errno::EFAULT.into())
            }
        }
    }

    fn required(&self) -> UserFlags {
        let mut required = UserFlags::USER | UserFlags::READ;
        required.set(UserFlags::WRITE, self.writable);
        required
    }
}
