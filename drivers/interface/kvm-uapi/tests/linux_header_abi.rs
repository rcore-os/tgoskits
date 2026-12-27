// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Authoritative ABI verification for `kvm-uapi` against the frozen upstream
//! Linux `v6.12` `x86_64` LP64 UAPI baseline (`include/uapi/linux/kvm.h`,
//! `arch/x86/include/uapi/asm/kvm.h`, and `include/uapi/linux/major.h`) and, on
//! `x86_64` Linux hosts, mandatory live system header verification via a
//! compiled C11 probe.
//!
//! Host header version compatibility basis: every `ioctl`, struct layout,
//! semantic field offset, and constant exported by `kvm-uapi` was frozen in
//! upstream Linux UAPI on or before `v5.19` (`KVM_VCPUEVENT_VALID_TRIPLE_FAULT`
//! landed in `v5.19`, all other items earlier) and remains binary-identical in
//! `v6.12`. The live C11 probe enforces `LINUX_VERSION_CODE >= KERNEL_VERSION(5, 19, 0)`
//! so CI (`6.8.x`) and newer `6.12+` host headers verify 100% of items without
//! `#ifdef` carve-outs.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    mem::{align_of, offset_of, size_of},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use kvm_uapi::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IoctlScope {
    System,
    Vm,
    Vcpu,
}

/// Returns `(scope, name, rust_value, expected_linux_lp64_value)` for all 70
/// exported `ioctl` constants.
fn all_ioctls() -> Vec<(IoctlScope, &'static str, u32, u32)> {
    use IoctlScope::{System, Vcpu, Vm};
    vec![
        // System-level ioctls (/dev/kvm)
        (
            System,
            "KVM_GET_API_VERSION",
            KVM_GET_API_VERSION,
            0x0000_ae00,
        ),
        (System, "KVM_CREATE_VM", KVM_CREATE_VM, 0x0000_ae01),
        (
            System,
            "KVM_GET_MSR_INDEX_LIST",
            KVM_GET_MSR_INDEX_LIST,
            0xc004_ae02,
        ),
        (
            System,
            "KVM_CHECK_EXTENSION",
            KVM_CHECK_EXTENSION,
            0x0000_ae03,
        ),
        (
            System,
            "KVM_GET_VCPU_MMAP_SIZE",
            KVM_GET_VCPU_MMAP_SIZE,
            0x0000_ae04,
        ),
        (
            System,
            "KVM_GET_SUPPORTED_CPUID",
            KVM_GET_SUPPORTED_CPUID,
            0xc008_ae05,
        ),
        (
            System,
            "KVM_GET_EMULATED_CPUID",
            KVM_GET_EMULATED_CPUID,
            0xc008_ae09,
        ),
        (
            System,
            "KVM_GET_MSR_FEATURE_INDEX_LIST",
            KVM_GET_MSR_FEATURE_INDEX_LIST,
            0xc004_ae0a,
        ),
        (
            System,
            "KVM_X86_GET_MCE_CAP_SUPPORTED",
            KVM_X86_GET_MCE_CAP_SUPPORTED,
            0x8008_ae9d,
        ),
        // VM-level ioctls (vm_fd)
        (Vm, "KVM_CREATE_VCPU", KVM_CREATE_VCPU, 0x0000_ae41),
        (Vm, "KVM_GET_DIRTY_LOG", KVM_GET_DIRTY_LOG, 0x4010_ae42),
        (
            Vm,
            "KVM_SET_NR_MMU_PAGES",
            KVM_SET_NR_MMU_PAGES,
            0x0000_ae44,
        ),
        (
            Vm,
            "KVM_SET_USER_MEMORY_REGION",
            KVM_SET_USER_MEMORY_REGION,
            0x4020_ae46,
        ),
        (Vm, "KVM_SET_TSS_ADDR", KVM_SET_TSS_ADDR, 0x0000_ae47),
        (
            Vm,
            "KVM_SET_IDENTITY_MAP_ADDR",
            KVM_SET_IDENTITY_MAP_ADDR,
            0x4008_ae48,
        ),
        (Vm, "KVM_CREATE_IRQCHIP", KVM_CREATE_IRQCHIP, 0x0000_ae60),
        (Vm, "KVM_IRQ_LINE", KVM_IRQ_LINE, 0x4008_ae61),
        (Vm, "KVM_GET_IRQCHIP", KVM_GET_IRQCHIP, 0xc208_ae62),
        (Vm, "KVM_SET_IRQCHIP", KVM_SET_IRQCHIP, 0x8208_ae63),
        (Vm, "KVM_CREATE_PIT", KVM_CREATE_PIT, 0x0000_ae64),
        (Vm, "KVM_IRQ_LINE_STATUS", KVM_IRQ_LINE_STATUS, 0xc008_ae67),
        (
            Vm,
            "KVM_REGISTER_COALESCED_MMIO",
            KVM_REGISTER_COALESCED_MMIO,
            0x4010_ae67,
        ),
        (
            Vm,
            "KVM_UNREGISTER_COALESCED_MMIO",
            KVM_UNREGISTER_COALESCED_MMIO,
            0x4010_ae68,
        ),
        (Vm, "KVM_SET_GSI_ROUTING", KVM_SET_GSI_ROUTING, 0x4008_ae6a),
        (
            Vm,
            "KVM_REINJECT_CONTROL",
            KVM_REINJECT_CONTROL,
            0x0000_ae71,
        ),
        (Vm, "KVM_IRQFD", KVM_IRQFD, 0x4020_ae76),
        (Vm, "KVM_CREATE_PIT2", KVM_CREATE_PIT2, 0x4040_ae77),
        (Vm, "KVM_SET_BOOT_CPU_ID", KVM_SET_BOOT_CPU_ID, 0x0000_ae78),
        (Vm, "KVM_IOEVENTFD", KVM_IOEVENTFD, 0x4040_ae79),
        (Vm, "KVM_SET_CLOCK", KVM_SET_CLOCK, 0x4030_ae7b),
        (Vm, "KVM_GET_CLOCK", KVM_GET_CLOCK, 0x8030_ae7c),
        (Vm, "KVM_GET_PIT2", KVM_GET_PIT2, 0x8070_ae9f),
        (Vm, "KVM_SET_PIT2", KVM_SET_PIT2, 0x4070_aea0),
        (Vm, "KVM_SIGNAL_MSI", KVM_SIGNAL_MSI, 0x4020_aea5),
        // vCPU-level ioctls (vcpu_fd; KVM_ENABLE_CAP / KVM_SET_TSC_KHZ / KVM_GET_TSC_KHZ
        // also apply to vm_fd when the corresponding capability is enabled)
        (Vcpu, "KVM_RUN", KVM_RUN, 0x0000_ae80),
        (Vcpu, "KVM_GET_REGS", KVM_GET_REGS, 0x8090_ae81),
        (Vcpu, "KVM_SET_REGS", KVM_SET_REGS, 0x4090_ae82),
        (Vcpu, "KVM_GET_SREGS", KVM_GET_SREGS, 0x8138_ae83),
        (Vcpu, "KVM_SET_SREGS", KVM_SET_SREGS, 0x4138_ae84),
        (Vcpu, "KVM_TRANSLATE", KVM_TRANSLATE, 0xc018_ae85),
        (Vcpu, "KVM_INTERRUPT", KVM_INTERRUPT, 0x4004_ae86),
        (Vcpu, "KVM_GET_MSRS", KVM_GET_MSRS, 0xc008_ae88),
        (Vcpu, "KVM_SET_MSRS", KVM_SET_MSRS, 0x4008_ae89),
        (
            Vcpu,
            "KVM_SET_SIGNAL_MASK",
            KVM_SET_SIGNAL_MASK,
            0x4004_ae8b,
        ),
        (Vcpu, "KVM_GET_FPU", KVM_GET_FPU, 0x81a0_ae8c),
        (Vcpu, "KVM_SET_FPU", KVM_SET_FPU, 0x41a0_ae8d),
        (Vcpu, "KVM_GET_LAPIC", KVM_GET_LAPIC, 0x8400_ae8e),
        (Vcpu, "KVM_SET_LAPIC", KVM_SET_LAPIC, 0x4400_ae8f),
        (Vcpu, "KVM_SET_CPUID2", KVM_SET_CPUID2, 0x4008_ae90),
        (Vcpu, "KVM_GET_CPUID2", KVM_GET_CPUID2, 0xc008_ae91),
        (Vcpu, "KVM_SET_VAPIC_ADDR", KVM_SET_VAPIC_ADDR, 0x4008_ae93),
        (Vcpu, "KVM_GET_MP_STATE", KVM_GET_MP_STATE, 0x8004_ae98),
        (Vcpu, "KVM_SET_MP_STATE", KVM_SET_MP_STATE, 0x4004_ae99),
        (Vcpu, "KVM_NMI", KVM_NMI, 0x0000_ae9a),
        (
            Vcpu,
            "KVM_SET_GUEST_DEBUG",
            KVM_SET_GUEST_DEBUG,
            0x4048_ae9b,
        ),
        (Vcpu, "KVM_X86_SETUP_MCE", KVM_X86_SETUP_MCE, 0x4008_ae9c),
        (Vcpu, "KVM_X86_SET_MCE", KVM_X86_SET_MCE, 0x4040_ae9e),
        (
            Vcpu,
            "KVM_GET_VCPU_EVENTS",
            KVM_GET_VCPU_EVENTS,
            0x8040_ae9f,
        ),
        (
            Vcpu,
            "KVM_SET_VCPU_EVENTS",
            KVM_SET_VCPU_EVENTS,
            0x4040_aea0,
        ),
        (Vcpu, "KVM_GET_DEBUGREGS", KVM_GET_DEBUGREGS, 0x8080_aea1),
        (Vcpu, "KVM_SET_DEBUGREGS", KVM_SET_DEBUGREGS, 0x4080_aea2),
        (Vcpu, "KVM_ENABLE_CAP", KVM_ENABLE_CAP, 0x4068_aea3),
        (Vcpu, "KVM_SET_TSC_KHZ", KVM_SET_TSC_KHZ, 0x0000_aea2),
        (Vcpu, "KVM_GET_TSC_KHZ", KVM_GET_TSC_KHZ, 0x0000_aea3),
        (Vcpu, "KVM_GET_XSAVE", KVM_GET_XSAVE, 0x9000_aea4),
        (Vcpu, "KVM_SET_XSAVE", KVM_SET_XSAVE, 0x5000_aea5),
        (Vcpu, "KVM_GET_XCRS", KVM_GET_XCRS, 0x8188_aea6),
        (Vcpu, "KVM_SET_XCRS", KVM_SET_XCRS, 0x4188_aea7),
        (Vcpu, "KVM_KVMCLOCK_CTRL", KVM_KVMCLOCK_CTRL, 0x0000_aead),
        (Vcpu, "KVM_SMI", KVM_SMI, 0x0000_aeb7),
    ]
}

