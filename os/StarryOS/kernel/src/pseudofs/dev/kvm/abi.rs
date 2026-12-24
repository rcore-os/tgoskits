//! Linux v6.18 include/uapi/linux/kvm.h and arch/x86/include/uapi/asm/kvm.h.
//! Only the native x86-64 layout is accepted.

use bytemuck::{Pod, Zeroable};

use crate::virt::{Regs, Sregs};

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
