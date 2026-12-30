//! Linux KVM x86_64 UAPI constants and wire-compatible structures.

use core::mem::{offset_of, size_of};

use bytemuck::{AnyBitPattern, NoUninit, Pod, Zeroable};

pub const KVM_API_VERSION: i32 = 12;

const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u32 {
    (dir << 30) | (size << 16) | (ty << 8) | nr
}

const fn io(ty: u32, nr: u32) -> u32 {
    ioc(0, ty, nr, 0)
}

const fn iow(ty: u32, nr: u32, size: u32) -> u32 {
    ioc(1, ty, nr, size)
}

const fn ior(ty: u32, nr: u32, size: u32) -> u32 {
    ioc(2, ty, nr, size)
}

const fn iowr(ty: u32, nr: u32, size: u32) -> u32 {
    ioc(3, ty, nr, size)
}

const KVMIO: u32 = 0xAE;

// System / /dev/kvm ioctls
pub const KVM_GET_API_VERSION: u32 = io(KVMIO, 0x00);
pub const KVM_CREATE_VM: u32 = io(KVMIO, 0x01);
pub const KVM_GET_MSR_INDEX_LIST: u32 = iowr(KVMIO, 0x02, size_of::<KvmMsrList>() as u32);
pub const KVM_CHECK_EXTENSION: u32 = io(KVMIO, 0x03);
pub const KVM_GET_VCPU_MMAP_SIZE: u32 = io(KVMIO, 0x04);
pub const KVM_GET_SUPPORTED_CPUID: u32 = iowr(KVMIO, 0x05, size_of::<KvmCpuid2>() as u32);
pub const KVM_GET_EMULATED_CPUID: u32 = iowr(KVMIO, 0x09, size_of::<KvmCpuid2>() as u32);
pub const KVM_GET_MSR_FEATURE_INDEX_LIST: u32 = iowr(KVMIO, 0x0A, size_of::<KvmMsrList>() as u32);

// VM ioctls
pub const KVM_CREATE_VCPU: u32 = io(KVMIO, 0x41);
pub const KVM_SET_USER_MEMORY_REGION: u32 =
    iow(KVMIO, 0x46, size_of::<KvmUserspaceMemoryRegion>() as u32);
pub const KVM_SET_TSS_ADDR: u32 = io(KVMIO, 0x47);
pub const KVM_SET_IDENTITY_MAP_ADDR: u32 = iow(KVMIO, 0x48, size_of::<u64>() as u32);
pub const KVM_CREATE_IRQCHIP: u32 = io(KVMIO, 0x60);
pub const KVM_IRQ_LINE: u32 = iow(KVMIO, 0x61, size_of::<KvmIrqLevel>() as u32);
pub const KVM_GET_IRQCHIP: u32 = iowr(KVMIO, 0x62, size_of::<KvmIrqchip>() as u32);
pub const KVM_SET_IRQCHIP: u32 = ior(KVMIO, 0x63, size_of::<KvmIrqchip>() as u32);
pub const KVM_IRQ_LINE_STATUS: u32 = iowr(KVMIO, 0x67, size_of::<KvmIrqLevel>() as u32);
pub const KVM_SET_GSI_ROUTING: u32 = iow(KVMIO, 0x6A, size_of::<KvmIrqRouting>() as u32);
pub const KVM_IRQFD: u32 = iow(KVMIO, 0x76, size_of::<KvmIrqfd>() as u32);
pub const KVM_CREATE_PIT2: u32 = iow(KVMIO, 0x77, size_of::<KvmPitConfig>() as u32);
pub const KVM_IOEVENTFD: u32 = iow(KVMIO, 0x79, size_of::<KvmIoEventfd>() as u32);
pub const KVM_SET_CLOCK: u32 = iow(KVMIO, 0x7B, size_of::<KvmClockData>() as u32);
pub const KVM_GET_CLOCK: u32 = ior(KVMIO, 0x7C, size_of::<KvmClockData>() as u32);
pub const KVM_GET_PIT2: u32 = ior(KVMIO, 0x9F, size_of::<KvmPitState2>() as u32);
pub const KVM_SET_PIT2: u32 = iow(KVMIO, 0xA0, size_of::<KvmPitState2>() as u32);
pub const KVM_SIGNAL_MSI: u32 = iow(KVMIO, 0xA5, size_of::<KvmMsi>() as u32);
pub const KVM_ENABLE_CAP: u32 = iow(KVMIO, 0xA3, size_of::<KvmEnableCap>() as u32);