struct StructSpec {
    name: &'static str,
    c_type: &'static str,
    rust_size: usize,
    rust_align: usize,
    expected_size: usize,
    expected_align: usize,
}

macro_rules! struct_spec {
    ($ty:ty, $c_ty:expr, $sz:expr, $al:expr) => {
        StructSpec {
            name: stringify!($ty),
            c_type: $c_ty,
            rust_size: size_of::<$ty>(),
            rust_align: align_of::<$ty>(),
            expected_size: $sz,
            expected_align: $al,
        }
    };
}

/// Returns layout metadata for all 60 public wire structures in `kvm-uapi`.
fn all_structs() -> Vec<StructSpec> {
    vec![
        // run.rs (10)
        struct_spec!(KvmRun, "struct kvm_run", 2352, 8),
        struct_spec!(KvmExitHw, "__typeof__(((struct kvm_run *)0)->hw)", 8, 8),
        struct_spec!(
            KvmExitFailEntry,
            "__typeof__(((struct kvm_run *)0)->fail_entry)",
            16,
            8
        ),
        struct_spec!(KvmExitIo, "__typeof__(((struct kvm_run *)0)->io)", 16, 8),
        struct_spec!(
            KvmExitMmio,
            "__typeof__(((struct kvm_run *)0)->mmio)",
            24,
            8
        ),
        struct_spec!(
            KvmExitDebug,
            "__typeof__(((struct kvm_run *)0)->debug.arch)",
            32,
            8
        ),
        struct_spec!(
            KvmExitInternal,
            "__typeof__(((struct kvm_run *)0)->internal)",
            136,
            8
        ),
        struct_spec!(
            KvmExitSystemEvent,
            "__typeof__(((struct kvm_run *)0)->system_event)",
            136,
            8
        ),
        struct_spec!(KvmExitEoi, "__typeof__(((struct kvm_run *)0)->eoi)", 1, 1),
        struct_spec!(KvmSyncRegs, "struct kvm_sync_regs", 520, 8),
        // irq.rs (17)
        struct_spec!(KvmIrqLevel, "struct kvm_irq_level", 8, 4),
        struct_spec!(KvmPicState, "struct kvm_pic_state", 16, 1),
        struct_spec!(KvmIoapicState, "struct kvm_ioapic_state", 216, 8),
        struct_spec!(KvmIrqchip, "struct kvm_irqchip", 520, 8),
        struct_spec!(KvmLapicState, "struct kvm_lapic_state", 1024, 1),
        struct_spec!(KvmPitConfig, "struct kvm_pit_config", 64, 4),
        struct_spec!(KvmPitChannelState, "struct kvm_pit_channel_state", 24, 8),
        struct_spec!(KvmPitState, "struct kvm_pit_state", 72, 8),
        struct_spec!(KvmPitState2, "struct kvm_pit_state2", 112, 8),
        struct_spec!(KvmReinjectControl, "struct kvm_reinject_control", 32, 1),
        struct_spec!(KvmIrqRoutingIrqchip, "struct kvm_irq_routing_irqchip", 8, 4),
        struct_spec!(KvmIrqRoutingMsi, "struct kvm_irq_routing_msi", 16, 4),
        struct_spec!(KvmIrqRoutingEntry, "struct kvm_irq_routing_entry", 48, 8),
        struct_spec!(KvmIrqRoutingHeader, "struct kvm_irq_routing", 8, 8),
        struct_spec!(KvmMsi, "struct kvm_msi", 32, 4),
        struct_spec!(KvmIoeventfd, "struct kvm_ioeventfd", 64, 8),
        struct_spec!(KvmIrqfd, "struct kvm_irqfd", 32, 4),
        // x86.rs (33)
        struct_spec!(
            KvmUserspaceMemoryRegion,
            "struct kvm_userspace_memory_region",
            32,
            8
        ),
        struct_spec!(KvmDirtyLog, "struct kvm_dirty_log", 16, 8),
        struct_spec!(
            KvmCoalescedMmioZone,
            "struct kvm_coalesced_mmio_zone",
            16,
            8
        ),
        struct_spec!(KvmCoalescedMmio, "struct kvm_coalesced_mmio", 24, 8),
        struct_spec!(
            KvmCoalescedMmioRingHeader,
            "struct kvm_coalesced_mmio_ring",
            8,
            8
        ),
        struct_spec!(KvmRegs, "struct kvm_regs", 144, 8),
        struct_spec!(KvmSegment, "struct kvm_segment", 24, 8),
        struct_spec!(KvmDtable, "struct kvm_dtable", 16, 8),
        struct_spec!(KvmSregs, "struct kvm_sregs", 312, 8),
        struct_spec!(KvmFpu, "struct kvm_fpu", 416, 8),
        struct_spec!(KvmXsave, "struct kvm_xsave", 4096, 4),
        struct_spec!(KvmXcr, "struct kvm_xcr", 16, 8),
        struct_spec!(KvmXcrs, "struct kvm_xcrs", 392, 8),
        struct_spec!(KvmMsrEntry, "struct kvm_msr_entry", 16, 8),
        struct_spec!(KvmMsrsHeader, "struct kvm_msrs", 8, 8),
        struct_spec!(KvmMsrListHeader, "struct kvm_msr_list", 4, 4),
        struct_spec!(KvmCpuidEntry2, "struct kvm_cpuid_entry2", 40, 4),
        struct_spec!(KvmCpuid2Header, "struct kvm_cpuid2", 8, 4),
        struct_spec!(KvmMpState, "struct kvm_mp_state", 4, 4),
        struct_spec!(
            KvmVcpuExceptionState,
            "__typeof__(((struct kvm_vcpu_events *)0)->exception)",
            8,
            4
        ),
        struct_spec!(
            KvmVcpuInterruptState,
            "__typeof__(((struct kvm_vcpu_events *)0)->interrupt)",
            4,
            1
        ),
        struct_spec!(
            KvmVcpuNmiState,
            "__typeof__(((struct kvm_vcpu_events *)0)->nmi)",
            4,
            1
        ),
        struct_spec!(
            KvmVcpuSmiState,
            "__typeof__(((struct kvm_vcpu_events *)0)->smi)",
            4,
            1
        ),
        struct_spec!(KvmVcpuEvents, "struct kvm_vcpu_events", 64, 8),
        struct_spec!(KvmDebugregs, "struct kvm_debugregs", 128, 8),
        struct_spec!(KvmGuestDebug, "struct kvm_guest_debug", 72, 8),
        struct_spec!(KvmX86Mce, "struct kvm_x86_mce", 64, 8),
        struct_spec!(KvmClockData, "struct kvm_clock_data", 48, 8),
        struct_spec!(KvmTranslation, "struct kvm_translation", 24, 8),
        struct_spec!(KvmInterrupt, "struct kvm_interrupt", 4, 4),
        struct_spec!(KvmVapicAddr, "struct kvm_vapic_addr", 8, 8),
        struct_spec!(KvmSignalMaskHeader, "struct kvm_signal_mask", 4, 4),
        struct_spec!(KvmEnableCap, "struct kvm_enable_cap", 104, 8),
    ]
}

