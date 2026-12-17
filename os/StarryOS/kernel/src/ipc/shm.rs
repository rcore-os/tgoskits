//! SysV shared-memory segment ownership and registry.
//!
//! Syscall decoding stays in syscall::ipc::shm. MM and task teardown use this
//! domain directly; attachment ownership is still being migrated to VMAs.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_runtime::{
    hal::{paging::MappingFlags, time::wall_time},
    task::sync::{RtSpinLock, RwSemaphore},
};
use bytemuck::AnyBitPattern;
use linux_raw_sys::general::*;

use super::{IPC_PRIVATE, IpcPerm};
use crate::{
    StarryError, StarryResult,
    mm::{AddressSpaceMutationOutcome, MmPin, SharedMemoryObject},
    task::{Cred, PidIdentityId, PidNamespaceId, PidSnapshot},
};

/// A `shm_atime`/`shm_dtime`/`shm_ctime` field of Linux `shmid64_ds`.
///
/// 64-bit targets store one 64-bit scalar; 32-bit targets store the Linux
/// little-endian low/high pair of `unsigned long` words, so the field stays
/// 4-byte aligned and the struct has no 32-bit padding.
#[cfg(target_pointer_width = "32")]
type ShmidTime = [__kernel_ulong_t; 2];
#[cfg(not(target_pointer_width = "32"))]
type ShmidTime = __kernel_time64_t;

fn shmid_time_from_secs(secs: u64) -> ShmidTime {
    #[cfg(target_pointer_width = "32")]
    {
        [
            (secs & 0xffff_ffff) as __kernel_ulong_t,
            (secs >> 32) as __kernel_ulong_t,
        ]
    }
    #[cfg(not(target_pointer_width = "32"))]
    {
        secs as __kernel_time64_t
    }
}

/// Data structure describing a shared memory segment.
#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, bytemuck::NoUninit)]
pub struct ShmidDs {
    /// operation permission struct
    pub(crate) shm_perm: IpcPerm,
    /// size of segment in bytes
    shm_segsz: __kernel_size_t,
    /// time of last shmat()
    shm_atime: ShmidTime,
    /// time of last shmdt()
    shm_dtime: ShmidTime,
    /// time of last change by shmctl()
    shm_ctime: ShmidTime,
    /// pid of creator
    shm_cpid: __kernel_pid_t,
    /// pid of last shmop
    shm_lpid: __kernel_pid_t,
    /// number of current attaches
    ///
    /// Linux `shmid64_ds` declares this as `__kernel_ulong_t`, NOT
    /// `unsigned short`. A narrow field here left the high bytes of glibc's
    /// `shm_nattch` read uninitialized (garbage attach count).
    shm_nattch: __kernel_ulong_t,
    /// Trailing reserved field present in Linux `shmid64_ds` (`__unused4`).
    __unused4: __kernel_ulong_t,
    /// Trailing reserved field present in Linux `shmid64_ds` (`__unused5`).
    __unused5: __kernel_ulong_t,
}

// `struct shmid64_ds` (asm-generic): `ipc64_perm` + segsz + 3×time + 2×pid +
// nattch + 2× trailing reserved word. 32-bit targets narrow `ipc64_perm`'s
// reserved words, `segsz`, timestamps, and `nattch` to 32-bit units, giving
// 84 bytes; 64-bit targets give 112. linux-raw-sys has no rv32
// `shmid64_ds`, so the offsets are spelled out and asserted.
const _: () = {
    use core::mem::{offset_of, size_of};

    assert!(offset_of!(ShmidDs, shm_perm) == 0);
    assert!(
        offset_of!(ShmidDs, shm_cpid)
            == if cfg!(target_pointer_width = "32") {
                64
            } else {
                80
            }
    );
    assert!(
        offset_of!(ShmidDs, shm_lpid)
            == if cfg!(target_pointer_width = "32") {
                68
            } else {
                84
            }
    );
    assert!(
        offset_of!(ShmidDs, __unused4)
            == if cfg!(target_pointer_width = "32") {
                76
            } else {
                96
            }
    );
    assert!(
        offset_of!(ShmidDs, __unused5)
            == if cfg!(target_pointer_width = "32") {
                80
            } else {
                104
            }
    );

    #[cfg(target_pointer_width = "32")]
    {
        assert!(size_of::<ShmidDs>() == 84);
        assert!(offset_of!(ShmidDs, shm_segsz) == 36);
        assert!(offset_of!(ShmidDs, shm_atime) == 40);
        assert!(offset_of!(ShmidDs, shm_dtime) == 48);
        assert!(offset_of!(ShmidDs, shm_ctime) == 56);
        assert!(offset_of!(ShmidDs, shm_nattch) == 72);
    }
    #[cfg(target_pointer_width = "64")]
    {
        assert!(size_of::<ShmidDs>() == 112);
        assert!(offset_of!(ShmidDs, shm_segsz) == 48);
        assert!(offset_of!(ShmidDs, shm_atime) == 56);
        assert!(offset_of!(ShmidDs, shm_dtime) == 64);
        assert!(offset_of!(ShmidDs, shm_ctime) == 72);
        assert!(offset_of!(ShmidDs, shm_nattch) == 88);
    }
};

