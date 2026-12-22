//! `memfd_create` backing object.
//!
//! A `Memfd` wraps a regular tmpfs-backed `File` and adds an inode-wide seal mask
//! so userspace can call `fcntl(F_ADD_SEALS, F_GET_SEALS)` and see Linux
//! semantics. The backing file is an anonymous tmpfs inode, so it has no
//! directory entry and `fstat(fd).st_nlink == 0` matches Linux's anonymous-inode
//! model.
//!
//! Seals tracked:
//!   - `F_SEAL_SEAL`    — no further seals allowed
//!   - `F_SEAL_SHRINK`  — file size cannot shrink
//!   - `F_SEAL_GROW`    — file size cannot grow
//!   - `F_SEAL_WRITE`   — no further writes via write(); also rejects new
//!     `MAP_SHARED|PROT_WRITE` mmap calls; adding it fails with `EBUSY`
//!     while any live shared writable mapping exists
//!   - `F_SEAL_FUTURE_WRITE` — like `F_SEAL_WRITE` for every future write
//!     path (write/pwrite/writev, data-changing fallocate, new `MAP_SHARED|PROT_WRITE`
//!     mmap), but mappings created before the seal keep write access, so
//!     adding it never returns `EBUSY`
//!
//! Wayland's `wl_shm` requires `F_SEAL_SHRINK`, which is fully enforced;
//! Chromium/Firefox seal read-only shared-memory snapshots with
//! `F_SEAL_FUTURE_WRITE` after populating them.

use alloc::{borrow::Cow, collections::BTreeMap, format, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use ax_fs_ng::{
    file::{FileCursor, WriteAppendMode, WriteOptions, WriteSyncMode},
    vfs::FileFlags,
};
use ax_io::IoBuf;
use ax_memory_addr::{MemoryAddr, VirtAddr, VirtAddrRange};
use ax_runtime::hal::paging::MappingFlags;
use axfs_ng_vfs::{FileRangeOperation, PreallocationMode};
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{
    FALLOC_FL_COLLAPSE_RANGE, FALLOC_FL_INSERT_RANGE, FALLOC_FL_PUNCH_HOLE, FALLOC_FL_ZERO_RANGE,
};

use super::{File, FileLike, IoDst, IoSrc, Kstat, StatfsIdentity, get_file_like};
use crate::{
    Errno, StarryError, StarryResult,
    mm::{
        AddrSpace, AddressSpaceId, MappingOperation, SharedFileMappingLease, SharedFileVmaRecord,
        is_address_space_live,
    },
    sync::Mutex,
};

pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x0010;

/// Mask of bits that can ever appear in a seal mask.
pub const F_SEAL_ALL: u32 =
    F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;

/// Seals that reject a fresh write, matching Linux's
/// `seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE)` guard in `mm/shmem.c`.
/// `F_SEAL_FUTURE_WRITE` blocks the same write paths as `F_SEAL_WRITE`;
/// the two only differ in whether adding the seal tolerates pre-existing
/// shared writable mappings (handled in `add_seals`).
pub const F_SEAL_ANY_WRITE: u32 = F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;

#[derive(Clone)]
pub struct MemfdRef(pub Arc<Memfd>);

pub struct Memfd {
    inner: Arc<File>,
    seals: AtomicU32,
    /// Writable shared VMA fragments grouped by their owning address space.
    ///
    /// The lifecycle registry decides whether an owner is still Linux-visible;
    /// a retiring MM therefore stops blocking `F_SEAL_WRITE` before its PTE
    /// frames are asynchronously reclaimed.  This mirrors Linux `exit_mmap()`
    /// without making a CPU activation or a temporary kernel pin look like a
    /// userspace mapping owner.
    shared_writable_mmaps: Mutex<BTreeMap<AddressSpaceId, u32>>,
    /// Userspace-visible name (the `name` arg to `memfd_create`). Included
    /// in the reported path so `/proc/*/fd/*` matches Linux's
    /// `/memfd:<name>` convention.
    name: String,
    /// Serializes seal-check-and-truncate to close the TOCTOU window
    /// between `check_truncate` and the underlying `set_len`.
    truncate_mtx: Mutex<()>,
}

struct BoundedIoSrc<'a, 'b> {
    inner: &'a mut IoSrc<'b>,
    remaining: usize,
}

impl IoBuf for BoundedIoSrc<'_, '_> {
    fn remaining(&self) -> usize {
        self.remaining.min(self.inner.remaining())
    }
}

impl ax_io::Read for BoundedIoSrc<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> ax_io::Result<usize> {
        let limit = buf.len().min(self.remaining());
        if limit == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..limit])?;
        self.remaining -= n;
        Ok(n)
    }
}