struct FieldSpec {
    label: String,
    rust_struct: &'static str,
    rust_field: Option<&'static str>,
    c_struct: &'static str,
    c_field: &'static str,
    rust_offset: usize,
    expected_offset: usize,
}

macro_rules! push_fields {
    ($vec:ident, $ty:ty, $c_ty:expr, [ $( ($field:ident, $c_field:expr, $off:expr) ),+ $(,)? ]) => {
        $(
            $vec.push(FieldSpec {
                label: concat!(stringify!($ty), ".", stringify!($field)).to_string(),
                rust_struct: stringify!($ty),
                rust_field: Some(stringify!($field)),
                c_struct: $c_ty,
                c_field: $c_field,
                rust_offset: offset_of!($ty, $field),
                expected_offset: $off,
            });
        )+
    };
}

/// Returns offset specifications for all 253 public semantic fields across all
/// 60 wire structs plus 9 composite `KvmRun` union sub-offsets (`262` total).
fn all_field_offsets() -> Vec<FieldSpec> {
    let mut out = Vec::with_capacity(262);
    push_fields!(
        out,
        KvmRun,
        "struct kvm_run",
        [
            (request_interrupt_window, "request_interrupt_window", 0),
            (immediate_exit, "immediate_exit", 1),
            (exit_reason, "exit_reason", 8),
            (
                ready_for_interrupt_injection,
                "ready_for_interrupt_injection",
                12
            ),
            (if_flag, "if_flag", 13),
            (flags, "flags", 14),
            (cr8, "cr8", 16),
            (apic_base, "apic_base", 24),
            (exit_payload, "padding", 32),
            (kvm_valid_regs, "kvm_valid_regs", 288),
            (kvm_dirty_regs, "kvm_dirty_regs", 296),
            (sync_regs, "s", 304)
        ]
    );
    push_fields!(
        out,
        KvmExitHw,
        "__typeof__(((struct kvm_run *)0)->hw)",
        [(hardware_exit_reason, "hardware_exit_reason", 0)]
    );
    push_fields!(
        out,
        KvmExitFailEntry,
        "__typeof__(((struct kvm_run *)0)->fail_entry)",
        [
            (
                hardware_entry_failure_reason,
                "hardware_entry_failure_reason",
                0
            ),
            (cpu, "cpu", 8)
        ]
    );
    push_fields!(
        out,
        KvmExitIo,
        "__typeof__(((struct kvm_run *)0)->io)",
        [
            (direction, "direction", 0),
            (size, "size", 1),
            (port, "port", 2),
            (count, "count", 4),
            (data_offset, "data_offset", 8)
        ]
    );
    push_fields!(
        out,
        KvmExitMmio,
        "__typeof__(((struct kvm_run *)0)->mmio)",
        [
            (phys_addr, "phys_addr", 0),
            (data, "data", 8),
            (len, "len", 16),
            (is_write, "is_write", 20)
        ]
    );
    push_fields!(
        out,
        KvmExitDebug,
        "__typeof__(((struct kvm_run *)0)->debug.arch)",
        [
            (exception, "exception", 0),
            (pc, "pc", 8),
            (dr6, "dr6", 16),
            (dr7, "dr7", 24)
        ]
    );
    push_fields!(
        out,
        KvmExitInternal,
        "__typeof__(((struct kvm_run *)0)->internal)",
        [
            (suberror, "suberror", 0),
            (ndata, "ndata", 4),
            (data, "data", 8)
        ]
    );
    push_fields!(
        out,
        KvmExitSystemEvent,
        "__typeof__(((struct kvm_run *)0)->system_event)",
        [
            (event_type, "type", 0),
            (ndata, "ndata", 4),
            (data, "data", 8)
        ]
    );
    push_fields!(
        out,
        KvmExitEoi,
        "__typeof__(((struct kvm_run *)0)->eoi)",
        [(vector, "vector", 0)]
    );
    push_fields!(
        out,
        KvmSyncRegs,
        "struct kvm_sync_regs",
        [
            (regs, "regs", 0),
            (sregs, "sregs", 144),
            (events, "events", 456)
        ]
    );
    push_fields!(
        out,
        KvmIrqLevel,
        "struct kvm_irq_level",
        [(irq_or_status, "irq", 0), (level, "level", 4)]
    );
    push_fields!(
        out,
        KvmPicState,
        "struct kvm_pic_state",
        [
            (last_irr, "last_irr", 0),
            (irr, "irr", 1),
            (imr, "imr", 2),
            (isr, "isr", 3),
            (priority_add, "priority_add", 4),
            (irq_base, "irq_base", 5),
            (read_reg_select, "read_reg_select", 6),
            (poll, "poll", 7),
            (special_mask, "special_mask", 8),
            (init_state, "init_state", 9),
            (auto_eoi, "auto_eoi", 10),
            (rotate_on_auto_eoi, "rotate_on_auto_eoi", 11),
            (special_fully_nested_mode, "special_fully_nested_mode", 12),
            (init4, "init4", 13),
            (elcr, "elcr", 14),
            (elcr_mask, "elcr_mask", 15)
        ]
    );
    push_fields!(
        out,
        KvmIoapicState,
        "struct kvm_ioapic_state",
        [
            (base_address, "base_address", 0),
            (ioregsel, "ioregsel", 8),
            (id, "id", 12),
            (irr, "irr", 16),
            (redirtbl, "redirtbl", 24)
        ]
    );
    push_fields!(
        out,
        KvmIrqchip,
        "struct kvm_irqchip",
        [(chip_id, "chip_id", 0), (chip, "chip", 8)]
    );
    push_fields!(
        out,
        KvmLapicState,
        "struct kvm_lapic_state",
        [(regs, "regs", 0)]
    );
    push_fields!(
        out,
        KvmPitConfig,
        "struct kvm_pit_config",
        [(flags, "flags", 0)]
    );
    push_fields!(
        out,
        KvmPitChannelState,
        "struct kvm_pit_channel_state",
        [
            (count, "count", 0),
            (latched_count, "latched_count", 4),
            (count_latched, "count_latched", 6),
            (status_latched, "status_latched", 7),
            (status, "status", 8),
            (read_state, "read_state", 9),
            (write_state, "write_state", 10),
            (write_latch, "write_latch", 11),
            (rw_mode, "rw_mode", 12),
            (mode, "mode", 13),
            (bcd, "bcd", 14),
            (gate, "gate", 15),
            (count_load_time, "count_load_time", 16)
        ]
    );
    push_fields!(
        out,
        KvmPitState,
        "struct kvm_pit_state",
        [(channels, "channels", 0)]
    );
    push_fields!(
        out,
        KvmPitState2,
        "struct kvm_pit_state2",
        [(channels, "channels", 0), (flags, "flags", 72)]
    );
    push_fields!(
        out,
        KvmReinjectControl,
        "struct kvm_reinject_control",
        [(pit_reinject, "pit_reinject", 0)]
    );
    push_fields!(
        out,
        KvmIrqRoutingIrqchip,
        "struct kvm_irq_routing_irqchip",
        [(irqchip, "irqchip", 0), (pin, "pin", 4)]
    );
    push_fields!(
        out,
        KvmIrqRoutingMsi,
        "struct kvm_irq_routing_msi",
        [
            (address_lo, "address_lo", 0),
            (address_hi, "address_hi", 4),
            (data, "data", 8),
            (devid, "devid", 12)
        ]
    );
    push_fields!(
        out,
        KvmIrqRoutingEntry,
        "struct kvm_irq_routing_entry",
        [
            (gsi, "gsi", 0),
            (entry_type, "type", 4),
            (flags, "flags", 8),
            (payload, "u", 16)
        ]
    );
    push_fields!(
        out,
        KvmIrqRoutingHeader,
        "struct kvm_irq_routing",
        [(nr, "nr", 0), (flags, "flags", 4)]
    );
    push_fields!(
        out,
        KvmMsi,
        "struct kvm_msi",
        [
            (address_lo, "address_lo", 0),
            (address_hi, "address_hi", 4),
            (data, "data", 8),
            (flags, "flags", 12),
            (devid, "devid", 16)
        ]
    );
    push_fields!(
        out,
        KvmIoeventfd,
        "struct kvm_ioeventfd",
        [
            (datamatch, "datamatch", 0),
            (addr, "addr", 8),
            (len, "len", 16),
            (fd, "fd", 20),
            (flags, "flags", 24)
        ]
    );
    push_fields!(
        out,
        KvmIrqfd,
        "struct kvm_irqfd",
        [
            (fd, "fd", 0),
            (gsi, "gsi", 4),
            (flags, "flags", 8),
            (resamplefd, "resamplefd", 12)
        ]
    );
    push_fields!(
        out,
        KvmUserspaceMemoryRegion,
        "struct kvm_userspace_memory_region",
        [
            (slot, "slot", 0),
            (flags, "flags", 4),
            (guest_phys_addr, "guest_phys_addr", 8),
            (memory_size, "memory_size", 16),
            (userspace_addr, "userspace_addr", 24)
        ]
    );
    push_fields!(
        out,
        KvmDirtyLog,
        "struct kvm_dirty_log",
        [(slot, "slot", 0), (dirty_bitmap, "dirty_bitmap", 8)]
    );
    push_fields!(
        out,
        KvmCoalescedMmioZone,
        "struct kvm_coalesced_mmio_zone",
        [(addr, "addr", 0), (size, "size", 8), (pio, "pio", 12)]
    );
    push_fields!(
        out,
        KvmCoalescedMmio,
        "struct kvm_coalesced_mmio",
        [
            (phys_addr, "phys_addr", 0),
            (len, "len", 8),
            (pio, "pio", 12),
            (data, "data", 16)
        ]
    );
    push_fields!(
        out,
        KvmCoalescedMmioRingHeader,
        "struct kvm_coalesced_mmio_ring",
        [(first, "first", 0), (last, "last", 4)]
    );
    push_fields!(
        out,
        KvmRegs,
        "struct kvm_regs",
        [
            (rax, "rax", 0),
            (rbx, "rbx", 8),
            (rcx, "rcx", 16),
            (rdx, "rdx", 24),
            (rsi, "rsi", 32),
            (rdi, "rdi", 40),
            (rsp, "rsp", 48),
            (rbp, "rbp", 56),
            (r8, "r8", 64),
            (r9, "r9", 72),
            (r10, "r10", 80),
            (r11, "r11", 88),
            (r12, "r12", 96),
            (r13, "r13", 104),
            (r14, "r14", 112),
            (r15, "r15", 120),
            (rip, "rip", 128),
            (rflags, "rflags", 136)
        ]
    );
    push_fields!(
        out,
        KvmSegment,
        "struct kvm_segment",
        [
            (base, "base", 0),
            (limit, "limit", 8),
            (selector, "selector", 12),
            (segment_type, "type", 14),
            (present, "present", 15),
            (dpl, "dpl", 16),
            (db, "db", 17),
            (s, "s", 18),
            (l, "l", 19),
            (g, "g", 20),
            (avl, "avl", 21),
            (unusable, "unusable", 22)
        ]
    );
    push_fields!(
        out,
        KvmDtable,
        "struct kvm_dtable",
        [(base, "base", 0), (limit, "limit", 8)]
    );
    push_fields!(
        out,
        KvmSregs,
        "struct kvm_sregs",
        [
            (cs, "cs", 0),
            (ds, "ds", 24),
            (es, "es", 48),
            (fs, "fs", 72),
            (gs, "gs", 96),
            (ss, "ss", 120),
            (tr, "tr", 144),
            (ldt, "ldt", 168),
            (gdt, "gdt", 192),
            (idt, "idt", 208),
            (cr0, "cr0", 224),
            (cr2, "cr2", 232),
            (cr3, "cr3", 240),
            (cr4, "cr4", 248),
            (cr8, "cr8", 256),
            (efer, "efer", 264),
            (apic_base, "apic_base", 272),
            (interrupt_bitmap, "interrupt_bitmap", 280)
        ]
    );
    push_fields!(
        out,
        KvmFpu,
        "struct kvm_fpu",
        [
            (fpr, "fpr", 0),
            (fcw, "fcw", 128),
            (fsw, "fsw", 130),
            (ftwx, "ftwx", 132),
            (last_opcode, "last_opcode", 134),
            (last_ip, "last_ip", 136),
            (last_dp, "last_dp", 144),
            (xmm, "xmm", 152),
            (mxcsr, "mxcsr", 408)
        ]
    );
    push_fields!(out, KvmXsave, "struct kvm_xsave", [(region, "region", 0)]);
    push_fields!(
        out,
        KvmXcr,
        "struct kvm_xcr",
        [(xcr, "xcr", 0), (value, "value", 8)]
    );
    push_fields!(
        out,
        KvmXcrs,
        "struct kvm_xcrs",
        [
            (nr_xcrs, "nr_xcrs", 0),
            (flags, "flags", 4),
            (xcrs, "xcrs", 8)
        ]
    );
    push_fields!(
        out,
        KvmMsrEntry,
        "struct kvm_msr_entry",
        [(index, "index", 0), (data, "data", 8)]
    );
    push_fields!(out, KvmMsrsHeader, "struct kvm_msrs", [(nmsrs, "nmsrs", 0)]);
    push_fields!(
        out,
        KvmMsrListHeader,
        "struct kvm_msr_list",
        [(nmsrs, "nmsrs", 0)]
    );
    push_fields!(
        out,
        KvmCpuidEntry2,
        "struct kvm_cpuid_entry2",
        [
            (function, "function", 0),
            (index, "index", 4),
            (flags, "flags", 8),
            (eax, "eax", 12),
            (ebx, "ebx", 16),
            (ecx, "ecx", 20),
            (edx, "edx", 24)
        ]
    );
    push_fields!(
        out,
        KvmCpuid2Header,
        "struct kvm_cpuid2",
        [(nent, "nent", 0)]
    );
    push_fields!(
        out,
        KvmMpState,
        "struct kvm_mp_state",
        [(mp_state, "mp_state", 0)]
    );
    push_fields!(
        out,
        KvmVcpuExceptionState,
        "__typeof__(((struct kvm_vcpu_events *)0)->exception)",
        [
            (injected, "injected", 0),
            (nr, "nr", 1),
            (has_error_code, "has_error_code", 2),
            (pending, "pending", 3),
            (error_code, "error_code", 4)
        ]
    );
    push_fields!(
        out,
        KvmVcpuInterruptState,
        "__typeof__(((struct kvm_vcpu_events *)0)->interrupt)",
        [
            (injected, "injected", 0),
            (nr, "nr", 1),
            (soft, "soft", 2),
            (shadow, "shadow", 3)
        ]
    );
    push_fields!(
        out,
        KvmVcpuNmiState,
        "__typeof__(((struct kvm_vcpu_events *)0)->nmi)",
        [
            (injected, "injected", 0),
            (pending, "pending", 1),
            (masked, "masked", 2)
        ]
    );
    push_fields!(
        out,
        KvmVcpuSmiState,
        "__typeof__(((struct kvm_vcpu_events *)0)->smi)",
        [
            (smm, "smm", 0),
            (pending, "pending", 1),
            (smm_inside_nmi, "smm_inside_nmi", 2),
            (latched_init, "latched_init", 3)
        ]
    );
    push_fields!(
        out,
        KvmVcpuEvents,
        "struct kvm_vcpu_events",
        [
            (exception, "exception", 0),
            (interrupt, "interrupt", 8),
            (nmi, "nmi", 12),
            (sipi_vector, "sipi_vector", 16),
            (flags, "flags", 20),
            (smi, "smi", 24),
            (triple_fault_pending, "triple_fault.pending", 28),
            (exception_has_payload, "exception_has_payload", 55),
            (exception_payload, "exception_payload", 56)
        ]
    );
    push_fields!(
        out,
        KvmDebugregs,
        "struct kvm_debugregs",
        [
            (db, "db", 0),
            (dr6, "dr6", 32),
            (dr7, "dr7", 40),
            (flags, "flags", 48)
        ]
    );
    push_fields!(
        out,
        KvmGuestDebug,
        "struct kvm_guest_debug",
        [(control, "control", 0), (debugreg, "arch.debugreg", 8)]
    );
    push_fields!(
        out,
        KvmX86Mce,
        "struct kvm_x86_mce",
        [
            (status, "status", 0),
            (addr, "addr", 8),
            (misc, "misc", 16),
            (mcg_status, "mcg_status", 24),
            (bank, "bank", 32)
        ]
    );
    push_fields!(
        out,
        KvmClockData,
        "struct kvm_clock_data",
        [
            (clock, "clock", 0),
            (flags, "flags", 8),
            (realtime, "realtime", 16),
            (host_tsc, "host_tsc", 24)
        ]
    );
    push_fields!(
        out,
        KvmTranslation,
        "struct kvm_translation",
        [
            (linear_address, "linear_address", 0),
            (physical_address, "physical_address", 8),
            (valid, "valid", 16),
            (writeable, "writeable", 17),
            (usermode, "usermode", 18)
        ]
    );
    push_fields!(out, KvmInterrupt, "struct kvm_interrupt", [(irq, "irq", 0)]);
    push_fields!(
        out,
        KvmVapicAddr,
        "struct kvm_vapic_addr",
        [(vapic_addr, "vapic_addr", 0)]
    );
    push_fields!(
        out,
        KvmSignalMaskHeader,
        "struct kvm_signal_mask",
        [(len, "len", 0)]
    );
    push_fields!(
        out,
        KvmEnableCap,
        "struct kvm_enable_cap",
        [(cap, "cap", 0), (flags, "flags", 4), (args, "args", 8)]
    );

    // Composite inline union payload offsets inside `struct kvm_run`
    for (label, c_field, rust_off, expected_off) in [
        (
            "KvmRun.io.direction",
            "io.direction",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, direction),
            32,
        ),
        (
            "KvmRun.io.size",
            "io.size",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, size),
            33,
        ),
        (
            "KvmRun.io.port",
            "io.port",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, port),
            34,
        ),
        (
            "KvmRun.io.count",
            "io.count",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, count),
            36,
        ),
        (
            "KvmRun.io.data_offset",
            "io.data_offset",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, data_offset),
            40,
        ),
        (
            "KvmRun.mmio.phys_addr",
            "mmio.phys_addr",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, phys_addr),
            32,
        ),
        (
            "KvmRun.mmio.data",
            "mmio.data",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, data),
            40,
        ),
        (
            "KvmRun.mmio.len",
            "mmio.len",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, len),
            48,
        ),
        (
            "KvmRun.mmio.is_write",
            "mmio.is_write",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, is_write),
            52,
        ),
    ] {
        out.push(FieldSpec {
            label: label.to_string(),
            rust_struct: "KvmRun",
            rust_field: None,
            c_struct: "struct kvm_run",
            c_field,
            rust_offset: rust_off,
            expected_offset: expected_off,
        });
    }
    out
}

