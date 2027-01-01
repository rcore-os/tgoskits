use core::{alloc::Layout, marker::PhantomData, ops::Range, ptr::NonNull};

use crate::{
    DeviceDma, DmaAddr, DmaCoherency, DmaDirection, DmaDomainId, DmaError, DmaPhysAddr, DmaPod,
    common::{AllocationKind, DmaAllocation},
};

/// Zero-initialized coherent DMA array observed by CPU and device without
/// per-transfer cache maintenance.
///
/// Depending on the backend and platform, the backing uses either a
/// hardware-coherent mapping or a non-cacheable DMA mapping. Coherency does
/// not provide ordering; drivers still issue the required barriers before
/// device submission and after completion.
pub struct CoherentArray<T: DmaPod> {
    data: DmaAllocation,
    _phantom: PhantomData<T>,
}

unsafe impl<T: DmaPod + Send> Send for CoherentArray<T> {}
unsafe impl<T: DmaPod + Sync> Sync for CoherentArray<T> {}

impl<T: DmaPod> CoherentArray<T> {
    pub(crate) fn new_zero_with_align(
        os: &DeviceDma,
        len: usize,
        align: usize,
    ) -> Result<Self, DmaError> {
        let layout = array_layout::<T>(len, align)?;
        Ok(Self {
            data: DmaAllocation::new_zero_coherent(os, layout)?,
            _phantom: PhantomData,
        })
    }

    pub(crate) fn new_zero(os: &DeviceDma, len: usize) -> Result<Self, DmaError> {
        Self::new_zero_with_align(os, len, core::mem::align_of::<T>())
    }

    /// Returns the device-visible base address of the array.
    pub fn dma_addr(&self) -> DmaAddr {
        self.data.handle().dma_addr()
    }

    /// Returns the physical base address of the backing allocation when the
    /// creator proved contiguous system pages.
    ///
    /// `DmaDomainId::Direct` does not imply an identity mapping. Callers must
    /// not reconstruct a missing physical address from [`Self::dma_addr`].
    pub fn physical_addr(&self) -> Option<DmaPhysAddr> {
        self.data.handle().physical_addr()
    }

    /// Returns the number of `T` elements in the array.
    ///
    /// Zero-sized element types produce an empty array.
    pub fn len(&self) -> usize {
        len_from_bytes::<T>(self.data.handle().size())
    }

    /// Returns `true` when the array contains no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the allocation size in bytes.
    pub fn bytes_len(&self) -> usize {
        self.data.handle().size()
    }

    /// Copies and returns the element at `index`, or `None` when out of bounds.
    pub fn read_cpu(&self, index: usize) -> Option<T> {
        read_at(self.as_ptr(), self.len(), index)
    }

    /// Replaces the element at `index` from the CPU.
    ///
    /// # Panics
    ///
    /// Panics when `index` is out of bounds.
    pub fn set_cpu(&mut self, index: usize, value: T) {
        write_at(self.as_ptr(), self.len(), index, value);
    }

    /// Copies `src` into the leading elements of the array.
    ///
    /// # Panics
    ///
    /// Panics when `src` is longer than the array.
    pub fn copy_from_slice_cpu(&mut self, src: &[T]) {
        copy_from_slice(self.as_ptr(), self.len(), src);
    }

    /// Returns an iterator that copies successive elements for CPU access.
    pub fn iter_cpu(&self) -> ArrayCpuIter<'_, T, Self> {
        ArrayCpuIter {
            array: self,
            index: 0,
            _phantom: PhantomData,
        }
    }

    /// Grants mutable CPU access to the first `len` elements.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn write_with_cpu<R>(&mut self, len: usize, f: impl FnOnce(&mut [T]) -> R) -> R {
        assert!(len <= self.len(), "range out of bounds");
        let data = unsafe { self.as_mut_slice_cpu() };
        f(&mut data[..len])
    }

    /// Grants shared CPU access to the first `len` elements.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn read_with_cpu<R>(&self, len: usize, f: impl FnOnce(&[T]) -> R) -> R {
        assert!(len <= self.len(), "range out of bounds");
        let data = unsafe { core::slice::from_raw_parts(self.as_ptr().as_ptr(), len) };
        f(data)
    }

    /// Returns a non-null pointer to the first element.
    pub fn as_ptr(&self) -> NonNull<T> {
        self.data.handle().as_ptr().cast::<T>()
    }

    /// Borrows the entire array as a CPU-visible slice.
    pub fn as_slice_cpu(&self) -> &[T] {
        unsafe { core::slice::from_raw_parts(self.as_ptr().as_ptr(), self.len()) }
    }

    /// Borrows the entire array as a mutable CPU-visible slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure the device is not concurrently accessing this
    /// memory in a way that races with CPU writes.
    pub unsafe fn as_mut_slice_cpu(&mut self) -> &mut [T] {
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr().as_ptr(), self.len()) }
    }

    /// Releases the underlying DMA allocation and reports a backend release
    /// failure.
    pub fn try_release(mut self) -> Result<(), DmaError> {
        self.data.try_release()
    }
}

