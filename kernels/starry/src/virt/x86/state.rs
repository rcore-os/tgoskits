//! Stopped x86 state, control register transitions and VMCS segment encoding.

use ax_cpu::virtualization::CrAccessInfo;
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

const PE: u64 = 1;
const PG: u64 = 1 << 31;
const PAE: u64 = 1 << 5;
pub(super) const LME: u64 = 1 << 8;
pub(super) const LMA: u64 = 1 << 10;
pub(super) const NXE: u64 = 1 << 11;
const SCE: u64 = 1;
pub(crate) const PHYS_BITS: u32 = 36;

pub(crate) fn canonical(address: u64) -> bool {
    matches!(address >> 47, 0 | 0x1ffff)
}

pub(super) fn valid_apic_base(value: u64) -> bool {
    // Only the physical base, BSP and global enable are supported.
    value >> PHYS_BITS == 0 && value & 0xfff & !0x900 == 0
}

fn active(s: &Sregs) -> bool {
    s.cr0 & PG != 0 && s.efer & LME != 0
}

// Validate the entire image before replacing the stopped vCPU. In IA-32e
// mode CS.L may still be clear, e.g. between MOV CR0 and the far jump.
pub(super) fn valid(s: &Sregs) -> bool {
    s.cr0 >> 32 == 0
        && s.cr0 & 0x6000_0000 != 0x2000_0000
        && (s.cr0 & PG == 0 || s.cr0 & PE != 0)
        && s.cr3 >> PHYS_BITS == 0
        && s.cr4 & !0x7ff == 0
        && s.cr8 <= 15
        && canonical(s.fs.base)
        && canonical(s.gs.base)
        && valid_apic_base(s.apic_base)
        && s.interrupt_bitmap == [0; 4]
        && s.efer & !(SCE | LME | LMA | NXE) == 0
        && (s.efer & LMA != 0) == active(s)
        // VMCS PDPTEs for legacy 32-bit PAE paging are not loaded here.
        && (s.cr0 & PG == 0 || (s.cr4 & PAE != 0) == active(s))
        && s.cs.l <= 1 && s.cs.db <= 1
        && (s.cs.l == 0 || (active(s) && s.cs.db == 0))
}

pub(super) fn write_efer(s: &mut Sregs, value: u64) -> bool {
    if value & !(SCE | LME | LMA | NXE) != 0 || (s.cr0 & PG != 0 && (value ^ s.efer) & LME != 0) {
        return false;
    }
    // LMA is read-only to WRMSR. Only a paging transition changes it.
    s.efer = (value & !LMA) | (s.efer & LMA);
    true
}

impl super::State {
    /// Register number from a four-bit VMX or REX-extended ModR/M field.
    pub(crate) fn gpr(&mut self, index: u8) -> &mut u64 {
        let r = &mut self.regs;
        match index {
            0 => &mut r.rax,
            1 => &mut r.rcx,
            2 => &mut r.rdx,
            3 => &mut r.rbx,
            4 => &mut r.rsp,
            5 => &mut r.rbp,
            6 => &mut r.rsi,
            7 => &mut r.rdi,
            8 => &mut r.r8,
            9 => &mut r.r9,
            10 => &mut r.r10,
            11 => &mut r.r11,
            12 => &mut r.r12,
            13 => &mut r.r13,
            14 => &mut r.r14,
            _ => &mut r.r15,
        }
    }

    pub(super) fn control_access(&mut self, info: CrAccessInfo) -> bool {
        let mut next = self.sregs;
        let reg = self.gpr(info.gpr);
        let value = if next.cs.l != 0 {
            *reg
        } else {
            *reg & u32::MAX as u64
        };
        match (info.access_type, info.cr_number) {
            (0, 0) => {
                if value >> 32 != 0 {
                    return false;
                }
                next.cr0 = (value & 0xe005_003f) | 0x10;
            }
            (0, 3) => next.cr3 = value,
            (0, 4) => next.cr4 = value,
            (0, 8) => next.cr8 = value,
            (1, 3 | 8) => {
                *reg = if info.cr_number == 3 {
                    next.cr3
                } else {
                    next.cr8
                };
                return true;
            }
            (2, 0) => next.cr0 &= !(1 << 3), // CLTS
            (3, 0) => next.cr0 = (next.cr0 & !0xe) | (u64::from(info.lmsw_source_data) & 15),
            _ => return false,
        }
        next.efer = (next.efer & !LMA) | if active(&next) { LMA } else { 0 };
        if !valid(&next) {
            return false;
        }
        // CR8 is software-only. CR3 is written separately at every entry.
        self.reload_sregs |= matches!(info.cr_number, 0 | 4);
        self.sregs = next;
        true
    }
}