/// Writes an uncaptured diagnostic line directly to stderr so `cargo xtask test`
/// (`Workspace / std tests`) records observable C11 probe status in CI logs
/// even when `libtest` captures standard `println!` / `eprintln!` macros.
fn emit_uncaptured_probe_log(line: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{line}");
    let _ = stderr.flush();
}

/// Returns `(c_macro_name, rust_value, expected_frozen_value)` for all 137
/// non-`ioctl` scalar UAPI constants exported by `kvm-uapi` that come verbatim
/// from upstream `<linux/kvm.h>` and `<asm/kvm.h>`.
fn all_uapi_constants() -> Vec<(&'static str, u64, u64)> {
    vec![
        // ioctl.rs magic byte (1)
        ("KVMIO", KVMIO as u64, 0xAE),
        // caps.rs top-level upstream UAPI constants (4)
        ("KVM_API_VERSION", KVM_API_VERSION as u64, 12),
        ("KVM_PIO_PAGE_OFFSET", KVM_PIO_PAGE_OFFSET as u64, 1),
        (
            "KVM_COALESCED_MMIO_PAGE_OFFSET",
            KVM_COALESCED_MMIO_PAGE_OFFSET as u64,
            2,
        ),
        ("KVM_NR_INTERRUPTS", KVM_NR_INTERRUPTS as u64, 256),
        // caps.rs KVM_CAP_* identifiers (58)
        ("KVM_CAP_IRQCHIP", KVM_CAP_IRQCHIP as u64, 0),
        ("KVM_CAP_HLT", KVM_CAP_HLT as u64, 1),
        (
            "KVM_CAP_MMU_SHADOW_CACHE_CONTROL",
            KVM_CAP_MMU_SHADOW_CACHE_CONTROL as u64,
            2,
        ),
        ("KVM_CAP_USER_MEMORY", KVM_CAP_USER_MEMORY as u64, 3),
        ("KVM_CAP_SET_TSS_ADDR", KVM_CAP_SET_TSS_ADDR as u64, 4),
        ("KVM_CAP_VAPIC", KVM_CAP_VAPIC as u64, 6),
        ("KVM_CAP_EXT_CPUID", KVM_CAP_EXT_CPUID as u64, 7),
        ("KVM_CAP_CLOCKSOURCE", KVM_CAP_CLOCKSOURCE as u64, 8),
        ("KVM_CAP_NR_VCPUS", KVM_CAP_NR_VCPUS as u64, 9),
        ("KVM_CAP_NR_MEMSLOTS", KVM_CAP_NR_MEMSLOTS as u64, 10),
        ("KVM_CAP_PIT", KVM_CAP_PIT as u64, 11),
        ("KVM_CAP_NOP_IO_DELAY", KVM_CAP_NOP_IO_DELAY as u64, 12),
        ("KVM_CAP_MP_STATE", KVM_CAP_MP_STATE as u64, 14),
        ("KVM_CAP_COALESCED_MMIO", KVM_CAP_COALESCED_MMIO as u64, 15),
        ("KVM_CAP_SYNC_MMU", KVM_CAP_SYNC_MMU as u64, 16),
        (
            "KVM_CAP_DESTROY_MEMORY_REGION_WORKS",
            KVM_CAP_DESTROY_MEMORY_REGION_WORKS as u64,
            21,
        ),
        ("KVM_CAP_USER_NMI", KVM_CAP_USER_NMI as u64, 22),
        (
            "KVM_CAP_SET_GUEST_DEBUG",
            KVM_CAP_SET_GUEST_DEBUG as u64,
            23,
        ),
        (
            "KVM_CAP_REINJECT_CONTROL",
            KVM_CAP_REINJECT_CONTROL as u64,
            24,
        ),
        ("KVM_CAP_IRQ_ROUTING", KVM_CAP_IRQ_ROUTING as u64, 25),
        (
            "KVM_CAP_IRQ_INJECT_STATUS",
            KVM_CAP_IRQ_INJECT_STATUS as u64,
            26,
        ),
        (
            "KVM_CAP_JOIN_MEMORY_REGIONS_WORKS",
            KVM_CAP_JOIN_MEMORY_REGIONS_WORKS as u64,
            30,
        ),
        ("KVM_CAP_MCE", KVM_CAP_MCE as u64, 31),
        ("KVM_CAP_IRQFD", KVM_CAP_IRQFD as u64, 32),
        ("KVM_CAP_PIT2", KVM_CAP_PIT2 as u64, 33),
        (
            "KVM_CAP_SET_BOOT_CPU_ID",
            KVM_CAP_SET_BOOT_CPU_ID as u64,
            34,
        ),
        ("KVM_CAP_PIT_STATE2", KVM_CAP_PIT_STATE2 as u64, 35),
        ("KVM_CAP_IOEVENTFD", KVM_CAP_IOEVENTFD as u64, 36),
        (
            "KVM_CAP_SET_IDENTITY_MAP_ADDR",
            KVM_CAP_SET_IDENTITY_MAP_ADDR as u64,
            37,
        ),
        ("KVM_CAP_ADJUST_CLOCK", KVM_CAP_ADJUST_CLOCK as u64, 39),
        (
            "KVM_CAP_INTERNAL_ERROR_DATA",
            KVM_CAP_INTERNAL_ERROR_DATA as u64,
            40,
        ),
        ("KVM_CAP_VCPU_EVENTS", KVM_CAP_VCPU_EVENTS as u64, 41),
        ("KVM_CAP_INTR_SHADOW", KVM_CAP_INTR_SHADOW as u64, 49),
        ("KVM_CAP_DEBUGREGS", KVM_CAP_DEBUGREGS as u64, 50),
        (
            "KVM_CAP_X86_ROBUST_SINGLESTEP",
            KVM_CAP_X86_ROBUST_SINGLESTEP as u64,
            51,
        ),
        ("KVM_CAP_ENABLE_CAP", KVM_CAP_ENABLE_CAP as u64, 54),
        ("KVM_CAP_XSAVE", KVM_CAP_XSAVE as u64, 55),
        ("KVM_CAP_XCRS", KVM_CAP_XCRS as u64, 56),
        ("KVM_CAP_TSC_CONTROL", KVM_CAP_TSC_CONTROL as u64, 60),
        ("KVM_CAP_GET_TSC_KHZ", KVM_CAP_GET_TSC_KHZ as u64, 61),
        ("KVM_CAP_MAX_VCPUS", KVM_CAP_MAX_VCPUS as u64, 66),
        (
            "KVM_CAP_TSC_DEADLINE_TIMER",
            KVM_CAP_TSC_DEADLINE_TIMER as u64,
            72,
        ),
        ("KVM_CAP_SYNC_REGS", KVM_CAP_SYNC_REGS as u64, 74),
        ("KVM_CAP_PCI_2_3", KVM_CAP_PCI_2_3 as u64, 75),
        ("KVM_CAP_KVMCLOCK_CTRL", KVM_CAP_KVMCLOCK_CTRL as u64, 76),
        ("KVM_CAP_SIGNAL_MSI", KVM_CAP_SIGNAL_MSI as u64, 77),
        ("KVM_CAP_READONLY_MEM", KVM_CAP_READONLY_MEM as u64, 81),
        ("KVM_CAP_IRQFD_RESAMPLE", KVM_CAP_IRQFD_RESAMPLE as u64, 82),
        ("KVM_CAP_EXT_EMUL_CPUID", KVM_CAP_EXT_EMUL_CPUID as u64, 95),
        (
            "KVM_CAP_IOAPIC_POLARITY_IGNORED",
            KVM_CAP_IOAPIC_POLARITY_IGNORED as u64,
            97,
        ),
        ("KVM_CAP_ENABLE_CAP_VM", KVM_CAP_ENABLE_CAP_VM as u64, 98),
        (
            "KVM_CAP_IOEVENTFD_NO_LENGTH",
            KVM_CAP_IOEVENTFD_NO_LENGTH as u64,
            100,
        ),
        (
            "KVM_CAP_CHECK_EXTENSION_VM",
            KVM_CAP_CHECK_EXTENSION_VM as u64,
            105,
        ),
        (
            "KVM_CAP_IOEVENTFD_ANY_LENGTH",
            KVM_CAP_IOEVENTFD_ANY_LENGTH as u64,
            122,
        ),
        ("KVM_CAP_MAX_VCPU_ID", KVM_CAP_MAX_VCPU_ID as u64, 128),
        ("KVM_CAP_IMMEDIATE_EXIT", KVM_CAP_IMMEDIATE_EXIT as u64, 136),
        (
            "KVM_CAP_GET_MSR_FEATURES",
            KVM_CAP_GET_MSR_FEATURES as u64,
            153,
        ),
        (
            "KVM_CAP_EXCEPTION_PAYLOAD",
            KVM_CAP_EXCEPTION_PAYLOAD as u64,
            164,
        ),
        // run.rs exit reasons, PIO directions, internal errors, system events, sync_regs (30)
        ("KVM_EXIT_UNKNOWN", KVM_EXIT_UNKNOWN as u64, 0),
        ("KVM_EXIT_EXCEPTION", KVM_EXIT_EXCEPTION as u64, 1),
        ("KVM_EXIT_IO", KVM_EXIT_IO as u64, 2),
        ("KVM_EXIT_HYPERCALL", KVM_EXIT_HYPERCALL as u64, 3),
        ("KVM_EXIT_DEBUG", KVM_EXIT_DEBUG as u64, 4),
        ("KVM_EXIT_HLT", KVM_EXIT_HLT as u64, 5),
        ("KVM_EXIT_MMIO", KVM_EXIT_MMIO as u64, 6),
        (
            "KVM_EXIT_IRQ_WINDOW_OPEN",
            KVM_EXIT_IRQ_WINDOW_OPEN as u64,
            7,
        ),
        ("KVM_EXIT_SHUTDOWN", KVM_EXIT_SHUTDOWN as u64, 8),
        ("KVM_EXIT_FAIL_ENTRY", KVM_EXIT_FAIL_ENTRY as u64, 9),
        ("KVM_EXIT_INTR", KVM_EXIT_INTR as u64, 10),
        ("KVM_EXIT_SET_TPR", KVM_EXIT_SET_TPR as u64, 11),
        ("KVM_EXIT_TPR_ACCESS", KVM_EXIT_TPR_ACCESS as u64, 12),
        ("KVM_EXIT_NMI", KVM_EXIT_NMI as u64, 16),
        (
            "KVM_EXIT_INTERNAL_ERROR",
            KVM_EXIT_INTERNAL_ERROR as u64,
            17,
        ),
        ("KVM_EXIT_SYSTEM_EVENT", KVM_EXIT_SYSTEM_EVENT as u64, 24),
        ("KVM_EXIT_IOAPIC_EOI", KVM_EXIT_IOAPIC_EOI as u64, 26),
        ("KVM_EXIT_IO_IN", KVM_EXIT_IO_IN as u64, 0),
        ("KVM_EXIT_IO_OUT", KVM_EXIT_IO_OUT as u64, 1),
        (
            "KVM_INTERNAL_ERROR_EMULATION",
            KVM_INTERNAL_ERROR_EMULATION as u64,
            1,
        ),
        (
            "KVM_INTERNAL_ERROR_SIMUL_EX",
            KVM_INTERNAL_ERROR_SIMUL_EX as u64,
            2,
        ),
        (
            "KVM_INTERNAL_ERROR_DELIVERY_EV",
            KVM_INTERNAL_ERROR_DELIVERY_EV as u64,
            3,
        ),
        (
            "KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON",
            KVM_INTERNAL_ERROR_UNEXPECTED_EXIT_REASON as u64,
            4,
        ),
        (
            "KVM_SYSTEM_EVENT_SHUTDOWN",
            KVM_SYSTEM_EVENT_SHUTDOWN as u64,
            1,
        ),
        ("KVM_SYSTEM_EVENT_RESET", KVM_SYSTEM_EVENT_RESET as u64, 2),
        ("KVM_SYSTEM_EVENT_CRASH", KVM_SYSTEM_EVENT_CRASH as u64, 3),
        ("KVM_SYNC_X86_REGS", KVM_SYNC_X86_REGS as u64, 1 << 0),
        ("KVM_SYNC_X86_SREGS", KVM_SYNC_X86_SREGS as u64, 1 << 1),
        ("KVM_SYNC_X86_EVENTS", KVM_SYNC_X86_EVENTS as u64, 1 << 2),
        (
            "KVM_SYNC_X86_VALID_FIELDS",
            KVM_SYNC_X86_VALID_FIELDS as u64,
            0x7,
        ),
        // irq.rs irqchip, PIT, routing, MSI, ioeventfd, irqfd constants (19)
        ("KVM_IRQCHIP_PIC_MASTER", KVM_IRQCHIP_PIC_MASTER as u64, 0),
        ("KVM_IRQCHIP_PIC_SLAVE", KVM_IRQCHIP_PIC_SLAVE as u64, 1),
        ("KVM_IRQCHIP_IOAPIC", KVM_IRQCHIP_IOAPIC as u64, 2),
        ("KVM_NR_IRQCHIPS", KVM_NR_IRQCHIPS as u64, 3),
        ("KVM_IOAPIC_NUM_PINS", KVM_IOAPIC_NUM_PINS as u64, 24),
        ("KVM_APIC_REG_SIZE", KVM_APIC_REG_SIZE as u64, 0x400),
        ("KVM_PIT_SPEAKER_DUMMY", KVM_PIT_SPEAKER_DUMMY as u64, 1),
        (
            "KVM_PIT_FLAGS_HPET_LEGACY",
            KVM_PIT_FLAGS_HPET_LEGACY as u64,
            1 << 0,
        ),
        (
            "KVM_PIT_FLAGS_SPEAKER_DATA_ON",
            KVM_PIT_FLAGS_SPEAKER_DATA_ON as u64,
            1 << 1,
        ),
        ("KVM_IRQ_ROUTING_IRQCHIP", KVM_IRQ_ROUTING_IRQCHIP as u64, 1),
        ("KVM_IRQ_ROUTING_MSI", KVM_IRQ_ROUTING_MSI as u64, 2),
        ("KVM_MSI_VALID_DEVID", KVM_MSI_VALID_DEVID as u64, 1 << 0),
        (
            "KVM_IOEVENTFD_FLAG_DATAMATCH",
            KVM_IOEVENTFD_FLAG_DATAMATCH as u64,
            1 << 0,
        ),
        (
            "KVM_IOEVENTFD_FLAG_PIO",
            KVM_IOEVENTFD_FLAG_PIO as u64,
            1 << 1,
        ),
        (
            "KVM_IOEVENTFD_FLAG_DEASSIGN",
            KVM_IOEVENTFD_FLAG_DEASSIGN as u64,
            1 << 2,
        ),
        (
            "KVM_IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY",
            KVM_IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY as u64,
            1 << 3,
        ),
        (
            "KVM_IOEVENTFD_VALID_FLAG_MASK",
            KVM_IOEVENTFD_VALID_FLAG_MASK as u64,
            0x1f,
        ),
        (
            "KVM_IRQFD_FLAG_DEASSIGN",
            KVM_IRQFD_FLAG_DEASSIGN as u64,
            1 << 0,
        ),
        (
            "KVM_IRQFD_FLAG_RESAMPLE",
            KVM_IRQFD_FLAG_RESAMPLE as u64,
            1 << 1,
        ),
        // x86.rs memory, coalesced MMIO, XCRS, CPUID, MP, events, guestdbg, clock (25)
        (
            "KVM_MEM_LOG_DIRTY_PAGES",
            KVM_MEM_LOG_DIRTY_PAGES as u64,
            1 << 0,
        ),
        ("KVM_MEM_READONLY", KVM_MEM_READONLY as u64, 1 << 1),
        ("KVM_COALESCED_MMIO_MAX", KVM_COALESCED_MMIO_MAX as u64, 170),
        ("KVM_MAX_XCRS", KVM_MAX_XCRS as u64, 16),
        (
            "KVM_CPUID_FLAG_SIGNIFCANT_INDEX",
            KVM_CPUID_FLAG_SIGNIFCANT_INDEX as u64,
            1 << 0,
        ),
        (
            "KVM_CPUID_FLAG_STATEFUL_FUNC",
            KVM_CPUID_FLAG_STATEFUL_FUNC as u64,
            1 << 1,
        ),
        (
            "KVM_CPUID_FLAG_STATE_READ_NEXT",
            KVM_CPUID_FLAG_STATE_READ_NEXT as u64,
            1 << 2,
        ),
        ("KVM_MP_STATE_RUNNABLE", KVM_MP_STATE_RUNNABLE as u64, 0),
        (
            "KVM_MP_STATE_UNINITIALIZED",
            KVM_MP_STATE_UNINITIALIZED as u64,
            1,
        ),
        (
            "KVM_MP_STATE_INIT_RECEIVED",
            KVM_MP_STATE_INIT_RECEIVED as u64,
            2,
        ),
        ("KVM_MP_STATE_HALTED", KVM_MP_STATE_HALTED as u64, 3),
        (
            "KVM_MP_STATE_SIPI_RECEIVED",
            KVM_MP_STATE_SIPI_RECEIVED as u64,
            4,
        ),
        (
            "KVM_VCPUEVENT_VALID_NMI_PENDING",
            KVM_VCPUEVENT_VALID_NMI_PENDING as u64,
            1 << 0,
        ),
        (
            "KVM_VCPUEVENT_VALID_SIPI_VECTOR",
            KVM_VCPUEVENT_VALID_SIPI_VECTOR as u64,
            1 << 1,
        ),
        (
            "KVM_VCPUEVENT_VALID_SHADOW",
            KVM_VCPUEVENT_VALID_SHADOW as u64,
            1 << 2,
        ),
        (
            "KVM_VCPUEVENT_VALID_SMM",
            KVM_VCPUEVENT_VALID_SMM as u64,
            1 << 3,
        ),
        (
            "KVM_VCPUEVENT_VALID_PAYLOAD",
            KVM_VCPUEVENT_VALID_PAYLOAD as u64,
            1 << 4,
        ),
        (
            "KVM_VCPUEVENT_VALID_TRIPLE_FAULT",
            KVM_VCPUEVENT_VALID_TRIPLE_FAULT as u64,
            1 << 5,
        ),
        (
            "KVM_X86_SHADOW_INT_MOV_SS",
            KVM_X86_SHADOW_INT_MOV_SS as u64,
            0x01,
        ),
        (
            "KVM_X86_SHADOW_INT_STI",
            KVM_X86_SHADOW_INT_STI as u64,
            0x02,
        ),
        (
            "KVM_GUESTDBG_ENABLE",
            KVM_GUESTDBG_ENABLE as u64,
            0x0000_0001,
        ),
        (
            "KVM_GUESTDBG_SINGLESTEP",
            KVM_GUESTDBG_SINGLESTEP as u64,
            0x0000_0002,
        ),
        (
            "KVM_GUESTDBG_USE_SW_BP",
            KVM_GUESTDBG_USE_SW_BP as u64,
            0x0001_0000,
        ),
        (
            "KVM_GUESTDBG_USE_HW_BP",
            KVM_GUESTDBG_USE_HW_BP as u64,
            0x0002_0000,
        ),
        ("KVM_CLOCK_TSC_STABLE", KVM_CLOCK_TSC_STABLE as u64, 2),
    ]
}