impl Memfd {
    /// Build a Memfd around an already-open backing file.
    ///
    /// `allow_sealing` — when false, `F_SEAL_SEAL` is set immediately so any
    /// `F_ADD_SEALS` fails with `EPERM`, matching Linux behavior for
    /// `memfd_create` without `MFD_ALLOW_SEALING`.
    pub fn new(inner: Arc<File>, name: String, allow_sealing: bool) -> Arc<Self> {
        let initial = if allow_sealing { 0 } else { F_SEAL_SEAL };
        Arc::new(Self {
            inner,
            seals: AtomicU32::new(initial),
            shared_writable_mmaps: Mutex::new(BTreeMap::new()),
            name,
            truncate_mtx: Mutex::new(()),
        })
    }

    /// Shared seal checks for ordinary writes and a transfer's locked output.
    /// `file` is the live open description whose cursor `writer` locks and
    /// whose write access and O_APPEND decide the write.
    pub(crate) fn write_with_cursor_options(
        &self,
        file: &File,
        src: &mut IoSrc,
        writer: &mut FileCursor<'_>,
        options: WriteOptions,
    ) -> StarryResult<usize> {
        if !src.is_empty()
            && writer
                .position()
                .checked_add(src.remaining() as u64)
                .is_none_or(|end| end > i64::MAX as u64)
        {
            return Err(StarryError::InvalidInput);
        }
        // The caller must lock the cursor before this seal lock.
        let _guard = self.truncate_mtx.lock();
        let seals = self.get_seals();
        if seals & F_SEAL_ANY_WRITE != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        if seals & F_SEAL_GROW == 0 {
            return file.write_after_seal_check(src, Some(writer), options);
        }
        // A nonempty append would grow the file. Otherwise the bounded
        // write below uses the cursor regardless of later flag changes.
        if options.should_append(file.inner().flags()) {
            return Err(StarryError::OperationNotPermitted);
        }
        // Linux shmem_write_begin rejects the first page write that would
        // extend the inode. Earlier pages remain committed. A request fitting
        // entirely within the last partial page is still valid.
        let len = file.inner().backend()?.location().len()?;
        let pos = writer.position();
        let want = grow_sealed_write_len(pos, src.remaining(), len);
        if want == 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        file.inner().access(FileFlags::WRITE)?;
        Ok(writer.write_with_options(
            BoundedIoSrc {
                inner: src,
                remaining: want,
            },
            WriteOptions {
                append: WriteAppendMode::Disable,
                sync: options.sync,
            },
        )?)
    }

    pub fn inner(&self) -> &Arc<File> {
        &self.inner
    }

    /// Recovers the shared [`Memfd`] for a file-like object, whether it is
    /// the Memfd wrapper itself or a plain `File` opened on the same
    /// anonymous inode. Callers that already resolved the descriptor use this
    /// to avoid a second fd-table lookup.
    pub fn from_file_like(any: &Arc<dyn FileLike>) -> StarryResult<Arc<Self>> {
        if let Ok(memfd) = any.clone().downcast_arc::<Memfd>() {
            return Ok(memfd);
        }
        let Some(file) = any.downcast_ref::<File>() else {
            return Err(StarryError::InvalidInput);
        };
        Self::from_ax_file(file.inner()).ok_or(StarryError::InvalidInput)
    }

    /// Recovers the shared [`Memfd`] from an `ax_fs_ng` file without going
    /// through the descriptor table.
    pub fn from_ax_file(file: &ax_fs_ng::File) -> Option<Arc<Self>> {
        Self::from_location(file.backend().ok()?.location())
    }

