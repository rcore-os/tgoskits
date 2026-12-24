use core::{mem::ManuallyDrop, num::NonZeroUsize, ptr::NonNull};

use crate::{
    ContiguousArray, DeviceDma, DmaAddr, DmaCoherency, DmaDirection, DmaDomainId, DmaError,
};

/// One device-visible DMA segment owned by a prepared request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaSegment {
    /// Device-visible starting address of this contiguous segment.
    pub addr: DmaAddr,
    /// Non-zero length of the segment in bytes.
    pub len: NonZeroUsize,
}

impl DmaSegment {
    /// Creates a contiguous DMA segment with a non-zero length.
    pub const fn new(addr: DmaAddr, len: NonZeroUsize) -> Self {
        Self { addr, len }
    }
}

/// CPU-owned contiguous DMA buffer that can be prepared for one async request.
pub struct CpuDmaBuffer {
    backing: ContiguousArray<u8>,
}

impl CpuDmaBuffer {
    /// Allocates a zero-initialized contiguous byte buffer of `len` bytes.
    ///
    /// `align` is promoted to at least one byte. The resulting buffer is
    /// guaranteed to be non-empty and remains CPU-owned until
    /// [`Self::prepare_for_device`] is called.
    pub fn new_zero(
        device: &DeviceDma,
        len: NonZeroUsize,
        align: usize,
        direction: DmaDirection,
    ) -> Result<Self, DmaError> {
        let backing =
            device.contiguous_array_zero_with_align(len.get(), align.max(1), direction)?;
        Ok(Self::from_contiguous(backing))
    }

    /// Wraps an existing non-empty contiguous byte array as a CPU-owned buffer.
    ///
    /// # Panics
    ///
    /// Panics when `backing` is empty.
    pub fn from_contiguous(backing: ContiguousArray<u8>) -> Self {
        assert!(
            !backing.is_empty(),
            "CpuDmaBuffer backing must be non-empty"
        );
        Self { backing }
    }

    /// Returns the buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.backing.bytes_len())
            .expect("CpuDmaBuffer never owns zero-sized backing")
    }

    /// Always returns `false`; a `CpuDmaBuffer` cannot be empty.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Returns the transfer direction fixed for this buffer.
    pub const fn direction(&self) -> DmaDirection {
        self.backing.direction()
    }

    /// Returns the address domain of the bound DMA device.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.backing.domain_id()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.backing.coherency()
    }

    /// Returns whether the retained backing belongs to the same DMA capability
    /// instance as `device`.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        self.backing.belongs_to(device)
    }

    /// Returns the CPU-visible base pointer.
    pub fn cpu_ptr(&self) -> NonNull<u8> {
        self.backing.as_ptr()
    }

    /// Returns the device-visible base address.
    pub fn dma_addr(&self) -> DmaAddr {
        self.backing.dma_addr()
    }

    /// Returns this buffer as one contiguous DMA segment.
    pub fn segment(&self) -> DmaSegment {
        DmaSegment::new(self.dma_addr(), self.len())
    }

    /// Borrows the buffer as a CPU-visible byte slice.
    pub fn as_slice_cpu(&self) -> &[u8] {
        self.backing.as_slice_cpu()
    }

    /// Borrows the buffer as a mutable CPU-visible byte slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure no device can access this buffer while the
    /// returned mutable CPU slice is used.
    pub unsafe fn as_mut_slice_cpu(&mut self) -> &mut [u8] {
        unsafe { self.backing.as_mut_slice_cpu() }
    }

    /// Copies `src` into the leading bytes of the buffer on the CPU.
    ///
    /// # Panics
    ///
    /// Panics when `src` is longer than the buffer.
    pub fn copy_from_slice_cpu(&mut self, src: &[u8]) {
        self.backing.copy_from_slice_cpu(src);
    }

    /// Prepares the full buffer for device access and marks it as prepared.
    pub fn prepare_for_device(self) -> PreparedDma {
        self.backing.prepare_for_device(0..self.backing.bytes_len());
        PreparedDma { buffer: self }
    }
}

/// DMA backing prepared for device access but not yet owned by hardware.
pub struct PreparedDma {
    buffer: CpuDmaBuffer,
}