// vCPU ioctls
pub const KVM_RUN: u32 = io(KVMIO, 0x80);
pub const KVM_GET_REGS: u32 = ior(KVMIO, 0x81, size_of::<KvmRegs>() as u32);
pub const KVM_SET_REGS: u32 = iow(KVMIO, 0x82, size_of::<KvmRegs>() as u32);
pub const KVM_GET_SREGS: u32 = ior(KVMIO, 0x83, size_of::<KvmSregs>() as u32);
pub const KVM_SET_SREGS: u32 = iow(KVMIO, 0x84, size_of::<KvmSregs>() as u32);
pub const KVM_INTERRUPT: u32 = iow(KVMIO, 0x86, size_of::<KvmInterrupt>() as u32);
pub const KVM_GET_MSRS: u32 = iowr(KVMIO, 0x88, size_of::<KvmMsrs>() as u32);
pub const KVM_SET_MSRS: u32 = iow(KVMIO, 0x89, size_of::<KvmMsrs>() as u32);
pub const KVM_GET_FPU: u32 = ior(KVMIO, 0x8C, size_of::<KvmFpu>() as u32);
pub const KVM_SET_FPU: u32 = iow(KVMIO, 0x8D, size_of::<KvmFpu>() as u32);
pub const KVM_GET_LAPIC: u32 = ior(KVMIO, 0x8E, size_of::<KvmLapicState>() as u32);
pub const KVM_SET_LAPIC: u32 = iow(KVMIO, 0x8F, size_of::<KvmLapicState>() as u32);
pub const KVM_SET_CPUID2: u32 = iow(KVMIO, 0x90, size_of::<KvmCpuid2>() as u32);
pub const KVM_GET_CPUID2: u32 = iowr(KVMIO, 0x91, size_of::<KvmCpuid2>() as u32);
pub const KVM_TPR_ACCESS_REPORTING: u32 =
    iowr(KVMIO, 0x92, size_of::<KvmTprAccessReporting>() as u32);
pub const KVM_SET_VAPIC_ADDR: u32 = iow(KVMIO, 0x93, size_of::<KvmVapicAddr>() as u32);
pub const KVM_GET_MP_STATE: u32 = ior(KVMIO, 0x98, size_of::<KvmMpState>() as u32);
pub const KVM_SET_MP_STATE: u32 = iow(KVMIO, 0x99, size_of::<KvmMpState>() as u32);
pub const KVM_X86_SETUP_MCE: u32 = iow(KVMIO, 0x9C, size_of::<u64>() as u32);
pub const KVM_X86_GET_MCE_CAP_SUPPORTED: u32 = ior(KVMIO, 0x9D, size_of::<u64>() as u32);
pub const KVM_GET_VCPU_EVENTS: u32 = ior(KVMIO, 0x9F, size_of::<KvmVcpuEvents>() as u32);
pub const KVM_SET_VCPU_EVENTS: u32 = iow(KVMIO, 0xA0, size_of::<KvmVcpuEvents>() as u32);
pub const KVM_GET_DEBUGREGS: u32 = ior(KVMIO, 0xA1, size_of::<KvmDebugregs>() as u32);
pub const KVM_SET_DEBUGREGS: u32 = iow(KVMIO, 0xA2, size_of::<KvmDebugregs>() as u32);
pub const KVM_SET_TSC_KHZ: u32 = io(KVMIO, 0xA2);
pub const KVM_GET_TSC_KHZ: u32 = io(KVMIO, 0xA3);
pub const KVM_GET_XSAVE: u32 = ior(KVMIO, 0xA4, size_of::<KvmXsave>() as u32);
pub const KVM_SET_XSAVE: u32 = iow(KVMIO, 0xA5, size_of::<KvmXsave>() as u32);
pub const KVM_GET_XCRS: u32 = ior(KVMIO, 0xA6, size_of::<KvmXcrs>() as u32);
pub const KVM_SET_XCRS: u32 = iow(KVMIO, 0xA7, size_of::<KvmXcrs>() as u32);

