use core::{alloc::Layout, marker::PhantomData, ptr::NonNull};

use crate::{DeviceDma, DmaAddr, DmaDirection, DmaError, DmaPod, common::DmaAllocation};

/// Zero-initialized coherent DMA value shared by the CPU and device.
///
/// Coherent memory requires no explicit cache maintenance for CPU-device
/// sharing, but drivers still provide barriers around submission and completion.
pub struct CoherentBox<T: DmaPod> {
    data: DmaAllocation,
    _marker: PhantomData<T>,
}

unsafe impl<T: DmaPod + Send> Send for CoherentBox<T> {}
unsafe impl<T: DmaPod + Sync> Sync for CoherentBox<T> {}

impl<T: DmaPod> CoherentBox<T> {
    pub(crate) fn new_zero(os: &DeviceDma) -> Result<Self, DmaError> {
        Self::new_zero_with_align(os, core::mem::align_of::<T>())
    }

    pub(crate) fn new_zero_with_align(os: &DeviceDma, align: usize) -> Result<Self, DmaError> {
        let data = DmaAllocation::new_zero_coherent(os, box_layout::<T>(align)?)?;
        Ok(Self {
            data,
            _marker: PhantomData,
        })
    }

    /// Returns the device-visible address of the value.
    pub fn dma_addr(&self) -> DmaAddr {
        self.data.handle().dma_addr()
    }

    /// Copies and returns the current value from the CPU mapping.
    pub fn read_cpu(&self) -> T {
        unsafe { self.as_ptr().read() }
    }

    /// Replaces the value through the CPU mapping.
    pub fn write_cpu(&mut self, value: T) {
        unsafe { self.as_ptr().write(value) };
    }

    /// Applies `f` to a CPU copy of the value and writes the result back.
    pub fn modify_cpu(&mut self, f: impl FnOnce(&mut T)) {
        let mut value = self.read_cpu();
        f(&mut value);
        self.write_cpu(value);
    }

    /// Returns a non-null CPU pointer to the stored value.
    pub fn as_ptr(&self) -> NonNull<T> {
        self.data.handle().as_ptr().cast::<T>()
    }

    /// Borrows the value's raw bytes mutably through the CPU mapping.
    ///
    /// # Safety
    ///
    /// The caller must ensure the device is not concurrently accessing this
    /// memory in a way that races with CPU writes.
    pub unsafe fn as_bytes_mut_cpu(&mut self) -> &mut [u8] {
        self.data.as_mut_slice()
    }
}

/// Zero-initialized contiguous DMA value backed by normal CPU memory.
///
/// CPU and device ownership transfers are explicit through
/// [`Self::prepare_for_device`] and [`Self::complete_for_cpu`], or through the
/// higher-level `*_for_device` and `*_from_device` helpers.
pub struct ContiguousBox<T: DmaPod> {
    data: DmaAllocation,
    _marker: PhantomData<T>,
}

unsafe impl<T: DmaPod + Send> Send for ContiguousBox<T> {}
unsafe impl<T: DmaPod + Sync> Sync for ContiguousBox<T> {}

impl<T: DmaPod> ContiguousBox<T> {
    pub(crate) fn new_zero(os: &DeviceDma, direction: DmaDirection) -> Result<Self, DmaError> {
        Self::new_zero_with_align(os, core::mem::align_of::<T>(), direction)
    }

    pub(crate) fn new_zero_with_align(
        os: &DeviceDma,
        align: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        let data = DmaAllocation::new_zero_contiguous(os, box_layout::<T>(align)?, direction)?;
        Ok(Self {
            data,
            _marker: PhantomData,
        })
    }

    /// Returns the device-visible address of the value.
    pub fn dma_addr(&self) -> DmaAddr {
        self.data.handle().dma_addr()
    }

    /// Copies and returns the current value from the CPU mapping.
    pub fn read_cpu(&self) -> T {
        unsafe { self.as_ptr().read() }
    }

    /// Replaces the value through the CPU mapping without device
    /// synchronization.
    pub fn write_cpu(&mut self, value: T) {
        unsafe { self.as_ptr().write(value) };
    }

    /// Applies `f` to a CPU copy of the value and writes the result back
    /// without device synchronization.
    pub fn modify_cpu(&mut self, f: impl FnOnce(&mut T)) {
        let mut value = self.read_cpu();
        f(&mut value);
        self.write_cpu(value);
    }

    /// Transfers the value from CPU ownership to the device.
    pub fn prepare_for_device(&self) {
        self.data.sync_for_device(0, core::mem::size_of::<T>());
    }

    /// Transfers the value from device ownership back to the CPU and makes
    /// device writes visible.
    pub fn complete_for_cpu(&self) {
        self.data.sync_for_cpu(0, core::mem::size_of::<T>());
    }

    /// Writes `value` from the CPU and prepares it for device access.
    pub fn write_for_device(&mut self, value: T) {
        self.write_cpu(value);
        self.prepare_for_device();
    }

    /// Modifies the value on the CPU and prepares the result for device access.
    pub fn modify_for_device(&mut self, f: impl FnOnce(&mut T)) {
        self.modify_cpu(f);
        self.prepare_for_device();
    }

    /// Completes device writes for CPU access and returns the resulting value.
    pub fn read_from_device(&self) -> T {
        self.complete_for_cpu();
        self.read_cpu()
    }

    /// Returns a non-null CPU pointer to the stored value.
    pub fn as_ptr(&self) -> NonNull<T> {
        self.data.handle().as_ptr().cast::<T>()
    }

    /// Borrows the value's raw bytes mutably through the CPU mapping.
    ///
    /// # Safety
    ///
    /// The caller must ensure the device is not concurrently accessing this
    /// memory in a way that races with CPU writes.
    pub unsafe fn as_bytes_mut_cpu(&mut self) -> &mut [u8] {
        self.data.as_mut_slice()
    }
}

fn box_layout<T>(align: usize) -> Result<Layout, DmaError> {
    Ok(Layout::from_size_align(
        core::mem::size_of::<T>(),
        crate::dma_alignment(core::mem::align_of::<T>(), align)?,
    )?)
}