impl PreparedDma {
    /// Returns the prepared buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        self.buffer.len()
    }

    /// Returns the transfer direction fixed for this buffer.
    pub const fn direction(&self) -> DmaDirection {
        self.buffer.direction()
    }

    /// Returns the address domain of the bound DMA device.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.buffer.domain_id()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.buffer.coherency()
    }

    /// Returns whether the retained backing belongs to the same DMA capability
    /// instance as `device`.
    ///
    /// This reads the owner carried through request preparation; it never mints
    /// a new capability from the request metadata.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        self.buffer.belongs_to(device)
    }

    /// Returns the CPU-visible base pointer.
    pub fn cpu_ptr(&self) -> NonNull<u8> {
        self.buffer.cpu_ptr()
    }

    /// Returns the device-visible base address.
    pub fn dma_addr(&self) -> DmaAddr {
        self.buffer.dma_addr()
    }

    /// Returns the prepared buffer as one contiguous DMA segment.
    pub fn segment(&self) -> DmaSegment {
        self.buffer.segment()
    }

    /// Returns the prepared buffer's segment list.
    ///
    /// A contiguous buffer always produces a single segment.
    pub fn segments(&self) -> [DmaSegment; 1] {
        [self.segment()]
    }

    /// Returns ownership to the CPU side without treating the buffer as
    /// submitted to hardware.
    pub fn into_cpu_buffer(self) -> CpuDmaBuffer {
        self.buffer
    }

    /// Returns backing for a request rejected before hardware submission.
    ///
    /// This is not request cancellation: callers may use it only while the
    /// prepared buffer has never been transferred to device ownership.
    pub fn complete_without_device(self) -> CompletedDma {
        if matches!(
            self.buffer.direction(),
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ) {
            self.buffer
                .backing
                .complete_for_cpu(0..self.buffer.backing.bytes_len());
        }
        CompletedDma {
            buffer: self.buffer,
        }
    }

    /// Transfers the prepared buffer into hardware-owned state.
    ///
    /// # Safety
    ///
    /// The caller must start hardware ownership using this prepared backing
    /// and later return it only after hardware is quiesced.
    pub unsafe fn into_in_flight(self) -> InFlightDma {
        InFlightDma {
            prepared: ManuallyDrop::new(self),
        }
    }
}

/// DMA backing currently owned by a hardware request.
///
/// Dropping this object intentionally leaks the backing as a last-resort
/// quarantine: safe callers must not observe memory reuse while hardware could
/// still be accessing it.
pub struct InFlightDma {
    prepared: ManuallyDrop<PreparedDma>,
}

impl InFlightDma {
    /// Returns the buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        self.prepared.len()
    }

    /// Returns the transfer direction fixed for this buffer.
    pub fn direction(&self) -> DmaDirection {
        self.prepared.direction()
    }

    /// Returns the address domain of the bound DMA device.
    pub fn domain_id(&self) -> DmaDomainId {
        self.prepared.domain_id()
    }

    /// Returns the device's cache-coherency property.
    pub fn coherency(&self) -> DmaCoherency {
        self.prepared.coherency()
    }

    /// Returns the CPU-visible base pointer while hardware owns the buffer.
    pub fn cpu_ptr(&self) -> NonNull<u8> {
        self.prepared.cpu_ptr()
    }

    /// Returns the device-visible base address while hardware owns the buffer.
    pub fn dma_addr(&self) -> DmaAddr {
        self.prepared.dma_addr()
    }

    /// Returns the in-flight buffer as one contiguous DMA segment.
    pub fn segment(&self) -> DmaSegment {
        self.prepared.segment()
    }

    /// Returns the buffer to CPU ownership after hardware has been quiesced.
    ///
    /// # Safety
    ///
    /// The caller must have stopped DMA bus-master access and any command/data
    /// engine that can touch this exact in-flight backing.
    pub unsafe fn complete_after_quiesce(mut self) -> CompletedDma {
        let prepared = unsafe { ManuallyDrop::take(&mut self.prepared) };
        if matches!(
            prepared.buffer.direction(),
            DmaDirection::FromDevice | DmaDirection::Bidirectional
        ) {
            prepared
                .buffer
                .backing
                .complete_for_cpu(0..prepared.buffer.backing.bytes_len());
        }
        CompletedDma {
            buffer: prepared.buffer,
        }
    }

    /// Moves the buffer into explicit quarantine so it cannot be recycled.
    pub fn quarantine(mut self) -> QuarantinedDma {
        let prepared = unsafe { ManuallyDrop::take(&mut self.prepared) };
        QuarantinedDma {
            prepared: ManuallyDrop::new(prepared),
        }
    }
}

/// DMA backing completed by hardware and visible to CPU again.
pub struct CompletedDma {
    buffer: CpuDmaBuffer,
}

impl CompletedDma {
    /// Returns the completed buffer length in bytes.
    pub fn len(&self) -> NonZeroUsize {
        self.buffer.len()
    }

    /// Returns the transfer direction fixed for this buffer.
    pub const fn direction(&self) -> DmaDirection {
        self.buffer.direction()
    }

    /// Copies the leading bytes of the completed buffer into `dst`.
    ///
    /// # Panics
    ///
    /// Panics when `dst` is longer than the buffer.
    pub fn copy_to_slice_cpu(&self, dst: &mut [u8]) {
        self.buffer
            .backing
            .read_with_cpu(dst.len(), |src| dst.copy_from_slice(src));
    }

    /// Returns the completed buffer to CPU-owned state.
    pub fn into_cpu_buffer(self) -> CpuDmaBuffer {
        self.buffer
    }
}

/// DMA backing that cannot yet be safely recycled.
///
/// This type deliberately has no accessor to recover the CPU buffer. Dropping
/// it leaks the backing, preserving the safety invariant.
pub struct QuarantinedDma {
    prepared: ManuallyDrop<PreparedDma>,
}

impl QuarantinedDma {
    /// Returns the quarantined buffer length for accounting.
    pub fn len(&self) -> NonZeroUsize {
        self.prepared.len()
    }

    /// Returns the address domain of the quarantined buffer.
    pub fn domain_id(&self) -> DmaDomainId {
        self.prepared.domain_id()
    }
}
