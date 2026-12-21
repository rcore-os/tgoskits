//! Dynamic, bitmap-indexed file descriptor table.
//!
//! Descriptor storage starts compact and grows geometrically up to
//! [`crate::task::NR_OPEN`]. All backing allocations and deallocations happen
//! outside the [`RawSpinRwLock`] critical section so raw table locks never
//! invoke the heap allocator or run destructors.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    StarryError, StarryResult,
    file::{FileDescriptor, FileLike, FileSlot, ProcFdInstallation, ProcSlotSnapshot},
    sync::RawSpinRwLock,
    task::{NR_OPEN, thread_allocation_point, try_thread_arc},
};

const INITIAL_CAPACITY: usize = 64;
const BITS_PER_WORD: usize = u64::BITS as usize;

const _: () = {
    assert!(INITIAL_CAPACITY.is_multiple_of(BITS_PER_WORD));
    assert!(NR_OPEN.is_multiple_of(BITS_PER_WORD));
    assert!(NR_OPEN <= i32::MAX as usize);
};

fn aligned_capacity(min_slots: usize) -> Option<usize> {
    if min_slots == 0 {
        return Some(0);
    }
    if min_slots > NR_OPEN {
        return None;
    }
    let rounded = min_slots.div_ceil(BITS_PER_WORD) * BITS_PER_WORD;
    Some(rounded.min(NR_OPEN))
}

fn next_capacity(current: usize, min_slots: usize) -> Option<usize> {
    if min_slots > NR_OPEN {
        return None;
    }
    let target = min_slots
        .max(current.saturating_mul(2))
        .max(INITIAL_CAPACITY);
    let pow2 = target.checked_next_power_of_two().unwrap_or(NR_OPEN);
    Some(pow2.min(NR_OPEN))
}

pub(super) struct FileTableStorage {
    slots: Vec<Option<FileSlot>>,
    /// Bit `fd` is set iff `slots[fd]` is occupied (`Installed` or `Reserved`).
    occupied: Vec<u64>,
    /// Bit `fd` is set iff `slots[fd]` is `Installed`.
    installed: Vec<u64>,
}

impl FileTableStorage {
    pub(super) const fn empty() -> Self {
        Self {
            slots: Vec::new(),
            occupied: Vec::new(),
            installed: Vec::new(),
        }
    }

    pub(super) fn try_with_capacity(capacity: usize) -> StarryResult<Self> {
        if capacity == 0 {
            return Ok(Self::empty());
        }
        debug_assert!(capacity.is_multiple_of(BITS_PER_WORD));
        debug_assert!(capacity <= NR_OPEN);

        let words = capacity / BITS_PER_WORD;

        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|_| StarryError::NoMemory)?;
        slots.resize_with(capacity, || None);

        let mut occupied = Vec::new();
        occupied
            .try_reserve_exact(words)
            .map_err(|_| StarryError::NoMemory)?;
        occupied.resize(words, 0);

        let mut installed = Vec::new();
        installed
            .try_reserve_exact(words)
            .map_err(|_| StarryError::NoMemory)?;
        installed.resize(words, 0);

        Ok(Self {
            slots,
            occupied,
            installed,
        })
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.slots.len()
    }

    #[inline]
    fn set_bit(bitmap: &mut [u64], fd: usize) {
        bitmap[fd / BITS_PER_WORD] |= 1u64 << (fd % BITS_PER_WORD);
    }

    #[inline]
    fn clear_bit(bitmap: &mut [u64], fd: usize) {
        bitmap[fd / BITS_PER_WORD] &= !(1u64 << (fd % BITS_PER_WORD));
    }

    fn first_free_in_range(&self, min_fd: usize, limit: usize) -> Option<usize> {
        let effective_limit = limit.min(self.slots.len());
        if min_fd >= effective_limit {
            return None;
        }
        let start_word = min_fd / BITS_PER_WORD;
        let start_bit = min_fd % BITS_PER_WORD;
        let end_word = effective_limit.div_ceil(BITS_PER_WORD);

        for (offset, &word) in self.occupied[start_word..end_word].iter().enumerate() {
            let word_idx = start_word + offset;
            let mut occupied_word = word;
            if offset == 0 && start_bit > 0 {
                occupied_word |= (1u64 << start_bit) - 1;
            }
            let free_bits = !occupied_word;
            if free_bits != 0 {
                let fd = word_idx * BITS_PER_WORD + free_bits.trailing_zeros() as usize;
                return (fd < effective_limit).then_some(fd);
            }
        }
        None
    }

    /// Consumes this detached storage and yields every installed descriptor.
    pub(super) fn into_installed_descriptors(mut self) -> impl Iterator<Item = FileDescriptor> {
        let mut cursor = 0;
        let end = self.slots.len();
        core::iter::from_fn(move || {
            let fd = first_set_bit(&self.installed, cursor, end)?;
            cursor = fd + 1;
            self.slots[fd].take().and_then(FileSlot::into_descriptor)
        })
    }
}