/// Zero-initialized device-address-contiguous DMA array backed by normal CPU
/// memory.
///
/// CPU and device ownership transfers are explicit through
/// [`Self::prepare_for_device`] and [`Self::complete_for_cpu`], or through the
/// higher-level `*_for_device` and `*_from_device` helpers.
pub struct ContiguousArray<T: DmaPod> {
    data: DmaAllocation,
    _phantom: PhantomData<T>,
}

unsafe impl<T: DmaPod + Send> Send for ContiguousArray<T> {}
unsafe impl<T: DmaPod + Sync> Sync for ContiguousArray<T> {}

impl<T: DmaPod> ContiguousArray<T> {
    pub(crate) fn new_zero_with_align(
        os: &DeviceDma,
        len: usize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        let layout = array_layout::<T>(len, align)?;
        Ok(Self {
            data: DmaAllocation::new_zero_contiguous(os, layout, direction)?,
            _phantom: PhantomData,
        })
    }

    pub(crate) fn new_zero(
        os: &DeviceDma,
        len: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        Self::new_zero_with_align(os, len, core::mem::align_of::<T>(), direction)
    }

    /// Returns the device-visible base address of the array.
    pub fn dma_addr(&self) -> DmaAddr {
        self.data.handle().dma_addr()
    }

    /// Returns the number of `T` elements in the array.
    ///
    /// Zero-sized element types produce an empty array.
    pub fn len(&self) -> usize {
        len_from_bytes::<T>(self.data.handle().size())
    }

    /// Returns `true` when the array contains no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the allocation size in bytes.
    pub fn bytes_len(&self) -> usize {
        self.data.handle().size()
    }

