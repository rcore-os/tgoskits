#![cfg(host_ivshmem_abi_contract)]

use std::{ffi::c_int, hint::black_box};

use linux_ivshmem::ffi::{
    ivshmem_close, ivshmem_list_peers, ivshmem_open, ivshmem_open_peer, ivshmem_read_shared,
    ivshmem_recv, ivshmem_send, ivshmem_set_notify, ivshmem_write_shared,
};

unsafe extern "C" {
    fn ivshmem_abi_contract_main() -> c_int;
    fn starry_ivshmem_notify_contract_main() -> c_int;
}

#[test]
fn linux_c_abi_contract_passes() {
    keep_linux_ffi_exports_linkable();
    // SAFETY: build.rs compiles this host-only C contract with the repository
    // headers and links it into this integration test binary.
    assert_eq!(unsafe { ivshmem_abi_contract_main() }, 0);
}

#[test]
fn starry_notify_reports_unsupported() {
    // SAFETY: build.rs compiles the Starry client for a /dev/null connection
    // and links its host-only contract into this integration test binary.
    assert_eq!(unsafe { starry_ivshmem_notify_contract_main() }, 0);
}

fn keep_linux_ffi_exports_linkable() {
    // The build script passes the C contract as a linker argument rather than
    // an rlib dependency. Referencing every exported function address here
    // resolves it from the Rust library before the contract object is linked.
    let _ = black_box((
        ivshmem_open as *const (),
        ivshmem_open_peer as *const (),
        ivshmem_list_peers as *const (),
        ivshmem_send as *const (),
        ivshmem_recv as *const (),
        ivshmem_write_shared as *const (),
        ivshmem_read_shared as *const (),
        ivshmem_set_notify as *const (),
        ivshmem_close as *const (),
    ));
}