/// Returns `(rust_const_name, optional_linux_major_h_macro, rust_value, expected_value)`
/// for the two project-named `/dev/kvm` character-device convenience constants
/// that are not exported by `include/uapi/linux/kvm.h`.
///
/// - `KVM_DEV_MAJOR` aliases `MISC_MAJOR` (`10`) from `include/uapi/linux/major.h`
///   and is checked against `<linux/major.h>` by the live C11 probe.
/// - `KVM_DEV_MINOR` aliases `KVM_MINOR` (`232`) from kernel-internal
///   `include/linux/miscdevice.h` and `Documentation/admin-guide/devices.txt`.
fn derived_device_node_constants() -> Vec<(&'static str, Option<&'static str>, u64, u64)> {
    vec![
        (
            "KVM_DEV_MAJOR",
            Some("MISC_MAJOR"),
            KVM_DEV_MAJOR as u64,
            10,
        ),
        ("KVM_DEV_MINOR", None, KVM_DEV_MINOR as u64, 232),
    ]
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("kvm-uapi-abi-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create exclusive temp dir for kvm-uapi probe");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn frozen_lp64_wire_contract_and_intra_scope_uniqueness() {
    let ioctls = all_ioctls();
    assert_eq!(ioctls.len(), 70);
    let mut seen_per_scope: BTreeMap<IoctlScope, BTreeSet<u32>> = BTreeMap::new();
    for (scope, name, actual, expected) in &ioctls {
        assert_eq!(
            actual, expected,
            "ioctl {name} drifted from frozen Linux x86_64 LP64 value"
        );
        assert!(
            seen_per_scope.entry(*scope).or_default().insert(*actual),
            "duplicate 32-bit ioctl {actual:#010x} ({name}) within scope {scope:?}"
        );
    }

    let structs = all_structs();
    assert_eq!(structs.len(), 60);
    for s in &structs {
        assert_eq!(
            s.rust_size, s.expected_size,
            "struct {} size mismatch",
            s.name
        );
        assert_eq!(
            s.rust_align, s.expected_align,
            "struct {} alignment mismatch",
            s.name
        );
    }

    let offsets = all_field_offsets();
    assert_eq!(offsets.len(), 262);
    for spec in &offsets {
        assert_eq!(
            spec.rust_offset, spec.expected_offset,
            "field offset {} mismatch",
            spec.label
        );
    }

    let uapi_consts = all_uapi_constants();
    assert_eq!(uapi_consts.len(), 137);
    for (name, actual, expected) in &uapi_consts {
        assert_eq!(
            actual, expected,
            "UAPI constant {name} drifted from frozen Linux v6.12 x86_64 value"
        );
    }

    let derived_consts = derived_device_node_constants();
    assert_eq!(derived_consts.len(), 2);
    for (name, _, actual, expected) in &derived_consts {
        assert_eq!(
            actual, expected,
            "derived device-node constant {name} drifted from assigned Linux misc number"
        );
    }

    // Exhaustiveness guard: every `pub struct`, every public semantic struct
    // field, and every `pub const` across all `src/*.rs` modules must appear in
    // the verification tables above, with zero duplicates or stale entries.
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let covered_structs: BTreeSet<String> = structs.iter().map(|s| s.name.to_string()).collect();
    assert_eq!(covered_structs.len(), structs.len());

    let covered_fields: BTreeSet<(String, String)> = offsets
        .iter()
        .filter_map(|f| {
            f.rust_field
                .map(|fld| (f.rust_struct.to_string(), fld.to_string()))
        })
        .collect();
    assert_eq!(covered_fields.len(), 253);

    let mut covered_consts: BTreeSet<String> = BTreeSet::new();
    for (_, name, ..) in &ioctls {
        assert!(
            covered_consts.insert((*name).to_string()),
            "duplicate ioctl entry `{name}` in verification table"
        );
    }
    for (name, ..) in &uapi_consts {
        assert!(
            covered_consts.insert((*name).to_string()),
            "duplicate UAPI constant `{name}` across verification tables"
        );
    }
    for (name, ..) in &derived_consts {
        assert!(
            covered_consts.insert((*name).to_string()),
            "duplicate derived constant `{name}` across verification tables"
        );
    }

    let audited_padding_names: BTreeSet<&str> = [
        "pad", "pad0", "pad1", "pad2", "padding", "padding1", "reserved",
    ]
    .into_iter()
    .collect();

    let mut discovered_structs: BTreeSet<String> = BTreeSet::new();
    let mut discovered_fields: BTreeSet<(String, String)> = BTreeSet::new();
    let mut discovered_consts: BTreeSet<String> = BTreeSet::new();
    for entry in fs::read_dir(&src_dir).expect("list kvm-uapi src directory") {
        let path = entry.expect("read src dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let file = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<unknown>");
        let text = fs::read_to_string(&path).expect("read kvm-uapi source file");
        let mut active_struct: Option<String> = None;
        for line in text.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("pub struct ") {
                let name = rest
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                assert!(
                    covered_structs.contains(name),
                    "public struct `{name}` in `{file}` is missing from linux_header_abi.rs"
                );
                discovered_structs.insert(name.to_string());
                active_struct = Some(name.to_string());
            } else if active_struct.is_some() && trimmed.starts_with('}') {
                active_struct = None;
            } else if let Some(struct_name) = active_struct.as_deref()
                && let Some(rest) = trimmed.strip_prefix("pub ")
                && let Some((raw_field, raw_ty)) = rest.split_once(':')
            {
                let field = raw_field.trim();
                let ty = raw_ty.trim().trim_end_matches(',');
                if audited_padding_names.contains(field) {
                    let is_primitive_pad = matches!(ty, "u8" | "u16" | "u32" | "u64")
                        || (ty.starts_with('[')
                            && (ty.contains("u8;")
                                || ty.contains("u16;")
                                || ty.contains("u32;")
                                || ty.contains("u64;")));
                    assert!(
                        is_primitive_pad,
                        "padding field `{struct_name}.{field}` in `{file}` has non-padding type \
                         `{ty}`"
                    );
                } else {
                    let key = (struct_name.to_string(), field.to_string());
                    assert!(
                        covered_fields.contains(&key),
                        "public semantic field `{struct_name}.{field}` in `{file}` is missing \
                         from linux_header_abi.rs"
                    );
                    discovered_fields.insert(key);
                }
            } else if let Some(rest) = trimmed.strip_prefix("pub const ")
                && !rest.starts_with("fn ")
            {
                let name = rest.split(':').next().unwrap_or("").trim();
                assert!(
                    covered_consts.contains(name),
                    "public constant `{name}` in `{file}` is missing from linux_header_abi.rs"
                );
                discovered_consts.insert(name.to_string());
            }
        }
    }

    assert_eq!(
        discovered_structs, covered_structs,
        "stale struct entries remain in linux_header_abi.rs"
    );
    assert_eq!(
        discovered_fields, covered_fields,
        "stale semantic field entries remain in linux_header_abi.rs"
    );
    assert_eq!(
        discovered_consts, covered_consts,
        "stale constant entries remain in linux_header_abi.rs"
    );
}

