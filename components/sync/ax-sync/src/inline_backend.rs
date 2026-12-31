//! In-place backend and owned acquisition storage.

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::{ManuallyDrop, MaybeUninit, align_of, size_of},
};

// The byte field covers the entire storage, including native padding that an
// erased backend may use. A move must preserve those bytes as well.
#[repr(C)]
union InlineValue<N, const BYTES: usize> {
    native: ManuallyDrop<N>,
    bytes: MaybeUninit<[u8; BYTES]>,
}

pub(crate) struct InlineBackend<N, const BYTES: usize> {
    value: UnsafeCell<InlineValue<N, BYTES>>,
    // Written only while unique. Publishing the lock publishes this flag and
    // the initialized value together; there is no lazy initialization race.
    ready: bool,
}

impl<N, const BYTES: usize> InlineBackend<N, BYTES> {
    pub(crate) const fn new(native: N) -> Self {
        Self {
            value: UnsafeCell::new(InlineValue {
                native: ManuallyDrop::new(native),
            }),
            ready: false,
        }
    }

    pub(crate) const fn check_layout<R: Send + Sync + 'static>() {
        assert!(
            size_of::<R>() <= BYTES,
            "raw lock exceeds ax-sync inline storage capacity"
        );
        assert!(
            align_of::<R>() <= align_of::<N>(),
            "raw lock exceeds ax-sync inline storage alignment"
        );
    }

    #[cfg(any(feature = "spin", feature = "rwlock"))]
    pub(crate) unsafe fn native(&self) -> &N {
        // SAFETY: the native provider never replaces the const-initialized value.
        unsafe { &(*self.value.get()).native }
    }

    #[cfg(feature = "mutex")]
    pub(crate) fn zeroed_backend_ptr<R: Send + Sync + 'static>(&self) -> *mut R {
        const { Self::check_layout::<R>() };
        self.value.get().cast()
    }

    pub(crate) unsafe fn init<R: Send + Sync + 'static>(&mut self, make: impl FnOnce() -> R) {
        Self::check_layout::<R>();
        if !self.ready {
            let raw = make();
            // SAFETY: `bytes` covers the entire union. Its base address has
            // the native field's alignment, checked for R above.
            unsafe {
                self.value
                    .get_mut()
                    .bytes
                    .as_mut_ptr()
                    .cast::<R>()
                    .write(raw)
            };
            self.ready = true;
        }
    }

    pub(crate) unsafe fn get<R: Send + Sync + 'static>(&self) -> Option<&R> {
        Self::check_layout::<R>();
        self.ready.then(|| {
            // SAFETY: the binding initialized this in-place R before publication
            // and cannot destroy it until every shared borrow has ended.
            unsafe { &*self.value.get().cast::<R>() }
        })
    }

    pub(crate) unsafe fn destroy<R: Send + Sync + 'static>(&mut self) {
        Self::check_layout::<R>();
        if core::mem::take(&mut self.ready) {
            // SAFETY: this erases the sole live R without leaving READY set if
            // its destructor panics. No ordinary guard can outlive this borrow.
            unsafe { self.value.get().cast::<R>().drop_in_place() };
        }
    }
}

pub(crate) struct InlineState {
    value: MaybeUninit<[usize; 2]>,
    _same_execution_context: PhantomData<*mut ()>,
}

impl InlineState {
    pub(crate) const fn check_layout<S: 'static>() {
        assert!(
            size_of::<S>() <= size_of::<[usize; 2]>(),
            "raw guard exceeds two words of ax-sync state"
        );
        assert!(
            align_of::<S>() <= align_of::<usize>(),
            "raw guard exceeds ax-sync state alignment"
        );
    }

    pub(crate) fn new<S: 'static>(state: S) -> Self {
        Self::check_layout::<S>();
        let mut result = Self {
            value: MaybeUninit::uninit(),
            _same_execution_context: PhantomData,
        };
        // SAFETY: the layout check covers S, and this is the unique write into
        // the return object's uninitialized inline storage.
        unsafe { result.value.as_mut_ptr().cast::<S>().write(state) };
        result
    }

    pub(crate) unsafe fn take<S: 'static>(self) -> S {
        Self::check_layout::<S>();
        // SAFETY: the caller pairs S with the initialization type; consuming
        // self guarantees even a zero-sized value is transferred only once.
        unsafe { self.value.as_ptr().cast::<S>().read() }
    }
}

