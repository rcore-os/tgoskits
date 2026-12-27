use core::{
    panic::Location,
    sync::atomic::{AtomicPtr, AtomicU32},
};

/// Lock-class storage whose layout is shared with the native provider.
#[repr(C)]
pub struct LockMetadata {
    class_id: AtomicU32,
    class_key: AtomicPtr<Location<'static>>,
}

impl LockMetadata {
    /// Creates metadata for a statically constructed lock class.
    #[track_caller]
    pub const fn new() -> Self {
        Self::with_class(Location::caller())
    }

    pub(crate) const fn with_class(site: &'static Location<'static>) -> Self {
        Self {
            class_id: AtomicU32::new(0),
            class_key: AtomicPtr::new(core::ptr::from_ref(site).cast_mut()),
        }
    }

    /// Returns the class-id storage for the runtime adapter.
    #[doc(hidden)]
    pub const fn class_id(&self) -> &AtomicU32 {
        &self.class_id
    }

    /// Returns the class-key storage for the runtime adapter.
    #[doc(hidden)]
    pub const fn class_key(&self) -> &AtomicPtr<Location<'static>> {
        &self.class_key
    }
}

impl Default for LockMetadata {
    #[track_caller]
    fn default() -> Self {
        Self::new()
    }
}
