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
    assert!(size_of::<KvmDirtyLog>() == 16);
    assert!(size_of::<KvmCoalescedMmioZone>() == 16);
    assert!(size_of::<KvmCoalescedMmio>() == 24);
    assert!(size_of::<KvmCoalescedMmioRingHeader>() == 8);
    assert!(KVM_COALESCED_MMIO_MAX == 170);

    assert!(size_of::<KvmRun>() == 2352);
    assert!(align_of::<KvmRun>() == 8);
    assert!(offset_of!(KvmRun, request_interrupt_window) == 0);
    assert!(offset_of!(KvmRun, immediate_exit) == 1);
    assert!(offset_of!(KvmRun, exit_reason) == 8);
    assert!(offset_of!(KvmRun, ready_for_interrupt_injection) == 12);
    assert!(offset_of!(KvmRun, if_flag) == 13);
    assert!(offset_of!(KvmRun, flags) == 14);
    assert!(offset_of!(KvmRun, cr8) == 16);
    assert!(offset_of!(KvmRun, apic_base) == 24);
    assert!(offset_of!(KvmRun, exit_payload) == 32);
    assert!(offset_of!(KvmRun, kvm_valid_regs) == 288);
    assert!(offset_of!(KvmRun, kvm_dirty_regs) == 296);
    assert!(offset_of!(KvmRun, sync_regs) == 304);

    assert!(size_of::<KvmExitHw>() == 8);
    assert!(size_of::<KvmExitIo>() == 16);
    assert!(offset_of!(KvmExitIo, port) == 2);
    assert!(offset_of!(KvmExitIo, count) == 4);
    assert!(offset_of!(KvmExitIo, data_offset) == 8);
    assert!(size_of::<KvmExitMmio>() == 24);
    assert!(size_of::<KvmExitDebug>() == 32);
    assert!(size_of::<KvmExitFailEntry>() == 16);
    assert!(size_of::<KvmExitInternal>() == 136);
    assert!(size_of::<KvmExitSystemEvent>() == 136);
    assert!(size_of::<KvmExitEoi>() == 1);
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

        run.sync_regs.fill(0xCC);
        let mut sync = KvmSyncRegs::default();
        sync.regs.rax = 0x1234_5678;
        run.write_sync_regs(&sync);
        assert_eq!(run.read_sync_regs().regs.rax, 0x1234_5678);
        assert!(
            run.sync_regs[core::mem::size_of::<KvmSyncRegs>()..]
                .iter()
                .all(|&b| b == 0)
        );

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
        assert!(
            bytemuck::bytes_of(&KvmFpu::default())
                .iter()
                .all(|&b| b == 0)
        );
    }
}