fn first_set_bit(bitmap: &[u64], start: usize, end_exclusive: usize) -> Option<usize> {
    let limit = end_exclusive.min(bitmap.len() * BITS_PER_WORD);
    if start >= limit {
        return None;
    }
    let start_word = start / BITS_PER_WORD;
    let start_bit = start % BITS_PER_WORD;
    let end_word = limit.div_ceil(BITS_PER_WORD);

    for (offset, &word) in bitmap[start_word..end_word].iter().enumerate() {
        let word_idx = start_word + offset;
        let mut bits = word;
        if offset == 0 && start_bit > 0 {
            bits &= !((1u64 << start_bit) - 1);
        }
        if bits != 0 {
            let fd = word_idx * BITS_PER_WORD + bits.trailing_zeros() as usize;
            return (fd < limit).then_some(fd);
        }
    }
    None
}

fn last_set_bit(bitmap: &[u64], start: usize, end_exclusive: usize) -> Option<usize> {
    let limit = end_exclusive.min(bitmap.len() * BITS_PER_WORD);
    if start >= limit {
        return None;
    }
    let start_word = start / BITS_PER_WORD;
    let last_idx = limit - 1;
    let last_word = last_idx / BITS_PER_WORD;
    let last_bit = last_idx % BITS_PER_WORD;

    for word_idx in (start_word..=last_word).rev() {
        let mut bits = bitmap[word_idx];
        if word_idx == last_word && last_bit < BITS_PER_WORD - 1 {
            bits &= (1u64 << (last_bit + 1)) - 1;
        }
        if word_idx == start_word {
            let start_bit = start % BITS_PER_WORD;
            if start_bit > 0 {
                bits &= !((1u64 << start_bit) - 1);
            }
        }
        if bits != 0 {
            let bit = (BITS_PER_WORD - 1) - bits.leading_zeros() as usize;
            let fd = word_idx * BITS_PER_WORD + bit;
            return (fd >= start && fd < limit).then_some(fd);
        }
    }
    None
}

pub struct InstalledFdIter<'a> {
    installed: &'a [u64],
    start: usize,
    end: usize,
}

impl Iterator for InstalledFdIter<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        let fd = first_set_bit(self.installed, self.start, self.end)?;
        self.start = fd + 1;
        Some(fd)
    }
}

impl DoubleEndedIterator for InstalledFdIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let fd = last_set_bit(self.installed, self.start, self.end)?;
        self.end = fd;
        Some(fd)
    }
}

enum SlotAttempt {
    Acquired(usize),
    Exhausted,
    NeedCapacity(usize),
}

/// Installed descriptors and private reservations in one shared file table.
pub struct FileTable {
    storage: FileTableStorage,
    count: usize,
    generation: Arc<AtomicUsize>,
}

impl FileTable {
    pub fn try_new() -> StarryResult<Self> {
        Self::try_with_capacity(INITIAL_CAPACITY)
    }

    pub(super) fn try_with_capacity(capacity: usize) -> StarryResult<Self> {
        thread_allocation_point().map_err(|_| StarryError::NoMemory)?;
        let storage = FileTableStorage::try_with_capacity(capacity)?;
        let generation = try_thread_arc(AtomicUsize::new(0)).map_err(|_| StarryError::NoMemory)?;
        Ok(Self {
            storage,
            count: 0,
            generation,
        })
    }

