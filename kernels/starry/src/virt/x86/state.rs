//! Architectural reset state and VMCS segment encoding. Wire types come from A.
use kvm_uapi::{KvmDtable as Table, KvmSegment as Segment, KvmSregs as Sregs};

pub(super) fn rights(segment: Segment) -> u32 {
    u32::from(segment.segment_type & 15)
        | (u32::from(segment.s & 1) << 4)
        | (u32::from(segment.dpl & 3) << 5)
        | (u32::from(segment.present & 1) << 7)
        | (u32::from(segment.avl & 1) << 12)
        | (u32::from(segment.l & 1) << 13)
        | (u32::from(segment.db & 1) << 14)
        | (u32::from(segment.g & 1) << 15)
        | (u32::from(segment.unusable & 1) << 16)
}

pub(super) fn reset() -> Sregs {
    let data = Segment {
        limit: 0xffff,
        segment_type: 3,
        present: 1,
        s: 1,
        ..Segment::default()
    };
    let system = Segment { s: 0, ..data };
    let table = Table {
        limit: 0xffff,
        ..Table::default()
    };
    Sregs {
        cs: Segment {
            selector: 0xf000,
            base: 0xffff0000,
            segment_type: 11,
            ..data
        },
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: Segment {
            segment_type: 11,
            ..system
        },
        ldt: Segment {
            segment_type: 2,
            ..system
        },
        gdt: table,
        idt: table,
        cr0: 0x60000010,
        apic_base: 0xfee00900,
        ..Sregs::default()
    }
}
