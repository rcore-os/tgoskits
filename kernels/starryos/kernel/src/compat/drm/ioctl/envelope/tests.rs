//! Behaviour of the shared ioctl payload envelope.

use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use linux_drm_uapi::uapi_drm_macros::{drm_iow, drm_iowr};

use super::with_ioctl_payload;
use crate::Errno;

/// A request number inside the DRM range; the envelope only looks at encoding.
const REQUEST: u32 = 0xbf;

#[test]
fn short_input_is_zero_extended_before_the_handler_runs() {
    let seen = RefCell::new(Vec::new());
    let written = RefCell::new(Vec::new());

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 4),
        drm_iowr(REQUEST, 8),
        |payload| {
            payload.copy_from_slice(&[0xaa; 4]);
            true
        },
        |payload| {
            *written.borrow_mut() = payload.to_vec();
            true
        },
        |payload| {
            *seen.borrow_mut() = payload.to_vec();
            0
        },
    );

    assert_eq!(result, 0);
    assert_eq!(&seen.borrow()[..], &[0xaa, 0xaa, 0xaa, 0xaa, 0, 0, 0, 0]);
    assert_eq!(&written.borrow()[..], &[0xaa, 0xaa, 0xaa, 0xaa]);
}

#[test]
fn oversized_payload_echoes_the_input_tail() {
    let written = RefCell::new(Vec::new());
    let input_size = Cell::new(0);

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 200),
        drm_iowr(REQUEST, 8),
        |payload| {
            input_size.set(payload.len());
            for (offset, byte) in payload.iter_mut().enumerate() {
                *byte = offset as u8;
            }
            true
        },
        |payload| {
            *written.borrow_mut() = payload.to_vec();
            true
        },
        |payload| {
            // The handler publishes its result in the struct prefix only.
            payload[..4].copy_from_slice(&[0x55; 4]);
            0
        },
    );

    assert_eq!(result, 0);
    assert_eq!(input_size.get(), 200);
    let written = written.borrow();
    assert_eq!(written.len(), 200);
    assert_eq!(&written[..4], &[0x55; 4]);
    for (offset, byte) in written.iter().enumerate().skip(4) {
        assert_eq!(*byte, offset as u8, "echoed tail byte at offset {offset}");
    }
}

#[test]
fn direction_absent_from_the_canonical_command_is_not_copied() {
    let read_size = Cell::new(0);
    let write_ran = Cell::new(false);

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 200),
        drm_iow(REQUEST, 8),
        |payload| {
            read_size.set(payload.len());
            true
        },
        |_| {
            write_ran.set(true);
            true
        },
        |_| 0,
    );

    assert_eq!(result, 0);
    assert_eq!(read_size.get(), 200);
    assert!(!write_ran.get());
}

#[test]
fn copy_in_fault_skips_the_handler_and_the_copy_out() {
    let handler_ran = Cell::new(false);
    let write_ran = Cell::new(false);

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 8),
        drm_iowr(REQUEST, 8),
        |_| false,
        |_| {
            write_ran.set(true);
            true
        },
        |_| {
            handler_ran.set(true);
            0
        },
    );

    assert_eq!(result, -Errno::EFAULT.into_raw());
    assert!(!handler_ran.get());
    assert!(!write_ran.get());
}

#[test]
fn handler_error_still_copies_out_and_a_copy_out_fault_takes_precedence() {
    let written = Cell::new(false);
    let handler_error = -Errno::EINVAL.into_raw();

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 8),
        drm_iowr(REQUEST, 8),
        |_| true,
        |_| {
            written.set(true);
            true
        },
        move |_| handler_error,
    );

    assert_eq!(result, handler_error);
    assert!(written.get());

    let result = with_ioctl_payload(
        drm_iowr(REQUEST, 8),
        drm_iowr(REQUEST, 8),
        |_| true,
        |_| false,
        move |_| handler_error,
    );

    assert_eq!(result, -Errno::EFAULT.into_raw());
}
