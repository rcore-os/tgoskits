//! I/O multiplexing:
//!
//! * [`select`](select::sys_select)
//! * [`poll`](poll::sys_poll)
//! * [`epoll_create`](epoll::sys_epoll_create)
//! * [`epoll_create1`](epoll::sys_epoll_create1)
//! * [`epoll_ctl`](epoll::sys_epoll_ctl)
//! * [`epoll_wait`](epoll::sys_epoll_wait)

#[cfg(feature = "epoll")]
mod epoll;
#[cfg(feature = "poll")]
mod poll;
#[cfg(feature = "select")]
mod select;

#[cfg(feature = "epoll")]
pub use self::epoll::{sys_epoll_create, sys_epoll_create1, sys_epoll_ctl, sys_epoll_wait};
#[cfg(feature = "poll")]
pub use self::poll::sys_poll;
#[cfg(feature = "select")]
pub use self::select::sys_select;

#[cfg(any(feature = "poll", feature = "select"))]
mod temporary;

// Some backends only publish IN/OUT. Expand the filter for source wakes
// and the snapshot for reporting, never the user's returned bit mask.
fn normal_events(mut events: axpoll::IoEvents) -> axpoll::IoEvents {
    use axpoll::IoEvents;

    for pair in [
        IoEvents::IN | IoEvents::RDNORM,
        IoEvents::OUT | IoEvents::WRNORM,
    ] {
        if events.intersects(pair) {
            events |= pair;
        }
    }
    events
}