// Capabilities
pub const KVM_CAP_IRQCHIP: u32 = 0;
pub const KVM_CAP_HLT: u32 = 1;
pub const KVM_CAP_USER_MEMORY: u32 = 3;
pub const KVM_CAP_SET_TSS_ADDR: u32 = 4;
pub const KVM_CAP_EXT_CPUID: u32 = 7;
pub const KVM_CAP_NR_VCPUS: u32 = 9;
pub const KVM_CAP_NR_MEMSLOTS: u32 = 10;
pub const KVM_CAP_PIT: u32 = 11;
pub const KVM_CAP_MP_STATE: u32 = 14;
pub const KVM_CAP_SYNC_MMU: u32 = 16;
pub const KVM_CAP_DESTROY_MEMORY_REGION_WORKS: u32 = 21;
pub const KVM_CAP_IRQ_ROUTING: u32 = 25;
pub const KVM_CAP_IRQ_INJECT_STATUS: u32 = 26;
pub const KVM_CAP_JOIN_MEMORY_REGIONS_WORKS: u32 = 30;
pub const KVM_CAP_MCE: u32 = 31;
pub const KVM_CAP_IRQFD: u32 = 32;
pub const KVM_CAP_PIT2: u32 = 33;
pub const KVM_CAP_PIT_STATE2: u32 = 35;
pub const KVM_CAP_IOEVENTFD: u32 = 36;
pub const KVM_CAP_SET_IDENTITY_MAP_ADDR: u32 = 37;
pub const KVM_CAP_ADJUST_CLOCK: u32 = 39;
pub const KVM_CAP_INTERNAL_ERROR_DATA: u32 = 40;
pub const KVM_CAP_VCPU_EVENTS: u32 = 41;
pub const KVM_CAP_DEBUGREGS: u32 = 50;
pub const KVM_CAP_X86_ROBUST_SINGLESTEP: u32 = 51;
pub const KVM_CAP_XSAVE: u32 = 55;
pub const KVM_CAP_XCRS: u32 = 56;
pub const KVM_CAP_GET_TSC_KHZ: u32 = 61;
pub const KVM_CAP_MAX_VCPUS: u32 = 66;
pub const KVM_CAP_TSC_DEADLINE_TIMER: u32 = 72;
pub const KVM_CAP_SIGNAL_MSI: u32 = 77;
pub const KVM_CAP_READONLY_MEM: u32 = 81;
pub const KVM_CAP_IRQFD_RESAMPLE: u32 = 82;
pub const KVM_CAP_IOEVENTFD_ANY_LENGTH: u32 = 122;
pub const KVM_CAP_IMMEDIATE_EXIT: u32 = 136;
pub const KVM_CAP_GET_MSR_FEATURES: u32 = 153;

pub const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
pub const KVM_MEM_READONLY: u32 = 1 << 1;

pub const KVM_CPUID_FLAG_SIGNIFCANT_INDEX: u32 = 1 << 0;

pub const KVM_EXIT_UNKNOWN: u32 = 0;
pub const KVM_EXIT_IO: u32 = 2;
pub const KVM_EXIT_HLT: u32 = 5;
pub const KVM_EXIT_MMIO: u32 = 6;
pub const KVM_EXIT_SHUTDOWN: u32 = 8;
pub const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub const KVM_EXIT_INTR: u32 = 10;
pub const KVM_EXIT_INTERNAL_ERROR: u32 = 17;