impl ShmidDs {
    fn new(key: i32, size: usize, mode: __kernel_mode_t, uid: u32, gid: u32) -> Self {
        Self {
            shm_perm: IpcPerm {
                key,
                uid,
                gid,
                cuid: uid,
                cgid: gid,
                mode,
                seq: 0,
                pad: 0,
                #[cfg(target_pointer_width = "64")]
                alignment_pad: 0,
                unused0: 0,
                unused1: 0,
            },
            shm_segsz: size as __kernel_size_t,
            shm_atime: shmid_time_from_secs(0),
            shm_dtime: shmid_time_from_secs(0),
            shm_ctime: shmid_time_from_secs(wall_time().as_secs()),
            shm_cpid: 0,
            shm_lpid: 0,
            shm_nattch: 0,
            __unused4: 0,
            __unused5: 0,
        }
    }

    /// Records the wall-clock time of the last change by `shmctl()`.
    pub(crate) fn set_ctime(&mut self, secs: u64) {
        self.shm_ctime = shmid_time_from_secs(secs);
    }
}

const SHM_DEST: __kernel_mode_t = 0o1000;

/// Identity and backing are immutable from publication to the last reference.
/// The RT lock covers only the short, non-sleeping IPC metadata transaction.
pub(crate) struct ShmSegment {
    pub(crate) shmid: i32,
    ns_id: u64,
    creator: PidSnapshot,
    mapping: ShmMapping,
    state: RtSpinLock<ShmState>,
}

struct ShmState {
    ds: ShmidDs,
    last_operator: Option<PidSnapshot>,
}

/// Parameters captured by shmget before publishing a new segment.
pub(crate) struct ShmCreation {
    pub key: i32,
    pub size: usize,
    pub shmflg: usize,
    pub creator: PidSnapshot,
    pub uid: u32,
    pub gid: u32,
    pub ns_id: u64,
}

/// Task-context shmat admission, distinct from the VMA's attachment reference.
///
/// The temporary nattch reference follows Linux do_shmat: take it under the
/// registry/object locks, do MM work without either lock, then release it.
pub(crate) struct ShmAttachPreparation {
    segment: Arc<ShmSegment>,
}

pub(crate) struct ShmMapping {
    pub(crate) pages: Arc<SharedMemoryObject>,
    pub(crate) length: usize,
    pub(crate) flags: MappingFlags,
}

impl ShmAttachPreparation {
    pub(crate) fn prepare(shmid: i32, ns_id: u64) -> StarryResult<Self> {
        let manager = SHM_MANAGER.read();
        let segment = manager
            .segment(shmid, ns_id)
            .ok_or(StarryError::InvalidInput)?;
        // The read guard excludes RMID from lookup through admission. An
        // Arc alone would keep memory alive but would not protect the ID.
        segment.admit()?;
        Ok(Self {
            segment: segment.clone(),
        })
    }

    pub(crate) fn mapping(&self) -> &ShmMapping {
        &self.segment.mapping
    }

    /// Records a published mapping while the caller still owns the MM mutex.
    pub(crate) fn record_attachment(
        &self,
        owner: PidIdentityId,
        operator: PidSnapshot,
        range: VirtAddrRange,
    ) {
        let mut manager = SHM_MANAGER.write();
        let old = manager.attachments.entry(owner).or_default().insert(
            range.start,
            Attachment {
                segment: self.segment.clone(),
                range,
            },
        );
        self.segment.record_attach(operator.clone());
        // A prior munmap may have freed this address before shmdt.
        if let Some(old) = &old {
            manager.release(&old.segment, Some(operator));
        }
        drop(manager);
    }
}