macro_rules! lock_storage {
    ($(#[$doc:meta])* $storage:ident, $native:ty, $initial:expr) => {
        $(#[$doc])*
        pub struct $storage(crate::inline_backend::InlineBackend<$native, { core::mem::size_of::<$native>() }>);

        impl $storage {
            pub(crate) const fn new() -> Self {
                Self(crate::inline_backend::InlineBackend::new($initial))
            }

            /// Checks that a typed raw backend fits this lock family.
            #[doc(hidden)]
            pub const fn check_layout<R: Send + Sync + 'static>() {
                crate::inline_backend::InlineBackend::<$native, { core::mem::size_of::<$native>() }>::check_layout::<R>();
            }

            /// Installs the erased backend if it has not yet been initialized.
            ///
            /// # Safety
            /// Use only in the uniquely bound provider, with the same `R` as
            /// every later access and destruction. Never mix with native access.
            pub unsafe fn init_backend<R: Send + Sync + 'static>(&mut self, make: impl FnOnce() -> R) {
                // SAFETY: this provider owns the erased storage representation.
                unsafe { self.0.init(make) }
            }

            /// Returns the initialized raw backend, or `None` before preheating.
            ///
            /// # Safety
            /// `R` must be exactly the type used by this provider's initializer.
            pub unsafe fn backend<R: Send + Sync + 'static>(&self) -> Option<&R> {
                // SAFETY: this provider is using the type it installed.
                unsafe { self.0.get() }
            }

            /// Destroys a live erased backend, if initialized.
            ///
            /// # Safety
            /// `R` must be exactly the initialized type, whose destructor must
            /// permit unique destruction even after a guard has been forgotten.
            pub unsafe fn destroy_backend<R: Send + Sync + 'static>(&mut self) {
                // SAFETY: the unique provider supplies the initialized type.
                unsafe { self.0.destroy::<R>() }
            }
        }

        // SAFETY: native accesses require the native provider's synchronization;
        // erased storage only accepts Send + Sync values and publishes them
        // through a unique borrow before exposing any shared reference.
        unsafe impl Sync for $storage {}
    };
}

#[cfg(any(feature = "spin", feature = "rwlock"))]
macro_rules! acquisition_state {
    ($(#[$doc:meta])* $state:ident) => {
        $(#[$doc])*
        pub struct $state {
            payload: crate::inline_backend::InlineState,
            context: crate::context_state::ContextState,
        }

        impl $state {
            /// Checks the size and alignment of a provider's acquisition token.
            #[doc(hidden)]
            pub const fn check_layout<S: 'static>() {
                crate::inline_backend::InlineState::check_layout::<S>();
            }

            /// Packages the exact per-acquisition token for later release.
            pub fn new<S: 'static>(token: S) -> Self {
                Self::with_context(token, crate::context_state::ContextState::new(0, 0))
            }

            /// Packages a token with separately stored native context state.
            pub fn with_context<S: 'static>(token: S, context: crate::context_state::ContextState) -> Self {
                Self { payload: crate::inline_backend::InlineState::new(token), context }
            }

            /// Returns the separately stored native context state.
            pub const fn context(&self) -> crate::context_state::ContextState {
                self.context
            }

            /// Extracts the original token by value.
            ///
            /// # Safety
            /// `S` must be the exact initialized type. The caller must discharge
            /// its release obligation on the same acquisition and in a valid context.
            pub unsafe fn take<S: 'static>(self) -> S {
                // SAFETY: the provider supplies the token's original type.
                unsafe { self.payload.take::<S>() }
            }
        }
    };
}

macro_rules! lock_request {
    ($request:ident, $storage:ident $(, $policy:ty)?) => {
        #[doc = concat!("Read-only acquisition inputs for [`", stringify!($storage), "`].")]
        pub struct $request<'a> {
            storage: &'a $storage,
            metadata: &'a LockMetadata,
            lock_addr: usize,
            subclass: u32,
            caller: &'static Location<'static>,
            $(policy: $policy,)?
        }

        impl<'a> $request<'a> {
            /// Borrows the backing storage for this lock.
            pub const fn storage(&self) -> &'a $storage { self.storage }
            /// Returns the lock class metadata established at construction.
            pub const fn metadata(&self) -> &'a LockMetadata { self.metadata }
            /// Returns the lock instance identity for diagnostics and release.
            pub const fn lock_addr(&self) -> usize { self.lock_addr }
            /// Returns the requested lockdep subclass.
            pub const fn subclass(&self) -> u32 { self.subclass }
            /// Returns the location that initiated this acquisition.
            pub const fn caller(&self) -> &'static Location<'static> { self.caller }
            $(
                /// Returns the context policy selected by the acquisition path.
                pub const fn policy(&self) -> $policy { self.policy }
            )?
        }
    };
}

#[cfg(any(feature = "spin", feature = "rwlock"))]
pub(crate) use acquisition_state;
pub(crate) use lock_request;
pub(crate) use lock_storage;
