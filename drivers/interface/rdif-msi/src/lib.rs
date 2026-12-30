//! Message-signaled interrupt provider driver interface.

#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::ops::{Deref, DerefMut};

pub use irq_framework::{IrqAffinity, IrqError, IrqId};
pub use rdif_base::DriverGeneric;

/// Opaque identifier of an MSI controller provider.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiProviderId(#[doc = "Raw provider identifier assigned by the MSI registry."] pub u64);

/// Identifier of a device requesting MSI vectors.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiDeviceId(#[doc = "Raw requester or device identifier."] pub u32);

/// Provider-local identifier of an MSI event.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct MsiEventId(#[doc = "Raw provider-defined event identifier."] pub u32);

/// Zero-based index of a vector within an MSI allocation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct MsiVectorIndex(#[doc = "Raw index of the vector within its allocation."] pub u16);

/// MSI address/data pair programmed into a device's interrupt capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiMessage {
    /// Destination address written to the MSI capability.
    pub address: u64,
    /// Data payload written with the address.
    pub data: u32,
}

impl MsiMessage {
    /// Creates an MSI message from its address and data values.
    pub const fn new(address: u64, data: u32) -> Self {
        Self { address, data }
    }
}

/// One allocated MSI vector and its routing metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiVector {
    /// Zero-based index of this vector within the allocation.
    pub index: MsiVectorIndex,
    /// Provider-local event identifier associated with this vector.
    pub event: MsiEventId,
    /// IRQ registered by the device driver.
    pub irq: IrqId,
    /// IRQ owned by the parent MSI interrupt controller.
    pub parent_irq: IrqId,
}

impl MsiVector {
    /// Creates a vector whose device-visible and parent IRQs are both `irq`.
    pub const fn new(index: MsiVectorIndex, event: MsiEventId, irq: IrqId) -> Self {
        Self {
            index,
            event,
            irq,
            parent_irq: irq,
        }
    }

    /// Creates a vector with distinct device-visible and parent-controller IRQs.
    pub const fn with_parent(
        index: MsiVectorIndex,
        event: MsiEventId,
        irq: IrqId,
        parent_irq: IrqId,
    ) -> Self {
        Self {
            index,
            event,
            irq,
            parent_irq,
        }
    }
}

/// Owned set of MSI vectors allocated to one device by one provider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MsiAllocation {
    provider: MsiProviderId,
    device: MsiDeviceId,
    vectors: Box<[MsiVector]>,
}

impl MsiAllocation {
    /// Creates an allocation record for `device` and `vectors` from `provider`.
    pub fn new(provider: MsiProviderId, device: MsiDeviceId, vectors: Box<[MsiVector]>) -> Self {
        Self {
            provider,
            device,
            vectors,
        }
    }

    /// Returns the provider that owns this allocation.
    pub const fn provider(&self) -> MsiProviderId {
        self.provider
    }

    /// Returns the device that owns these vectors.
    pub const fn device(&self) -> MsiDeviceId {
        self.device
    }

    /// Borrows the allocated vectors.
    pub fn vectors(&self) -> &[MsiVector] {
        &self.vectors
    }

    /// Consumes the allocation and returns its boxed vector slice.
    pub fn into_vectors(self) -> Box<[MsiVector]> {
        self.vectors
    }
}

/// Parameters for requesting MSI vectors for a device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiRequest {
    /// Device requesting the vectors.
    pub device: MsiDeviceId,
    /// Number of vectors requested.
    pub vector_count: u16,
    /// Preferred CPU affinity for the interrupt vectors.
    pub affinity: IrqAffinity,
}

impl MsiRequest {
    /// Creates a request for `vector_count` vectors with [`IrqAffinity::Any`].
    pub const fn new(device: MsiDeviceId, vector_count: u16) -> Self {
        Self {
            device,
            vector_count,
            affinity: IrqAffinity::Any,
        }
    }

    /// Sets the preferred CPU affinity for the requested vectors.
    pub const fn affinity(mut self, affinity: IrqAffinity) -> Self {
        self.affinity = affinity;
        self
    }
}

/// Checks a closed vector on its former hardware receivers. Run without
/// device or provider locks. Failure leaves the vector reserved.
pub trait ReceiverFence: Send + Sync {
    /// Confirm that no earlier hardware delivery can reach a reused vector.
    /// Success applies only to the closed allocation that issued this fence.
    fn drain(&self) -> Result<(), IrqError>;
}

