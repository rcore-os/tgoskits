//! Shared file table for hosted PRIME and DMA buffer tests.

use alloc::vec::Vec;
use core::{
    ffi::{c_char, c_int, c_void},
    ptr,
    sync::atomic::{AtomicI32, Ordering},
};

use drm_kapi::{
    anon_file::{File, FileOperations, fput_file, get_file_file, new_file},
    config::is_err,
    kernel_services::{FileOps, install_file_ops},
};
use spin::{Mutex, MutexGuard};

static TEST_LOCK: Mutex<()> = Mutex::new(());
static FD_TABLE: Mutex<Vec<(c_int, usize)>> = Mutex::new(Vec::new());
static NEXT_FD: AtomicI32 = AtomicI32::new(10);
static PLAIN_FILE_OPS: FileOperations = FileOperations::empty();

/// Mock implementation of Linux `anon_inode_getfile()` for hosted DRM tests.
///
/// # Safety
/// - `name` must be null or point to a valid null-terminated C string.
/// - `fops` must point to a live `FileOperations` structure outliving the returned file.
/// - `private_data` must be a valid pointer or cookie for the file instance.
unsafe extern "C" fn anon_inode_getfile(
    name: *const c_char,
    fops: *const c_void,
    private_data: *mut c_void,
    flags: c_int,
) -> *mut File {
    // SAFETY: The test provider receives the same lifetime contract as the driver.
    unsafe { new_file(name, fops, private_data, flags) }
}

struct TestFd(c_int);

impl drm_kapi::kernel_services::ReservedFd for TestFd {
    fn fd(&self) -> c_int {
        self.0
    }

    unsafe fn install(self: alloc::boxed::Box<Self>, file: *mut File) {
        FD_TABLE.lock().push((self.0, file as usize));
    }
}

/// # Safety
/// Callable via C ABI function pointer. If `fd` is present in `FD_TABLE`, its stored pointer must remain a valid `File`.
unsafe extern "C" fn fget(fd: c_int) -> *mut File {
    let table = FD_TABLE.lock();
    match table.iter().find(|(entry, _)| *entry == fd) {
        // SAFETY: `*file` was installed into FD_TABLE as a live `File` pointer; get_file_file increments its reference count.
        Some((_, file)) => unsafe { get_file_file(*file as *mut File) },
        None => ptr::null_mut(),
    }
}

static TEST_FILE_OPS: FileOps = FileOps {
    anon_inode_getfile,
    reserve: |_| {
        Ok(alloc::boxed::Box::new(TestFd(
            NEXT_FD.fetch_add(1, Ordering::SeqCst),
        )))
    },
    fget,
};

pub(crate) fn install() {
    install_file_ops(&TEST_FILE_OPS).expect("DRM tests must share one LinuxKPI file-ops provider");
}

pub(crate) fn serial() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock()
}

pub(crate) fn install_plain_file() -> c_int {
    let slot = drm_kapi::kernel_services::reserve_fd(0).unwrap();
    let fd = slot.fd();
    // SAFETY: The operations table is static and needs no payload.
    let file = unsafe {
        new_file(
            c"plain-test-file".as_ptr(),
            ptr::addr_of!(PLAIN_FILE_OPS).cast(),
            ptr::null_mut(),
            0,
        )
    };
    assert!(!file.is_null() && !is_err(file));
    // SAFETY: Transfer the newly allocated file into the reserved slot.
    unsafe { slot.install(file) };
    fd
}

pub(crate) fn close_fd(fd: c_int) {
    let mut table = FD_TABLE.lock();
    if let Some(index) = table.iter().position(|(entry, _)| *entry == fd) {
        let (_, file) = table.remove(index);
        // SAFETY: `file` was stored in FD_TABLE with an owned reference; fput_file releases that reference.
        unsafe { fput_file(file as *mut File) };
    }
}