impl Drop for ShmAttachPreparation {
    fn drop(&mut self) {
        SHM_MANAGER.write().release(&self.segment, None);
    }
}

impl ShmSegment {
    /// Creates a segment before its ID is inserted into the registry.
    fn new(creation: ShmCreation) -> StarryResult<Self> {
        let ShmCreation {
            key,
            size,
            shmflg,
            creator,
            uid,
            gid,
            ns_id,
        } = creation;
        let ipc_mode = (shmflg & 0o777) as u16;

        let mut mapping_flags = MappingFlags::from_name("USER").unwrap();
        if shmflg & 0o400 != 0 {
            mapping_flags.insert(MappingFlags::READ);
        }
        if shmflg & 0o200 != 0 {
            // RISC-V reserves W=1,R=0 for leaf PTEs; WRITE implies READ here so
            // the riscv64 PTE layer can auto-correct. This is a page-table-level
            // workaround and must NOT leak into the user-visible IPC mode.
            mapping_flags.insert(MappingFlags::WRITE | MappingFlags::READ);
        }
        if shmflg & 0o100 != 0 {
            mapping_flags.insert(MappingFlags::EXECUTE);
        }

        let length = size
            .checked_next_multiple_of(PAGE_SIZE_4K)
            .ok_or(StarryError::InvalidInput)?;
        // Like Linux newseg, publish one backing object. Its sparse page
        // index is empty until faults actually populate the shared pages.
        let pages = Arc::try_new(SharedMemoryObject::allocate(length, PAGE_SIZE_4K)?)
            .map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            shmid: super::next_ipc_id(),
            ns_id,
            creator,
            mapping: ShmMapping {
                pages,
                length,
                flags: mapping_flags,
            },
            state: RtSpinLock::new(ShmState {
                ds: ShmidDs::new(key, size, ipc_mode as __kernel_mode_t, uid, gid),
                last_operator: None,
            }),
        })
    }

    fn admit(&self) -> StarryResult {
        let mut state = self.state.lock();
        state.ds.shm_nattch = state
            .ds
            .shm_nattch
            .checked_add(1)
            .ok_or(StarryError::NoMemory)?;
        Ok(())
    }

    fn record_attach(&self, operator: PidSnapshot) {
        let now = shmid_time_from_secs(wall_time().as_secs());
        let mut state = self.state.lock();
        state.ds.shm_nattch += 1;
        state.ds.shm_atime = now;
        let previous = state.last_operator.replace(operator);
        drop(state);
        drop(previous);
    }

    pub(crate) fn update_permissions(&self, requested: &IpcPerm) {
        let now = shmid_time_from_secs(wall_time().as_secs());
        let mut state = self.state.lock();
        state.ds.shm_perm.update_from_user(requested);
        state.ds.shm_ctime = now;
    }

    pub(crate) fn status(&self, observer: PidNamespaceId) -> ShmidDs {
        let (mut status, last_operator) = {
            let state = self.state.lock();
            (state.ds, state.last_operator.clone())
        };
        status.shm_cpid = self
            .creator
            .visible_number(observer)
            .map_or(0, |number| number.get() as __kernel_pid_t);
        status.shm_lpid = last_operator
            .as_ref()
            .and_then(|operator| operator.visible_number(observer))
            .map_or(0, |number| number.get() as __kernel_pid_t);
        status
    }

    /// Checks the requested size and access to an existing shared-memory segment.
    pub(crate) fn lookup_id(&self, size: usize, flags: usize, cred: &Cred) -> StarryResult<isize> {
        let ds = self.state.lock().ds;
        if size as __kernel_size_t > ds.shm_segsz {
            return Err(StarryError::InvalidInput);
        }

        let perm = &ds.shm_perm;
        let granted = if cred.euid == perm.uid || cred.euid == perm.cuid {
            perm.mode >> 6
        } else if cred.in_group(perm.gid) || cred.in_group(perm.cgid) {
            perm.mode >> 3
        } else {
            perm.mode
        };
        // The requested access may be written in any of the three mode fields.
        let requested = (flags | flags >> 3 | flags >> 6) & 0o7;
        if requested & !(granted as usize) != 0 && !cred.has_cap(CAP_IPC_OWNER) {
            return Err(StarryError::PermissionDenied);
        }
        Ok(self.shmid as isize)
    }
}

