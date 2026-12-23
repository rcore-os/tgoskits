// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Pure-Rust `#![no_std]` wire structures and `ioctl` encodings for the Linux
//! `x86_64` `/dev/kvm` userspace ABI (`KVM_API_VERSION = 12`).
//!
//! This crate intentionally uses zero `bindgen` or C header dependencies. Every
//! structure carries explicit padding so `bytemuck::Zeroable` responses never
//! expose uninitialized kernel stack bytes, and compile-time assertions lock
//! every size, alignment, and field offset to the frozen Linux LP64 ABI.

#![no_std]
#![deny(missing_docs)]

#[cfg(not(all(target_pointer_width = "64", target_endian = "little")))]
compile_error!("kvm-uapi supports only 64-bit little-endian platforms");

pub mod caps;
pub mod ioctl;
pub mod irq;
pub mod run;
pub mod x86;

pub use caps::*;
pub use ioctl::*;
pub use irq::*;
pub use run::*;
pub use x86::*;

// Compile-time layout assertions verified against Linux include/uapi/linux/kvm.h
// and arch/x86/include/uapi/asm/kvm.h on x86_64 LP64.
const _: () = {
    use core::mem::{align_of, offset_of, size_of};

    assert!(size_of::<KvmUserspaceMemoryRegion>() == 32);
    assert!(align_of::<KvmUserspaceMemoryRegion>() == 8);

    assert!(size_of::<KvmRun>() == 2352);
    assert!(align_of::<KvmRun>() == 8);
    assert!(offset_of!(KvmRun, exit_reason) == 8);
    assert!(offset_of!(KvmRun, cr8) == 16);
    assert!(offset_of!(KvmRun, apic_base) == 24);
    assert!(offset_of!(KvmRun, exit_payload) == 32);
    assert!(offset_of!(KvmRun, kvm_valid_regs) == 288);
    assert!(offset_of!(KvmRun, kvm_dirty_regs) == 296);
    assert!(offset_of!(KvmRun, sync_regs) == 304);

    assert!(size_of::<KvmExitIo>() == 16);
    assert!(size_of::<KvmExitMmio>() == 24);
    assert!(size_of::<KvmExitDebug>() == 32);
    assert!(size_of::<KvmExitFailEntry>() == 16);
    assert!(size_of::<KvmExitInternal>() == 136);
    assert!(size_of::<KvmExitSystemEvent>() == 136);
    assert!(size_of::<KvmSyncRegs>() == 520);

    assert!(size_of::<KvmRegs>() == 144);
    assert!(size_of::<KvmSegment>() == 24);
    assert!(size_of::<KvmDtable>() == 16);
    assert!(size_of::<KvmSregs>() == 312);
    assert!(offset_of!(KvmSregs, gdt) == 192);
    assert!(offset_of!(KvmSregs, cr0) == 224);
    assert!(offset_of!(KvmSregs, interrupt_bitmap) == 280);

    assert!(size_of::<KvmFpu>() == 416);
    assert!(offset_of!(KvmFpu, xmm) == 152);
    assert!(offset_of!(KvmFpu, mxcsr) == 408);
    assert!(size_of::<KvmXsave>() == 4096);
    assert!(size_of::<KvmXcr>() == 16);
    assert!(size_of::<KvmXcrs>() == 392);

    assert!(size_of::<KvmMsrEntry>() == 16);
    assert!(size_of::<KvmMsrsHeader>() == 8);
    assert!(size_of::<KvmMsrListHeader>() == 4);
    assert!(size_of::<KvmCpuidEntry2>() == 40);
    assert!(size_of::<KvmCpuid2Header>() == 8);
    assert!(size_of::<KvmMpState>() == 4);

    assert!(size_of::<KvmVcpuEvents>() == 64);
    assert!(offset_of!(KvmVcpuEvents, sipi_vector) == 16);
    assert!(offset_of!(KvmVcpuEvents, smi) == 24);
    assert!(offset_of!(KvmVcpuEvents, triple_fault_pending) == 28);
    assert!(offset_of!(KvmVcpuEvents, exception_has_payload) == 55);
    assert!(offset_of!(KvmVcpuEvents, exception_payload) == 56);

    assert!(size_of::<KvmDebugregs>() == 128);
    assert!(size_of::<KvmGuestDebug>() == 72);
    assert!(size_of::<KvmX86Mce>() == 64);
    assert!(size_of::<KvmClockData>() == 48);
    assert!(size_of::<KvmTranslation>() == 24);
    assert!(size_of::<KvmInterrupt>() == 4);
    assert!(size_of::<KvmEnableCap>() == 104);

    assert!(size_of::<KvmPicState>() == 16);
    assert!(size_of::<KvmIoapicState>() == 216);
    assert!(offset_of!(KvmIoapicState, redirtbl) == 24);
    assert!(size_of::<KvmIrqchip>() == 520);
    assert!(offset_of!(KvmIrqchip, chip) == 8);
    assert!(size_of::<KvmLapicState>() == 1024);
    assert!(size_of::<KvmPitConfig>() == 64);
    assert!(size_of::<KvmPitChannelState>() == 24);
    assert!(offset_of!(KvmPitChannelState, count_load_time) == 16);
    assert!(size_of::<KvmPitState>() == 72);
    assert!(size_of::<KvmPitState2>() == 112);
    assert!(size_of::<KvmIrqLevel>() == 8);
    assert!(size_of::<KvmIrqRoutingEntry>() == 48);
    assert!(offset_of!(KvmIrqRoutingEntry, payload) == 16);
    assert!(size_of::<KvmIrqRoutingHeader>() == 8);
    assert!(size_of::<KvmMsi>() == 32);
    assert!(size_of::<KvmIoeventfd>() == 64);
    assert!(size_of::<KvmIrqfd>() == 32);
};

