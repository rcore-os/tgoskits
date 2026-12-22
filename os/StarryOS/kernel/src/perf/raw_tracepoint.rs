//! Raw-tracepoint perf event, created via `bpf(BPF_RAW_TRACEPOINT_OPEN)`
//! rather than `perf_event_open(2)`. This gives the BPF program access to
//! the raw `&[u64]` args slice instead of the cooked text record.
//!
//! Adapted from `Starry-OS/StarryOS:ebpf-kmod`
//! (`kernel/src/perf/raw_tracepoint.rs`) to ax-tracepoint 0.6:
//! `RawTraceEventFunc::new(closure, data)` replaces the trait-object
//! callback, and registration goes through
//! `ExtTracePoint::register(TraceCallbackType::RawEvent(...))`.

use alloc::{borrow::Cow, boxed::Box, sync::Arc};
use core::any::Any;

use ax_tracepoint::{RawTraceEventFunc, TraceCallbackType};
use axpoll::Pollable;
use kbpf_basic::raw_tracepoint::BpfRawTracePointArg;

use crate::{
    StarryError, StarryResult,
    file::{FileLike, StatfsIdentity, add_file_like, get_file_like},
    perf::bpf::OwnedEbpfVm,
    tracepoint::{KernelExtTracePoint, find_ext_tracepoint_by_name},
};

/// Closure signature accepted by `RawTraceEventFunc::new` for raw tracepoints:
/// the tracing layer passes the raw `&[u64]` arg slice plus the type-erased
/// per-callback payload, and the closure dispatches into the BPF VM.
type RawTpCallback = Box<dyn Fn(&[u64], &(dyn Any + Send + Sync)) + Send + Sync>;

/// Per-fd raw tracepoint event: owns the ExtTracePoint Arc + the
/// registered callback so Drop can unregister it.
pub struct RawTracepointPerfEvent {
    ext_tp: KernelExtTracePoint,
    callback: Arc<RawTraceEventFunc>,
}

impl Pollable for RawTracepointPerfEvent {
    fn poll(&self) -> axpoll::IoEvents {
        axpoll::IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: axpoll::IoEvents,
    ) {
        // Raw tracepoint events deliver through the attached BPF program,
        // never through fd readiness.
    }
}

impl FileLike for RawTracepointPerfEvent {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::Unsupported)
    }

    fn validate_read_access(&self) -> StarryResult {
        Err(StarryError::Unsupported)
    }

    fn read(&self, _dst: &mut crate::file::IoDst) -> StarryResult<usize> {
        Err(StarryError::Unsupported)
    }

    fn write(&self, _src: &mut crate::file::IoSrc) -> StarryResult<usize> {
        Err(StarryError::Unsupported)
    }

    fn stat(&self) -> StarryResult<crate::file::Kstat> {
        Ok(crate::file::Kstat::default())
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[raw_tracepoint_perf_event]".into()
    }
}

impl Drop for RawTracepointPerfEvent {
    fn drop(&mut self) {
        self.ext_tp.update(|ext_tp| {
            ext_tp.unregister(TraceCallbackType::RawEvent(self.callback.clone()));
        });
    }
}

impl RawTracepointPerfEvent {
    /// Register a BPF program as a raw-tracepoint callback on `ext_tp`.
    pub fn new(ext_tp: KernelExtTracePoint, bpf_prog: Arc<dyn FileLike>) -> StarryResult<Self> {
        // `OwnedEbpfVm` keeps the program's instruction buffer alive for as
        // long as the interpreter borrows into it, and `execute_program`
        // runs off `&self`, so the VM is invoked directly from the immutable
        // raw-tracepoint callback closure — no lock required.
        struct Ctx {
            vm: OwnedEbpfVm,
        }
        let ctx = Box::new(Ctx {
            vm: OwnedEbpfVm::new(bpf_prog)?,
        });

        let func: RawTpCallback = Box::new(|args: &[u64], data: &(dyn Any + Send + Sync)| {
            // `RawTraceEventFunc` keeps the payload as `Box<dyn Any + Send + Sync>`
            // and hands the closure `&self.data`, so the concrete type observed
            // here is the *box*, not `Ctx`. Downcast through the box first.
            let ctx = data
                .downcast_ref::<Box<dyn Any + Send + Sync>>()
                .and_then(|boxed| boxed.downcast_ref::<Ctx>())
                .expect("raw_tracepoint Ctx mismatch");
            // SAFETY: raw tracepoint hands us the raw `&[u64]` arg
            // slice on the tracing fast path; the slice lives for the
            // duration of the call. The BPF VM wants a `&mut [u8]`
            // context view of the same bytes.
            let arg_bytes = unsafe {
                core::slice::from_raw_parts_mut(
                    args.as_ptr() as *mut u8,
                    core::mem::size_of_val(args),
                )
            };
            if let Err(e) = ctx.vm.execute_program(arg_bytes) {
                error!("raw_tracepoint BPF program failed: {e:?}");
            }
        });
        let callback = Arc::new(RawTraceEventFunc::new(func, ctx));
        ext_tp.update(|state| {
            state.register(TraceCallbackType::RawEvent(callback.clone()));
        });
        Ok(Self { ext_tp, callback })
    }
}

/// Implementation of `bpf(BPF_RAW_TRACEPOINT_OPEN)`: look up the named
/// tracepoint, attach `prog_fd`, and return a fresh fd for the resulting
/// event (its lifetime keeps the callback registered).
pub fn bpf_raw_tracepoint_open(arg: BpfRawTracePointArg) -> StarryResult<isize> {
    let ext_tp = find_ext_tracepoint_by_name(&arg.name).ok_or(StarryError::InvalidInput)?;
    let prog = get_file_like(arg.prog_fd as _)?;
    let event = RawTracepointPerfEvent::new(ext_tp, prog)?;
    // bpf object fds (incl. the raw-tracepoint link) are close-on-exec in Linux.
    let fd = add_file_like(Arc::new(event), true)?;
    Ok(fd as isize)
}
