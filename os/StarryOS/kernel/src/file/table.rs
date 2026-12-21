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
    file::{DetachedSlot, FileDescriptor, FileLike, FileSlot, ProcFdInstallation, ProcSlotSnapshot},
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

pub(crate) struct FileTableStorage {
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
        // Growing the backing storage is a fallible allocation boundary even
        // when the caller starts from an existing table, so fault injection
        // observes and can fail it before any storage is reserved.
        thread_allocation_point().map_err(|_| StarryError::NoMemory)?;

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
            self.slots[fd]
                .take()
                .and_then(|slot| slot.into_parts().0)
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

/// Bitmap words one raw table guard may scan while advancing a range cursor.
///
/// The bound decouples the work done under one table lock from the table
/// capacity: when the budget runs out the walk reports where it resumes and the
/// caller continues after releasing the guard.
const RANGE_WORD_BUDGET: usize = 16;

/// Installed descriptors one raw table guard may examine while advancing a
/// range cursor.
const RANGE_SLOT_BUDGET: usize = 64;

/// How a visit of one installed descriptor steers a bounded range walk.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum WalkControl {
    /// Keep walking the range.
    Continue,
    /// Stop the walk at this descriptor: the caller consumed its result.
    Stop,
}

/// Outcome of one bounded walk over a descriptor range under one raw guard.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum RangeStep {
    /// The visit stopped at this installed descriptor.
    Found(usize),
    /// The per-guard budget ran out; resume the same walk at this cursor.
    Continue(usize),
    /// The range holds no further installed descriptor.
    Done,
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

    /// Installs `descriptor` at an exact descriptor number.
    ///
    /// Test-only: production paths reserve a slot through `reserve_in_range()`
    /// or replace one through `replace_installed()`, so they never install into
    /// a number they have not already reserved.
    #[cfg(test)]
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

    /// Detaches the descriptor installed at `fd` together with its `/proc`
    /// installation identity.
    ///
    /// The returned value is dropped by the caller after the raw table lock is
    /// released: both halves can own the last reference to heap state.
    pub fn remove(&mut self, fd: usize) -> DetachedSlot {
        // A concurrent close cannot consume another syscall's reservation.
        if self.get(fd).is_none() {
            return DetachedSlot::empty();
        }
        let (descriptor, identity) = self.storage.slots[fd]
            .take()
            .map_or((None, None), FileSlot::into_parts);
        FileTableStorage::clear_bit(&mut self.storage.occupied, fd);
        FileTableStorage::clear_bit(&mut self.storage.installed, fd);
        self.count -= 1;
        self.changed();
        DetachedSlot::new(descriptor, identity)
    }

    /// Atomically replaces the descriptor installed at `target_fd` with a
    /// duplicate of `source_fd`.
    ///
    /// Mirrors Linux `ksys_dup3` inside the table lock: the source descriptor is
    /// revalidated (its validity wins over every target check), a reserved
    /// target reports `EBUSY`, and slot, bitmaps, count and generation change in
    /// one update. The displaced descriptor is returned so close callbacks run
    /// outside the lock. A rejected replacement leaves the target slot and the
    /// `/proc` installation identity it carries untouched, and a successful one
    /// installs a fresh identity instead of inheriting the displaced slot's.
    pub(super) fn replace_installed(
        &mut self,
        source_fd: usize,
        target_fd: usize,
        cloexec: bool,
    ) -> StarryResult<DetachedSlot> {
        let Some(source) = self.get(source_fd) else {
            return Err(StarryError::BadFileDescriptor);
        };
        let replacement = FileDescriptor {
            inner: Arc::clone(&source.inner),
            cloexec,
        };
        if target_fd >= self.storage.capacity() {
            return Err(StarryError::BadFileDescriptor);
        }
        let displaced = match self.storage.slots[target_fd].take() {
            Some(slot) => {
                let (descriptor, identity) = slot.into_parts();
                if descriptor.is_none() {
                    // Linux reports EBUSY while another syscall holds the number.
                    self.storage.slots[target_fd] = Some(FileSlot::Reserved);
                    return Err(StarryError::ResourceBusy);
                }
                DetachedSlot::new(descriptor, identity)
            }
            None => DetachedSlot::empty(),
        };
        self.storage.slots[target_fd] = Some(FileSlot::installed(replacement));
        FileTableStorage::set_bit(&mut self.storage.occupied, target_fd);
        FileTableStorage::set_bit(&mut self.storage.installed, target_fd);
        if displaced.descriptor().is_none() {
            self.count += 1;
        }
        self.changed();
        Ok(displaced)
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

    /// Exclusive upper bound of the descriptor numbers a clone copies for
    /// `exclude`, an inclusive `[first, last]` range that is about to be closed.
    ///
    /// Linux `sane_fdtable_size()` shrinks the copy only while the highest
    /// installed descriptor falls inside that range: every descriptor at or
    /// above `first` is then about to be closed, so the copy only needs the
    /// descriptors below it. When any descriptor lives above `last`, the range
    /// is a hole in the middle of the table and the complete installed set is
    /// copied, including the descriptors the close operation removes afterwards.
    fn clone_copy_end(&self, exclude: Option<(usize, usize)>) -> usize {
        let cap = self.storage.capacity();
        match exclude {
            Some((first, last)) => match self.last_id() {
                Some(highest) if highest >= first && highest <= last => first.min(cap),
                _ => cap,
            },
            None => cap,
        }
    }

    /// Highest descriptor a clone of this table copies for `exclude`.
    fn clone_highest_copied(&self, exclude: Option<(usize, usize)>) -> Option<usize> {
        last_set_bit(&self.storage.installed, 0, self.clone_copy_end(exclude))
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

    fn copy_installed_from(&mut self, source: &Self, exclude: Option<(usize, usize)>) {
        debug_assert_eq!(self.count, 0);
        let end = source.clone_copy_end(exclude);
        self.copy_installed_range_from(source, 0, end);
    }

    /// Walks installed descriptors in `[cursor, last]` under one bounded budget.
    ///
    /// The walk examines at most [`RANGE_WORD_BUDGET`] bitmap words and at most
    /// [`RANGE_SLOT_BUDGET`] installed slots, so one raw table guard never does
    /// work proportional to the table capacity. When either budget runs out the
    /// walk returns [`RangeStep::Continue`] with the cursor its caller resumes
    /// from after releasing the guard. `visit` runs under that guard and must
    /// neither allocate nor destroy a descriptor.
    pub(super) fn walk_installed_range(
        &mut self,
        cursor: usize,
        last: usize,
        mut visit: impl FnMut(&mut Self, usize) -> WalkControl,
    ) -> RangeStep {
        let end_exclusive = last.saturating_add(1).min(self.capacity());
        if cursor >= end_exclusive {
            return RangeStep::Done;
        }
        let end_word = end_exclusive.div_ceil(BITS_PER_WORD);
        let mut word_idx = cursor / BITS_PER_WORD;
        let mut first_bit = cursor % BITS_PER_WORD;
        let mut words_left = RANGE_WORD_BUDGET;
        let mut slots_left = RANGE_SLOT_BUDGET;
        #[cfg(all(test, not(axtest)))]
        let mut words_scanned = 0usize;
        #[cfg(all(test, not(axtest)))]
        let mut slots_visited = 0usize;
        #[cfg(all(test, not(axtest)))]
        let batch_started = tests::begin_range_batch();
        let step = 'walk: loop {
            if word_idx >= end_word {
                break RangeStep::Done;
            }
            if words_left == 0 {
                break RangeStep::Continue(word_idx * BITS_PER_WORD + first_bit);
            }
            words_left -= 1;
            #[cfg(all(test, not(axtest)))]
            {
                words_scanned += 1;
            }
            let mut bits = self.storage.installed[word_idx] & (u64::MAX << first_bit);
            if word_idx + 1 == end_word {
                let end_bit = end_exclusive % BITS_PER_WORD;
                if end_bit != 0 {
                    bits &= (1u64 << end_bit) - 1;
                }
            }
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let fd = word_idx * BITS_PER_WORD + bit;
                if slots_left == 0 {
                    // The slot budget is spent: resume exactly at this
                    // installed descriptor so no visit is repeated.
                    break 'walk RangeStep::Continue(fd);
                }
                slots_left -= 1;
                #[cfg(all(test, not(axtest)))]
                {
                    slots_visited += 1;
                }
                bits &= bits - 1;
                if visit(self, fd) == WalkControl::Stop {
                    break 'walk RangeStep::Found(fd);
                }
            }
            word_idx += 1;
            first_bit = 0;
        };
        #[cfg(all(test, not(axtest)))]
        tests::record_range_batch(batch_started, words_scanned, slots_visited);
        step
    }
}

