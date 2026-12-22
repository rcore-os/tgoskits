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