pub const KVM_EXIT_IO_IN: u8 = 0;
pub const KVM_EXIT_IO_OUT: u8 = 1;

pub const KVM_IRQCHIP_PIC_MASTER: u32 = 0;
pub const KVM_IRQCHIP_PIC_SLAVE: u32 = 1;
pub const KVM_IRQCHIP_IOAPIC: u32 = 2;

pub const KVM_IRQ_ROUTING_IRQCHIP: u32 = 1;
pub const KVM_IRQ_ROUTING_MSI: u32 = 2;

pub const KVM_MP_STATE_RUNNABLE: u32 = 0;
pub const KVM_MP_STATE_HALTED: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmUserspaceMemoryRegion {
    pub slot: u32,
    pub flags: u32,
    pub guest_phys_addr: u64,
    pub memory_size: u64,
    pub userspace_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, AnyBitPattern, NoUninit)]
pub struct KvmRegs {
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

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, AnyBitPattern, NoUninit)]
pub struct KvmSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    pub type_: u8,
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

impl KvmSegment {
    pub const fn real_mode_data() -> Self {
        Self {
            base: 0,
            limit: 0xffff,
            selector: 0,
            type_: 3,
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    pub const fn real_mode_cs() -> Self {
        Self {
            base: 0xffff_0000,
            limit: 0xffff,
            selector: 0xf000,
            type_: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 1,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    pub const fn tss_reset() -> Self {
        Self {
            base: 0,
            limit: 0xffff,
            selector: 0,
            type_: 0xb,
            present: 1,
            dpl: 0,
            db: 0,
            s: 0,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    pub const fn ldtr_reset() -> Self {
        Self {
            base: 0,
            limit: 0xffff,
            selector: 0,
            type_: 2,
            present: 1,
            dpl: 0,
            db: 0,
            s: 0,
            l: 0,
            g: 0,
            avl: 0,
            unusable: 0,
            padding: 0,
        }
    }

    pub fn from_vmx_access_rights(base: u64, limit: u32, selector: u16, ar: u32) -> Self {
        let unusable = u8::from(ar & (1 << 16) != 0);
        Self {
            base,
            limit,
            selector,
            type_: (ar & 0xf) as u8,
            s: ((ar >> 4) & 1) as u8,
            dpl: ((ar >> 5) & 3) as u8,
            present: ((ar >> 7) & 1) as u8,
            avl: ((ar >> 12) & 1) as u8,
            l: ((ar >> 13) & 1) as u8,
            db: ((ar >> 14) & 1) as u8,
            g: ((ar >> 15) & 1) as u8,
            unusable,
            padding: 0,
        }
    }

    pub const fn to_vmx_access_rights(self) -> u32 {
        if self.unusable != 0 {
            return 1 << 16;
        }
        (self.type_ as u32 & 0xf)
            | ((self.s as u32 & 1) << 4)
            | ((self.dpl as u32 & 3) << 5)
            | ((self.present as u32 & 1) << 7)
            | ((self.avl as u32 & 1) << 12)
            | ((self.l as u32 & 1) << 13)
            | ((self.db as u32 & 1) << 14)
            | ((self.g as u32 & 1) << 15)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, AnyBitPattern, NoUninit)]
pub struct KvmDtable {
    pub base: u64,
    pub limit: u16,
    pub padding: [u16; 3],
}

impl KvmDtable {
    pub const fn reset() -> Self {
        Self {
            base: 0,
            limit: 0xffff,
            padding: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, AnyBitPattern, NoUninit)]
pub struct KvmSregs {
    pub cs: KvmSegment,
    pub ds: KvmSegment,
    pub es: KvmSegment,
    pub fs: KvmSegment,
    pub gs: KvmSegment,
    pub ss: KvmSegment,
    pub tr: KvmSegment,
    pub ldt: KvmSegment,
    pub gdt: KvmDtable,
    pub idt: KvmDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub interrupt_bitmap: [u64; 4],
}

impl KvmSregs {
    pub const fn reset_state() -> Self {
        Self {
            cs: KvmSegment::real_mode_cs(),
            ds: KvmSegment::real_mode_data(),
            es: KvmSegment::real_mode_data(),
            fs: KvmSegment::real_mode_data(),
            gs: KvmSegment::real_mode_data(),
            ss: KvmSegment::real_mode_data(),
            tr: KvmSegment::tss_reset(),
            ldt: KvmSegment::ldtr_reset(),
            gdt: KvmDtable::reset(),
            idt: KvmDtable::reset(),
            cr0: 0x6000_0010,
            cr2: 0,
            cr3: 0,
            cr4: 0,
            cr8: 0,
            efer: 0,
            apic_base: 0xfee0_0900,
            interrupt_bitmap: [0; 4],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmCpuidEntry2 {
    pub function: u32,
    pub index: u32,
    pub flags: u32,
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub padding: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmCpuid2 {
    pub nent: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmMsrEntry {
    pub index: u32,
    pub reserved: u32,
    pub data: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmMsrs {
    pub nmsrs: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmMsrList {
    pub nmsrs: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmPitConfig {
    pub flags: u32,
    pub pad: [u32; 15],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Pod, Zeroable)]
pub struct KvmPitChannelState {
    pub count: u32,
    pub latched_count: u16,
    pub count_latched: u8,
    pub status_latched: u8,
    pub status: u8,
    pub read_state: u8,
    pub write_state: u8,
    pub write_latch: u8,
    pub rw_mode: u8,
    pub mode: u8,
    pub bcd: u8,
    pub gate: u8,
    pub count_load_time: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmPitState2 {
    pub channels: [KvmPitChannelState; 3],
    pub flags: u32,
    pub reserved: [u32; 9],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIrqchip {
    pub chip_id: u32,
    pub pad: u32,
    pub chip: [u8; 512],
}

impl Default for KvmIrqchip {
    fn default() -> Self {
        Self {
            chip_id: 0,
            pad: 0,
            chip: [0; 512],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIrqLevel {
    pub irq: u32,
    pub level: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIrqRoutingEntry {
    pub gsi: u32,
    pub kind: u32,
    pub flags: u32,
    pub pad: u32,
    pub payload: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIrqRouting {
    pub nr: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmClockData {
    pub clock: u64,
    pub flags: u32,
    pub pad0: u32,
    pub realtime: u64,
    pub host_tsc: u64,
    pub pad: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmLapicState {
    pub regs: [u8; 1024],
}

impl Default for KvmLapicState {
    fn default() -> Self {
        Self { regs: [0; 1024] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmFpu {
    pub fpr: [[u8; 16]; 8],
    pub fcw: u16,
    pub fsw: u16,
    pub ftwx: u8,
    pub pad1: u8,
    pub last_opcode: u16,
    pub last_ip: u64,
    pub last_dp: u64,
    pub xmm: [[u8; 16]; 16],
    pub mxcsr: u32,
    pub pad2: u32,
}

impl Default for KvmFpu {
    fn default() -> Self {
        Self {
            fpr: [[0; 16]; 8],
            fcw: 0x037f,
            fsw: 0,
            ftwx: 0,
            pad1: 0,
            last_opcode: 0,
            last_ip: 0,
            last_dp: 0,
            xmm: [[0; 16]; 16],
            mxcsr: 0x1f80,
            pad2: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmXsave {
    pub region: [u32; 1024],
}

impl Default for KvmXsave {
    fn default() -> Self {
        Self { region: [0; 1024] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, Pod, Zeroable)]
pub struct KvmXcr {
    pub xcr: u32,
    pub reserved: u32,
    pub value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmXcrs {
    pub nr_xcrs: u32,
    pub flags: u32,
    pub xcrs: [KvmXcr; 16],
    pub padding: [u64; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmVcpuEvents {
    pub data: [u8; 64],
}

impl Default for KvmVcpuEvents {
    fn default() -> Self {
        Self { data: [0; 64] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmDebugregs {
    pub db: [u64; 4],
    pub dr6: u64,
    pub dr7: u64,
    pub flags: u64,
    pub reserved: [u64; 9],
}

impl Default for KvmDebugregs {
    fn default() -> Self {
        Self {
            db: [0; 4],
            dr6: 0xffff_0ff0,
            dr7: 0x400,
            flags: 0,
            reserved: [0; 9],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmMpState {
    pub mp_state: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmMsi {
    pub address_lo: u32,
    pub address_hi: u32,
    pub data: u32,
    pub flags: u32,
    pub devid: u32,
    pub pad: [u8; 12],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmInterrupt {
    pub irq: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIrqfd {
    pub fd: u32,
    pub gsi: u32,
    pub flags: u32,
    pub resamplefd: u32,
    pub pad: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmIoEventfd {
    pub datamatch: u64,
    pub addr: u64,
    pub len: u32,
    pub fd: i32,
    pub flags: u32,
    pub pad: [u8; 36],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, AnyBitPattern, NoUninit)]
pub struct KvmEnableCap {
    pub cap: u32,
    pub flags: u32,
    pub args: [u64; 4],
    pub pad: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmVapicAddr {
    pub vapic_addr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmTprAccessReporting {
    pub enabled: u32,
    pub flags: u32,
    pub pad: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmRunIo {
    pub direction: u8,
    pub size: u8,
    pub port: u16,
    pub count: u32,
    pub data_offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmRunMmio {
    pub phys_addr: u64,
    pub data: [u8; 8],
    pub len: u32,
    pub is_write: u8,
    pub padding: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmRunFailEntry {
    pub hardware_entry_failure_reason: u64,
    pub cpu: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, AnyBitPattern, NoUninit)]
pub struct KvmRunInternalError {
    pub suberror: u32,
    pub ndata: u32,
    pub data: [u64; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRun {
    pub request_interrupt_window: u8,
    pub immediate_exit: u8,
    pub padding1: [u8; 6],
    pub exit_reason: u32,
    pub ready_for_interrupt_injection: u8,
    pub if_flag: u8,
    pub flags: u16,
    pub cr8: u64,
    pub apic_base: u64,
    pub exit_payload: [u8; 256],
    pub kvm_valid_regs: u64,
    pub kvm_dirty_regs: u64,
    pub sync_regs: [u8; 2048],
}

impl KvmRun {
    pub const DATA_OFFSET: usize = size_of::<Self>();
    pub const IMMEDIATE_EXIT_OFFSET: usize = offset_of!(Self, immediate_exit);
    pub const EXIT_REASON_OFFSET: usize = offset_of!(Self, exit_reason);
    pub const READY_FOR_IRQ_OFFSET: usize = offset_of!(Self, ready_for_interrupt_injection);
    pub const IF_FLAG_OFFSET: usize = offset_of!(Self, if_flag);
    pub const CR8_OFFSET: usize = offset_of!(Self, cr8);
    pub const APIC_BASE_OFFSET: usize = offset_of!(Self, apic_base);
    pub const EXIT_PAYLOAD_OFFSET: usize = offset_of!(Self, exit_payload);
    pub const EXIT_PAYLOAD_LEN: usize = 256;
}

const _: () = {
    assert!(KVM_GET_API_VERSION == 0x0000_AE00);
    assert!(KVM_CREATE_VM == 0x0000_AE01);
    assert!(KVM_GET_MSR_INDEX_LIST == 0xC004_AE02);
    assert!(KVM_CHECK_EXTENSION == 0x0000_AE03);
    assert!(KVM_GET_VCPU_MMAP_SIZE == 0x0000_AE04);
    assert!(KVM_GET_SUPPORTED_CPUID == 0xC008_AE05);
    assert!(KVM_GET_EMULATED_CPUID == 0xC008_AE09);
    assert!(KVM_GET_MSR_FEATURE_INDEX_LIST == 0xC004_AE0A);
    assert!(KVM_CREATE_VCPU == 0x0000_AE41);
    assert!(KVM_SET_USER_MEMORY_REGION == 0x4020_AE46);
    assert!(KVM_SET_TSS_ADDR == 0x0000_AE47);
    assert!(KVM_SET_IDENTITY_MAP_ADDR == 0x4008_AE48);
    assert!(KVM_CREATE_IRQCHIP == 0x0000_AE60);
    assert!(KVM_IRQ_LINE == 0x4008_AE61);
    assert!(KVM_GET_IRQCHIP == 0xC208_AE62);
    assert!(KVM_SET_IRQCHIP == 0x8208_AE63);
    assert!(KVM_IRQ_LINE_STATUS == 0xC008_AE67);
    assert!(KVM_SET_GSI_ROUTING == 0x4008_AE6A);
    assert!(KVM_CREATE_PIT2 == 0x4040_AE77);
    assert!(KVM_SET_CLOCK == 0x4030_AE7B);
    assert!(KVM_GET_CLOCK == 0x8030_AE7C);
    assert!(KVM_RUN == 0x0000_AE80);
    assert!(KVM_GET_REGS == 0x8090_AE81);
    assert!(KVM_SET_REGS == 0x4090_AE82);
    assert!(KVM_GET_SREGS == 0x8138_AE83);
    assert!(KVM_SET_SREGS == 0x4138_AE84);
    assert!(KVM_INTERRUPT == 0x4004_AE86);
    assert!(KVM_GET_MSRS == 0xC008_AE88);
    assert!(KVM_SET_MSRS == 0x4008_AE89);
    assert!(KVM_GET_FPU == 0x81A0_AE8C);
    assert!(KVM_SET_FPU == 0x41A0_AE8D);
    assert!(KVM_GET_LAPIC == 0x8400_AE8E);
    assert!(KVM_SET_LAPIC == 0x4400_AE8F);
    assert!(KVM_SET_CPUID2 == 0x4008_AE90);
    assert!(KVM_GET_CPUID2 == 0xC008_AE91);
    assert!(KVM_TPR_ACCESS_REPORTING == 0xC028_AE92);
    assert!(KVM_SET_VAPIC_ADDR == 0x4008_AE93);
    assert!(KVM_GET_MP_STATE == 0x8004_AE98);
    assert!(KVM_SET_MP_STATE == 0x4004_AE99);
    assert!(KVM_X86_SETUP_MCE == 0x4008_AE9C);
    assert!(KVM_X86_GET_MCE_CAP_SUPPORTED == 0x8008_AE9D);
    assert!(KVM_GET_PIT2 == 0x8070_AE9F);
    assert!(KVM_SET_PIT2 == 0x4070_AEA0);
    assert!(KVM_GET_VCPU_EVENTS == 0x8040_AE9F);
    assert!(KVM_SET_VCPU_EVENTS == 0x4040_AEA0);
    assert!(KVM_GET_DEBUGREGS == 0x8080_AEA1);
    assert!(KVM_SET_DEBUGREGS == 0x4080_AEA2);
    assert!(KVM_SET_TSC_KHZ == 0x0000_AEA2);
    assert!(KVM_GET_TSC_KHZ == 0x0000_AEA3);
    assert!(KVM_ENABLE_CAP == 0x4068_AEA3);
    assert!(KVM_GET_XSAVE == 0x9000_AEA4);
    assert!(KVM_SET_XSAVE == 0x5000_AEA5);
    assert!(KVM_SIGNAL_MSI == 0x4020_AEA5);
    assert!(KVM_GET_XCRS == 0x8188_AEA6);
    assert!(KVM_SET_XCRS == 0x4188_AEA7);

    assert!(size_of::<KvmUserspaceMemoryRegion>() == 32);
    assert!(size_of::<KvmRegs>() == 144);
    assert!(size_of::<KvmSegment>() == 24);
    assert!(size_of::<KvmDtable>() == 16);
    assert!(size_of::<KvmSregs>() == 312);
    assert!(size_of::<KvmRun>() == 2352);
    assert!(size_of::<KvmCpuidEntry2>() == 40);
    assert!(size_of::<KvmCpuid2>() == 8);
    assert!(size_of::<KvmMsrEntry>() == 16);
    assert!(size_of::<KvmMsrs>() == 8);
    assert!(size_of::<KvmMsrList>() == 4);
    assert!(size_of::<KvmPitConfig>() == 64);
    assert!(size_of::<KvmPitState2>() == 112);
    assert!(size_of::<KvmIrqchip>() == 520);
    assert!(size_of::<KvmIrqLevel>() == 8);
    assert!(size_of::<KvmIrqRoutingEntry>() == 48);
    assert!(size_of::<KvmIrqRouting>() == 8);
    assert!(size_of::<KvmClockData>() == 48);
    assert!(size_of::<KvmLapicState>() == 1024);
    assert!(size_of::<KvmFpu>() == 416);
    assert!(size_of::<KvmXsave>() == 4096);
    assert!(size_of::<KvmXcrs>() == 392);
    assert!(size_of::<KvmVcpuEvents>() == 64);
    assert!(size_of::<KvmDebugregs>() == 128);
    assert!(size_of::<KvmMpState>() == 4);
    assert!(size_of::<KvmMsi>() == 32);
    assert!(size_of::<KvmEnableCap>() == 104);
    assert!(size_of::<KvmVapicAddr>() == 8);
    assert!(size_of::<KvmTprAccessReporting>() == 40);

    assert!(offset_of!(KvmRun, exit_reason) == 8);
    assert!(offset_of!(KvmRun, ready_for_interrupt_injection) == 12);
    assert!(offset_of!(KvmRun, if_flag) == 13);
    assert!(offset_of!(KvmRun, exit_payload) == 32);
    assert!(offset_of!(KvmRun, kvm_valid_regs) == 288);
    assert!(offset_of!(KvmRun, sync_regs) == 304);
};

#[cfg(test)]
mod tests {
    use core::mem::size_of;

    use super::{
        KVM_API_VERSION, KVM_EXIT_HLT, KVM_EXIT_IO, KVM_EXIT_INTR, KVM_EXIT_MMIO,
        KVM_EXIT_UNKNOWN, KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE, KvmRun,
    };

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn kvm_run_volatile_offsets_match_linux_uapi() {
        assert_eq!(KvmRun::IMMEDIATE_EXIT_OFFSET, 1);
        assert_eq!(KvmRun::EXIT_REASON_OFFSET, 8);
        assert_eq!(KvmRun::READY_FOR_IRQ_OFFSET, 12);
        assert_eq!(KvmRun::IF_FLAG_OFFSET, 13);
        assert_eq!(KvmRun::CR8_OFFSET, 16);
        assert_eq!(KvmRun::APIC_BASE_OFFSET, 24);
        assert_eq!(KvmRun::EXIT_PAYLOAD_OFFSET, 32);
        assert_eq!(KvmRun::EXIT_PAYLOAD_LEN, 256);
        assert_eq!(KvmRun::DATA_OFFSET, size_of::<KvmRun>());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn kvm_ioctl_numbers_and_exit_codes_match_abi() {
        assert_eq!(KVM_API_VERSION, 12);
        assert_eq!(KVM_EXIT_UNKNOWN, 0);
        assert_eq!(KVM_EXIT_IO, 2);
        assert_eq!(KVM_EXIT_HLT, 5);
        assert_eq!(KVM_EXIT_MMIO, 6);
        assert_eq!(KVM_EXIT_INTR, 10);
        assert_eq!(KVM_MP_STATE_RUNNABLE, 0);
        assert_eq!(KVM_MP_STATE_HALTED, 3);
    }
}