/// Outcome of one table attempt run under the raw table write guard.
enum Attempt<T> {
    /// The operation finished with this result.
    Done(T),
    /// The operation rejected the request with this error.
    Failed(StarryError),
    /// The operation needs this capacity before it can finish.
    NeedCapacity(usize),
}

/// Runs one table operation, growing the table between attempts.
///
/// `attempt` runs under the raw table write guard and either completes the
/// operation or reports the capacity it needs. That larger storage is
/// allocated outside the lock and adopted under it, and the displaced storage
/// is dropped after unlocking, so no raw table lock allocates or destroys heap
/// state. A fallible allocation keeps its own error; an attempt that keeps
/// needing capacity terminates because the growth helper reports it.
fn with_fd_capacity<T>(
    table: &Arc<RawSpinRwLock<FileTable>>,
    mut attempt: impl FnMut(&mut FileTable) -> Attempt<T>,
) -> StarryResult<T> {
    loop {
        let step = {
            let mut guard = table.write();
            attempt(&mut guard)
        };
        match step {
            Attempt::Done(value) => return Ok(value),
            Attempt::Failed(error) => return Err(error),
            Attempt::NeedCapacity(capacity) => {
                let replacement = FileTableStorage::try_with_capacity(capacity)?;
                let displaced = {
                    let mut guard = table.write();
                    guard.adopt_storage(replacement)
                };
                drop(displaced);
            }
        }
    }
}