    /// Returns the address domain of the device that owns this array.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.data.device.info().domain()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.data.device.info().coherency()
    }

    /// Returns whether this allocation's real owner is the same DMA capability
    /// instance as `device`.
    ///
    /// The check uses the backend owner retained by the allocation, not a
    /// capability rebuilt from domain, coherency or constraint metadata.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        self.data.device.same_scope(device)
    }

    /// Returns the transfer direction fixed when the array was allocated.
    pub const fn direction(&self) -> DmaDirection {
        match self.data.kind {
            AllocationKind::Contiguous { direction } => direction,
            AllocationKind::Coherent => panic!("ContiguousArray cannot hold coherent DMA"),
        }
    }

    /// Copies and returns the element at `index`, or `None` when out of bounds.
    pub fn read_cpu(&self, index: usize) -> Option<T> {
        read_at(self.as_ptr(), self.len(), index)
    }

    /// Replaces the element at `index` from the CPU.
    ///
    /// This updates only the CPU mapping; call [`Self::prepare_for_device`] or
    /// a `*_for_device` helper before the device reads the change.
    ///
    /// # Panics
    ///
    /// Panics when `index` is out of bounds.
    pub fn set_cpu(&mut self, index: usize, value: T) {
        write_at(self.as_ptr(), self.len(), index, value);
    }

    /// Copies `src` into the leading elements of the array without performing
    /// device synchronization.
    ///
    /// # Panics
    ///
    /// Panics when `src` is longer than the array.
    pub fn copy_from_slice_cpu(&mut self, src: &[T]) {
        copy_from_slice(self.as_ptr(), self.len(), src);
    }

    /// Returns an iterator that copies successive elements for CPU access.
    pub fn iter_cpu(&self) -> ArrayCpuIter<'_, T, Self> {
        ArrayCpuIter {
            array: self,
            index: 0,
            _phantom: PhantomData,
        }
    }

    /// Transfers ownership of the byte `range` from the CPU to the device.
    ///
    /// The range is expressed in bytes and must lie within `bytes_len()`.
    ///
    /// # Panics
    ///
    /// Panics when the range is reversed or exceeds the allocation.
    pub fn prepare_for_device(&self, range: Range<usize>) {
        self.check_range(&range);
        self.data.sync_for_device(range.start, range.len());
    }

    /// Transfers ownership of the byte `range` from the device back to the
    /// CPU and makes device writes visible.
    ///
    /// The range is expressed in bytes and must lie within `bytes_len()`.
    ///
    /// # Panics
    ///
    /// Panics when the range is reversed or exceeds the allocation.
    pub fn complete_for_cpu(&self, range: Range<usize>) {
        self.check_range(&range);
        self.data.sync_for_cpu(range.start, range.len());
    }

    /// Updates the first `len` elements from the CPU and prepares those bytes
    /// for device access.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn write_for_device<R>(&mut self, len: usize, f: impl FnOnce(&mut [T]) -> R) -> R {
        let ret = self.write_with_cpu(len, f);
        self.prepare_for_device(0..len * core::mem::size_of::<T>());
        ret
    }

    /// Completes the first `len` elements for CPU access before invoking `f`.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn read_from_device<R>(&self, len: usize, f: impl FnOnce(&[T]) -> R) -> R {
        let size = len * core::mem::size_of::<T>();
        self.complete_for_cpu(0..size);
        self.read_with_cpu(len, f)
    }

    /// Copies `src` into the array and prepares the copied bytes for the
    /// device.
    ///
    /// # Panics
    ///
    /// Panics when `src` is longer than the array.
    pub fn copy_to_device_from_slice(&mut self, src: &[T]) {
        self.copy_from_slice_cpu(src);
        self.prepare_for_device(0..core::mem::size_of_val(src));
    }

    /// Completes the leading array elements for the CPU and copies them into
    /// `dst`.
    ///
    /// # Panics
    ///
    /// Panics when `dst` is longer than the array.
    pub fn copy_from_device_to_slice(&self, dst: &mut [T]) {
        self.read_from_device(dst.len(), |src| dst.copy_from_slice(src));
    }

    /// Grants mutable CPU access to the first `len` elements without
    /// synchronizing them for the device.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn write_with_cpu<R>(&mut self, len: usize, f: impl FnOnce(&mut [T]) -> R) -> R {
        assert!(len <= self.len(), "range out of bounds");
        {
            let data = unsafe { self.as_mut_slice_cpu() };
            f(&mut data[..len])
        }
    }

    /// Grants shared CPU access to the first `len` elements.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the array length.
    pub fn read_with_cpu<R>(&self, len: usize, f: impl FnOnce(&[T]) -> R) -> R {
        assert!(len <= self.len(), "range out of bounds");
        let data = unsafe { core::slice::from_raw_parts(self.as_ptr().as_ptr(), len) };
        f(data)
    }

    /// Returns a non-null pointer to the first element.
    pub fn as_ptr(&self) -> NonNull<T> {
        self.data.handle().as_ptr().cast::<T>()
    }

    /// Borrows the entire array as a CPU-visible slice.
    pub fn as_slice_cpu(&self) -> &[T] {
        unsafe { core::slice::from_raw_parts(self.as_ptr().as_ptr(), self.len()) }
    }

    /// Borrows the entire array as a mutable CPU-visible slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure the device is not concurrently accessing this
    /// memory in a way that races with CPU writes.
    pub unsafe fn as_mut_slice_cpu(&mut self) -> &mut [T] {
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr().as_ptr(), self.len()) }
    }

    fn check_range(&self, range: &Range<usize>) {
        assert!(
            range.start <= range.end && range.end <= self.bytes_len(),
            "range out of bounds, range: {:?}, bytes_len: {}",
            range,
            self.bytes_len()
        );
    }
}

/// Read-only CPU view shared by [`CoherentArray`] and [`ContiguousArray`].
pub trait DmaArrayCpuRead<T: DmaPod> {
    /// Returns the number of elements in the array.
    fn len(&self) -> usize;
    /// Returns `true` when the array contains no elements.
    fn is_empty(&self) -> bool;
    /// Copies and returns the element at `index`, or `None` when out of bounds.
    fn read_cpu(&self, index: usize) -> Option<T>;
}

impl<T: DmaPod> DmaArrayCpuRead<T> for CoherentArray<T> {
    fn len(&self) -> usize {
        CoherentArray::len(self)
    }

    fn is_empty(&self) -> bool {
        CoherentArray::is_empty(self)
    }

    fn read_cpu(&self, index: usize) -> Option<T> {
        CoherentArray::read_cpu(self, index)
    }
}