/// MSI provider operations for allocating, programming, and freeing vectors.
pub trait Interface: DriverGeneric {
    /// Allocates exactly `request.vector_count` vectors for `request.device`.
    fn allocate_vectors(&mut self, request: &MsiRequest) -> Result<Vec<MsiVector>, IrqError>;

    /// Builds the MSI address/data message for `vector`.
    fn compose_message(&self, vector: &MsiVector) -> Result<MsiMessage, IrqError>;

    /// Enables or disables interrupt generation for `vector`.
    ///
    /// The default implementation returns [`IrqError::Unsupported`].
    fn set_vector_enabled(&mut self, _vector: &MsiVector, _enabled: bool) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Updates the target CPU affinity of `vector`.
    ///
    /// The default implementation returns [`IrqError::Unsupported`].
    fn set_vector_affinity(
        &mut self,
        _vector: &MsiVector,
        _affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        Err(IrqError::Unsupported)
    }

    /// Prevents new dispatches after the caller has masked this vector.
    /// Return false while a previously admitted interrupt is still active.
    /// Implementations must not wait while holding the provider lock.
    fn quiesce_vector(&mut self, vector: &MsiVector) -> Result<bool, IrqError> {
        if vector.irq != vector.parent_irq {
            return Err(IrqError::Unsupported);
        }
        Ok(true)
    }

    /// Returns any hardware drain needed after closing software dispatch.
    /// Providers reusing hardware identifiers must reject a direct free until
    /// the drain succeeds. Non-recycling providers need no additional fence.
    fn receiver_fence(
        &self,
        _vector: &MsiVector,
    ) -> Result<Option<Arc<dyn ReceiverFence>>, IrqError> {
        Ok(None)
    }

    /// Releases a previously allocated vector set.
    fn free_vectors(&mut self, allocation: MsiAllocation) -> Result<(), IrqError>;
}

/// Type-erased MSI provider bound to a provider identifier.
pub struct Msi {
    provider: MsiProviderId,
    inner: Box<dyn Interface>,
}

impl Msi {
    /// Creates a provider wrapper with identity `provider` around `driver`.
    pub fn new<T: Interface>(provider: MsiProviderId, driver: T) -> Self {
        Self {
            provider,
            inner: Box::new(driver),
        }
    }

    /// Returns the identifier of this provider.
    pub const fn provider(&self) -> MsiProviderId {
        self.provider
    }

    /// Allocates vectors for `request` and records their ownership.
    ///
    /// Returns [`IrqError::InvalidIrq`] when the requested count is zero or the
    /// provider returns a different number of vectors.
    pub fn allocate(&mut self, request: MsiRequest) -> Result<MsiAllocation, IrqError> {
        if request.vector_count == 0 {
            return Err(IrqError::InvalidIrq);
        }
        let vectors = self.inner.allocate_vectors(&request)?;
        if vectors.len() != usize::from(request.vector_count) {
            return Err(IrqError::InvalidIrq);
        }
        Ok(MsiAllocation::new(
            self.provider,
            request.device,
            vectors.into_boxed_slice(),
        ))
    }

    /// Builds the MSI message for `vector` through the wrapped provider.
    pub fn compose_message(&self, vector: &MsiVector) -> Result<MsiMessage, IrqError> {
        self.inner.compose_message(vector)
    }

    /// Enables or disables interrupt generation for `vector`.
    pub fn set_vector_enabled(
        &mut self,
        vector: &MsiVector,
        enabled: bool,
    ) -> Result<(), IrqError> {
        self.inner.set_vector_enabled(vector, enabled)
    }

    /// Updates the target CPU affinity of `vector`.
    pub fn set_vector_affinity(
        &mut self,
        vector: &MsiVector,
        affinity: IrqAffinity,
    ) -> Result<(), IrqError> {
        self.inner.set_vector_affinity(vector, affinity)
    }

    /// Closes all routes after the mask has reached the device. On false,
    /// release the provider lock before retrying so handlers can finish.
    /// On true, perform any [receiver fence](Interface::receiver_fence)
    /// outside that lock before freeing the vectors.
    pub fn quiesce(&mut self, allocation: &MsiAllocation) -> Result<bool, IrqError> {
        if allocation.provider != self.provider {
            return Err(IrqError::InvalidIrq);
        }
        let mut drained = true;
        for vector in allocation.vectors() {
            drained &= self.inner.quiesce_vector(vector)?;
        }
        Ok(drained)
    }