/// Ensures `table` can hold descriptor number `fd` without allocating under
/// the table lock.
///
/// Only tests and fixtures grow a table without installing through it; the
/// production paths reserve or replace through the shared growth process.
#[cfg(test)]
pub(crate) fn ensure_fd_capacity(table: &Arc<RawSpinRwLock<FileTable>>, fd: usize) -> StarryResult {
    let required = fd
        .checked_add(1)
        .filter(|&slots| slots <= NR_OPEN)
        .ok_or(StarryError::BadFileDescriptor)?;
    with_fd_capacity(table, |table| {
        let capacity = table.capacity();
        if capacity >= required {
            return Attempt::Done(());
        }
        match next_capacity(capacity, required) {
            Some(capacity) => Attempt::NeedCapacity(capacity),
            None => Attempt::Failed(StarryError::BadFileDescriptor),
        }
    })
}

/// Reserves the lowest free descriptor in `[min_fd, limit)` without allocating
/// under the table lock.
pub(super) fn reserve_in_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    min_fd: usize,
    limit: usize,
) -> StarryResult<usize> {
    let limit = limit.min(NR_OPEN);
    with_fd_capacity(table, |table| match table.try_reserve_in_range(min_fd, limit) {
        SlotAttempt::Acquired(fd) => Attempt::Done(fd),
        SlotAttempt::Exhausted => Attempt::Failed(StarryError::TooManyOpenFiles),
        SlotAttempt::NeedCapacity(capacity) => Attempt::NeedCapacity(capacity),
    })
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
    let mut rejected = None;
    let result = with_fd_capacity(table, |table| match table.try_reserve_in_range(min_fd, limit) {
        SlotAttempt::Acquired(fd) => {
            let descriptor = pending.take().expect("pending descriptor");
            match table.install_reserved(fd, descriptor) {
                Ok(()) => Attempt::Done(fd),
                Err(descriptor) => {
                    // Hand the descriptor back out of the raw table guard: its
                    // destructor may wake waiters.
                    rejected = Some(descriptor);
                    Attempt::Failed(StarryError::BadState)
                }
            }
        }
        SlotAttempt::Exhausted => Attempt::Failed(StarryError::TooManyOpenFiles),
        SlotAttempt::NeedCapacity(capacity) => Attempt::NeedCapacity(capacity),
    });
    // Neither the unused nor the rejected descriptor may be destroyed while a
    // raw table guard is held.
    drop(pending);
    if let Some(descriptor) = rejected {
        drop(descriptor);
        panic!("freshly reserved descriptor slot disappeared before install");
    }
    result
}

/// Clones all installed descriptors from `table` without allocating while
/// holding its raw read lock.
pub(crate) fn clone_file_table(table: &Arc<RawSpinRwLock<FileTable>>) -> StarryResult<FileTable> {
    clone_file_table_excluding(table, None)
}

/// Clones installed descriptors from `table` for an exclusive copy that is
/// about to close `exclude` (an inclusive `[first, last]` range), without
/// allocating while holding its raw read lock.
///
/// The copy follows Linux `sane_fdtable_size()`: a table whose highest
/// installed descriptor sits inside `exclude` loses everything at or above
/// `first`, so the copy shrinks to the descriptors below it, while a range that
/// leaves installed descriptors above `last` is copied in full and closed
/// afterwards.
pub(crate) fn clone_file_table_excluding(
    table: &Arc<RawSpinRwLock<FileTable>>,
    exclude: Option<(usize, usize)>,
) -> StarryResult<FileTable> {
    loop {
        let needed_capacity = {
            let guard = table.read();
            guard
                .clone_highest_copied(exclude)
                .and_then(|last| aligned_capacity(last + 1))
                .unwrap_or(0)
                .max(INITIAL_CAPACITY)
        };
        let mut cloned = FileTable::try_with_capacity(needed_capacity)?;
        let guard = table.read();
        let required_slots = guard
            .clone_highest_copied(exclude)
            .map_or(0, |last| last + 1);
        if required_slots > cloned.capacity() {
            drop(guard);
            drop(cloned);
            continue;
        }
        cloned.copy_installed_from(&guard, exclude);
        cloned
            .generation
            .store(guard.generation.load(Ordering::Acquire), Ordering::Release);
        return Ok(cloned);
    }
}