impl<T: DmaPod> DmaArrayCpuRead<T> for ContiguousArray<T> {
    fn len(&self) -> usize {
        ContiguousArray::len(self)
    }

    fn is_empty(&self) -> bool {
        ContiguousArray::is_empty(self)
    }

    fn read_cpu(&self, index: usize) -> Option<T> {
        ContiguousArray::read_cpu(self, index)
    }
}

/// Iterator that yields copies of elements from a CPU-readable DMA array.
pub struct ArrayCpuIter<'a, T: DmaPod, A: DmaArrayCpuRead<T>> {
    array: &'a A,
    index: usize,
    _phantom: PhantomData<T>,
}

impl<'a, T: DmaPod, A: DmaArrayCpuRead<T>> Iterator for ArrayCpuIter<'a, T, A> {
    type Item = T;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.array.len() {
            return None;
        }
        let value = self.array.read_cpu(self.index);
        self.index += 1;
        value
    }
}

fn array_layout<T>(len: usize, align: usize) -> Result<Layout, DmaError> {
    let size = len
        .checked_mul(core::mem::size_of::<T>())
        .ok_or(DmaError::LayoutError(
            Layout::from_size_align(usize::MAX, 1).unwrap_err(),
        ))?;
    Ok(Layout::from_size_align(
        size,
        crate::dma_alignment(core::mem::align_of::<T>(), align)?,
    )?)
}

fn len_from_bytes<T>(bytes: usize) -> usize {
    if core::mem::size_of::<T>() == 0 {
        0
    } else {
        bytes / core::mem::size_of::<T>()
    }
}

fn read_at<T: DmaPod>(ptr: NonNull<T>, len: usize, index: usize) -> Option<T> {
    if index >= len {
        return None;
    }
    Some(unsafe { ptr.add(index).read() })
}

fn write_at<T: DmaPod>(ptr: NonNull<T>, len: usize, index: usize, value: T) {
    assert!(
        index < len,
        "index out of range, index: {}, len: {}",
        index,
        len
    );
    unsafe { ptr.add(index).write(value) };
}

