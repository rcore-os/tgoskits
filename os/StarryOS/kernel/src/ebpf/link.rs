use alloc::{borrow::Cow, sync::Arc};

use axpoll::{IoEvents, Pollable};
use kbpf_basic::linux_bpf::{bpf_attach_type, bpf_attr};

use crate::{
    Errno, StarryError, StarryResult,
    ebpf::prog::BpfProg,
    file::{FileLike, get_file_like, prepare_file_like},
    perf::PerfEvent,
    task::UserTaskRef,
};

/// A perf-event attachment owns the event until the last link descriptor closes.
struct PerfBpfLink(Arc<PerfEvent>);

impl Drop for PerfBpfLink {
    fn drop(&mut self) {
        self.0.release_bpf_link();
    }
}

impl Pollable for PerfBpfLink {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
        // The link is an attachment handle with no readiness events.
    }
}

impl FileLike for PerfBpfLink {
    fn supports_epoll(&self) -> bool {
        false
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[bpf_link]".into()
    }
}

pub(super) fn create(current: &UserTaskRef, attr: &bpf_attr) -> StarryResult<isize> {
    // SAFETY: the dispatcher selected LINK_CREATE and the user input was copied
    // into a zero-extended bpf_attr whose link fields are integers.
    let link = unsafe { attr.link_create };
    if link.attach_type != bpf_attach_type::BPF_PERF_EVENT as u32 || link.flags != 0 {
        return Err(StarryError::InvalidInput);
    }
    // SAFETY: the attach type above selects the perf-event union member.
    let (prog_fd, target_fd, cookie) = unsafe {
        (
            link.__bindgen_anon_1.prog_fd as i32,
            link.__bindgen_anon_2.target_fd as i32,
            link.__bindgen_anon_3.perf_event.bpf_cookie,
        )
    };
    if cookie != 0 {
        return Err(StarryError::OperationNotSupported);
    }

    // This runtime does not yet isolate arbitrary BPF memory accesses.
    let thread = current.as_thread();
    if !thread.cred().has_cap_perfmon()
        || !thread.proc_data.namespace_snapshot().in_initial_user_ns()
    {
        return Err(Errno::EPERM.into());
    }

    let prog = get_file_like(prog_fd)?
        .into_any_arc()
        .downcast::<BpfProg>()
        .map_err(|_| StarryError::InvalidInput)?;
    let target = get_file_like(target_fd)?
        .into_any_arc()
        .downcast::<PerfEvent>()
        .map_err(|_| StarryError::BadFileDescriptor)?;

    // Reserve the descriptor before publishing the attachment to callbacks.
    let descriptor = prepare_file_like(
        || {
            target.attach_bpf_link(prog)?;
            Ok(Arc::new(PerfBpfLink(target)))
        },
        true,
    )?;
    let fd = descriptor.fd();
    descriptor.install();
    Ok(fd as isize)
}