struct Attachment {
    segment: Arc<ShmSegment>,
    range: VirtAddrRange,
}

/// The registry owns both indices and the single record for each mapped
/// address. Membership and attachment changes require the write side.
pub(crate) struct ShmManager {
    keys: BTreeMap<(i32, u64), i32>,
    segments: BTreeMap<i32, Arc<ShmSegment>>,
    attachments: BTreeMap<PidIdentityId, BTreeMap<VirtAddr, Attachment>>,
}

impl ShmManager {
    const fn new() -> Self {
        Self {
            keys: BTreeMap::new(),
            segments: BTreeMap::new(),
            attachments: BTreeMap::new(),
        }
    }

    pub(crate) fn create(&mut self, creation: ShmCreation) -> StarryResult<i32> {
        let key = (creation.key, creation.ns_id);
        let segment =
            Arc::try_new(ShmSegment::new(creation)?).map_err(|_| StarryError::NoMemory)?;
        let id = segment.shmid;
        // A wrapping IPC allocator must never replace a live admission.
        if id < 0 || self.segments.contains_key(&id) {
            return Err(StarryError::StorageFull);
        }
        if key.0 != IPC_PRIVATE {
            self.keys.insert(key, id);
        }
        self.segments.insert(id, segment);
        Ok(id)
    }

    pub(crate) fn get_shmid_by_key(&self, key: i32, ns_id: u64) -> Option<i32> {
        self.keys.get(&(key, ns_id)).copied()
    }

    pub(crate) fn segment(&self, shmid: i32, ns_id: u64) -> Option<&Arc<ShmSegment>> {
        self.segments
            .get(&shmid)
            .filter(|segment| segment.ns_id == ns_id)
    }

    pub(crate) fn namespace_segments(&self, ns_id: u64) -> impl Iterator<Item = &ShmSegment> {
        self.segments
            .values()
            .map(Arc::as_ref)
            .filter(move |segment| segment.ns_id == ns_id)
    }

    pub(crate) fn namespace_usage(&self, ns_id: u64) -> (i32, u64) {
        self.namespace_segments(ns_id)
            .fold((0, 0), |(ids, pages), segment| {
                (
                    ids + 1,
                    pages + (segment.mapping.length / PAGE_SIZE_4K) as u64,
                )
            })
    }

    /// Drop the returned reference after releasing the registry write lock.
    pub(crate) fn mark_for_removal(
        &mut self,
        shmid: i32,
        ns_id: u64,
    ) -> StarryResult<Option<Arc<ShmSegment>>> {
        let segment = self
            .segment(shmid, ns_id)
            .ok_or(StarryError::InvalidInput)?;
        let (key, destroy) = {
            let mut state = segment.state.lock();
            let key = core::mem::replace(&mut state.ds.shm_perm.key, IPC_PRIVATE);
            state.ds.shm_perm.mode |= SHM_DEST;
            (key, state.ds.shm_nattch == 0)
        };
        if key != IPC_PRIVATE {
            self.keys.remove(&(key, ns_id));
        }
        Ok(if destroy {
            self.segments.remove(&shmid)
        } else {
            None
        })
    }

    /// Cancellation and VMA close share the same last-reference decision.
    /// The caller retains the segment until after dropping the registry lock.
    fn release(&mut self, segment: &Arc<ShmSegment>, operator: Option<PidSnapshot>) {
        let detached = operator.map(|pid| (pid, shmid_time_from_secs(wall_time().as_secs())));
        let mut state = segment.state.lock();
        let previous = detached.and_then(|(pid, now)| {
            state.ds.shm_dtime = now;
            state.last_operator.replace(pid)
        });
        state.ds.shm_nattch = state
            .ds
            .shm_nattch
            .checked_sub(1)
            .expect("shm reference underflow");
        let destroy = state.ds.shm_nattch == 0 && state.ds.shm_perm.mode & SHM_DEST != 0;
        drop(state);
        drop(previous);
        if destroy {
            self.segments.remove(&segment.shmid);
        }
    }

