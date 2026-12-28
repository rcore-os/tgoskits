use ax_memory_addr::{PAGE_SIZE_4K, VirtAddr, VirtAddrRange};
use ax_mm::paging::MappingFlags;
use bytemuck::AnyBitPattern;

use super::{
    IPC_CREAT, IPC_EXCL, IPC_INFO, IPC_PRIVATE, IPC_RMID, IPC_SET, IPC_STAT, SHM_INFO, SHM_STAT,
};
use crate::{
    StarryError,
    ipc::{
        has_ipc_permission,
        shm::{self, SHM_MANAGER, ShmAttachPreparation, ShmCreation, ShmidDs},
    },
    mm::{AddressSpaceMutationOutcome, MappingOperation, UserPtr, VmMutPtr, VmPtr},
};

bitflags::bitflags! {
    /// flags for sys_shmat
    #[derive(Debug)]
    struct ShmAtFlags: u32 {
        /* attach read-only else read-write */
        const SHM_RDONLY = 0o10000;
        /* round attach address to SHMLBA */
        const SHM_RND = 0o20000;
        /* take-over region on attach */
        const SHM_REMAP = 0o40000;
    }
}

/// System-wide shared memory info returned by IPC_INFO.
#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, bytemuck::NoUninit)]
struct ShmInfo64 {
    shmmax: u64,
    shmmin: u64,
    shmmni: u64,
    shmseg: u64,
    shmall: u64,
}

/// Shared memory usage info returned by SHM_INFO.
#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, bytemuck::NoUninit)]
struct ShmInfo {
    used_ids: i32,
    _pad: i32,
    shm_tot: u64,
    shm_rss: u64,
    shm_swp: u64,
    swap_attempts: u64,
    swap_successes: u64,
}

pub fn sys_shmget(
    current: &crate::task::UserTaskRef,
    key: i32,
    size: usize,
    shmflg: usize,
) -> crate::StarryResult<isize> {
    let curr = current;
    let thread = curr.as_thread();
    let operator = thread.proc_data.identity().snapshot();
    let cred = thread.cred();
    let ns_id = thread
        .proc_data
        .namespace_snapshot()
        .ipc_ns
        .lock_irqsave()
        .ns_id;
    let mut shm_manager = SHM_MANAGER.write();

    if key != IPC_PRIVATE {
        // A segment already exists for this key.
        if let Some(shmid) = shm_manager.get_shmid_by_key(key, ns_id) {
            // IPC_CREAT | IPC_EXCL requires the creation to fail when the
            // segment is already present. See Linux ipcget_public().
            if shmflg & IPC_CREAT as usize != 0 && shmflg & IPC_EXCL as usize != 0 {
                return Err(StarryError::AlreadyExists);
            }
            let segment = shm_manager
                .segment(shmid, ns_id)
                .ok_or(StarryError::NotFound)?;
            return segment.lookup_id(size, shmflg, &cred);
        }

        // No segment exists for this key: create one only when IPC_CREAT
        // is requested, otherwise the lookup fails with ENOENT.
        if shmflg & IPC_CREAT as usize == 0 {
            return Err(StarryError::NotFound);
        }
    }

    let shmid = shm_manager.create(ShmCreation {
        key,
        size,
        shmflg,
        creator: operator,
        uid: cred.euid,
        gid: cred.egid,
        ns_id,
    })?;
    Ok(shmid as isize)
}

pub fn sys_shmat(
    current: &crate::task::UserTaskRef,
    shmid: i32,
    addr: usize,
    shmflg: u32,
) -> crate::StarryResult<isize> {
    let shm_flg = ShmAtFlags::from_bits_truncate(shmflg);

    let curr = current;
    let proc_data = &curr.as_thread().proc_data;
    let pid = proc_data.proc.pid();
    let owner = proc_data.identity().id();
    let operator = proc_data.identity().snapshot();

    info!("shmat pid={pid} shmid={shmid} enter");

    let ns_id = proc_data.namespace_snapshot().ipc_ns.lock_irqsave().ns_id;
    let preparation = ShmAttachPreparation::prepare(shmid, ns_id)?;
    let mapping = preparation.mapping();
    let mut mapping_flags = mapping.flags;
    if shm_flg.contains(ShmAtFlags::SHM_RDONLY) {
        mapping_flags.remove(MappingFlags::WRITE);
    }

    // Mirror Linux do_shmat(): a nonzero shmaddr must be SHMLBA-aligned unless
    // SHM_RND rounds it down, and SHM_REMAP requires a nonzero resulting address.
    let start_aligned = if addr == 0 {
        if shm_flg.contains(ShmAtFlags::SHM_REMAP) {
            return Err(StarryError::InvalidInput);
        }
        0
    } else if shm_flg.contains(ShmAtFlags::SHM_RND) {
        let rounded = ax_memory_addr::align_down_4k(addr);
        if rounded == 0 && shm_flg.contains(ShmAtFlags::SHM_REMAP) {
            return Err(StarryError::InvalidInput);
        }
        rounded
    } else if addr & (PAGE_SIZE_4K - 1) != 0 {
        return Err(StarryError::InvalidInput);
    } else {
        addr
    };
    let length = mapping.length;
    let aspace_arc = proc_data.pin_aspace()?;
    let (start_addr, outcome) = {
        let mut aspace = aspace_arc.lock();
        let range = VirtAddrRange::new(aspace.base(), aspace.end());
        let start_addr = aspace
            .find_free_area(VirtAddr::from(start_aligned), length, range, PAGE_SIZE_4K)
            .or_else(|| aspace.find_free_area(aspace.base(), length, range, PAGE_SIZE_4K))
            .ok_or(StarryError::NoMemory)?;
        let backend = MappingOperation::new_shared(start_addr, mapping.pages.clone());
        let outcome = aspace.map_outcome(start_addr, length, mapping_flags, false, backend)?;
        // PublishedPendingTlb already owns a VMA; it must retain its attach
        // reference even if the syscall reports the pending TLB error.
        preparation.record_attachment(
            owner,
            operator,
            VirtAddrRange::from_start_size(start_addr, length),
        );
        (start_addr, outcome)
    };
    // Linux releases its temporary nattch reference after mmap_write_unlock.
    drop(preparation);
    match outcome {
        AddressSpaceMutationOutcome::Complete => Ok(start_addr.as_usize() as isize),
        AddressSpaceMutationOutcome::PublishedPendingTlb(error) => Err(error),
    }
}