/// Replaces `target_fd` with a duplicate of `source_fd` following Linux
/// `ksys_dup3` ordering.
///
/// The source descriptor is validated before any table growth, so an invalid
/// source reports `EBADF` even when growing the table would fail. The larger
/// storage is allocated outside the lock and adopted under it; the final source
/// recheck, the `EBUSY` report for a reserved target and the single
/// slot/bitmap/count/generation update then happen atomically. The displaced
/// descriptor is returned for close callbacks outside the lock. A failed
/// replacement leaves the target slot and its installation identity unchanged.
pub(crate) fn dup_at(
    table: &Arc<RawSpinRwLock<FileTable>>,
    source_fd: usize,
    target_fd: usize,
    cloexec: bool,
) -> StarryResult<DetachedSlot> {
    if table.read().get(source_fd).is_none() {
        return Err(StarryError::BadFileDescriptor);
    }
    let result = with_fd_capacity(table, |table| {
        // Linux `ksys_dup3` validates the source descriptor before every target
        // check, including a target that needs a larger table.
        if table.get(source_fd).is_none() {
            return Attempt::Failed(StarryError::BadFileDescriptor);
        }
        if target_fd >= table.capacity() {
            return match next_capacity(table.capacity(), target_fd.saturating_add(1)) {
                Some(capacity) => Attempt::NeedCapacity(capacity),
                None => Attempt::Failed(StarryError::TooManyOpenFiles),
            };
        }
        match table.replace_installed(source_fd, target_fd, cloexec) {
            Ok(displaced) => Attempt::Done(displaced),
            Err(error) => Attempt::Failed(error),
        }
    });
    match result {
        // A descriptor number the table cannot grow to is an invalid
        // descriptor number for `dup`, while every other growth failure (such
        // as ENOMEM) keeps its own error.
        Err(StarryError::TooManyOpenFiles) => Err(StarryError::BadFileDescriptor),
        result => result,
    }
}

/// Marks every installed descriptor in the inclusive range `[first, last]`
/// close-on-exec.
///
/// Only installed bits are visited: the cursor comes from the table bitmap, so
/// a sparse table costs one bitmap probe per installed descriptor rather than
/// one visit per descriptor number. Each write guard walks within the shared
/// word and slot budget and the cursor resumes after unlocking, so marking
/// never pins the table or allocates while the guard is held.
pub(crate) fn set_cloexec_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    first: usize,
    last: usize,
) {
    let mut cursor = first;
    loop {
        let step = {
            let mut guard = table.write();
            guard.walk_installed_range(cursor, last, |table, fd| {
                table
                    .set_cloexec(fd, true)
                    .expect("installed bitmap must point to an installed descriptor");
                WalkControl::Continue
            })
        };
        match step {
            // The walk only stops early at a visit that asked for it; resume
            // after that descriptor rather than visiting it twice.
            RangeStep::Found(fd) => cursor = fd + 1,
            RangeStep::Continue(next) => cursor = next,
            RangeStep::Done => return,
        }
    }
}

/// Detaches every installed descriptor in the inclusive range `[first, last]`
/// that `should_close` selects and hands it to `close` outside the lock.
///
/// The cursor walks installed bits only, one write guard does at most the
/// shared word and slot budget of scanning, each descriptor is detached as a
/// [`DetachedSlot`] under the guard and the detached value plus `close` run
/// after that guard is released, so neither allocation nor descriptor
/// destruction happens inside the raw table lock.
pub(crate) fn drain_installed_range(
    table: &Arc<RawSpinRwLock<FileTable>>,
    first: usize,
    last: usize,
    should_close: impl Fn(&FileDescriptor) -> bool,
    mut close: impl FnMut(FileDescriptor),
) {
    let mut cursor = first;
    loop {
        let mut detached: Option<DetachedSlot> = None;
        let step = {
            let mut guard = table.write();
            guard.walk_installed_range(cursor, last, |table, fd| {
                if table.get(fd).is_some_and(&should_close) {
                    detached = Some(table.remove(fd));
                    WalkControl::Stop
                } else {
                    WalkControl::Continue
                }
            })
        };
        // The detached slot carries the `/proc` identity token out of the raw
        // table lock: destroying it runs outside the guard.
        let selected = detached.and_then(DetachedSlot::into_descriptor);
        match step {
            RangeStep::Found(fd) => {
                cursor = fd + 1;
                if let Some(descriptor) = selected {
                    close(descriptor);
                }
            }
            RangeStep::Continue(next) => cursor = next,
            RangeStep::Done => return,
        }
    }
}

