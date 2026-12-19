//! Tracepoint perf event. The user attaches a BPF program to a static
//! tracepoint identified by its numeric id (from
//! `/sys/kernel/debug/tracing/events/<sys>/<event>/id`).
//!
//! Adapted from `Starry-OS/StarryOS:ebpf-kmod` (`kernel/src/perf/tracepoint.rs`)
//! to use ax-tracepoint **0.6**:
//!
//! * ax-tracepoint 0.6 dropped the `TracePoint<L, K>` lock parameter — there
//!   is a single generic over `K: KernelTraceOps`, and `ExtTracePoint<K>`
//!   wraps callback management.
//! * `TraceEventFunc::new(closure, data)` replaces the trait-object based
//!   `TracePointCallBackFunc::call(entry)` callback registration.
//! * Registration goes through `ExtTracePoint::register(TraceCallbackType::Event(...))`
//!   rather than `TracePoint::register_event_callback(id, callback)`.
//! * The Starry tracepoint registry updates the atomic callback gate while
//!   holding its state lock; `ExtTracePoint::register` only edits that state.

use alloc::{boxed::Box, sync::Arc};
use core::any::Any;

use ax_tracepoint::{TraceCallbackType, TraceEventFunc};
use axpoll::Pollable;
use kbpf_basic::perf::{PerfProbeArgs, PerfProbeConfig};

use crate::{
    StarryError, StarryResult,
    file::FileLike,
    perf::{PerfEventOps, bpf::OwnedEbpfVm},
    tracepoint::{KernelExtTracePoint, lookup_ext_tracepoint},
};

/// Closure signature accepted by `TraceEventFunc::new` for cooked tracepoints:
/// the tracing layer hands over an exclusive event record plus the type-erased
/// per-callback payload, and the closure dispatches into the BPF VM.
type TpCallback = Box<dyn Fn(&mut [u8], &(dyn Any + Send + Sync)) + Send + Sync>;

/// Per-fd tracepoint perf event. Holds the Arc<Mutex<ExtTracePoint>> so we
/// can register/unregister callbacks on drop; remembers the callback
/// payload so the same registration can be undone (ax-tracepoint 0.6
/// `unregister(callback)` compares Arc pointer identity).
pub struct TracepointPerfEvent {
    _args: PerfProbeArgs,
    ext_tp: KernelExtTracePoint,
    registered: alloc::vec::Vec<Arc<TraceEventFunc>>,
    enabled: bool,
}

impl core::fmt::Debug for TracepointPerfEvent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TracepointPerfEvent").finish()
    }
}

impl TracepointPerfEvent {
    /// Create a perf event for the given resolved tracepoint.
    pub fn new(args: PerfProbeArgs, ext_tp: KernelExtTracePoint) -> Self {
        Self {
            _args: args,
            ext_tp,
            registered: alloc::vec::Vec::new(),
            enabled: false,
        }
    }

    fn clear_callbacks(&mut self) {
        let registered = core::mem::take(&mut self.registered);
        self.ext_tp.update(|ext_tp| {
            for callback in registered {
                // Older dispatch snapshots can still hold this callback.
                callback.set_perf_enable(false);
                ext_tp.unregister(TraceCallbackType::Event(callback));
            }
        });
    }
}

impl Pollable for TracepointPerfEvent {
    fn poll(&self) -> axpoll::IoEvents {
        axpoll::IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: axpoll::IoEvents,
    ) {
        // Tracepoint perf events do not deliver readiness through poll;
        // sample delivery is via the attached BPF program or trace_pipe.
    }
}

impl PerfEventOps for TracepointPerfEvent {
    fn set_bpf_prog(&mut self, bpf_prog: Arc<dyn FileLike>) -> StarryResult<()> {
        // `OwnedEbpfVm` bundles the rbpf interpreter with the `Arc<BpfProg>`
        // that backs its instruction slice (drop order is field-order, so
        // the borrower dies before the buffer). `execute_program` runs off
        // `&self`, so the VM is driven directly from the `&dyn Any` the
        // `TraceEventFunc` closure receives — no lock required.
        struct Ctx {
            vm: OwnedEbpfVm,
        }
        let ctx = Box::new(Ctx {
            vm: OwnedEbpfVm::new(bpf_prog)?,
        });

        let func: TpCallback = Box::new(|entry: &mut [u8], data: &(dyn Any + Send + Sync)| {
            // `TraceEventFunc` keeps the payload as `Box<dyn Any + Send + Sync>`
            // and hands the closure `&self.data`, so the concrete type observed
            // here is the *box*, not `Ctx` (same as the raw-tracepoint path in
            // `raw_tracepoint.rs`). Downcast through the box first.
            let ctx = data
                .downcast_ref::<Box<dyn Any + Send + Sync>>()
                .and_then(|boxed| boxed.downcast_ref::<Ctx>())
                .expect("tracepoint Ctx mismatch");
            if let Err(e) = ctx.vm.execute_program(entry) {
                error!("tracepoint BPF program failed: {e:?}");
            }
        });
        let callback = Arc::new(TraceEventFunc::new(func, ctx));
        self.registered
            .try_reserve(1)
            .map_err(|_| StarryError::NoMemory)?;
        callback.set_perf_enable(self.enabled);
        self.ext_tp.update(|ext_tp| {
            ext_tp.register(TraceCallbackType::Event(callback.clone()));
        });
        self.registered.push(callback);
        Ok(())
    }

    fn enable(&mut self) -> StarryResult<()> {
        // ax-tracepoint dispatch only invokes a cooked `TraceEventFunc` when
        // its per-callback `perf_enabled` flag is set (see ax-tracepoint 0.6
        // `basic_macro.rs`), and `TraceEventFunc::new` starts disabled. So a
        // perf event that is registered but not enabled would silently never
        // fire — we must flip the flag on every callback we registered.
        for cb in &self.registered {
            cb.set_perf_enable(true);
        }
        self.enabled = true;
        Ok(())
    }

    fn disable(&mut self) -> StarryResult<()> {
        for cb in &self.registered {
            cb.set_perf_enable(false);
        }
        self.enabled = false;
        Ok(())
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn clear_bpf_link(&mut self) {
        self.clear_callbacks();
    }
}

impl Drop for TracepointPerfEvent {
    fn drop(&mut self) {
        self.clear_callbacks();
    }
}

/// Build a tracepoint perf event from `perf_event_open` args. The config
/// field carries the numeric tracepoint id (the same value debugfs
/// `events/<sys>/<event>/id` reports).
pub fn perf_event_open_tracepoint(args: PerfProbeArgs) -> StarryResult<TracepointPerfEvent> {
    let tp_id = match args.config {
        PerfProbeConfig::Raw(id) => id as u32,
        _ => return Err(StarryError::InvalidInput),
    };
    let ext_tp = lookup_ext_tracepoint(tp_id).ok_or(StarryError::NotFound)?;
    Ok(TracepointPerfEvent::new(args, ext_tp))
}