#[cfg(test)]
mod tests {
    use bytemuck::Zeroable;

    use super::*;

    #[test]
    fn ioctl_numbers_match_linux_x86_64_uapi() {
        assert_eq!(KVM_GET_API_VERSION, 0x0000_ae00);
        assert_eq!(KVM_CREATE_VM, 0x0000_ae01);
        assert_eq!(KVM_GET_MSR_INDEX_LIST, 0xc004_ae02);
        assert_eq!(KVM_CHECK_EXTENSION, 0x0000_ae03);
        assert_eq!(KVM_GET_VCPU_MMAP_SIZE, 0x0000_ae04);
        assert_eq!(KVM_GET_SUPPORTED_CPUID, 0xc008_ae05);
        assert_eq!(KVM_GET_EMULATED_CPUID, 0xc008_ae09);
        assert_eq!(KVM_GET_MSR_FEATURE_INDEX_LIST, 0xc004_ae0a);

        assert_eq!(KVM_CREATE_VCPU, 0x0000_ae41);
        assert_eq!(KVM_GET_DIRTY_LOG, 0x4010_ae42);
        assert_eq!(KVM_SET_NR_MMU_PAGES, 0x0000_ae44);
        assert_eq!(KVM_SET_USER_MEMORY_REGION, 0x4020_ae46);
        assert_eq!(KVM_SET_TSS_ADDR, 0x0000_ae47);
        assert_eq!(KVM_SET_IDENTITY_MAP_ADDR, 0x4008_ae48);
        assert_eq!(KVM_CREATE_IRQCHIP, 0x0000_ae60);
        assert_eq!(KVM_IRQ_LINE, 0x4008_ae61);
        assert_eq!(KVM_GET_IRQCHIP, 0xc208_ae62);
        assert_eq!(KVM_SET_IRQCHIP, 0x8208_ae63);
        assert_eq!(KVM_CREATE_PIT, 0x0000_ae64);
        assert_eq!(KVM_IRQ_LINE_STATUS, 0xc008_ae67);
        assert_eq!(KVM_SET_GSI_ROUTING, 0x4008_ae6a);
        assert_eq!(KVM_REINJECT_CONTROL, 0x0000_ae71);
        assert_eq!(KVM_IRQFD, 0x4020_ae76);
        assert_eq!(KVM_CREATE_PIT2, 0x4040_ae77);
        assert_eq!(KVM_SET_BOOT_CPU_ID, 0x0000_ae78);
        assert_eq!(KVM_IOEVENTFD, 0x4040_ae79);
        assert_eq!(KVM_SET_CLOCK, 0x4030_ae7b);
        assert_eq!(KVM_GET_CLOCK, 0x8030_ae7c);
        assert_eq!(KVM_GET_PIT2, 0x8070_ae9f);
        assert_eq!(KVM_SET_PIT2, 0x4070_aea0);
        assert_eq!(KVM_SET_TSC_KHZ, 0x0000_aea2);
        assert_eq!(KVM_GET_TSC_KHZ, 0x0000_aea3);
        assert_eq!(KVM_SIGNAL_MSI, 0x4020_aea5);

        assert_eq!(KVM_RUN, 0x0000_ae80);
        assert_eq!(KVM_GET_REGS, 0x8090_ae81);
        assert_eq!(KVM_SET_REGS, 0x4090_ae82);
        assert_eq!(KVM_GET_SREGS, 0x8138_ae83);
        assert_eq!(KVM_SET_SREGS, 0x4138_ae84);
        assert_eq!(KVM_TRANSLATE, 0xc018_ae85);
        assert_eq!(KVM_INTERRUPT, 0x4004_ae86);
        assert_eq!(KVM_GET_MSRS, 0xc008_ae88);
        assert_eq!(KVM_SET_MSRS, 0x4008_ae89);
        assert_eq!(KVM_SET_SIGNAL_MASK, 0x4004_ae8b);
        assert_eq!(KVM_GET_FPU, 0x81a0_ae8c);
        assert_eq!(KVM_SET_FPU, 0x41a0_ae8d);
        assert_eq!(KVM_GET_LAPIC, 0x8400_ae8e);
        assert_eq!(KVM_SET_LAPIC, 0x4400_ae8f);
        assert_eq!(KVM_SET_CPUID2, 0x4008_ae90);
        assert_eq!(KVM_GET_CPUID2, 0xc008_ae91);
        assert_eq!(KVM_SET_VAPIC_ADDR, 0x4008_ae93);
        assert_eq!(KVM_GET_MP_STATE, 0x8004_ae98);
        assert_eq!(KVM_SET_MP_STATE, 0x4004_ae99);
        assert_eq!(KVM_NMI, 0x0000_ae9a);
        assert_eq!(KVM_SET_GUEST_DEBUG, 0x4048_ae9b);
        assert_eq!(KVM_X86_SETUP_MCE, 0x4008_ae9c);
        assert_eq!(KVM_X86_GET_MCE_CAP_SUPPORTED, 0x8008_ae9d);
        assert_eq!(KVM_X86_SET_MCE, 0x4040_ae9e);
        assert_eq!(KVM_GET_VCPU_EVENTS, 0x8040_ae9f);
        assert_eq!(KVM_SET_VCPU_EVENTS, 0x4040_aea0);
        assert_eq!(KVM_GET_DEBUGREGS, 0x8080_aea1);
        assert_eq!(KVM_SET_DEBUGREGS, 0x4080_aea2);
        assert_eq!(KVM_ENABLE_CAP, 0x4068_aea3);
        assert_eq!(KVM_GET_XSAVE, 0x9000_aea4);
        assert_eq!(KVM_SET_XSAVE, 0x5000_aea5);
        assert_eq!(KVM_GET_XCRS, 0x8188_aea6);
        assert_eq!(KVM_SET_XCRS, 0x4188_aea7);
        assert_eq!(KVM_KVMCLOCK_CTRL, 0x0000_aead);
        assert_eq!(KVM_SMI, 0x0000_aeb7);
    }

