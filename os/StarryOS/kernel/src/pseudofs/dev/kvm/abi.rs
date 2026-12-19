//! Linux v6.18 include/uapi/linux/kvm.h and arch/x86/include/uapi/asm/kvm.h.
//! Only the native x86-64 layout is accepted.

use bytemuck::{Pod, Zeroable};

pub(super) const GET_API_VERSION: u32 = 0xae00;
pub(super) const CREATE_VM: u32 = 0xae01;
pub(super) const CHECK_EXTENSION: u32 = 0xae03;
pub(super) const GET_VCPU_MMAP_SIZE: u32 = 0xae04;
pub(super) const CREATE_VCPU: u32 = 0xae41;
pub(super) const SET_USER_MEMORY_REGION: u32 = 0x4020_ae46;
pub(super) const RUN: u32 = 0xae80;
pub(super) const GET_REGS: u32 = 0x8090_ae81;
pub(super) const SET_REGS: u32 = 0x4090_ae82;
pub(super) const GET_SREGS: u32 = 0x8138_ae83;
pub(super) const SET_SREGS: u32 = 0x4138_ae84;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Region {
    pub slot: u32,
    pub flags: u32,
    pub guest: u64,
    pub len: u64,
    pub user: u64,
}

#[derive(Clone, Copy, Pod, Zeroable, Default)]
#[repr(C)]
pub(super) struct Regs {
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
pub(super) struct Segment {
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
pub(super) struct Table {
    pub base: u64,
    pub limit: u16,
    padding: [u16; 3],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Sregs {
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

const _: () = {
    assert!(size_of::<Region>() == 32);
    assert!(size_of::<Regs>() == 144);
    assert!(size_of::<Sregs>() == 312);
};

pub(super) const GET_MSR_INDEX_LIST: u32 = 0xc004_ae02;
pub(super) const GET_SUPPORTED_CPUID: u32 = 0xc008_ae05;
pub(super) const SET_TSS_ADDR: u32 = 0xae47;
pub(super) const GET_MSRS: u32 = 0xc008_ae88;
pub(super) const SET_MSRS: u32 = 0x4008_ae89;
pub(super) const GET_FPU: u32 = 0x81a0_ae8c;
pub(super) const SET_FPU: u32 = 0x41a0_ae8d;
pub(super) const SET_CPUID2: u32 = 0x4008_ae90;
pub(super) const GET_CPUID2: u32 = 0xc008_ae91;
pub(super) const GET_MP_STATE: u32 = 0x8004_ae98;
pub(super) const SET_MP_STATE: u32 = 0x4004_ae99;

#[derive(Clone, Copy, Default, Zeroable, Pod)]
#[repr(C)]
pub(super) struct Cpuid {
    pub leaf: u32,
    pub sub: u32,
    pub flags: u32,
    pub result: [u32; 4],
    pub padding: [u32; 3],
}

#[derive(Clone, Copy, Default, Zeroable, Pod)]
#[repr(C)]
pub(super) struct Msr {
    pub index: u32,
    pub reserved: u32,
    pub value: u64,
}

#[derive(Clone, Copy, Zeroable, Pod, PartialEq)]
#[repr(C)]
pub(super) struct Fpu {
    pub fpr: [[u8; 16]; 8],
    pub fcw: u16,
    pub fsw: u16,
    pub ftw: u8,
    pub reserved: u8,
    pub opcode: u16,
    pub ip: u64,
    pub dp: u64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
    pub padding: u32,
}

pub(super) const SET_GSI_ROUTING: u32 = 0x4008_ae6a;
pub(super) const IRQ_LINE: u32 = 0x4008_ae61;
pub(super) const INTERRUPT: u32 = 0x4004_ae86;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Route {
    pub gsi: u32,
    pub kind: u32,
    pub flags: u32,
    pub pad: u32,
    pub data: [u32; 8],
}
