use core::panic::Location;

use crate::sync::{
    lockdep as common,
    lockdep::{LockSubclass, LockdepMapView, PreparedAcquire},
    mutex::MutexBackend,
};

pub(crate) struct LockdepAcquire<'lock> {
    prepared: PreparedAcquire<'lock>,
    inner: common::Lockdep,
}

pub(in crate::sync) struct LockdepAcquireRequest<'lock> {
    pub map: LockdepMapView<'lock>,
    pub addr: usize,
    pub subclass: LockSubclass,
    pub is_try: bool,
    pub caller: &'static Location<'static>,
}

impl<'lock> LockdepAcquire<'lock> {
    #[inline(always)]
    #[track_caller]
    pub(crate) fn prepare_nested(
        lock: &'lock MutexBackend,
        is_try: bool,
        subclass: LockSubclass,
    ) -> Self {
        let addr = lock as *const _ as *const () as usize;
        Self::prepare_view(LockdepAcquireRequest {
            map: lock.lockdep.view(),
            addr,
            subclass,
            is_try,
            caller: Location::caller(),
        })
    }

    pub(in crate::sync) fn prepare_view(request: LockdepAcquireRequest<'lock>) -> Self {
        Self::prepare_sleeping(request, common::HeldLockKind::Mutex, "mutex")
    }

    pub(in crate::sync) fn prepare_sleeping(
        request: LockdepAcquireRequest<'lock>,
        kind: common::HeldLockKind,
        trace_kind: &'static str,
    ) -> Self {
        let prepared = common::prepare_acquire(
            request.map,
            kind,
            request.addr,
            request.caller,
            request.subclass,
            request.is_try,
            false,
        );
        let inner = common::Lockdep::prepare(trace_kind, request.addr, request.is_try, None);
        Self { prepared, inner }
    }

    #[inline(always)]
    pub(crate) fn finish(self, acquired: bool) {
        self.inner.finish(acquired);
        if acquired {
            common::finish_acquire_task(&self.prepared);
        }
    }
}

#[inline(always)]
pub(crate) fn release(lock: &MutexBackend) {
    let addr = lock as *const _ as *const () as usize;
    release_external(addr);
}

#[inline(always)]
pub(in crate::sync) fn release_external(addr: usize) {
    common::release_task(addr);
    common::Lockdep::release("mutex", addr, None);
}
