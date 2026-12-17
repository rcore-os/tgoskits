use alloc::{string::String, sync::Arc, vec::Vec};
use core::ffi::c_char;

use ax_fs_ng::vfs::{CachedFile, FileBackend, FileFlags};
use ax_lazyinit::OnceLock;
use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::Mountpoint;
use linux_raw_sys::general::{MFD_CLOEXEC, O_RDWR};

pub(crate) use crate::file::memfd::{
    apply_shared_writable_deltas as memfd_apply_shared_writable_deltas,
    check_write_seal_for_shared_file_backend as memfd_check_write_seal_for_shared_file_backend,
    collect_metas_touching_mprotect_range as memfd_collect_metas_touching_mprotect_range,
    on_after_map as memfd_on_after_map,
    prepare_aspace_replace_deltas as memfd_prepare_aspace_replace_deltas,
    prepare_aspace_unmap_deltas as memfd_prepare_aspace_unmap_deltas,
    prepare_new_mapping_delta as memfd_prepare_new_mapping_delta,
    resync_shared_writable_counts_after_mprotect as memfd_resync_shared_writable_counts_after_mprotect,
};
use crate::{
    StarryError, StarryResult,
    file::{
        File, FileLike, add_file_like,
        memfd::{Memfd, MemfdRef},
    },
    mm::vm_load,
};

// Anonymous shmem files live on an internal mount outside process namespaces.
static SHMEM: OnceLock<(Arc<Mountpoint>, Arc<axfs_backends::memory::MemoryFs>)> = OnceLock::new();

/// `MFD_ALLOW_SEALING` — bit 1. `linux-raw-sys` does not export it on every
/// target, so define locally.
const MFD_ALLOW_SEALING: u32 = 0x0002;

/// `MFD_HUGETLB` — bit 2. We do not back memfds with hugepages yet, so reject it.
const MFD_HUGETLB: u32 = 0x0004;
/// `MFD_NOEXEC_SEAL` — Linux 6.3+. Removes the backing inode's execute bits.
/// Locking those mode bits with `F_SEAL_EXEC` is not implemented yet.
const MFD_NOEXEC_SEAL: u32 = 0x0008;
/// `MFD_EXEC` — explicitly selects the default executable inode mode.
const MFD_EXEC: u32 = 0x0010;

/// Linux enforces `NAME_MAX - strlen("memfd:")` = 249 bytes for the name.
const MEMFD_NAME_MAX: usize = 249;

pub fn sys_memfd_create(
    current: &crate::task::UserTaskRef,
    name: *const c_char,
    flags: u32,
) -> crate::StarryResult<isize> {
    let valid_flags = MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC;
    if flags & !valid_flags != 0 || flags & MFD_HUGETLB != 0 {
        return Err(StarryError::InvalidInput);
    }

    let cloexec = flags & MFD_CLOEXEC != 0;
    let allow_sealing = flags & MFD_ALLOW_SEALING != 0;

    let name_str = load_memfd_name(current, name)?;

    let (mountpoint, tmpfs) = SHMEM.call_once(|| {
        let (filesystem, tmpfs) = axfs_backends::memory::tmpfs_with_handle();
        (Mountpoint::new_root(&filesystem), tmpfs)
    });
    let cred = current.as_thread().cred();
    // Linux shmem_file_setup creates an executable anonymous inode; the
    // explicit no-exec flag removes its execute bits before publication.
    let mode = if flags & MFD_NOEXEC_SEAL != 0 {
        0o666
    } else {
        0o777
    };
    let entry = tmpfs.create_anonymous_file(
        &name_str,
        axfs_ng_vfs::NodePermission::from_bits_truncate(mode),
        cred.fsuid,
        cred.fsgid,
    )?;
    let loc = axfs_ng_vfs::Location::new(mountpoint.clone(), entry);

    // Like Linux alloc_file_pseudo(), the initial anonymous file does not
    // acquire pathname-open write access. A later open of its procfs fd does.
    let file = ax_fs_ng::File::new(
        FileBackend::Cached(CachedFile::get_or_create(loc.clone())?),
        FileFlags::READ | FileFlags::WRITE,
    );

    let inner = Arc::new(File::new(file, O_RDWR)?);
    let memfd = Memfd::new(inner, name_str, allow_sealing);
    loc.user_data().insert(MemfdRef(memfd.clone()));
    add_file_like(memfd, cloexec).map(|fd| fd as _)
}

fn load_memfd_name(current: &crate::task::UserTaskRef, name: *const c_char) -> StarryResult<String> {
    let mut cursor = name.cast::<u8>();
    let limit = MEMFD_NAME_MAX + 1;
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        // Stop at the page boundary so a short name never needs the next page.
        let page_remaining = PAGE_SIZE_4K - cursor.addr() % PAGE_SIZE_4K;
        let count = page_remaining.min(limit - bytes.len());
        let chunk = vm_load(current, cursor, count)?;
        if let Some(end) = chunk.iter().position(|byte| *byte == 0) {
            bytes.extend_from_slice(&chunk[..end]);
            return String::from_utf8(bytes).map_err(|_| StarryError::IllegalBytes);
        }
        bytes.extend_from_slice(&chunk);
        cursor = cursor.wrapping_add(count);
    }
    Err(StarryError::InvalidInput)
}

fn memfd_from_file_like(file_like: &Arc<dyn FileLike>) -> Option<Arc<Memfd>> {
    if let Ok(memfd) = file_like.clone().downcast_arc::<Memfd>() {
        return Some(memfd);
    }
    let file = file_like.downcast_ref::<File>()?;
    file.inner()
        .backend()
        .ok()?
        .location()
        .user_data()
        .get::<MemfdRef>()
        .map(|memfd| memfd.0.clone())
}

pub fn memfd_check_write_seal(file_like: &Arc<dyn FileLike>) -> StarryResult<()> {
    let Some(memfd) = memfd_from_file_like(file_like) else {
        return Ok(());
    };
    memfd.check_write_seal()
}

pub fn memfd_check_resize_seals(
    file_like: &Arc<dyn FileLike>,
    old_len: u64,
    new_len: u64,
) -> StarryResult<()> {
    let Some(memfd) = memfd_from_file_like(file_like) else {
        return Ok(());
    };
    let seals = memfd.get_seals();
    if new_len < old_len && seals & crate::file::memfd::F_SEAL_SHRINK != 0 {
        return Err(StarryError::OperationNotPermitted);
    }
    if new_len > old_len && seals & crate::file::memfd::F_SEAL_GROW != 0 {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(())
}

pub fn memfd_checks_before_stream_write(
    file_like: &Arc<dyn FileLike>,
    write_len: u64,
) -> StarryResult<()> {
    if write_len == 0 {
        return Ok(());
    }
    memfd_check_write_seal(file_like)
}

/// Preserves Linux's EFAULT-before-seal ordering for scalar stream writes.
///
/// Non-memfd streams keep the user buffer as an I/O cursor and therefore skip
/// eager address-space preparation. A memfd can reject the write before
/// consuming that cursor, so its input range must be validated first.
pub fn memfd_checks_before_write_at(
    file_like: &Arc<dyn FileLike>,
    _offset: u64,
    write_len: u64,
) -> StarryResult<()> {
    if write_len == 0 {
        return Ok(());
    }
    memfd_check_write_seal(file_like)
}
