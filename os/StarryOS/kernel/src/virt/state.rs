//! Stopped x86 state. The native layout can be copied directly by the
//! userspace adapter. The host consumes only validated register values.
use bytemuck::{Pod, Zeroable};

#[derive(Clone, Copy, Pod, Zeroable, Default)]
#[repr(C)]
pub(crate) struct Regs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

#[derive(Clone, Copy, Pod, Zeroable, Default)]
#[repr(C)]
pub(crate) struct Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub kind: u8,
    pub present: u8,
    pub dpl: u8,
    pub db: u8,
    pub s: u8,
    pub l: u8,
    pub g: u8,
    pub avl: u8,
    pub unusable: u8,
    pub padding: u8,
}

impl Segment {
    pub fn rights(self) -> u32 {
        u32::from(self.kind & 15)
            | (u32::from(self.s & 1) << 4)
            | (u32::from(self.dpl & 3) << 5)
            | (u32::from(self.present & 1) << 7)
            | (u32::from(self.avl & 1) << 12)
            | (u32::from(self.l & 1) << 13)
            | (u32::from(self.db & 1) << 14)
            | (u32::from(self.g & 1) << 15)
            | (u32::from(self.unusable & 1) << 16)
    }
}

#[derive(Clone, Copy, Pod, Zeroable, Default)]
#[repr(C)]
pub(crate) struct Table {
    pub base: u64,
    pub limit: u16,
    padding: [u16; 3],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(crate) struct Sregs {
    pub cs: Segment,
    pub ds: Segment,
    pub es: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ss: Segment,
    pub tr: Segment,
    pub ldt: Segment,
    pub gdt: Table,
    pub idt: Table,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupts: [u64; 4],
}

impl Default for Sregs {
    fn default() -> Self {
        let data = Segment {
            limit: 0xffff,
            kind: 3,
            present: 1,
            s: 1,
            ..Segment::default()
        };
        let system = Segment { s: 0, ..data };
        let table = Table {
            limit: 0xffff,
            ..Table::default()
        };
        Self {
            cs: Segment {
                selector: 0xf000,
                base: 0xffff0000,
                kind: 11,
                ..data
            },
            ds: data,
            es: data,
            fs: data,
            gs: data,
            ss: data,
            tr: Segment { kind: 11, ..system },
            ldt: Segment { kind: 2, ..system },
            gdt: table,
            idt: table,
            cr0: 0x60000010,
            apic_base: 0xfee00900,
            ..Self::zeroed()
        }
    }
}

#[derive(Clone, Copy, Default, Zeroable, Pod)]
#[repr(C)]
pub(crate) struct Cpuid {
    pub leaf: u32,
    pub sub: u32,
    pub flags: u32,
    pub result: [u32; 4],
    pub padding: [u32; 3],
}