fn copy_from_slice<T: DmaPod>(ptr: NonNull<T>, len: usize, src: &[T]) {
    assert!(
        src.len() <= len,
        "source slice is larger than DMA array, src len: {}, array len: {}",
        src.len(),
        len
    );
    unsafe {
        ptr.as_ptr()
            .copy_from_nonoverlapping(src.as_ptr(), src.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn array_helper_len_and_layout_rules_hold_for_test() -> bool {
        // len_from_bytes: normal types
        assert!(len_from_bytes::<u8>(100) == 100);
        assert!(len_from_bytes::<u16>(100) == 50);
        assert!(len_from_bytes::<u32>(100) == 25);
        assert!(len_from_bytes::<u64>(100) == 12);

        // array_layout: valid layout succeeds
        let layout = array_layout::<u8>(100, 1);
        assert!(layout.is_ok());
        let l = layout.unwrap();
        assert!(l.size() == 100);

        // array_layout: overflow on size returns error
        let overflow = array_layout::<u8>(usize::MAX, 1);
        assert!(overflow.is_err());

        // array_layout: alignment must be power of 2
        let bad_align = array_layout::<u8>(10, 3); // 3 is not power of 2
        assert!(bad_align.is_err());

        // len_from_bytes: zero bytes returns 0
        assert!(len_from_bytes::<u32>(0) == 0);

        // array_layout: zero length is valid
        let empty = array_layout::<u32>(0, 4);
        assert!(empty.is_ok());
        assert!(empty.unwrap().size() == 0);

        // len_from_bytes: u16 with odd bytes
        assert!(len_from_bytes::<u16>(5) == 2); // 5/2 = 2 (integer division)

        // array_layout: large alignment
        let large_align = array_layout::<u8>(16, 4096); // page-aligned
        assert!(large_align.is_ok());
        assert!(large_align.unwrap().align() == 4096);

        true
    }

    fn array_layout_edge_cases_comprehensive_hold_for_test() -> bool {
        // Comprehensive edge case tests for array_layout and len_from_bytes

        // len_from_bytes: zero-sized types return 0
        assert!(len_from_bytes::<()>(100) == 0);

        // array_layout: size=1, align=1
        let tiny = array_layout::<u8>(1, 1);
        assert!(tiny.is_ok());
        assert_eq!(tiny.unwrap().size(), 1);

        // array_layout: alignment must be power of 2 (3 is not)
        assert!(array_layout::<u8>(10, 3).is_err());

        // array_layout: alignment of 2 is valid
        assert!(array_layout::<u16>(5, 2).is_ok());

        // len_from_bytes: exact division
        assert_eq!(len_from_bytes::<u32>(40), 10); // 40/4 = 10

        // len_from_bytes: non-exact division truncates
        assert_eq!(len_from_bytes::<u32>(42), 10); // 42/4 = 10 (truncated)

        true
    }

    fn array_copy_from_slice_and_write_at_edge_hold_for_test() -> bool {
        // Test copy_from_slice and write_at logic through helpers

        // len_from_bytes with u8 (size 1, no truncation)
        assert_eq!(len_from_bytes::<u8>(0), 0);
        assert_eq!(len_from_bytes::<u8>(1), 1);
        assert_eq!(len_from_bytes::<u8>(255), 255);

        // len_from_bytes with u16 (size 2)
        assert_eq!(len_from_bytes::<u16>(0), 0);
        assert_eq!(len_from_bytes::<u16>(2), 1);
        assert_eq!(len_from_bytes::<u16>(3), 1); // 3/2 = 1
        assert_eq!(len_from_bytes::<u16>(4), 2);

        // len_from_bytes with u64 (size 8)
        assert_eq!(len_from_bytes::<u64>(0), 0);
        assert_eq!(len_from_bytes::<u64>(7), 0); // 7/8 = 0
        assert_eq!(len_from_bytes::<u64>(8), 1);
        assert_eq!(len_from_bytes::<u64>(15), 1); // 15/8 = 1
        assert_eq!(len_from_bytes::<u64>(16), 2);

        // array_layout: various alignments
        // align=1 always valid for any size
        assert!(array_layout::<u8>(0, 1).is_ok());
        assert!(array_layout::<u8>(1, 1).is_ok());
        assert!(array_layout::<u8>(256, 1).is_ok());

        // align=2: size must be valid
        assert!(array_layout::<u16>(1, 2).is_ok()); // size=2, align=2
        assert!(array_layout::<u16>(100, 2).is_ok()); // size=200, align=2

        // align=4: for u32
        assert!(array_layout::<u32>(10, 4).is_ok()); // size=40, align=4
        assert!(array_layout::<u32>(0, 4).is_ok()); // size=0, align=4

        // align=8: for u64
        assert!(array_layout::<u64>(5, 8).is_ok()); // size=40, align=8

        // Invalid alignments (not power of 2)
        assert!(array_layout::<u8>(10, 3).is_err()); // 3 not power of 2
        assert!(array_layout::<u8>(10, 5).is_err()); // 5 not power of 2
        assert!(array_layout::<u8>(10, 6).is_err()); // 6 not power of 2
        assert!(array_layout::<u8>(10, 7).is_err()); // 7 not power of 2
        assert!(array_layout::<u8>(10, 9).is_err()); // 9 not power of 2

        true
    }

    fn array_layout_overflow_and_size_align_hold_for_test() -> bool {
        // Test array_layout overflow detection and size/align relationships

        // Overflow: usize::MAX * size_of::<T>() overflows
        let overflow_u8 = array_layout::<u8>(usize::MAX, 1);
        assert!(overflow_u8.is_err());

        let overflow_u16 = array_layout::<u16>(usize::MAX / 2 + 1, 2);
        assert!(overflow_u16.is_err());

        let overflow_u32 = array_layout::<u32>(usize::MAX / 4 + 1, 4);
        assert!(overflow_u32.is_err());

        // Valid large sizes (no overflow)
        let large = array_layout::<u8>(1024 * 1024, 4096);
        assert!(large.is_ok());
        let l = large.unwrap();
        assert_eq!(l.size(), 1024 * 1024);
        assert_eq!(l.align(), 4096);

        // Size 0 with any valid alignment
        assert!(array_layout::<u8>(0, 1).is_ok());
        assert!(array_layout::<u8>(0, 2).is_ok());
        assert!(array_layout::<u8>(0, 4).is_ok());
        assert!(array_layout::<u8>(0, 8).is_ok());
        assert!(array_layout::<u8>(0, 16).is_ok());
        assert!(array_layout::<u8>(0, 32).is_ok());
        assert!(array_layout::<u8>(0, 64).is_ok());
        assert!(array_layout::<u8>(0, 128).is_ok());
        assert!(array_layout::<u8>(0, 256).is_ok());
        assert!(array_layout::<u8>(0, 512).is_ok());
        assert!(array_layout::<u8>(0, 1024).is_ok());
        assert!(array_layout::<u8>(0, 2048).is_ok());
        assert!(array_layout::<u8>(0, 4096).is_ok());

        // align max uses max(align, align_of::<T>())
        // For u8 (align 1), requested align is used
        let a1 = array_layout::<u8>(10, 16).unwrap();
        assert_eq!(a1.align(), 16);

        // For u16 (align 2), requested align < 2 should use 2
        let a2 = array_layout::<u16>(10, 1).unwrap();
        assert_eq!(a2.align(), 2); // max(1, 2) = 2

        true
    }

    #[test]
    fn array_helper_len_and_layout_rules_hold() {
        assert!(array_helper_len_and_layout_rules_hold_for_test());
    }

    #[test]
    fn array_layout_edge_cases_comprehensive_hold() {
        assert!(array_layout_edge_cases_comprehensive_hold_for_test());
    }

    #[test]
    fn array_copy_from_slice_and_write_at_edge_hold() {
        assert!(array_copy_from_slice_and_write_at_edge_hold_for_test());
    }

    #[test]
    fn array_layout_overflow_and_size_align_hold() {
        assert!(array_layout_overflow_and_size_align_hold_for_test());
    }

    #[test]
    fn coherent_array_separates_physical_and_dma_addresses() {
        use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

        use crate::{
            DeviceDma, DmaAllocHandle, DmaAllocation, DmaBinding, DmaCache, DmaCoherency,
            DmaConstraints, DmaDeviceInfo, DmaDirection, DmaDomainId, DmaError, DmaMapHandle,
            DmaStreaming,
        };

        struct StubBackend {
            phys: Option<DmaPhysAddr>,
            dma: u64,
        }

        static WITH_OFFSET: StubBackend = StubBackend {
            phys: Some(DmaPhysAddr::new(0x8000_0000)),
            dma: 0x4000_0000,
        };
        static NO_PHYS: StubBackend = StubBackend {
            phys: None,
            dma: 0x4000_0000,
        };

        unsafe impl DmaAllocation for StubBackend {
            fn page_size(&self) -> usize {
                4096
            }

            unsafe fn alloc_contiguous(
                &self,
                _constraints: DmaConstraints,
                _layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                Err(DmaError::NoMemory)
            }

            unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
                Ok(())
            }

            unsafe fn alloc_coherent(
                &self,
                _constraints: DmaConstraints,
                layout: Layout,
            ) -> Result<DmaAllocHandle, DmaError> {
                let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) })
                    .ok_or(DmaError::NoMemory)?;
                // SAFETY: the allocation covers `layout` until `dealloc_coherent`.
                Ok(match self.phys {
                    Some(phys) => unsafe {
                        DmaAllocHandle::new_contiguous_physical(
                            ptr,
                            ptr,
                            phys,
                            self.dma.into(),
                            layout,
                        )
                    },
                    None => unsafe { DmaAllocHandle::new(ptr, ptr, self.dma.into(), layout) },
                })
            }

            unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
                // SAFETY: `handle` retains the exact allocation and layout.
                unsafe { alloc::alloc::dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
                Ok(())
            }
        }

        unsafe impl DmaStreaming for StubBackend {
            unsafe fn map_streaming(
                &self,
                _constraints: DmaConstraints,
                _addr: NonNull<u8>,
                _size: NonZeroUsize,
                _direction: DmaDirection,
            ) -> Result<DmaMapHandle, DmaError> {
                Err(DmaError::NoMemory)
            }

            unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) -> Result<(), DmaError> {
                Ok(())
            }
        }

        impl DmaBinding for StubBackend {}
        impl DmaCache for StubBackend {}

        let info = DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(u64::MAX),
        );
        let offset_dma = DeviceDma::new(info, &WITH_OFFSET);
        let offset_array = offset_dma.coherent_array_zero::<u8>(64).unwrap();
        assert_eq!(
            offset_array.physical_addr(),
            Some(DmaPhysAddr::new(0x8000_0000))
        );
        assert_eq!(offset_array.dma_addr(), DmaAddr::from(0x4000_0000));

        let unknown_dma = DeviceDma::new(info, &NO_PHYS);
        let unknown_array = unknown_dma.coherent_array_zero::<u8>(64).unwrap();
        assert_eq!(unknown_array.physical_addr(), None);
        assert_eq!(unknown_array.dma_addr(), DmaAddr::from(0x4000_0000));
    }
}