pub fn sys_shmctl(
    current: &crate::task::UserTaskRef,
    shmid: i32,
    cmd: u32,
    buf: UserPtr<ShmidDs>,
) -> crate::StarryResult<isize> {
    let cmd = cmd as i32;

    let curr = current;
    let thread = curr.as_thread();
    let cred = thread.cred();
    let ns_id = thread
        .proc_data
        .namespace_snapshot()
        .ipc_ns
        .lock_irqsave()
        .ns_id;
    let pid_observer = thread.active_pid_namespace().id();

    // IPC_INFO: system-wide shared memory limits (no segment lookup).
    if cmd == IPC_INFO {
        let ns_count = SHM_MANAGER.read().namespace_segments(ns_id).count();
        let info = ShmInfo64 {
            shmmax: usize::MAX as u64,
            shmmin: 1,
            shmmni: 4096,
            shmseg: 4096,
            shmall: usize::MAX as u64 / PAGE_SIZE_4K as u64,
        };
        let ptr = buf.as_ptr() as *mut ShmInfo64;
        ptr.vm_write(current, info)?;
        let max_idx = ns_count.saturating_sub(1) as isize;
        return Ok(max_idx);
    }

    // SHM_INFO: shared memory usage statistics for this namespace.
    if cmd == SHM_INFO {
        let (used_ids, shm_tot) = SHM_MANAGER.read().namespace_usage(ns_id);
        let info = ShmInfo {
            used_ids,
            _pad: 0,
            shm_tot,
            shm_rss: shm_tot,
            shm_swp: 0,
            swap_attempts: 0,
            swap_successes: 0,
        };
        let ptr = buf.as_ptr() as *mut ShmInfo;
        ptr.vm_write(current, info)?;
        // shmctl_shm_info returns zero when there is no highest index.
        // The ABI's signed used_ids would otherwise turn zero into -1.
        return Ok((used_ids - 1).max(0) as isize);
    }

    // SHM_STAT: return the shmid_ds for the shmid at the given index,
    // counting only segments in this namespace.
    if cmd == SHM_STAT {
        let (actual_shmid, shmid_ds) = {
            let manager = SHM_MANAGER.read();
            let segment = manager
                .namespace_segments(ns_id)
                .nth(shmid as usize)
                .ok_or(StarryError::InvalidInput)?;
            (segment.shmid, segment.status(pid_observer))
        };
        if !has_ipc_permission(&shmid_ds.shm_perm, cred.euid, cred.egid, false) {
            return Err(StarryError::PermissionDenied);
        }
        buf.as_ptr().vm_write(current, shmid_ds)?;
        return Ok(actual_shmid as isize);
    }

    if cmd == IPC_RMID {
        // If no processes are attached, destroy the segment immediately.
        // Otherwise mark it for deferred destruction and remove the key
        // mapping so future shmget() calls won't find it. See Linux
        // do_shm_rmid() in ipc/shm.c.
        let retired = SHM_MANAGER.write().mark_for_removal(shmid, ns_id)?;
        drop(retired);
        return Ok(0);
    }

    // Copy before locking. Keep the ID stable through the update or
    // snapshot, then release IPC locks before accessing user memory.
    if cmd == IPC_SET {
        let requested = (buf.as_ptr() as *const ShmidDs).vm_read(current)?;
        SHM_MANAGER
            .write()
            .segment(shmid, ns_id)
            .ok_or(StarryError::InvalidInput)?
            .update_permissions(&requested.shm_perm);
        return Ok(0);
    }
    if cmd != IPC_STAT {
        return Err(StarryError::InvalidInput);
    }
    let output = SHM_MANAGER
        .read()
        .segment(shmid, ns_id)
        .ok_or(StarryError::InvalidInput)?
        .status(pid_observer);
    if !buf.is_null() {
        buf.as_ptr().vm_write(current, output)?;
    }
    Ok(0)
}

pub fn sys_shmdt(current: &crate::task::UserTaskRef, shmaddr: usize) -> crate::StarryResult<isize> {
    let proc_data = &current.as_thread().proc_data;
    shm::detach(
        proc_data.identity().id(),
        proc_data.identity().snapshot(),
        &proc_data.pin_aspace()?,
        VirtAddr::from(shmaddr),
    )?;
    Ok(0)
}