    #[inline]
    pub(crate) fn generation(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.generation)
    }

    #[inline]
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        self.storage.capacity()
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn get(&self, fd: usize) -> Option<&FileDescriptor> {
        match self.storage.slots.get(fd)?.as_ref()? {
            FileSlot::Installed { descriptor, .. } => Some(descriptor),
            FileSlot::Reserved => None,
        }
    }

    pub fn add(&mut self, descriptor: FileDescriptor) -> Result<usize, FileDescriptor> {
        let Some(fd) = self.storage.first_free_in_range(0, self.storage.capacity()) else {
            return Err(descriptor);
        };
        self.put_installed(fd, descriptor);
        Ok(fd)
    }

    pub fn add_at(
        &mut self,
        fd: usize,
        descriptor: FileDescriptor,
    ) -> Result<usize, FileDescriptor> {
        if fd >= self.storage.capacity() || self.storage.slots[fd].is_some() {
            return Err(descriptor);
        }
        self.put_installed(fd, descriptor);
        Ok(fd)
    }

    fn put_installed(&mut self, fd: usize, descriptor: FileDescriptor) {
        debug_assert!(self.storage.slots[fd].is_none());
        self.storage.slots[fd] = Some(FileSlot::installed(descriptor));
        FileTableStorage::set_bit(&mut self.storage.occupied, fd);
        FileTableStorage::set_bit(&mut self.storage.installed, fd);
        self.count += 1;
        self.changed();
    }

    fn put_reserved(&mut self, fd: usize) {
        debug_assert!(self.storage.slots[fd].is_none());
        self.storage.slots[fd] = Some(FileSlot::Reserved);
        FileTableStorage::set_bit(&mut self.storage.occupied, fd);
        self.count += 1;
        self.changed();
    }

    pub fn remove(&mut self, fd: usize) -> Option<FileDescriptor> {
        // A concurrent close cannot consume another syscall's reservation.
        self.get(fd)?;
        let descriptor = self.storage.slots[fd]
            .take()
            .and_then(FileSlot::into_descriptor);
        FileTableStorage::clear_bit(&mut self.storage.occupied, fd);
        FileTableStorage::clear_bit(&mut self.storage.installed, fd);
        self.count -= 1;
        self.changed();
        descriptor
    }

    pub fn ids(&self) -> InstalledFdIter<'_> {
        InstalledFdIter {
            installed: &self.storage.installed,
            start: 0,
            end: self.storage.capacity(),
        }
    }

    pub fn last_id(&self) -> Option<usize> {
        self.ids().next_back()
    }

    pub(crate) fn next_installed_in_range(
        &self,
        start: usize,
        end_inclusive: usize,
    ) -> Option<usize> {
        let end_exclusive = end_inclusive
            .saturating_add(1)
            .min(self.storage.capacity());
        first_set_bit(&self.storage.installed, start, end_exclusive)
    }

    pub(crate) fn is_reserved(&self, fd: usize) -> bool {
        matches!(
            self.storage.slots.get(fd).and_then(Option::as_ref),
            Some(FileSlot::Reserved)
        )
    }

    pub(crate) fn set_cloexec(&mut self, fd: usize, cloexec: bool) -> StarryResult {
        let Some(Some(FileSlot::Installed { descriptor, .. })) = self.storage.slots.get_mut(fd) else {
            return Err(StarryError::BadFileDescriptor);
        };
        if descriptor.cloexec != cloexec {
            descriptor.cloexec = cloexec;
            self.changed();
        }
        Ok(())
    }

    /// Samples an installed descriptor together with its `/proc` installation
    /// identity without creating an identity that does not exist yet.
    pub(super) fn proc_descriptor_snapshot(
        &self,
        fd: usize,
    ) -> Option<ProcSlotSnapshot> {
        let Some(Some(FileSlot::Installed {
            descriptor,
            proc_identity,
        })) = self.storage.slots.get(fd)
        else {
            return None;
        };
        Some((Arc::clone(&descriptor.inner), proc_identity.clone()))
    }

    /// Records `identity` for an installed slot that has none yet and returns
    /// the descriptor together with the identity now attached to that slot.
    ///
    /// A slot that already carries an identity keeps it, so `/proc` views of
    /// one installation keep observing the same token across table sharers.
    /// The caller's identity is borrowed so this path never drops a heap
    /// allocation while the raw table lock is held.
    pub(super) fn install_proc_identity(
        &mut self,
        fd: usize,
        identity: &Arc<()>,
    ) -> Option<ProcFdInstallation> {
        let Some(Some(FileSlot::Installed {
            descriptor,
            proc_identity,
        })) = self.storage.slots.get_mut(fd)
        else {
            return None;
        };
        let file = Arc::clone(&descriptor.inner);
        let identity = match proc_identity {
            Some(existing) => Arc::clone(existing),
            None => {
                *proc_identity = Some(Arc::clone(identity));
                Arc::clone(identity)
            }
        };
        Some((file, identity))
    }

    /// Pins the installed file only while `fd` still holds the sampled
    /// installation identity.
    pub(super) fn pin_proc_descriptor(
        &self,
        fd: usize,
        installation: &Weak<()>,
    ) -> Option<Arc<dyn FileLike>> {
        match self.storage.slots.get(fd)?.as_ref()? {
            FileSlot::Installed {
                descriptor,
                proc_identity: Some(current),
            } if core::ptr::eq(installation.as_ptr(), Arc::as_ptr(current)) => {
                Some(Arc::clone(&descriptor.inner))
            }
            _ => None,
        }
    }

    fn try_reserve_in_range(&mut self, min_fd: usize, limit: usize) -> SlotAttempt {
        let limit = limit.min(NR_OPEN);
        if let Some(fd) = self.storage.first_free_in_range(min_fd, limit) {
            self.put_reserved(fd);
            return SlotAttempt::Acquired(fd);
        }
        let next_fd = min_fd.max(self.storage.capacity());
        if next_fd >= limit {
            return SlotAttempt::Exhausted;
        }
        match next_capacity(self.storage.capacity(), next_fd + 1) {
            Some(cap) => SlotAttempt::NeedCapacity(cap),
            None => SlotAttempt::Exhausted,
        }
    }

    pub(crate) fn install_reserved(
        &mut self,
        fd: usize,
        descriptor: FileDescriptor,
    ) -> Result<(), FileDescriptor> {
        let Some(Some(slot @ FileSlot::Reserved)) = self.storage.slots.get_mut(fd) else {
            return Err(descriptor);
        };
        *slot = FileSlot::installed(descriptor);
        FileTableStorage::set_bit(&mut self.storage.installed, fd);
        self.changed();
        Ok(())
    }

    pub(crate) fn release_reserved(&mut self, fd: usize) {
        assert!(
            self.is_reserved(fd),
            "releasing an unreserved file descriptor"
        );
        self.storage.slots[fd] = None;
        FileTableStorage::clear_bit(&mut self.storage.occupied, fd);
        self.count -= 1;
        self.changed();
    }

    /// Moves all slots into `replacement` without allocating or dropping.
    ///
    /// Returns the displaced storage (either the old empty backing or the
    /// unneeded `replacement`) so the caller can drop it outside the lock.
    fn adopt_storage(&mut self, mut replacement: FileTableStorage) -> FileTableStorage {
        if self.storage.capacity() >= replacement.capacity() {
            return replacement;
        }
        let old_words = self.storage.occupied.len();
        replacement.occupied[..old_words].copy_from_slice(&self.storage.occupied);
        replacement.installed[..old_words].copy_from_slice(&self.storage.installed);

        for (word_idx, &word) in self.storage.occupied.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let fd = word_idx * BITS_PER_WORD + bit;
                replacement.slots[fd] = self.storage.slots[fd].take();
                bits &= bits - 1;
            }
        }
        // Clear old bitmaps so the returned storage stays internally consistent.
        self.storage.occupied.fill(0);
        self.storage.installed.fill(0);
        core::mem::swap(&mut self.storage, &mut replacement);
        replacement
    }

    /// Detaches all storage without allocating or dropping under the lock.
    pub(super) fn take_storage(&mut self) -> FileTableStorage {
        let detached = core::mem::replace(&mut self.storage, FileTableStorage::empty());
        self.count = 0;
        self.changed();
        detached
    }

    /// Copies all installed descriptors from `source` into pre-sized storage.
    pub(super) fn highest_installed_excluding(
        &self,
        exclude: Option<(usize, usize)>,
    ) -> Option<usize> {
        let Some((excl_start, excl_end)) = exclude else {
            return self.last_id();
        };
        let cap = self.capacity();
        if let Some(after_start) = excl_end.checked_add(1)
            && after_start < cap
            && let Some(fd) = last_set_bit(&self.storage.installed, after_start, cap)
        {
            return Some(fd);
        }
        if excl_start > 0 {
            return last_set_bit(&self.storage.installed, 0, excl_start.min(cap));
        }
        None
    }

    fn copy_installed_range_from(&mut self, source: &Self, start: usize, end_exclusive: usize) {
        let end = end_exclusive.min(source.capacity());
        if start >= end {
            return;
        }
        let iter = InstalledFdIter {
            installed: &source.storage.installed,
            start,
            end,
        };
        for fd in iter {
            let descriptor = source
                .get(fd)
                .expect("installed bitmap must point to an installed descriptor")
                .clone();
            self.put_installed(fd, descriptor);
        }
    }

    fn copy_installed_excluding_from(&mut self, source: &Self, exclude: Option<(usize, usize)>) {
        debug_assert_eq!(self.count, 0);
        let cap = source.capacity();
        match exclude {
            None => self.copy_installed_range_from(source, 0, cap),
            Some((excl_start, excl_end)) => {
                self.copy_installed_range_from(source, 0, excl_start);
                if let Some(after_start) = excl_end.checked_add(1) {
                    self.copy_installed_range_from(source, after_start, cap);
                }
            }
        }
    }
}