    fn detach(
        &mut self,
        owner: PidIdentityId,
        operator: PidSnapshot,
        addr: VirtAddr,
    ) -> Attachment {
        let mappings = self
            .attachments
            .get_mut(&owner)
            .expect("MM holds the attachment");
        let attachment = mappings.remove(&addr).expect("MM holds the mapping");
        if mappings.is_empty() {
            self.attachments.remove(&owner);
        }
        self.release(&attachment.segment, Some(operator));
        attachment
    }
}

/// Lock order: MM mutex -> sleeping registry semaphore -> segment RT lock.
/// Never enter MM, copy user memory or wait for another lock under the
/// segment lock. No IPC lock spans map or unmap.
pub(crate) static SHM_MANAGER: RwSemaphore<ShmManager> = RwSemaphore::new(ShmManager::new());

/// Serialize address lookup, unmap and detach against address reuse. Like
/// Linux shmdt, use the existing mapping even after an IPC namespace switch.
pub(crate) fn detach(
    owner: PidIdentityId,
    operator: PidSnapshot,
    aspace: &MmPin,
    addr: VirtAddr,
) -> StarryResult {
    let mut mm = aspace.lock();
    let range = SHM_MANAGER
        .read()
        .attachments
        .get(&owner)
        .and_then(|mappings| mappings.get(&addr))
        .ok_or(StarryError::InvalidInput)?
        .range;
    let outcome = mm.unmap_outcome(range.start, range.size())?;
    let retired = SHM_MANAGER.write().detach(owner, operator, addr);
    drop(mm);
    drop(retired);
    match outcome {
        AddressSpaceMutationOutcome::Complete => Ok(()),
        AddressSpaceMutationOutcome::PublishedPendingTlb(error) => Err(error),
    }
}

/// The last thread releases every published unmap, retaining only records
/// whose MM transaction failed before publication.
pub fn clear_proc_shm(owner: PidIdentityId, operator: PidSnapshot, aspace: &MmPin) {
    let addresses: Vec<_> = {
        let manager = SHM_MANAGER.read();
        let Some(mappings) = manager.attachments.get(&owner) else {
            return;
        };
        mappings.keys().copied().collect()
    };
    for addr in addresses {
        if let Err(error) = detach(owner, operator.clone(), aspace, addr) {
            warn!("shared-memory exit unmap at {addr:?}: {error}");
        }
    }
}

#[cfg(axtest)]
mod tests {
    use super::*;

    #[axtest::axtest]
    fn rmid_preserves_an_admitted_attach_until_cancelled() {
        let namespace = crate::task::new_test_pid_namespace();
        let (identity, _role) = crate::task::new_test_process_identity(&namespace);
        let ns_id = crate::namespace::IpcNamespace::new_root().ns_id;
        let shmid = SHM_MANAGER
            .write()
            .create(ShmCreation {
                key: IPC_PRIVATE,
                size: PAGE_SIZE_4K,
                shmflg: 0o600,
                creator: identity.snapshot(),
                uid: 0,
                gid: 0,
                ns_id,
            })
            .unwrap();
        let segment = SHM_MANAGER.read().segment(shmid, ns_id).unwrap().clone();
        let other_ns = crate::namespace::IpcNamespace::new_root().ns_id;
        assert!(matches!(
            ShmAttachPreparation::prepare(shmid, other_ns),
            Err(StarryError::InvalidInput)
        ));
        let preparation = ShmAttachPreparation::prepare(shmid, ns_id).unwrap();
        SHM_MANAGER.write().mark_for_removal(shmid, ns_id).unwrap();
        let retained = SHM_MANAGER.read().segment(shmid, ns_id).is_some();
        drop(preparation);
        let removed = SHM_MANAGER.read().segment(shmid, ns_id).is_none();
        assert!(
            retained,
            "RMID must preserve a segment already admitted by shmat"
        );
        assert!(
            removed,
            "cancelling the last attach preparation must complete RMID"
        );
        // This observer Arc intentionally survives removal: allocation
        // lifetime alone must not keep the segment in the IPC registry.
        assert_eq!(segment.state.lock().ds.shm_nattch, 0);
    }
}
