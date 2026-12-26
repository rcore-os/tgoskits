//! Axtest adapters for the production guest-console mux.

#![allow(
    dead_code,
    reason = "the harness compiles the complete production module but tests its private state \
              machine"
)]

pub(crate) mod host {
    pub(super) fn submit_host_bytes(_bytes: &[u8]) {}

    pub(super) fn notify_serial_worker() {}
}

pub(crate) fn drain_output() {
    let mut worker = mux::SerialOutputWorker::default();
    while worker
        .service(|| 0, |_, _| Ok(()))
        .expect("service virtual serial output")
    {}
}

#[path = "../src/guest_console/mux/mod.rs"]
pub(crate) mod mux;