/// Ensures `table` can hold descriptor number `fd` without allocating under
/// the table lock.
pub(crate) fn ensure_fd_capacity(table: &Arc<RawSpinRwLock<FileTable>>, fd: usize) -> StarryResult {
    let required = fd
        .checked_add(1)
        .filter(|&slots| slots <= NR_OPEN)
        .ok_or(StarryError::BadFileDescriptor)?;
    loop {
        let needed_capacity = {
            let guard = table.read();
            if guard.capacity() >= required {
                return Ok(());
            }
            next_capacity(guard.capacity(), required).ok_or(StarryError::BadFileDescriptor)?
        };
        let replacement = FileTableStorage::try_with_capacity(needed_capacity)?;
        let displaced = {
            let mut guard = table.write();
            guard.adopt_storage(replacement)
        };
        drop(displaced);
    }
}

/// Reserves the lowest free descriptor in `[min_fd, limit)` without allocating
/// under the table lock.
pub(super) fn reserve_in_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    min_fd: usize,
    limit: usize,
) -> StarryResult<usize> {
    let limit = limit.min(NR_OPEN);
    loop {
        let needed_capacity = {
            let mut guard = table.write();
            match guard.try_reserve_in_range(min_fd, limit) {
                SlotAttempt::Acquired(fd) => return Ok(fd),
                SlotAttempt::Exhausted => return Err(StarryError::TooManyOpenFiles),
                SlotAttempt::NeedCapacity(cap) => cap,
            }
        };
        let replacement = FileTableStorage::try_with_capacity(needed_capacity)?;
        let displaced = {
            let mut guard = table.write();
            guard.adopt_storage(replacement)
        };
        drop(displaced);
    }
}

