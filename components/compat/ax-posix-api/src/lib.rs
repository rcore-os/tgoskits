//! POSIX-compatible APIs for [ArceOS] modules
//!
//! [ArceOS]: https://github.com/arceos-org/arceos

#![cfg_attr(all(not(test), not(doc)), no_std)]
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::needless_update)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

#[macro_use]
extern crate ax_log;
extern crate ax_runtime;

extern crate alloc;

#[macro_use]
pub mod utils;

mod error;
mod imp;
mod sync;

pub use error::{PosixError, PosixResult};

/// Platform-specific constants and parameters.
pub mod config {
    /// Stack size used when callers do not provide an explicit task stack.
    pub const TASK_STACK_SIZE: usize = ax_runtime::thread::default_task_stack_size();
}

/// POSIX C types.
#[rustfmt::skip]
#[allow(nonstandard_style, dead_code, missing_docs)]
pub mod ctypes_gen {
    include!(concat!(env!("OUT_DIR"), "/ctypes_gen.rs"));
}

#[cfg(feature = "eventfd")]
pub use imp::eventfd::sys_eventfd;
#[cfg(feature = "fd")]
pub use imp::fd_ops::{sys_close, sys_dup, sys_dup2, sys_fcntl};
#[cfg(feature = "fs")]
pub use imp::fs::{
    sys_fstat, sys_fstatat, sys_futimens, sys_getcwd, sys_getdents64, sys_lseek, sys_lstat,
    sys_mkdirat, sys_open, sys_openat, sys_rename, sys_renameat, sys_stat, sys_unlinkat,
};
#[cfg(feature = "poll")]
pub use imp::io_mpx::sys_poll;
#[cfg(feature = "select")]
pub use imp::io_mpx::sys_select;
#[cfg(feature = "epoll")]
pub use imp::io_mpx::{sys_epoll_create, sys_epoll_create1, sys_epoll_ctl, sys_epoll_wait};
#[cfg(feature = "net")]
pub use imp::net::{
    sys_accept, sys_bind, sys_connect, sys_freeaddrinfo, sys_getaddrinfo, sys_getpeername,
    sys_getsockname, sys_getsockopt, sys_listen, sys_recv, sys_recvfrom, sys_send, sys_sendto,
    sys_setsockopt, sys_shutdown, sys_socket,
};
#[cfg(feature = "pipe")]
pub use imp::pipe::{sys_pipe, sys_pipe2};
pub use imp::{
    io::{sys_read, sys_write, sys_writev},
    pthread::{
        mutex::{
            sys_pthread_mutex_destroy, sys_pthread_mutex_init, sys_pthread_mutex_lock,
            sys_pthread_mutex_trylock, sys_pthread_mutex_unlock,
        },
        sys_pthread_create, sys_pthread_detach, sys_pthread_exit, sys_pthread_join,
        sys_pthread_self,
    },
    resources::{sys_getrlimit, sys_setrlimit},
    sys::sys_sysconf,
    task::{sys_exit, sys_getpid, sys_sched_yield},
    time::{sys_clock_gettime, sys_nanosleep},
};

pub use self::ctypes_gen as ctypes;
