//! mm-layer tests for [`CopyCursor`]'s two commit policies.
//!
//! These pin the contract ZR233 asked for: one walk, two return policies,
//! `return n` always advances `n`, and all-or-error leaves the cursor
//! unmoved on failure.

use ax_memory_addr::VirtAddr;

use super::copy_cursor::{
    write_record, CopyCursor, CopySegment, CopyTarget, MemoryTarget,
};

/// Target that faults after `ok_bytes` successful bytes.
struct FaultAfter {
    ok_bytes: usize,
    copied: usize,
}

/// Target that declines a non-empty copy with `Ok(0)` — the shape the real
/// `AspaceCopyTarget` used to have for a zero-delivery fault (review
/// 6478772524: `Ok(0)` made AIO reads report res = 0, indistinguishable
/// from EOF).
struct ZeroDelivery;

impl CopyTarget for FaultAfter {
    fn copy_out(&mut self, _addr: VirtAddr, buf: &[u8]) -> Result<usize, starry_vm::VmError> {
        if self.copied >= self.ok_bytes {
            return Err(starry_vm::VmError::BadAddress);
        }
        let room = self.ok_bytes - self.copied;
        let n = room.min(buf.len());
        self.copied += n;
        Ok(n)
    }
}

impl CopyTarget for ZeroDelivery {
    fn copy_out(&mut self, _addr: VirtAddr, _buf: &[u8]) -> Result<usize, starry_vm::VmError> {
        Ok(0)
    }
}

fn segs() -> [CopySegment; 2] {
    [
        CopySegment {
            addr: VirtAddr::from_usize(0),
            len: 4,
        },
        CopySegment {
            addr: VirtAddr::from_usize(100),
            len: 4,
        },
    ]
}

#[test]
fn write_partial_reports_prefix_across_segments() {
    let segs = segs();
    // MemoryTarget maps the segment addresses as offsets into the buffer,
    // so the buffer must cover the highest segment (addr 100..104).
    let mut buf = [0u8; 128];
    let mut cursor = CopyCursor::new(&segs, MemoryTarget { buf: &mut buf });
    // 6 bytes: 4 into segment 0, 2 into segment 1.
    let n = cursor.write_partial(b"abcdef").unwrap();
    assert_eq!(n, 6);
    assert_eq!(cursor.remaining_mut(), 2);
    assert_eq!(&buf[0..4], b"abcd");
    assert_eq!(&buf[100..102], b"ef");
}

#[test]
fn write_all_fills_capacity_as_short_write() {
    let segs = segs();
    let mut buf = [0u8; 128];
    let mut cursor = CopyCursor::new(&segs, MemoryTarget { buf: &mut buf });
    // Destination is 8 bytes, ask for 10: short write of 8, not EFAULT.
    let n = cursor.write_all(b"0123456789").unwrap();
    assert_eq!(n, 8);
    assert_eq!(cursor.remaining_mut(), 0);
}

#[test]
fn write_all_torn_copy_does_not_advance() {
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, FaultAfter {
        ok_bytes: 3,
        copied: 0,
    });
    let err = cursor.write_all(b"01234567").unwrap_err();
    assert!(matches!(err, starry_vm::VmError::BadAddress));
    // Cursor is unmoved: a later write still starts at byte 0.
    assert_eq!(cursor.remaining_mut(), 8);
}

#[test]
fn write_partial_torn_copy_keeps_prefix() {
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, FaultAfter {
        ok_bytes: 3,
        copied: 0,
    });
    let n = cursor.write_partial(b"01234567").unwrap();
    assert_eq!(n, 3);
    assert_eq!(cursor.remaining_mut(), 5);
}

#[test]
fn write_partial_zero_progress_fault_is_error() {
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, FaultAfter {
        ok_bytes: 0,
        copied: 0,
    });
    let err = cursor.write_partial(b"x").unwrap_err();
    assert!(matches!(err, starry_vm::VmError::BadAddress));
    assert_eq!(cursor.remaining_mut(), 8);
}

#[test]
fn write_partial_zero_delivery_ok_zero_is_error() {
    // Same contract when the backend signals the zero-delivery fault as
    // `Ok(0)` instead of `Err` (the real AspaceCopyTarget shape): zero
    // delivery with data available must be BadAddress, never a silent 0
    // (Linux `filemap_read`: `already_read ? already_read : error`).
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, ZeroDelivery);
    let err = cursor.write_partial(b"x").unwrap_err();
    assert!(matches!(err, starry_vm::VmError::BadAddress));
    assert_eq!(cursor.remaining_mut(), 8);
}

#[test]
fn write_partial_empty_request_stays_ok_zero() {
    // The zero-length request completes with 0 and must not become an error
    // (probe Z4/Z5), even against a zero-delivery backend.
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, ZeroDelivery);
    assert_eq!(cursor.write_partial(b"").unwrap(), 0);
}

#[test]
fn write_partial_later_segment_zero_delivery_keeps_prefix() {
    // Once bytes landed, a zero-delivery fault on a later segment stops the
    // transfer at the delivered prefix instead of erroring (probe Z3).
    let segs = segs();
    let mut cursor = CopyCursor::new(&segs, FaultAfter {
        ok_bytes: 4,
        copied: 0,
    });
    // 8 bytes into two 4-byte segments: the first segment fills, the second
    // faults at its first byte — 4 bytes are delivered, no error.
    let n = cursor.write_partial(b"abcdefgh").unwrap();
    assert_eq!(n, 4);
    assert_eq!(cursor.remaining_mut(), 4);
}

#[test]
fn write_record_truncates_without_efault() {
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 3,
    }];
    let mut buf = [0u8; 3];
    let mut cursor = CopyCursor::new(&segs, MemoryTarget { buf: &mut buf });
    // Record is longer than capacity: truncation, not EFAULT.
    let n = write_record(&mut cursor, b"abcdef").unwrap();
    assert_eq!(n, 3);
    assert_eq!(cursor.remaining_mut(), 0);
}

#[test]
fn write_record_torn_copy_is_efault() {
    let segs = [CopySegment {
        addr: VirtAddr::from_usize(0),
        len: 8,
    }];
    let mut cursor = CopyCursor::new(&segs, FaultAfter {
        ok_bytes: 2,
        copied: 0,
    });
    let err = write_record(&mut cursor, b"abcdef").unwrap_err();
    assert!(matches!(err, ax_io::IoError::BadAddress));
}

#[test]
fn return_n_always_advances_n() {
    let segs = segs();
    let mut buf = [0u8; 8];
    let mut cursor = CopyCursor::new(&segs, MemoryTarget { buf: &mut buf });
    let before = cursor.remaining_mut();
    let n = cursor.write_partial(b"abc").unwrap();
    assert_eq!(before - cursor.remaining_mut(), n);
}