#[cfg(all(test, not(axtest)))]
pub(super) mod tests {
    extern crate std;

    use alloc::{borrow::Cow, sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use axpoll::{IoEvents, Pollable, SharedRegistrationSink};

    use super::{
        FileTable, INITIAL_CAPACITY, RANGE_SLOT_BUDGET, RANGE_WORD_BUDGET, clone_file_table,
        clone_file_table_excluding, drain_installed_range, dup_at, ensure_fd_capacity, insert_in_range,
        reserve_in_range, set_cloexec_range,
    };
    use crate::{
        StarryError, StarryResult,
        file::{FileDescriptor, FileLike, IoDst, IoSrc, Kstat},
        sync::{RawSpinLock, RawSpinRwLock},
        task::NR_OPEN,
    };

    /// Work the shared range walks performed under one raw table guard each.
    ///
    /// Tests that read these counters hold [`RANGE_WORK_GUARD`] so another test
    /// thread cannot contribute to their delta.
    static RANGE_BATCHES: AtomicUsize = AtomicUsize::new(0);
    static RANGE_WORDS: AtomicUsize = AtomicUsize::new(0);
    static RANGE_SLOTS: AtomicUsize = AtomicUsize::new(0);
    static RANGE_MAX_BATCH_WORDS: AtomicUsize = AtomicUsize::new(0);
    static RANGE_MAX_BATCH_SLOTS: AtomicUsize = AtomicUsize::new(0);
    static RANGE_MAX_BATCH_NANOS: AtomicUsize = AtomicUsize::new(0);
    static RANGE_WORK_GUARD: RawSpinLock<()> = RawSpinLock::new(());

    pub(super) fn begin_range_batch() -> Instant {
        Instant::now()
    }

    pub(super) fn record_range_batch(started: Instant, words: usize, slots: usize) {
        RANGE_BATCHES.fetch_add(1, Ordering::Relaxed);
        RANGE_WORDS.fetch_add(words, Ordering::Relaxed);
        RANGE_SLOTS.fetch_add(slots, Ordering::Relaxed);
        RANGE_MAX_BATCH_WORDS.fetch_max(words, Ordering::Relaxed);
        RANGE_MAX_BATCH_SLOTS.fetch_max(slots, Ordering::Relaxed);
        let elapsed = started.elapsed().as_nanos().min(usize::MAX as u128) as usize;
        RANGE_MAX_BATCH_NANOS.fetch_max(elapsed, Ordering::Relaxed);
    }

    /// Cumulative and worst-case work of the range walks `operation` ran.
    #[derive(Debug)]
    struct RangeWork {
        batches: usize,
        words: usize,
        slots: usize,
        max_batch_words: usize,
        max_batch_slots: usize,
        max_batch_nanos: usize,
    }

    impl RangeWork {
        /// Panics unless every guard hold stayed inside the shared budget.
        fn assert_within_budget(&self) {
            assert!(
                self.max_batch_words <= RANGE_WORD_BUDGET,
                "one guard scanned {} bitmap words, budget is {RANGE_WORD_BUDGET}",
                self.max_batch_words
            );
            assert!(
                self.max_batch_slots <= RANGE_SLOT_BUDGET,
                "one guard visited {} installed slots, budget is {RANGE_SLOT_BUDGET}",
                self.max_batch_slots
            );
        }
    }

    fn measure_range_work(operation: impl FnOnce()) -> RangeWork {
        RANGE_BATCHES.store(0, Ordering::Relaxed);
        RANGE_WORDS.store(0, Ordering::Relaxed);
        RANGE_SLOTS.store(0, Ordering::Relaxed);
        RANGE_MAX_BATCH_WORDS.store(0, Ordering::Relaxed);
        RANGE_MAX_BATCH_SLOTS.store(0, Ordering::Relaxed);
        RANGE_MAX_BATCH_NANOS.store(0, Ordering::Relaxed);
        operation();
        RangeWork {
            batches: RANGE_BATCHES.load(Ordering::Relaxed),
            words: RANGE_WORDS.load(Ordering::Relaxed),
            slots: RANGE_SLOTS.load(Ordering::Relaxed),
            max_batch_words: RANGE_MAX_BATCH_WORDS.load(Ordering::Relaxed),
            max_batch_slots: RANGE_MAX_BATCH_SLOTS.load(Ordering::Relaxed),
            max_batch_nanos: RANGE_MAX_BATCH_NANOS.load(Ordering::Relaxed),
        }
    }

    struct DummyFile {
        tag: usize,
    }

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

    fn dummy_descriptor(cloexec: bool) -> FileDescriptor {
        tagged_descriptor(cloexec, 0)
    }

    fn tagged_descriptor(cloexec: bool, tag: usize) -> FileDescriptor {
        FileDescriptor {
            inner: Arc::new(DummyFile { tag }),
            cloexec,
        }
    }

    fn tag_of(descriptor: &FileDescriptor) -> usize {
        descriptor
            .inner
            .downcast_ref::<DummyFile>()
            .expect("dummy descriptor")
            .tag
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
        let removed_low = table.write().remove(63);
        assert!(removed_low.descriptor().is_some());
        drop(removed_low);
        let removed_high = table.write().remove(1024);
        assert!(removed_high.descriptor().is_some());
        drop(removed_high);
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
    fn clone_excluding_range_shrinks_tail_and_keeps_middle_hole() {
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        {
            let mut guard = table.write();
            assert!(guard.add_at(0, tagged_descriptor(false, 10)).is_ok());
            assert!(guard.add_at(2, tagged_descriptor(true, 20)).is_ok());
            assert!(guard.add_at(1500, tagged_descriptor(true, 30)).is_ok());
            assert!(guard.add_at(2047, tagged_descriptor(false, 40)).is_ok());
        }
        assert!(table.read().capacity() >= 2048);

        // The highest installed descriptor sits inside the range that is about
        // to be closed, so everything from `first` up is gone and the copy
        // shrinks below it, back to INITIAL_CAPACITY.
        let tail_punched = clone_file_table_excluding(&table, Some((3, usize::MAX))).unwrap();
        assert_eq!(tail_punched.capacity(), INITIAL_CAPACITY);
        assert_eq!(tail_punched.ids().collect::<Vec<_>>(), alloc::vec![0, 2]);
        assert!(tail_punched.get(2).unwrap().cloexec);

        // A descriptor survives above the range, so the range is a hole in the
        // middle of the table: the copy keeps every installed descriptor,
        // including the ones the close operation removes afterwards.
        let middle = clone_file_table_excluding(&table, Some((2, 1500))).unwrap();
        assert!(middle.capacity() >= 2048);
        assert_eq!(
            middle.ids().collect::<Vec<_>>(),
            alloc::vec![0, 2, 1500, 2047]
        );
        assert_eq!(tag_of(middle.get(2).unwrap()), 20);
        assert_eq!(tag_of(middle.get(1500).unwrap()), 30);

        // Excluding the entire descriptor space yields an empty minimum table.
        let empty = clone_file_table_excluding(&table, Some((0, usize::MAX))).unwrap();
        assert_eq!(empty.capacity(), INITIAL_CAPACITY);
        assert_eq!(empty.count(), 0);
    }

    #[test]
    fn close_range_closes_the_middle_hole_outside_the_lock() {
        let _guard = RANGE_WORK_GUARD.lock();
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        {
            let mut guard = table.write();
            assert!(guard.add_at(0, tagged_descriptor(false, 10)).is_ok());
            assert!(guard.add_at(2, tagged_descriptor(true, 20)).is_ok());
            assert!(guard.add_at(1500, tagged_descriptor(true, 30)).is_ok());
            assert!(guard.add_at(2047, tagged_descriptor(false, 40)).is_ok());
        }
        // `CLOSE_RANGE_UNSHARE` prepares one private copy before the range is
        // closed; a descriptor above the range keeps the middle hole in it.
        let private = Arc::new(RawSpinRwLock::new(
            clone_file_table_excluding(&table, Some((2, 1500))).unwrap(),
        ));
        assert_eq!(
            private.read().ids().collect::<Vec<_>>(),
            alloc::vec![0, 2, 1500, 2047]
        );

        let closed = Arc::new(RawSpinLock::new(Vec::new()));
        let collector = Arc::clone(&closed);
        let callback_table = Arc::clone(&private);
        drain_installed_range(&private, 2, 1500, |_| true, |descriptor| {
            // The close callback runs after the raw table guard is released.
            assert!(
                callback_table.try_write().is_some(),
                "a descriptor must not be closed under the table lock"
            );
            collector.lock().push(tag_of(&descriptor));
        });

        assert_eq!(*closed.lock(), alloc::vec![20, 30]);
        assert_eq!(
            private.read().ids().collect::<Vec<_>>(),
            alloc::vec![0, 2047]
        );
        assert_eq!(tag_of(private.read().get(0).unwrap()), 10);
        assert_eq!(tag_of(private.read().get(2047).unwrap()), 40);
        // Only the private copy closed the range, so the shared source table
        // and its other sharers keep every descriptor.
        assert_eq!(
            table.read().ids().collect::<Vec<_>>(),
            alloc::vec![0, 2, 1500, 2047]
        );
    }

    #[test]
    fn sparse_high_fd_range_walk_visits_only_installed_descriptors() {
        let _guard = RANGE_WORK_GUARD.lock();
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        {
            let mut guard = table.write();
            assert!(guard.add_at(0, tagged_descriptor(false, 1)).is_ok());
            assert!(guard.add_at(1500, tagged_descriptor(false, 2)).is_ok());
            assert!(guard.add_at(2047, tagged_descriptor(false, 3)).is_ok());
        }

        let mut closed = Vec::new();
        let work = measure_range_work(|| {
            drain_installed_range(&table, 0, 2047, |_| true, |descriptor| {
                closed.push(tag_of(&descriptor));
            });
        });

        assert_eq!(closed, alloc::vec![1, 2, 3]);
        assert_eq!(table.read().count(), 0);
        // Only installed descriptors are visited; an integer scan over
        // [0, 2047] would need 2048 slot visits.
        assert_eq!(work.slots, 3);
        work.assert_within_budget();
        // The empty stretch between fd 1 and fd 1500 is walked in bounded
        // batches: the guard is released whenever the budget runs out.
        assert!(
            work.batches >= 4,
            "a sparse high range must resume across bounded batches"
        );
        assert_eq!(
            work.max_batch_words, RANGE_WORD_BUDGET,
            "the word budget must bound the longest guard"
        );
        std::println!(
            "sparse high range: batches={} words={} slots={} max_batch_words={} max_batch_slots={} max_guard_ns={}",
            work.batches,
            work.words,
            work.slots,
            work.max_batch_words,
            work.max_batch_slots,
            work.max_batch_nanos,
        );

        // The ordinary low-descriptor path keeps the same cost: one visited
        // slot per installed descriptor and no empty batch.
        {
            let mut guard = table.write();
            for fd in 0..3 {
                assert!(guard.add_at(fd, tagged_descriptor(false, fd)).is_ok());
            }
        }
        let low = measure_range_work(|| {
            drain_installed_range(&table, 0, 2, |_| true, |descriptor| {
                drop(descriptor);
            });
        });
        assert_eq!(table.read().count(), 0);
        assert_eq!(low.slots, 3);
        assert_eq!(low.batches, 3);
        assert_eq!(low.words, 3);
        low.assert_within_budget();
    }

    #[test]
    fn cloexec_marking_marks_each_installed_descriptor_once_across_budgets() {
        let _guard = RANGE_WORK_GUARD.lock();
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        let installed: Vec<usize> = (1..=200).map(|index| index * 2).collect();
        {
            let mut guard = table.write();
            for &fd in &installed {
                assert!(guard.add_at(fd, tagged_descriptor(false, fd)).is_ok());
            }
            assert!(guard.add_at(2047, tagged_descriptor(false, 2047)).is_ok());
        }
        // The reservation sits inside the marked range but is not installed.
        let reserved = reserve_in_range(&table, 301, 1000).unwrap();
        assert_eq!(reserved, 301);

        let first = installed[0];
        let last = installed[installed.len() - 1];
        let work = measure_range_work(|| set_cloexec_range(&table, first, last));

        let guard = table.read();
        for &fd in &installed {
            assert!(
                guard.get(fd).is_some_and(|descriptor| descriptor.cloexec),
                "installed descriptor {fd} was not marked"
            );
        }
        assert!(
            !guard.get(2047).unwrap().cloexec,
            "a descriptor outside the range keeps its flag"
        );
        assert!(
            guard.is_reserved(reserved),
            "a reserved slot is not an installed descriptor"
        );
        assert_eq!(guard.count(), installed.len() + 2);
        drop(guard);
        assert!(
            installed.len() > RANGE_SLOT_BUDGET * 2,
            "the slot budget must be exercised across several batches"
        );
        assert_eq!(
            work.slots,
            installed.len(),
            "each installed descriptor is visited once across all batches"
        );
        assert_eq!(
            work.max_batch_slots, RANGE_SLOT_BUDGET,
            "the slot budget must bound the longest guard"
        );
        assert_eq!(
            work.batches,
            installed.len().div_ceil(RANGE_SLOT_BUDGET),
            "marking resumes right after the descriptor that spent the budget"
        );
        work.assert_within_budget();
    }

    #[test]
    fn unmatched_range_scan_keeps_each_guard_within_the_slot_budget() {
        let _guard = RANGE_WORK_GUARD.lock();
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        let installed = 300;
        {
            let mut guard = table.write();
            for fd in 0..installed {
                assert!(guard.add_at(fd, tagged_descriptor(false, fd)).is_ok());
            }
        }

        let mut closes = 0;
        let work = measure_range_work(|| {
            drain_installed_range(&table, 0, 2047, |_| false, |_descriptor| closes += 1);
        });

        assert_eq!(closes, 0, "no installed descriptor matches the selection");
        assert_eq!(table.read().count(), installed);
        assert_eq!(
            work.slots, installed,
            "a scan without a match still visits every installed descriptor once"
        );
        assert_eq!(
            work.max_batch_slots, RANGE_SLOT_BUDGET,
            "the longest guard may visit at most the slot budget"
        );
        assert!(
            work.batches >= installed.div_ceil(RANGE_SLOT_BUDGET),
            "the guard must be released once the slot budget is spent"
        );
        work.assert_within_budget();
        std::println!(
            "unmatched scan: batches={} words={} slots={} max_batch_words={} max_batch_slots={} max_guard_ns={}",
            work.batches,
            work.words,
            work.slots,
            work.max_batch_words,
            work.max_batch_slots,
            work.max_batch_nanos,
        );
    }

    #[test]
    fn dup_at_replaces_atomically_and_keeps_state_on_failure() {
        let table = Arc::new(RawSpinRwLock::new(FileTable::try_new().unwrap()));
        ensure_fd_capacity(&table, 2047).unwrap();
        {
            let mut guard = table.write();
            assert!(guard.add_at(1, tagged_descriptor(false, 10)).is_ok());
            assert!(guard.add_at(5, tagged_descriptor(false, 50)).is_ok());
            assert!(guard.add_at(2047, tagged_descriptor(false, 90)).is_ok());
        }
        let identity = Arc::new(());
        assert!(table.write().install_proc_identity(5, &identity).is_some());

        // An invalid source reports EBADF before any target check and before
        // the table grows for the target number.
        let capacity = table.read().capacity();
        assert!(matches!(
            dup_at(&table, 99, 1500, false),
            Err(StarryError::BadFileDescriptor)
        ));
        assert_eq!(table.read().capacity(), capacity);
        // Growing the table for the target number must not happen before the
        // source descriptor is validated: an invalid source keeps the table at
        // its current capacity even when the target needs a larger one.
        assert!(matches!(
            dup_at(&table, 99, 5000, false),
            Err(StarryError::BadFileDescriptor)
        ));
        assert_eq!(
            table.read().capacity(),
            capacity,
            "an invalid source must not grow the table for the target"
        );
        assert!(matches!(
            dup_at(&table, 99, 5, true),
            Err(StarryError::BadFileDescriptor)
        ));
        // The unified table limit rejects a target beyond NR_OPEN.
        assert!(matches!(
            dup_at(&table, 1, NR_OPEN, false),
            Err(StarryError::BadFileDescriptor)
        ));
        // A reserved target reports EBUSY without consuming the reservation, and
        // source validity still wins over the reservation check.
        let reserved = reserve_in_range(&table, 7, 8).unwrap();
        assert_eq!(reserved, 7);
        assert!(matches!(
            dup_at(&table, 1, 7, false),
            Err(StarryError::ResourceBusy)
        ));
        assert!(matches!(
            dup_at(&table, 99, 7, false),
            Err(StarryError::BadFileDescriptor)
        ));
        {
            let guard = table.read();
            assert!(guard.is_reserved(7));
            assert!(guard.get(7).is_none());
            assert_eq!(guard.count(), 4);
            assert_eq!(guard.get(1).map(tag_of), Some(10));
            assert_eq!(guard.get(5).map(tag_of), Some(50));
            let (_, kept) = guard.proc_descriptor_snapshot(5).unwrap();
            assert!(
                Arc::ptr_eq(&kept.unwrap(), &identity),
                "a failed replacement keeps the target installation identity"
            );
        }

        // A successful replacement swaps the target in one generation update
        // and hands back the displaced descriptor for close callbacks.
        let generation = table.read().generation();
        let before = generation.load(Ordering::Acquire);
        let displaced = dup_at(&table, 1, 5, true)
            .unwrap()
            .into_descriptor()
            .expect("the installed target holds a displaced descriptor");
        assert_eq!(tag_of(&displaced), 50);
        assert!(!displaced.cloexec);
        assert_eq!(generation.load(Ordering::Acquire) - before, 1);
        {
            let guard = table.read();
            let replaced = guard.get(5).unwrap();
            assert_eq!(tag_of(replaced), 10);
            assert!(replaced.cloexec);
            assert_eq!(guard.count(), 4);
            let (_, fresh) = guard.proc_descriptor_snapshot(5).unwrap();
            assert!(
                fresh.is_none(),
                "a replacement installation must not inherit the displaced identity"
            );
        }

        // Replacing a free descriptor installs it and counts it once.
        let before = generation.load(Ordering::Acquire);
        assert!(
            dup_at(&table, 1, 9, false)
                .unwrap()
                .descriptor()
                .is_none()
        );
        assert_eq!(generation.load(Ordering::Acquire) - before, 1);
        assert_eq!(table.read().count(), 5);
        assert_eq!(tag_of(table.read().get(9).unwrap()), 10);
        table.write().release_reserved(reserved);
        assert_eq!(table.read().count(), 4);
    }
}
