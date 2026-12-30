mod stdio;

pub mod io;
pub mod resources;
pub mod sys;
pub mod task;
pub mod time;

#[cfg(feature = "eventfd")]
pub mod eventfd;
#[cfg(feature = "fd")]
pub mod fd_ops;
#[cfg(feature = "fs")]
pub mod fs;
#[cfg(any(feature = "select", feature = "poll", feature = "epoll"))]
pub mod io_mpx;
#[cfg(feature = "net")]
pub mod net;
#[cfg(feature = "pipe")]
pub mod pipe;
pub mod pthread;

#[cfg(any(
    feature = "pipe",
    feature = "eventfd",
    feature = "poll",
    feature = "select",
    feature = "epoll"
))]
mod wait;