    /// Releases `allocation` after verifying that it belongs to this provider.
    ///
    /// Returns [`IrqError::InvalidIrq`] when the provider identifiers differ.
    pub fn free(&mut self, allocation: MsiAllocation) -> Result<(), IrqError> {
        if allocation.provider != self.provider {
            return Err(IrqError::InvalidIrq);
        }
        self.inner.free_vectors(allocation)
    }

    /// Borrows the wrapped provider as `T` when its concrete type is `T`.
    pub fn typed_ref<T: Interface>(&self) -> Option<&T> {
        self.raw_any()?.downcast_ref()
    }

    /// Borrows the wrapped provider as `T` mutably when its concrete type is
    /// `T`.
    pub fn typed_mut<T: Interface>(&mut self) -> Option<&mut T> {
        self.raw_any_mut()?.downcast_mut()
    }
}

impl DriverGeneric for Msi {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn raw_any(&self) -> Option<&dyn core::any::Any> {
        Some(self.inner.as_ref() as &dyn core::any::Any)
    }

    fn raw_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
        Some(self.inner.as_mut() as &mut dyn core::any::Any)
    }
}

impl Deref for Msi {
    type Target = dyn Interface;

    fn deref(&self) -> &Self::Target {
        self.inner.as_ref()
    }
}

impl DerefMut for Msi {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner.as_mut()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec::Vec};
    use core::cell::RefCell;

    extern crate alloc;

    use irq_framework::{HwIrq, IrqDomainId, IrqError, IrqId};
    use rdif_base::DriverGeneric;

    use crate::{
        Interface, Msi, MsiAllocation, MsiDeviceId, MsiEventId, MsiMessage, MsiProviderId,
        MsiRequest, MsiVector, MsiVectorIndex,
    };

    struct MockProvider {
        freed: RefCell<Vec<MsiAllocation>>,
    }

    impl DriverGeneric for MockProvider {
        fn name(&self) -> &str {
            "mock-msi"
        }
    }

    impl Interface for MockProvider {
        fn allocate_vectors(&mut self, request: &MsiRequest) -> Result<Vec<MsiVector>, IrqError> {
            Ok((0..request.vector_count)
                .map(|index| {
                    MsiVector::new(
                        MsiVectorIndex(index),
                        MsiEventId(32 + u32::from(index)),
                        IrqId::new(IrqDomainId(7), HwIrq(8192 + u32::from(index))),
                    )
                })
                .collect())
        }

        fn compose_message(&self, vector: &MsiVector) -> Result<MsiMessage, IrqError> {
            Ok(MsiMessage::new(0x0808_0000, vector.event.0))
        }

        fn free_vectors(&mut self, allocation: MsiAllocation) -> Result<(), IrqError> {
            self.freed.borrow_mut().push(allocation);
            Ok(())
        }
    }

    #[test]
    fn allocation_records_provider_device_and_vectors() {
        let provider = MsiProviderId(3);
        let mut msi = Msi::new(
            provider,
            MockProvider {
                freed: RefCell::new(Vec::new()),
            },
        );

        let allocation = msi
            .allocate(MsiRequest::new(MsiDeviceId(0x1234), 2))
            .unwrap();

        assert_eq!(allocation.provider(), provider);
        assert_eq!(allocation.device(), MsiDeviceId(0x1234));
        assert_eq!(allocation.vectors().len(), 2);
        assert_eq!(allocation.vectors()[1].index, MsiVectorIndex(1));
        assert_eq!(
            allocation.vectors()[1].parent_irq,
            allocation.vectors()[1].irq
        );
        assert_eq!(
            msi.compose_message(&allocation.vectors()[1]).unwrap(),
            MsiMessage::new(0x0808_0000, 33)
        );
    }

    #[test]
    fn freeing_allocation_rejects_wrong_provider() {
        let mut msi = Msi::new(
            MsiProviderId(7),
            MockProvider {
                freed: RefCell::new(Vec::new()),
            },
        );
        let wrong = MsiAllocation::new(
            MsiProviderId(8),
            MsiDeviceId(1),
            Box::new([MsiVector::new(
                MsiVectorIndex(0),
                MsiEventId(4),
                IrqId::new(IrqDomainId(7), HwIrq(8192)),
            )]),
        );

        assert_eq!(msi.free(wrong), Err(IrqError::InvalidIrq));
    }
}