/// Installs `descriptor` into the lowest free slot in `[min_fd, limit)`
/// without allocating or dropping `descriptor` under the table lock.
pub(crate) fn insert_in_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    min_fd: usize,
    limit: usize,
    descriptor: FileDescriptor,
) -> StarryResult<usize> {
    let limit = limit.min(NR_OPEN);
    let mut pending = Some(descriptor);
    loop {
        let needed_capacity = {
            let mut guard = table.write();
            match guard.try_reserve_in_range(min_fd, limit) {
                SlotAttempt::Acquired(fd) => {
                    let descriptor = pending.take().expect("pending descriptor");
                    if let Err(descriptor) = guard.install_reserved(fd, descriptor) {
                        drop(guard);
                        drop(descriptor);
                        panic!("freshly reserved descriptor slot disappeared before install");
                    }
                    return Ok(fd);
                }
                SlotAttempt::Exhausted => {
                    drop(guard);
                    drop(pending);
                    return Err(StarryError::TooManyOpenFiles);
                }
                SlotAttempt::NeedCapacity(cap) => cap,
            }
        };
        let replacement = match FileTableStorage::try_with_capacity(needed_capacity) {
            Ok(storage) => storage,
            Err(error) => {
                drop(pending);
                return Err(error);
            }
        };
        let displaced = {
            let mut guard = table.write();
            guard.adopt_storage(replacement)
        };
        drop(displaced);
    }
}