    /// Resolves the shared seals before an open description exists.
    pub fn from_location(loc: &axfs_ng_vfs::Location) -> Option<Arc<Self>> {
        loc.user_data()
            .get::<MemfdRef>()
            .map(|memfd| memfd.0.clone())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn get_seals(&self) -> u32 {
        self.seals.load(Ordering::Acquire)
    }

    pub fn check_write_seal(&self) -> StarryResult {
        if self.get_seals() & F_SEAL_ANY_WRITE != 0 {
            Err(StarryError::OperationNotPermitted)
        } else {
            Ok(())
        }
    }

    /// Add the given seals to the current set. Returns `OperationNotPermitted`
    /// if `F_SEAL_SEAL` is already set (so the mask is frozen), or
    /// `InvalidInput` if the requested seal bits are outside the supported
    /// mask.
    pub fn add_seals(&self, add: u32) -> StarryResult {
        if add & !F_SEAL_ALL != 0 {
            return Err(StarryError::InvalidInput);
        }
        // Hold `truncate_mtx` across the seal publish so in-flight
        // `set_len_sealed` calls either finish before we set the seal (and
        // their check_truncate saw the pre-seal mask) or start after we
        // set it (and see the new mask). Without this, a concurrent
        // ftruncate could pass its seal check with the pre-seal mask,
        // call set_len, and materialize a shrink/grow the seal was
        // intended to forbid. Linux's memfd_fcntl takes inode_lock here
        // for the same reason.
        let _trunc = self.truncate_mtx.lock();
        let mut prev = self.seals.load(Ordering::Acquire);
        loop {
            if prev & F_SEAL_SEAL != 0 {
                return Err(StarryError::OperationNotPermitted);
            }
            if add & F_SEAL_WRITE != 0
                && prev & F_SEAL_WRITE == 0
                && self
                    .shared_writable_mmaps
                    .lock()
                    .iter()
                    .any(|(mm_id, count)| *count != 0 && is_address_space_live(*mm_id))
            {
                return Err(StarryError::ResourceBusy);
            }
            let new = prev | add;
            match self
                .seals
                .compare_exchange_weak(prev, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        Ok(())
    }

    /// Check `F_SEAL_SHRINK`/`F_SEAL_GROW` against a proposed new size.
    /// Returns `Err(OperationNotPermitted)` if the operation is disallowed.
    fn check_truncate(&self, current_len: u64, new_len: u64) -> StarryResult {
        let seals = self.get_seals();
        if new_len < current_len && seals & F_SEAL_SHRINK != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        if new_len > current_len && seals & F_SEAL_GROW != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        Ok(())
    }

    /// Serializes O_TRUNC with seal publication and other size changes.
    pub fn truncate_backend_for_open(
        &self,
        backend: &ax_fs_ng::vfs::FileBackend,
    ) -> axfs_ng_vfs::VfsResult<()> {
        let _guard = self.truncate_mtx.lock();
        let current_len = backend.location().len()?;
        self.check_truncate(current_len, 0)
            .map_err(|_| axfs_ng_vfs::VfsError::OperationNotPermitted)?;
        backend.set_len(0)
    }

    /// Holds the seal lock from the size snapshot through the range mutation.
    pub fn fallocate_sealed(
        &self,
        file: &ax_fs_ng::File,
        operation: u32,
        offset: u64,
        len: u64,
        keep_size: bool,
    ) -> StarryResult<()> {
        let backend = file.access(FileFlags::WRITE)?;
        let _guard = self.truncate_mtx.lock();
        if operation != 0 && self.get_seals() & F_SEAL_ANY_WRITE != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        let old_len = backend.location().len()?;
        let end = offset
            .checked_add(len)
            .ok_or(StarryError::from(Errno::EFBIG))?;
        if end > u32::MAX as u64 * 4096 {
            return Err(StarryError::from(Errno::EFBIG));
        }
        let new_len = match operation {
            FALLOC_FL_COLLAPSE_RANGE => {
                old_len.checked_sub(len).ok_or(StarryError::InvalidInput)?
            }
            FALLOC_FL_INSERT_RANGE => old_len
                .checked_add(len)
                .ok_or(StarryError::from(Errno::EFBIG))?,
            _ if keep_size => old_len,
            _ => old_len.max(end),
        };
        if new_len > u32::MAX as u64 * 4096 {
            return Err(StarryError::from(Errno::EFBIG));
        }
        self.check_truncate(old_len, new_len)?;
        let range = match operation {
            0 if keep_size => return Err(StarryError::OperationNotSupported),
            0 => {
                if new_len != old_len {
                    backend.set_len(new_len)?;
                }
                return Ok(());
            }
            FALLOC_FL_ZERO_RANGE => FileRangeOperation::ZeroRange(if keep_size {
                PreallocationMode::KeepSize
            } else {
                PreallocationMode::ExtendSize
            }),
            FALLOC_FL_PUNCH_HOLE => FileRangeOperation::PunchHole,
            FALLOC_FL_COLLAPSE_RANGE => FileRangeOperation::CollapseRange,
            FALLOC_FL_INSERT_RANGE => FileRangeOperation::InsertRange,
            _ => return Err(StarryError::OperationNotSupported),
        };
        backend.operate_range(offset, len, range)?;
        Ok(())
    }

    /// Seal-aware `ftruncate`. Holds `truncate_mtx` across the length
    /// query, seal check, and underlying `set_len` to close the TOCTOU
    /// window: without this lock, two concurrent `ftruncate` calls could
    /// both read the pre-shrink size, both pass `check_truncate`, and
    /// both race on `set_len`, with only the last write observed.
    pub fn set_len_sealed(&self, file: &ax_fs_ng::File, new_len: u64) -> StarryResult {
        let _guard = self.truncate_mtx.lock();
        let current_len = file.backend()?.location().len()?;
        self.check_truncate(current_len, new_len)?;
        file.access(FileFlags::WRITE)?.set_len(new_len)?;
        Ok(())
    }

    /// Seal-aware offset write (`pwrite64`/`pwritev2`). Routes around
    /// the underlying `File::write_at` so `F_SEAL_WRITE` rejects with
    /// `EPERM` and `F_SEAL_GROW` is enforced with Linux's
    /// shmem_write_begin semantics: each page-sized block must fit
    /// within EOF, so only complete 4 KiB chunks below the last partial
    /// page are written; a write starting in the last partial page and
    /// crossing EOF is rejected with `EPERM`.
    ///
    /// `truncate_mtx` is taken before the seal load so a concurrent
    /// `add_seals(F_SEAL_GROW)` cannot publish between us reading
    /// the seal and performing the write — without that ordering,
    /// the unsealed fast path could escape into a write that grows
    /// the file after the seal landed.
    pub fn write_at(&self, data: &[u8], offset: u64) -> StarryResult<usize> {
        self.write_at_with_options(
            self.inner.inner(),
            data,
            offset,
            WriteOptions {
                append: WriteAppendMode::Disable,
                sync: WriteSyncMode::None,
            },
        )
    }

    /// Like [`Self::write_at`], with append and sync options for this call:
    /// a selected append writes at EOF (and is rejected by `F_SEAL_GROW`
    /// since it always grows the file), while a rejected append keeps the
    /// given `offset`. `file` is the live open description (for a
    /// procfs-reopened memfd this differs from the Memfd's original backing
    /// file) and supplies write access and flags.
    pub fn write_at_with_options(
        &self,
        file: &ax_fs_ng::File,
        data: &[u8],
        offset: u64,
        options: WriteOptions,
    ) -> StarryResult<usize> {
        // Zero-length pwrite/pwritev succeeds unconditionally on Linux,
        // even on a sealed memfd, and does not advance the file size.
        // Short-circuit before any seal check (verified against
        // memfd_create + F_ADD_SEALS(F_SEAL_WRITE / F_SEAL_GROW) on a
        // stock host: pwrite(fd, _, 0, _) returns 0 in both cases).
        if data.is_empty() {
            return Ok(0);
        }
        file.access(FileFlags::WRITE)?;
        // Freeze the append decision across the seal check and the write.
        let append = if options.should_append(file.flags()) {
            WriteAppendMode::Force
        } else {
            WriteAppendMode::Disable
        };
        let options = WriteOptions { append, ..options };
        let _guard = self.truncate_mtx.lock();
        let seals = self.get_seals();
        if seals & F_SEAL_ANY_WRITE != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        if seals & F_SEAL_GROW == 0 {
            return Ok(file.write_at_with_options(data, offset, options)?);
        }
        if append == WriteAppendMode::Force {
            return Err(StarryError::OperationNotPermitted);
        }
        // F_SEAL_GROW Linux semantics (verified against memfd_create +
        // F_ADD_SEALS(F_SEAL_GROW) on a stock host):
        //   - a write fitting within EOF succeeds in full,
        //   - otherwise only complete page-aligned blocks below EOF commit;
        //     a last partial page crossing EOF returns -1 EPERM.
        // EPERM here is distinct from the F_SEAL_WRITE path above which
        // rejects every write; F_SEAL_GROW only rejects growth.
        let cur_len = file.backend()?.location().len()?;
        if offset >= cur_len {
            return Err(StarryError::OperationNotPermitted);
        }
        let want = grow_sealed_write_len(offset, data.len(), cur_len);
        if want == 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        Ok(file.write_at_with_options(&data[..want], offset, options)?)
    }
}

/// Bytes writable at `pos` under `F_SEAL_GROW` for a `len`-byte write when
/// the file is `cur_len` bytes long. Linux shmem checks growth per page:
/// a request fitting within EOF writes fully, while a growing request may
/// only commit complete page-aligned blocks below the last partial page.
fn grow_sealed_write_len(pos: u64, len: usize, cur_len: u64) -> usize {
    if (len as u64) <= cur_len.saturating_sub(pos) {
        len
    } else {
        ((cur_len / 4096) * 4096)
            .saturating_sub(pos)
            .min(len as u64) as usize
    }
}

fn memfd_from_file_backend(backend: &MappingOperation) -> Option<Arc<Memfd>> {
    memfd_from_shared_file(&backend.shared_file_lease()?)
}

fn memfd_from_shared_file(file: &SharedFileMappingLease) -> Option<Arc<Memfd>> {
    file.cache_location()
        .user_data()
        .get::<MemfdRef>()
        .map(|memfd| memfd.0.clone())
}

fn memfd_from_shared_writable_area(area: &SharedFileVmaRecord) -> Option<Arc<Memfd>> {
    if !area.rights.contains(MappingFlags::WRITE) {
        return None;
    }
    memfd_from_shared_file(&area.file)
}

fn apply_shared_writable_count_delta(memfd: &Memfd, mm_id: AddressSpaceId, delta: i32) {
    let mut mappings = memfd.shared_writable_mmaps.lock();
    if delta > 0 {
        let count = mappings.entry(mm_id).or_default();
        let add = delta as u32;
        let Some(next) = count.checked_add(add) else {
            warn!(
                "memfd shared writable VMA count overflow for mm {} (cur={}, add={add}); \
                 retaining saturated busy state",
                mm_id.get(),
                *count
            );
            *count = u32::MAX;
            return;
        };
        *count = next;
    } else if delta < 0 {
        let sub = (-delta) as u32;
        let Some(count) = mappings.get_mut(&mm_id) else {
            warn!(
                "memfd shared writable VMA count missing for mm {} while subtracting {sub}",
                mm_id.get()
            );
            return;
        };
        if *count < sub {
            warn!(
                "memfd shared writable VMA count underflow for mm {} (cur={}, sub={sub}); leaving \
                 count unchanged",
                mm_id.get(),
                *count
            );
            return;
        }
        *count -= sub;
        if *count == 0 {
            mappings.remove(&mm_id);
        }
    }
}

/// A side-band update prepared from an address-space mutation.  Preparing the
/// update is read-only; the counter is changed only after the corresponding
/// VMA publication has succeeded.  This keeps memfd seals from observing a
/// mapping that a failed `munmap`/`mremap` left behind.
#[derive(Clone)]
pub(crate) struct SharedWritableDelta {
    memfd: Arc<Memfd>,
    mm_id: AddressSpaceId,
    delta: i32,
}

pub(crate) fn apply_shared_writable_deltas(deltas: &[SharedWritableDelta]) {
    for delta in deltas {
        apply_shared_writable_count_delta(delta.memfd.as_ref(), delta.mm_id, delta.delta);
    }
}

pub fn check_write_seal_for_shared_file_backend(file: &SharedFileMappingLease) -> StarryResult {
    let Some(memfd) = memfd_from_shared_file(file) else {
        return Ok(());
    };
    memfd.check_write_seal()
}

/// Applies Linux `MADV_REMOVE` to one VMA fragment.
///
/// Linux deliberately walks VMAs in address order and does not roll back an
/// earlier hole when a later VMA fails.  This function therefore owns exactly
/// one file operation: it validates the shared/write-capable file, serializes
/// memfd seals when present, and delegates the mapping/cache transition to the
/// filesystem's `PUNCH_HOLE` operation.  It never emulates a hole with a loop
/// of partial writes.
pub(crate) fn punch_shared_file_backend(
    file_mapping: &SharedFileMappingLease,
    file_offset: u64,
    len: usize,
) -> StarryResult {
    file_mapping.check_flags(MappingFlags::WRITE)?;
    let len = u64::try_from(len).map_err(|_| StarryError::InvalidInput)?;
    file_offset
        .checked_add(len)
        .ok_or(StarryError::InvalidInput)?;
    if len == 0 {
        return Ok(());
    }

    if let Some(memfd) = memfd_from_shared_file(file_mapping) {
        let _seal_guard = memfd.truncate_mtx.lock();
        if memfd.get_seals() & F_SEAL_ANY_WRITE != 0 {
            return Err(StarryError::OperationNotPermitted);
        }
        file_mapping
            .cache()
            .operate_range(file_offset, len, FileRangeOperation::PunchHole)?;
    } else {
        file_mapping
            .cache()
            .operate_range(file_offset, len, FileRangeOperation::PunchHole)?;
    }
    Ok(())
}

pub(crate) fn on_after_map(aspace: &AddrSpace, start: VirtAddr) {
    let Some(area) = aspace.shared_file_vma_at(start) else {
        return;
    };
    let Some(memfd) = memfd_from_shared_writable_area(&area) else {
        return;
    };
    apply_shared_writable_count_delta(memfd.as_ref(), aspace.address_space_id(), 1);
}

/// Computes the memfd writable-count changes caused by removing a range of
/// VMA metadata.  No counter is touched and no callback is invoked.
pub(crate) fn prepare_aspace_unmap_deltas(
    aspace: &AddrSpace,
    ustart: VirtAddr,
    ulen: usize,
) -> Vec<SharedWritableDelta> {
    let Some(uend) = ustart.checked_add(ulen) else {
        return Vec::new();
    };
    let mut deltas = Vec::new();
    for area in aspace.shared_file_vmas_in(VirtAddrRange::new(ustart, uend)) {
        let a0 = area.range.start;
        let a1 = area.range.end;
        let Some(memfd) = memfd_from_shared_writable_area(&area) else {
            continue;
        };
        if ustart <= a0 && uend >= a1 {
            deltas.push(SharedWritableDelta {
                memfd,
                mm_id: aspace.address_space_id(),
                delta: -1,
            });
        } else if ustart > a0 && uend < a1 {
            // Strict interior unmap splits one writable shared VMA into two.
            deltas.push(SharedWritableDelta {
                memfd,
                mm_id: aspace.address_space_id(),
                delta: 1,
            });
        }
    }
    deltas
}

pub(crate) fn collect_metas_touching_mprotect_range(
    aspace: &AddrSpace,
    ustart: VirtAddr,
    ulen: usize,
) -> Vec<Arc<Memfd>> {
    let Some(uend) = ustart.checked_add(ulen) else {
        return Vec::new();
    };
    let mut memfds = Vec::new();
    for area in aspace.shared_file_vmas_in(VirtAddrRange::new(ustart, uend)) {
        let Some(memfd) = memfd_from_shared_file(&area.file) else {
            continue;
        };
        if !memfds.iter().any(|x: &Arc<Memfd>| Arc::ptr_eq(x, &memfd)) {
            memfds.push(memfd);
        }
    }
    memfds
}

pub(crate) fn resync_shared_writable_counts_after_mprotect(
    aspace: &AddrSpace,
    touched: &[Arc<Memfd>],
) {
    for memfd in touched {
        let mut count: u32 = 0;
        for area in aspace.shared_file_vmas() {
            let Some(mapped) = memfd_from_shared_writable_area(&area) else {
                continue;
            };
            if Arc::ptr_eq(&mapped, memfd) {
                count = count.saturating_add(1);
            }
        }
        let mm_id = aspace.address_space_id();
        let mut mappings = memfd.shared_writable_mmaps.lock();
        if count == 0 {
            mappings.remove(&mm_id);
        } else {
            mappings.insert(mm_id, count);
        }
    }
}

/// Prepares the writable count for a fresh, non-overlapping mapping.
/// The caller applies it only after publishing the new VMA.
pub(crate) fn prepare_new_mapping_delta(
    mm_id: AddressSpaceId,
    flags: MappingFlags,
    backend: &MappingOperation,
) -> Option<SharedWritableDelta> {
    if !flags.contains(MappingFlags::WRITE) {
        return None;
    }
    memfd_from_file_backend(backend).map(|memfd| SharedWritableDelta {
        memfd,
        mm_id,
        delta: 1,
    })
}

/// Computes the old/new writable-count transition for a metadata replacement
/// without publishing it. The caller owns the commit ordering.
pub(crate) fn prepare_aspace_replace_deltas(
    aspace: &AddrSpace,
    ustart: VirtAddr,
    ulen: usize,
    new_flags: MappingFlags,
    new_backend: &MappingOperation,
) -> Vec<SharedWritableDelta> {
    let mut deltas = Vec::new();
    let Some(uend) = ustart.checked_add(ulen) else {
        return deltas;
    };
    for old in aspace.shared_file_vmas_in(VirtAddrRange::new(ustart, uend)) {
        if let Some(memfd) = memfd_from_shared_file(&old.file)
            && old.rights.contains(MappingFlags::WRITE)
        {
            deltas.push(SharedWritableDelta {
                memfd,
                mm_id: aspace.address_space_id(),
                delta: -1,
            });
        }
    }
    if let Some(delta) =
        prepare_new_mapping_delta(aspace.address_space_id(), new_flags, new_backend)
    {
        deltas.push(delta);
    }
    deltas
}

impl FileLike for Memfd {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        self.inner.statfs_identity()
    }

    fn validate_write_access(&self) -> StarryResult {
        self.inner.validate_write_access()
    }

    fn validate_read_access(&self) -> StarryResult {
        self.inner.validate_read_access()
    }

    fn read(&self, dst: &mut IoDst) -> StarryResult<usize> {
        self.inner.read(dst)
    }

    fn write(&self, src: &mut IoSrc) -> StarryResult<usize> {
        self.validate_write_access()?;
        // Zero-length write(2)/writev(2) (including pwritev2 with an
        // empty iov)
        // succeeds unconditionally on Linux even against a sealed memfd
        // and never advances the file. Short-circuit before any seal
        // check so a count==0 write returns 0 rather than synthesizing
        // EPERM. Verified on a stock host against F_SEAL_WRITE and
        // F_SEAL_GROW.
        if src.remaining() == 0 {
            return Ok(0);
        }
        // Position(s) always precede truncate_mtx. Neither sealing nor
        // truncation may take the cursor in the reverse order.
        let file = self.inner();
        let mut writer = file
            .inner()
            .lock_cursor()
            .ok_or(StarryError::InvalidInput)?;
        self.write_with_cursor_options(file, src, &mut writer, WriteOptions::default())
    }

    fn stat(&self) -> StarryResult<Kstat> {
        self.inner.stat()
    }

    fn path(&self) -> Cow<'_, str> {
        // Linux reports memfds as `/memfd:<name> (deleted)` via
        // `readlink /proc/<pid>/fd/<n>`. We drop the " (deleted)" suffix
        // since callers here are primarily internal `path()` consumers
        // not readlink.
        format!("/memfd:{}", self.name).into()
    }

    fn file_mmap(&self) -> StarryResult<(ax_fs_ng::vfs::FileBackend, ax_fs_ng::vfs::FileFlags)> {
        // Reuse the inner File's mmap path so file-backed shared/private
        // mappings on memfd fds work the same as on regular files. Seal
        // enforcement for `MAP_SHARED|PROT_WRITE` runs in `sys_mmap`
        // before this is called.
        self.inner.file_mmap()
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        self.inner.ioctl(current, cmd, arg)
    }

    fn open_flags(&self) -> u32 {
        self.inner.open_flags()
    }

    fn append(&self) -> bool {
        self.inner.append()
    }

    fn set_append(&self, append: bool) -> StarryResult {
        self.inner.set_append(append)
    }

    fn nonblocking(&self) -> bool {
        self.inner.nonblocking()
    }

    fn set_nonblocking(&self, non_blocking: bool) -> StarryResult {
        self.inner.set_nonblocking(non_blocking)
    }

    fn owner(&self) -> StarryResult<i32> {
        self.inner.owner()
    }

    fn set_owner(&self, owner: i32) -> StarryResult {
        self.inner.set_owner(owner)
    }

    fn from_fd(fd: core::ffi::c_int) -> StarryResult<Arc<Self>>
    where
        Self: Sized + 'static,
    {
        Memfd::from_file_like(&get_file_like(fd)?)
    }
}

impl Pollable for Memfd {
    fn poll(&self) -> IoEvents {
        self.inner.poll()
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { self.inner.register_shared(sink, events) };
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { self.inner.register_exclusive(sink, events) };
    }
}
