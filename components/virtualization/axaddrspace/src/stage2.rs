//! Off-line materialization of an owned second-stage translation snapshot.

use ax_memory_addr::PhysAddr;
use axvm_types::{GuestPhysAddr, MappingFlags};

use crate::{AddrSpace, AddrSpaceResult, LinearMapping, NestedPageTableOps};

/// Stage-two permissions for ordinary, executable guest RAM only.
///
/// NPT checks guest accesses as user accesses, independent of guest privilege.
/// EPT encodes only the R/W/X bits. Each alias needs its own write grant.
pub const fn guest_ram_flags(writable: bool) -> MappingFlags {
    let ram = MappingFlags::READ
        .union(MappingFlags::EXECUTE)
        .union(MappingFlags::USER);
    if writable {
        ram.union(MappingFlags::WRITE)
    } else {
        ram
    }
}

/// A validated, immutable snapshot of RAM grants and reserved device windows.
///
/// # Safety
///
/// All returned extents must be authorized for this guest and their declared
/// access. Implementations must hold their backing or an enclosing resource
/// lease until the snapshot is retired. Cloning or aliasing a grant must not
/// extend access beyond that authorization. Only trusted host adapters can
/// turn physical addresses into such grants.
pub unsafe trait MappingOwner {
    /// The exact translations authorized by this snapshot.
    fn mappings(&self) -> impl Iterator<Item = LinearMapping>;
}

/// An inactive or retained root together with its backing. The table must
/// drop before its owner, including on failed construction.
pub struct Stage2Root<T: NestedPageTableOps, M: MappingOwner> {
    space: AddrSpace<T>,
    owner: M,
}

impl<T: NestedPageTableOps, M: MappingOwner> Stage2Root<T, M> {
    /// Build in isolation. No mapping becomes visible in the running root
    /// when a later range fails validation or table allocation.
    pub fn prepare(table: T, base: GuestPhysAddr, size: usize, owner: M) -> AddrSpaceResult<Self> {
        let mut staged = Self {
            space: AddrSpace::new_empty(table, base, size)?,
            owner,
        };
        Self::populate_inactive(&mut staged.space, &staged.owner)?;
        Ok(staged)
    }

    /// Materialize a boot root that cannot be entered yet. The caller owns
    /// both objects and must discard the inactive table on construction error.
    pub fn populate_inactive(space: &mut AddrSpace<T>, owner: &M) -> AddrSpaceResult {
        for mapping in owner.mappings() {
            space.map_linear(mapping.guest, mapping.host, mapping.size, mapping.flags)?;
        }
        Ok(())
    }

    /// Root for the architecture adapter's install request.
    pub fn root_paddr(&self) -> PhysAddr {
        self.space.page_table_root()
    }

    /// Backing retained until every user has retired this root.
    pub fn owner(&self) -> &M {
        &self.owner
    }

    /// Destroy a retired table before returning the backing for deferred release.
    /// The caller must first exclude new users and finish hardware retirement.
    pub fn into_owner(self) -> M {
        drop(self.space);
        self.owner
    }

    /// Exchange both parts under the VM owner's publication lock. The caller
    /// must retain the previous root through all hardware invalidations.
    #[must_use]
    pub fn replace(mut self, space: &mut AddrSpace<T>, owner: &mut M) -> Self {
        core::mem::swap(&mut self.space, space);
        core::mem::swap(&mut self.owner, owner);
        self
    }
}