/// Clones all installed descriptors from `table` without allocating while
/// holding its raw read lock.
pub(crate) fn clone_file_table(table: &Arc<RawSpinRwLock<FileTable>>) -> StarryResult<FileTable> {
    clone_file_table_excluding(table, None)
}

/// Clones installed descriptors from `table` outside `exclude` (an inclusive
/// `[start, end]` range) without allocating while holding its raw read lock.
///
/// Sizing the destination table to the highest surviving descriptor outside
/// `exclude` matches Linux's `CLOSE_RANGE_UNSHARE` punch-hole behavior so
/// descriptors about to be closed do not force a large table allocation.
pub(crate) fn clone_file_table_excluding(
    table: &Arc<RawSpinRwLock<FileTable>>,
    exclude: Option<(usize, usize)>,
) -> StarryResult<FileTable> {
    loop {
        let needed_capacity = {
            let guard = table.read();
            guard
                .highest_installed_excluding(exclude)
                .and_then(|last| aligned_capacity(last + 1))
                .unwrap_or(0)
                .max(INITIAL_CAPACITY)
        };
        let mut cloned = FileTable::try_with_capacity(needed_capacity)?;
        let guard = table.read();
        let required_slots = guard
            .highest_installed_excluding(exclude)
            .map_or(0, |last| last + 1);
        if required_slots > cloned.capacity() {
            drop(guard);
            drop(cloned);
            continue;
        }
        cloned.copy_installed_excluding_from(&guard, exclude);
        cloned
            .generation
            .store(guard.generation.load(Ordering::Acquire), Ordering::Release);
        return Ok(cloned);
    }
}

#[cfg(all(test, not(axtest)))]
pub(super) mod tests {
    use alloc::{borrow::Cow, sync::Arc, vec::Vec};

    use axpoll::{IoEvents, Pollable, SharedRegistrationSink};

    use super::{
        FileTable, INITIAL_CAPACITY, clone_file_table, clone_file_table_excluding,
        ensure_fd_capacity, insert_in_range, reserve_in_range,
    };
    use crate::{
        StarryError, StarryResult,
        file::{FileDescriptor, FileLike, IoDst, IoSrc, Kstat},
        sync::RawSpinRwLock,
        task::NR_OPEN,
    };

    struct DummyFile;

    impl Pollable for DummyFile {
        fn poll(&self) -> IoEvents {
            IoEvents::empty()
        }

        unsafe fn register_shared(&self, _sink: &mut dyn SharedRegistrationSink, _events: IoEvents) {}
    }

    impl FileLike for DummyFile {
        fn validate_write_access(&self) -> StarryResult {
            Ok(())
        }

        fn read(&self, _dst: &mut IoDst) -> StarryResult<usize> {
            Ok(0)
        }

        fn write(&self, _src: &mut IoSrc) -> StarryResult<usize> {
            Ok(0)
        }

        fn stat(&self) -> StarryResult<Kstat> {
            Ok(Kstat::default())
        }

