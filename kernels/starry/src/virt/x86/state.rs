//! Architectural reset state and VMCS/VMCB segment encodings. Wire types come from A.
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

/// Encodes the 12-bit AMD VMCB segment attribute word (`offset +0x2`).
///
/// AMD VMCB packs `AVL/L/DB/G` at bits `8..=11` (removing bits `16..=19` of the
/// GDT descriptor high dword), whereas Intel VMCS places them at bits `12..=15`.
/// An unusable segment keeps every other attribute and only clears `P`, as
/// Linux v6.12 `svm_set_segment` does, so `KVM_SET_SREGS` -> `KVM_GET_SREGS`
/// preserves the same fields as the VMX access-rights encoding.
pub(super) const fn vmcb_attr(segment: Segment) -> u16 {
    let present = (segment.present & 1 != 0) && segment.unusable == 0;
    (segment.segment_type as u16 & 0xf)
        | ((segment.s as u16 & 1) << 4)
        | ((segment.dpl as u16 & 0x3) << 5)
        | ((present as u16) << 7)
        | ((segment.avl as u16 & 1) << 8)
        | ((segment.l as u16 & 1) << 9)
        | ((segment.db as u16 & 1) << 10)
        | ((segment.g as u16 & 1) << 11)
}

/// Decodes a [`KvmSegment`] from raw AMD VMCB `(selector, base, limit, attr)`.
pub(super) const fn from_vmcb_segment(selector: u16, base: u64, limit: u32, attr: u16) -> Segment {
    let present = ((attr >> 7) & 1) as u8;
    Segment {
        base,
        limit,
        selector,
        segment_type: (attr & 0xf) as u8,
        present,
        dpl: ((attr >> 5) & 0x3) as u8,
        db: ((attr >> 10) & 1) as u8,
        s: ((attr >> 4) & 1) as u8,
        l: ((attr >> 9) & 1) as u8,
        g: ((attr >> 11) & 1) as u8,
        avl: ((attr >> 8) & 1) as u8,
        unusable: if present == 0 { 1 } else { 0 },
        padding: 0,
    }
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

#[cfg(all(test, axtest))]
mod tests {
    use bytemuck::bytes_of;

    use super::*;

    #[axtest::axtest]
    fn vmcb_twelve_bit_attributes_preserve_long_and_default_size_bits() {
        let code64 = Segment {
            base: 0,
            limit: 0xffff_ffff,
            selector: 0x08,
            segment_type: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 1,
            g: 1,
            avl: 0,
            unusable: 0,
            padding: 0,
        };
        assert_eq!(vmcb_attr(code64), 0x0a9b);
        assert_eq!(
            bytes_of(&from_vmcb_segment(0x08, 0, 0xffff_ffff, 0x0a9b)),
            bytes_of(&code64)
        );

        let code32 = Segment {
            selector: 0x08,
            db: 1,
            l: 0,
            ..code64
        };
        assert_eq!(vmcb_attr(code32), 0x0c9b);
        assert_eq!(
            bytes_of(&from_vmcb_segment(0x08, 0, 0xffff_ffff, 0x0c9b)),
            bytes_of(&code32)
        );

        // Unusable segments keep every attribute except P, matching Linux
        // v6.12 `svm_set_segment`, so `KVM_SET_SREGS` -> `KVM_GET_SREGS`
        // preserves type/s/dpl/l/db/g like the VMX access-rights encoding.
        let unusable = Segment {
            unusable: 1,
            ..code64
        };
        assert_eq!(vmcb_attr(unusable), 0x0a1b);
        let decoded = from_vmcb_segment(0x08, 0, 0xffff_ffff, 0x0a1b);
        assert_eq!(
            (decoded.unusable, decoded.present, decoded.segment_type),
            (1, 0, 0xb)
        );
        assert_eq!((decoded.s, decoded.l, decoded.g), (1, 1, 1));
        assert_eq!(from_vmcb_segment(0, 0, 0, 0).unusable, 1);
    }
}