    #[test]
    fn kvm_run_payload_and_irqchip_views_roundtrip_without_residual_bytes() {
        let mut run = KvmRun::zeroed();
        run.exit_payload.fill(0xAA);
        let mmio = KvmExitMmio {
            phys_addr: 0xfec0_0000,
            data: [1, 2, 3, 4, 0, 0, 0, 0],
            len: 4,
            is_write: 1,
            pad: [0; 3],
        };
        run.exit_reason = KVM_EXIT_MMIO;
        run.write_payload(&mmio);
        let decoded: KvmExitMmio = run.read_payload();
        assert_eq!(decoded.phys_addr, 0xfec0_0000);
        assert_eq!(decoded.len, 4);
        assert_eq!(decoded.is_write, 1);
        assert_eq!(&decoded.data[..4], &[1, 2, 3, 4]);
        assert!(run.exit_payload[24..].iter().all(|&b| b == 0));

        let io = KvmExitIo {
            direction: KVM_EXIT_IO_OUT,
            size: 1,
            port: 0x3f8,
            count: 1,
            data_offset: 4096,
        };
        run.write_payload(&io);
        let decoded_io: KvmExitIo = run.read_payload();
        assert_eq!(decoded_io.port, 0x3f8);
        assert_eq!(decoded_io.data_offset, 4096);
        assert!(run.exit_payload[16..].iter().all(|&b| b == 0));

        let mut chip = KvmIrqchip {
            chip_id: KVM_IRQCHIP_IOAPIC,
            pad: 0,
            chip: [0xFF; 512],
        };
        let mut ioapic = KvmIoapicState::default();
        ioapic.base_address = 0xfec0_0000;
        ioapic.redirtbl[2] = 0x0001_0032;
        chip.set_ioapic(&ioapic);
        let out = chip.ioapic();
        assert_eq!(out.base_address, 0xfec0_0000);
        assert_eq!(out.redirtbl[2], 0x0001_0032);
        assert!(chip.chip[216..].iter().all(|&b| b == 0));
    }
}