        fn path(&self) -> Cow<'_, str> {
            Cow::Borrowed("dummy")
        }
    }

    pub(in crate::file) fn dummy_descriptor(cloexec: bool) -> FileDescriptor {
        FileDescriptor {
            inner: Arc::new(DummyFile),
            cloexec,
        }
    }

    #[test]
    fn dynamic_growth_crosses_legacy_1024_ceiling_and_reuses_released_slots() {
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        assert_eq!(table.read().capacity(), INITIAL_CAPACITY);

        let limit = 1150;
        let mut allocated = Vec::with_capacity(limit);
        for expected_fd in 0..limit {
            let fd = insert_in_range(&table, 0, limit, dummy_descriptor(expected_fd % 2 == 0))
                .expect("descriptor below raised limit must allocate");
            assert_eq!(fd, expected_fd);
            allocated.push(fd);
        }

        assert!(table.read().capacity() >= limit);
        assert_eq!(table.read().count(), limit);
        assert_eq!(table.read().last_id(), Some(limit - 1));
        assert!(matches!(
            insert_in_range(&table, 0, limit, dummy_descriptor(false)),
            Err(StarryError::TooManyOpenFiles)
        ));

        // Removing a low slot and a high slot keeps lowest-free allocation and
        // bitmap iteration consistent across word boundaries.
        assert!(table.write().remove(63).is_some());
        assert!(table.write().remove(1024).is_some());
        assert_eq!(
            insert_in_range(&table, 0, limit, dummy_descriptor(false)).unwrap(),
            63
        );
        assert_eq!(
            insert_in_range(&table, 1024, limit, dummy_descriptor(true)).unwrap(),
            1024
        );
        assert!(table.read().get(1024).unwrap().cloexec);

        let forward: Vec<usize> = table.read().ids().collect();
        let mut reverse: Vec<usize> = table.read().ids().rev().collect();
        reverse.reverse();
        assert_eq!(forward, allocated);
        assert_eq!(reverse, allocated);

        let detached = table.write().take_storage();
        assert_eq!(table.read().count(), 0);
        assert_eq!(table.read().last_id(), None);
        assert_eq!(detached.into_installed_descriptors().count(), limit);
    }

    #[test]
    fn high_fd_reservation_range_scan_and_clone_semantics() {
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 1500).unwrap();
        assert!(table.write().add_at(1500, dummy_descriptor(true)).is_ok());

        // A reservation at 1501 stays invisible to get(), ids(), and clones.
        let reserved = reserve_in_range(&table, 1500, 2048).unwrap();
        assert_eq!(reserved, 1501);
        assert!(table.read().is_reserved(1501));
        assert!(table.read().get(1501).is_none());
        assert_eq!(table.read().next_installed_in_range(1500, 2047), Some(1500));
        assert_eq!(table.read().next_installed_in_range(1501, 2047), None);

        let cloned = clone_file_table(&table).unwrap();
        assert_eq!(cloned.count(), 1);
        assert!(cloned.get(1500).is_some());
        assert!(cloned.get(1501).is_none());
        assert!(!cloned.is_reserved(1501));

        // Exhausting [2047, 2048) returns EMFILE while keeping nr_open bounded.
        assert_eq!(reserve_in_range(&table, 2047, 2048).unwrap(), 2047);
        assert!(matches!(
            reserve_in_range(&table, 2047, 2048),
            Err(StarryError::TooManyOpenFiles)
        ));
        assert!(matches!(
            ensure_fd_capacity(&table, NR_OPEN),
            Err(StarryError::BadFileDescriptor)
        ));

        table.write().release_reserved(1501);
        table.write().release_reserved(2047);
        assert_eq!(table.read().count(), 1);
    }

    #[test]
    fn clone_excluding_range_shrinks_tail_and_skips_middle_hole() {
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        {
            let mut guard = table.write();
            assert!(guard.add_at(0, dummy_descriptor(false)).is_ok());
            assert!(guard.add_at(2, dummy_descriptor(true)).is_ok());
            assert!(guard.add_at(1500, dummy_descriptor(true)).is_ok());
            assert!(guard.add_at(2047, dummy_descriptor(false)).is_ok());
        }
        assert!(table.read().capacity() >= 2048);

        // Excluding the tail [3, usize::MAX] avoids copying high descriptors
        // and shrinks the cloned table back to INITIAL_CAPACITY.
        let tail_punched = clone_file_table_excluding(&table, Some((3, usize::MAX))).unwrap();
        assert_eq!(tail_punched.capacity(), INITIAL_CAPACITY);
        assert_eq!(tail_punched.ids().collect::<Vec<_>>(), alloc::vec![0, 2]);
        assert!(tail_punched.get(2).unwrap().cloexec);

        // Excluding a middle hole [2, 1500] skips those slots while preserving
        // surviving descriptors below and above the hole.
        let mid_punched = clone_file_table_excluding(&table, Some((2, 1500))).unwrap();
        assert!(mid_punched.capacity() >= 2048);
        assert_eq!(mid_punched.ids().collect::<Vec<_>>(), alloc::vec![0, 2047]);
        assert!(mid_punched.get(2).is_none());
        assert!(mid_punched.get(1500).is_none());

        // Excluding the entire descriptor space yields an empty minimum table.
        let empty = clone_file_table_excluding(&table, Some((0, usize::MAX))).unwrap();
        assert_eq!(empty.capacity(), INITIAL_CAPACITY);
        assert_eq!(empty.count(), 0);
    }
}