#[test]
fn matches_host_linux_kvm_headers() {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        emit_uncaptured_probe_log(&format!(
            "KVM_UAPI_LINUX_HEADER_PROBE_SKIPPED: reason=non-x86_64-linux-host target_os={} \
             target_arch={}",
            env::consts::OS,
            env::consts::ARCH
        ));
        return;
    }

    // Delegate Linux UAPI header discovery (`<linux/kvm.h>`, `<linux/major.h>`,
    // `<linux/version.h>`) directly to the host C compiler rather than pre-checking
    // `/usr/include/...` on the filesystem, so non-FHS environments (Nix, custom
    // `--sysroot`, `CPATH`, `C_INCLUDE_PATH`, `CPPFLAGS`, or `CFLAGS`) work while
    // missing headers still fail compilation deterministically. Note that `CC`,
    // `HOST_CC`, `CPPFLAGS`, and `CFLAGS` are tokenized with `split_whitespace`
    // and do not parse shell-quoted paths containing spaces.
    let (cc_bin, cc_extra_args) = ["CC", "HOST_CC"]
        .into_iter()
        .filter_map(|k| env::var(k).ok())
        .chain(["cc", "clang", "gcc"].into_iter().map(String::from))
        .find_map(|raw| {
            let mut parts = raw.split_whitespace().map(String::from);
            let bin = parts.next()?;
            let extra: Vec<String> = parts.collect();
            Command::new(&bin)
                .args(&extra)
                .arg("--version")
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|_| (bin, extra))
        })
        .unwrap_or_else(|| {
            panic!(
                "x86_64 Linux host is missing a working C compiler (`CC`, `HOST_CC`, `cc`, \
                 `clang`, or `gcc`); kvm-uapi does not allow silent header-probe skips on x86_64 \
                 Linux"
            )
        });
    let env_flags: Vec<String> = ["CPPFLAGS", "CFLAGS"]
        .into_iter()
        .filter_map(|k| env::var(k).ok())
        .flat_map(|v| v.split_whitespace().map(String::from).collect::<Vec<_>>())
        .collect();

    let ioctls = all_ioctls();
    let structs = all_structs();
    let offsets = all_field_offsets();
    let uapi_consts = all_uapi_constants();
    let derived_consts = derived_device_node_constants();

    let mut c_src = String::from(
        "#include <linux/kvm.h>\n#include <linux/major.h>\n#include <linux/version.h>\n#include \
         <stddef.h>\n#include <stdio.h>\n_Static_assert(LINUX_VERSION_CODE >= KERNEL_VERSION(5, \
         19, 0), \"kvm-uapi live C11 header probe requires Linux UAPI headers >= 5.19 (reference \
         tag v6.12)\");\n#ifndef PAGE_SIZE\n#define PAGE_SIZE 4096UL\n#endif\nint main(void) {\n    \
         printf(\"version:major=%u\\nversion:patchlevel=%u\\nversion:sublevel=%u\\n\", \
         (unsigned)(LINUX_VERSION_MAJOR), (unsigned)(LINUX_VERSION_PATCHLEVEL), \
         (unsigned)(LINUX_VERSION_SUBLEVEL));\n",
    );

    for (_, name, ..) in &ioctls {
        c_src.push_str(&format!(
            "    printf(\"ioctl:{name}=%lu\\n\", (unsigned long)({name}));\n"
        ));
    }
    for s in &structs {
        c_src.push_str(&format!(
            "    printf(\"size:{}=%zu\\nalign:{}=%zu\\n\", sizeof({}), _Alignof({}));\n",
            s.name, s.name, s.c_type, s.c_type
        ));
    }
    for spec in &offsets {
        c_src.push_str(&format!(
            "    printf(\"offset:{}=%zu\\n\", offsetof({}, {}));\n",
            spec.label, spec.c_struct, spec.c_field
        ));
    }
    for (name, ..) in &uapi_consts {
        c_src.push_str(&format!(
            "    printf(\"const:{name}=%llu\\n\", (unsigned long long)({name}));\n"
        ));
    }
    for (rust_name, maybe_c_macro, ..) in &derived_consts {
        if let Some(c_macro) = maybe_c_macro {
            c_src.push_str(&format!(
                "    printf(\"derived:{rust_name}=%llu\\n\", (unsigned long long)({c_macro}));\n"
            ));
        }
    }
    c_src.push_str("    return 0;\n}\n");

    let tmp = TempDirGuard::new();
    let src_path = tmp.path().join("probe.c");
    let bin_path = tmp.path().join("probe");
    fs::write(&src_path, c_src).expect("write C probe source");

    let compile = Command::new(&cc_bin)
        .args(&cc_extra_args)
        .args(&env_flags)
        .args(["-std=gnu11", "-Wall", "-Wextra", "-Werror"])
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("invoke host C compiler for kvm-uapi header probe");
    assert!(
        compile.status.success(),
        "failed to compile <linux/kvm.h> probe with `{cc_bin}` (ensure Linux UAPI headers >= 5.19 \
         are visible to the compiler's include path or configured sysroot):\nstdout: {}\nstderr: \
         {}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin_path)
        .output()
        .expect("execute compiled <linux/kvm.h> probe");
    assert!(run.status.success(), "C probe exited with non-zero status");

    let mut observed: BTreeMap<String, u64> = BTreeMap::new();
    for line in String::from_utf8_lossy(&run.stdout).lines() {
        let (k, v) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("malformed probe output line: {line}"));
        let parsed: u64 = v
            .parse()
            .unwrap_or_else(|e| panic!("invalid integer in probe line {line}: {e}"));
        observed.insert(k.to_string(), parsed);
    }

    for (_, name, rust_val, _) in &ioctls {
        let key = format!("ioctl:{name}");
        assert_eq!(
            observed.get(&key).copied(),
            Some(*rust_val as u64),
            "Linux header mismatch for {key}"
        );
    }
    for s in &structs {
        let sz_key = format!("size:{}", s.name);
        let al_key = format!("align:{}", s.name);
        assert_eq!(
            observed.get(&sz_key).copied(),
            Some(s.rust_size as u64),
            "Linux header mismatch for {sz_key}"
        );
        assert_eq!(
            observed.get(&al_key).copied(),
            Some(s.rust_align as u64),
            "Linux header mismatch for {al_key}"
        );
    }
    for spec in &offsets {
        let key = format!("offset:{}", spec.label);
        assert_eq!(
            observed.get(&key).copied(),
            Some(spec.rust_offset as u64),
            "Linux header mismatch for {key}"
        );
    }
    for (name, rust_val, _) in &uapi_consts {
        let key = format!("const:{name}");
        assert_eq!(
            observed.get(&key).copied(),
            Some(*rust_val),
            "Linux header mismatch for {key}"
        );
    }
    let mut verified_major_consts = 0usize;
    for (rust_name, maybe_c_macro, rust_val, _) in &derived_consts {
        if maybe_c_macro.is_some() {
            let key = format!("derived:{rust_name}");
            assert_eq!(
                observed.get(&key).copied(),
                Some(*rust_val),
                "Linux <linux/major.h> mismatch for {key}"
            );
            verified_major_consts += 1;
        }
    }

    let ver_major = observed.get("version:major").copied().unwrap_or(0);
    let ver_patch = observed.get("version:patchlevel").copied().unwrap_or(0);
    let ver_sub = observed.get("version:sublevel").copied().unwrap_or(0);
    emit_uncaptured_probe_log(&format!(
        "KVM_UAPI_LINUX_HEADER_PROBE_OK: compiler={cc_bin} \
         linux_headers={ver_major}.{ver_patch}.{ver_sub} ioctls={} structs={} offsets={} \
         uapi_consts={} major_consts={verified_major_consts}",
        ioctls.len(),
        structs.len(),
        offsets.len(),
        uapi_consts.len(),
    ));
}
