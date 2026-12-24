// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
//! Authoritative ABI verification for `kvm-uapi` against frozen Linux x86_64
//! LP64 wire values and, when available on the host, live `<linux/kvm.h>` /
//! `<asm/kvm.h>` system headers compiled via a C11 probe.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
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

/// Returns `(label, c_struct, c_field, rust_offset, expected_offset)` for critical
/// ABI fields, including every `kvm_run` / `RunArea` offset shared with userspace.
fn all_field_offsets() -> Vec<(&'static str, &'static str, &'static str, usize, usize)> {
    vec![
        (
            "KvmRun.request_interrupt_window",
            "struct kvm_run",
            "request_interrupt_window",
            offset_of!(KvmRun, request_interrupt_window),
            0,
        ),
        (
            "KvmRun.immediate_exit",
            "struct kvm_run",
            "immediate_exit",
            offset_of!(KvmRun, immediate_exit),
            1,
        ),
        (
            "KvmRun.exit_reason",
            "struct kvm_run",
            "exit_reason",
            offset_of!(KvmRun, exit_reason),
            8,
        ),
        (
            "KvmRun.ready_for_interrupt_injection",
            "struct kvm_run",
            "ready_for_interrupt_injection",
            offset_of!(KvmRun, ready_for_interrupt_injection),
            12,
        ),
        (
            "KvmRun.if_flag",
            "struct kvm_run",
            "if_flag",
            offset_of!(KvmRun, if_flag),
            13,
        ),
        (
            "KvmRun.flags",
            "struct kvm_run",
            "flags",
            offset_of!(KvmRun, flags),
            14,
        ),
        (
            "KvmRun.cr8",
            "struct kvm_run",
            "cr8",
            offset_of!(KvmRun, cr8),
            16,
        ),
        (
            "KvmRun.apic_base",
            "struct kvm_run",
            "apic_base",
            offset_of!(KvmRun, apic_base),
            24,
        ),
        (
            "KvmRun.io.direction",
            "struct kvm_run",
            "io.direction",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, direction),
            32,
        ),
        (
            "KvmRun.io.size",
            "struct kvm_run",
            "io.size",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, size),
            33,
        ),
        (
            "KvmRun.io.port",
            "struct kvm_run",
            "io.port",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, port),
            34,
        ),
        (
            "KvmRun.io.count",
            "struct kvm_run",
            "io.count",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, count),
            36,
        ),
        (
            "KvmRun.io.data_offset",
            "struct kvm_run",
            "io.data_offset",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitIo, data_offset),
            40,
        ),
        (
            "KvmRun.mmio.phys_addr",
            "struct kvm_run",
            "mmio.phys_addr",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, phys_addr),
            32,
        ),
        (
            "KvmRun.mmio.data",
            "struct kvm_run",
            "mmio.data",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, data),
            40,
        ),
        (
            "KvmRun.mmio.len",
            "struct kvm_run",
            "mmio.len",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, len),
            48,
        ),
        (
            "KvmRun.mmio.is_write",
            "struct kvm_run",
            "mmio.is_write",
            offset_of!(KvmRun, exit_payload) + offset_of!(KvmExitMmio, is_write),
            52,
        ),
        (
            "KvmRun.kvm_valid_regs",
            "struct kvm_run",
            "kvm_valid_regs",
            offset_of!(KvmRun, kvm_valid_regs),
            288,
        ),
        (
            "KvmRun.kvm_dirty_regs",
            "struct kvm_run",
            "kvm_dirty_regs",
            offset_of!(KvmRun, kvm_dirty_regs),
            296,
        ),
        (
            "KvmRun.sync_regs",
            "struct kvm_run",
            "s",
            offset_of!(KvmRun, sync_regs),
            304,
        ),
        (
            "KvmSregs.gdt",
            "struct kvm_sregs",
            "gdt",
            offset_of!(KvmSregs, gdt),
            192,
        ),
        (
            "KvmSregs.cr0",
            "struct kvm_sregs",
            "cr0",
            offset_of!(KvmSregs, cr0),
            224,
        ),
        (
            "KvmSregs.interrupt_bitmap",
            "struct kvm_sregs",
            "interrupt_bitmap",
            offset_of!(KvmSregs, interrupt_bitmap),
            280,
        ),
        (
            "KvmFpu.xmm",
            "struct kvm_fpu",
            "xmm",
            offset_of!(KvmFpu, xmm),
            152,
        ),
        (
            "KvmFpu.mxcsr",
            "struct kvm_fpu",
            "mxcsr",
            offset_of!(KvmFpu, mxcsr),
            408,
        ),
        (
            "KvmVcpuEvents.sipi_vector",
            "struct kvm_vcpu_events",
            "sipi_vector",
            offset_of!(KvmVcpuEvents, sipi_vector),
            16,
        ),
        (
            "KvmVcpuEvents.smi",
            "struct kvm_vcpu_events",
            "smi",
            offset_of!(KvmVcpuEvents, smi),
            24,
        ),
        (
            "KvmVcpuEvents.triple_fault_pending",
            "struct kvm_vcpu_events",
            "triple_fault.pending",
            offset_of!(KvmVcpuEvents, triple_fault_pending),
            28,
        ),
        (
            "KvmVcpuEvents.exception_has_payload",
            "struct kvm_vcpu_events",
            "exception_has_payload",
            offset_of!(KvmVcpuEvents, exception_has_payload),
            55,
        ),
        (
            "KvmVcpuEvents.exception_payload",
            "struct kvm_vcpu_events",
            "exception_payload",
            offset_of!(KvmVcpuEvents, exception_payload),
            56,
        ),
        (
            "KvmIoapicState.redirtbl",
            "struct kvm_ioapic_state",
            "redirtbl",
            offset_of!(KvmIoapicState, redirtbl),
            24,
        ),
        (
            "KvmIrqchip.chip",
            "struct kvm_irqchip",
            "chip",
            offset_of!(KvmIrqchip, chip),
            8,
        ),
        (
            "KvmPitChannelState.count_load_time",
            "struct kvm_pit_channel_state",
            "count_load_time",
            offset_of!(KvmPitChannelState, count_load_time),
            16,
        ),
        (
            "KvmIrqRoutingEntry.payload",
            "struct kvm_irq_routing_entry",
            "u",
            offset_of!(KvmIrqRoutingEntry, payload),
            16,
        ),
    ]
}

/// Returns `(c_macro_name, rust_value)` for scalar UAPI constants verified against
/// `<linux/kvm.h>` and `<asm/kvm.h>`.
fn all_uapi_constants() -> Vec<(&'static str, u64)> {
    vec![
        ("KVM_API_VERSION", KVM_API_VERSION as u64),
        ("KVM_PIO_PAGE_OFFSET", KVM_PIO_PAGE_OFFSET as u64),
        (
            "KVM_COALESCED_MMIO_PAGE_OFFSET",
            KVM_COALESCED_MMIO_PAGE_OFFSET as u64,
        ),
        ("KVM_NR_INTERRUPTS", KVM_NR_INTERRUPTS as u64),
        // All 58 KVM_CAP_* identifiers
        ("KVM_CAP_IRQCHIP", KVM_CAP_IRQCHIP as u64),
        ("KVM_CAP_HLT", KVM_CAP_HLT as u64),
        (
            "KVM_CAP_MMU_SHADOW_CACHE_CONTROL",
            KVM_CAP_MMU_SHADOW_CACHE_CONTROL as u64,
        ),
        ("KVM_CAP_USER_MEMORY", KVM_CAP_USER_MEMORY as u64),
        ("KVM_CAP_SET_TSS_ADDR", KVM_CAP_SET_TSS_ADDR as u64),
        ("KVM_CAP_VAPIC", KVM_CAP_VAPIC as u64),
        ("KVM_CAP_EXT_CPUID", KVM_CAP_EXT_CPUID as u64),
        ("KVM_CAP_CLOCKSOURCE", KVM_CAP_CLOCKSOURCE as u64),
        ("KVM_CAP_NR_VCPUS", KVM_CAP_NR_VCPUS as u64),
        ("KVM_CAP_NR_MEMSLOTS", KVM_CAP_NR_MEMSLOTS as u64),
        ("KVM_CAP_PIT", KVM_CAP_PIT as u64),
        ("KVM_CAP_NOP_IO_DELAY", KVM_CAP_NOP_IO_DELAY as u64),
        ("KVM_CAP_MP_STATE", KVM_CAP_MP_STATE as u64),
        ("KVM_CAP_COALESCED_MMIO", KVM_CAP_COALESCED_MMIO as u64),
        ("KVM_CAP_SYNC_MMU", KVM_CAP_SYNC_MMU as u64),
        (
            "KVM_CAP_DESTROY_MEMORY_REGION_WORKS",
            KVM_CAP_DESTROY_MEMORY_REGION_WORKS as u64,
        ),
        ("KVM_CAP_USER_NMI", KVM_CAP_USER_NMI as u64),
        ("KVM_CAP_SET_GUEST_DEBUG", KVM_CAP_SET_GUEST_DEBUG as u64),
        ("KVM_CAP_REINJECT_CONTROL", KVM_CAP_REINJECT_CONTROL as u64),
        ("KVM_CAP_IRQ_ROUTING", KVM_CAP_IRQ_ROUTING as u64),
        (
            "KVM_CAP_IRQ_INJECT_STATUS",
            KVM_CAP_IRQ_INJECT_STATUS as u64,
        ),
        (
            "KVM_CAP_JOIN_MEMORY_REGIONS_WORKS",
            KVM_CAP_JOIN_MEMORY_REGIONS_WORKS as u64,
        ),
        ("KVM_CAP_MCE", KVM_CAP_MCE as u64),
        ("KVM_CAP_IRQFD", KVM_CAP_IRQFD as u64),
        ("KVM_CAP_PIT2", KVM_CAP_PIT2 as u64),
        ("KVM_CAP_SET_BOOT_CPU_ID", KVM_CAP_SET_BOOT_CPU_ID as u64),
        ("KVM_CAP_PIT_STATE2", KVM_CAP_PIT_STATE2 as u64),
        ("KVM_CAP_IOEVENTFD", KVM_CAP_IOEVENTFD as u64),
        (
            "KVM_CAP_SET_IDENTITY_MAP_ADDR",
            KVM_CAP_SET_IDENTITY_MAP_ADDR as u64,
        ),
        ("KVM_CAP_ADJUST_CLOCK", KVM_CAP_ADJUST_CLOCK as u64),
        (
            "KVM_CAP_INTERNAL_ERROR_DATA",
            KVM_CAP_INTERNAL_ERROR_DATA as u64,
        ),
        ("KVM_CAP_VCPU_EVENTS", KVM_CAP_VCPU_EVENTS as u64),
        ("KVM_CAP_INTR_SHADOW", KVM_CAP_INTR_SHADOW as u64),
        ("KVM_CAP_DEBUGREGS", KVM_CAP_DEBUGREGS as u64),
        (
            "KVM_CAP_X86_ROBUST_SINGLESTEP",
            KVM_CAP_X86_ROBUST_SINGLESTEP as u64,
        ),
        ("KVM_CAP_ENABLE_CAP", KVM_CAP_ENABLE_CAP as u64),
        ("KVM_CAP_XSAVE", KVM_CAP_XSAVE as u64),
        ("KVM_CAP_XCRS", KVM_CAP_XCRS as u64),
        ("KVM_CAP_TSC_CONTROL", KVM_CAP_TSC_CONTROL as u64),
        ("KVM_CAP_GET_TSC_KHZ", KVM_CAP_GET_TSC_KHZ as u64),
        ("KVM_CAP_MAX_VCPUS", KVM_CAP_MAX_VCPUS as u64),
        (
            "KVM_CAP_TSC_DEADLINE_TIMER",
            KVM_CAP_TSC_DEADLINE_TIMER as u64,
        ),
        ("KVM_CAP_SYNC_REGS", KVM_CAP_SYNC_REGS as u64),
        ("KVM_CAP_PCI_2_3", KVM_CAP_PCI_2_3 as u64),
        ("KVM_CAP_KVMCLOCK_CTRL", KVM_CAP_KVMCLOCK_CTRL as u64),
        ("KVM_CAP_SIGNAL_MSI", KVM_CAP_SIGNAL_MSI as u64),
        ("KVM_CAP_READONLY_MEM", KVM_CAP_READONLY_MEM as u64),
        ("KVM_CAP_IRQFD_RESAMPLE", KVM_CAP_IRQFD_RESAMPLE as u64),
        ("KVM_CAP_EXT_EMUL_CPUID", KVM_CAP_EXT_EMUL_CPUID as u64),
        (
            "KVM_CAP_IOAPIC_POLARITY_IGNORED",
            KVM_CAP_IOAPIC_POLARITY_IGNORED as u64,
        ),
        ("KVM_CAP_ENABLE_CAP_VM", KVM_CAP_ENABLE_CAP_VM as u64),
        (
            "KVM_CAP_IOEVENTFD_NO_LENGTH",
            KVM_CAP_IOEVENTFD_NO_LENGTH as u64,
        ),
        (
            "KVM_CAP_CHECK_EXTENSION_VM",
            KVM_CAP_CHECK_EXTENSION_VM as u64,
        ),
        (
            "KVM_CAP_IOEVENTFD_ANY_LENGTH",
            KVM_CAP_IOEVENTFD_ANY_LENGTH as u64,
        ),
        ("KVM_CAP_MAX_VCPU_ID", KVM_CAP_MAX_VCPU_ID as u64),
        ("KVM_CAP_IMMEDIATE_EXIT", KVM_CAP_IMMEDIATE_EXIT as u64),
        ("KVM_CAP_GET_MSR_FEATURES", KVM_CAP_GET_MSR_FEATURES as u64),
        (
            "KVM_CAP_EXCEPTION_PAYLOAD",
            KVM_CAP_EXCEPTION_PAYLOAD as u64,
        ),
        // Exit reasons, MP states, memory & eventfd flags
        ("KVM_EXIT_UNKNOWN", KVM_EXIT_UNKNOWN as u64),
        ("KVM_EXIT_EXCEPTION", KVM_EXIT_EXCEPTION as u64),
        ("KVM_EXIT_IO", KVM_EXIT_IO as u64),
        ("KVM_EXIT_HYPERCALL", KVM_EXIT_HYPERCALL as u64),
        ("KVM_EXIT_DEBUG", KVM_EXIT_DEBUG as u64),
        ("KVM_EXIT_HLT", KVM_EXIT_HLT as u64),
        ("KVM_EXIT_MMIO", KVM_EXIT_MMIO as u64),
        ("KVM_EXIT_IRQ_WINDOW_OPEN", KVM_EXIT_IRQ_WINDOW_OPEN as u64),
        ("KVM_EXIT_SHUTDOWN", KVM_EXIT_SHUTDOWN as u64),
        ("KVM_EXIT_FAIL_ENTRY", KVM_EXIT_FAIL_ENTRY as u64),
        ("KVM_EXIT_INTR", KVM_EXIT_INTR as u64),
        ("KVM_EXIT_SET_TPR", KVM_EXIT_SET_TPR as u64),
        ("KVM_EXIT_TPR_ACCESS", KVM_EXIT_TPR_ACCESS as u64),
        ("KVM_EXIT_NMI", KVM_EXIT_NMI as u64),
        ("KVM_EXIT_INTERNAL_ERROR", KVM_EXIT_INTERNAL_ERROR as u64),
        ("KVM_EXIT_SYSTEM_EVENT", KVM_EXIT_SYSTEM_EVENT as u64),
        ("KVM_EXIT_IOAPIC_EOI", KVM_EXIT_IOAPIC_EOI as u64),
        ("KVM_EXIT_IO_IN", KVM_EXIT_IO_IN as u64),
        ("KVM_EXIT_IO_OUT", KVM_EXIT_IO_OUT as u64),
        ("KVM_MEM_LOG_DIRTY_PAGES", KVM_MEM_LOG_DIRTY_PAGES as u64),
        ("KVM_MEM_READONLY", KVM_MEM_READONLY as u64),
        ("KVM_MP_STATE_RUNNABLE", KVM_MP_STATE_RUNNABLE as u64),
        (
            "KVM_MP_STATE_UNINITIALIZED",
            KVM_MP_STATE_UNINITIALIZED as u64,
        ),
        (
            "KVM_MP_STATE_INIT_RECEIVED",
            KVM_MP_STATE_INIT_RECEIVED as u64,
        ),
        ("KVM_MP_STATE_HALTED", KVM_MP_STATE_HALTED as u64),
        (
            "KVM_MP_STATE_SIPI_RECEIVED",
            KVM_MP_STATE_SIPI_RECEIVED as u64,
        ),
        ("KVM_IRQ_ROUTING_IRQCHIP", KVM_IRQ_ROUTING_IRQCHIP as u64),
        ("KVM_IRQ_ROUTING_MSI", KVM_IRQ_ROUTING_MSI as u64),
        (
            "KVM_IOEVENTFD_FLAG_DATAMATCH",
            KVM_IOEVENTFD_FLAG_DATAMATCH as u64,
        ),
        ("KVM_IOEVENTFD_FLAG_PIO", KVM_IOEVENTFD_FLAG_PIO as u64),
        (
            "KVM_IOEVENTFD_FLAG_DEASSIGN",
            KVM_IOEVENTFD_FLAG_DEASSIGN as u64,
        ),
        ("KVM_IRQFD_FLAG_DEASSIGN", KVM_IRQFD_FLAG_DEASSIGN as u64),
        ("KVM_IRQFD_FLAG_RESAMPLE", KVM_IRQFD_FLAG_RESAMPLE as u64),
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

    for (label, _, _, actual, expected) in all_field_offsets() {
        assert_eq!(actual, expected, "field offset {label} mismatch");
    }

    assert_eq!(KVM_RUN_USER_OWNED_HEADER_BYTES, 8);
    assert_eq!(KVM_VCPU_MMAP_PAGES, 3);
    assert_eq!(KVM_COALESCED_MMIO_MAX, 170);

    // Exhaustiveness guard: every public struct and every ioctl / KVM_CAP_*
    // constant declared in `src/` must appear in the verification tables above.
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let covered_ioctls: BTreeSet<&str> = ioctls.iter().map(|(_, n, ..)| *n).collect();
    let covered_structs: BTreeSet<&str> = structs.iter().map(|s| s.name).collect();
    let covered_consts: BTreeSet<&str> = all_uapi_constants().into_iter().map(|(n, _)| n).collect();

    for file in ["ioctl.rs", "caps.rs", "run.rs", "irq.rs", "x86.rs"] {
        let text = fs::read_to_string(src_dir.join(file)).expect("read kvm-uapi source file");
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
            } else if file == "ioctl.rs"
                && let Some(rest) = trimmed.strip_prefix("pub const KVM_")
            {
                let suffix = rest.split(':').next().unwrap_or("").trim();
                let name = format!("KVM_{suffix}");
                assert!(
                    covered_ioctls.contains(name.as_str()),
                    "ioctl `{name}` in `ioctl.rs` is missing from linux_header_abi.rs"
                );
            } else if file == "caps.rs"
                && let Some(rest) = trimmed.strip_prefix("pub const KVM_CAP_")
            {
                let suffix = rest.split(':').next().unwrap_or("").trim();
                let name = format!("KVM_CAP_{suffix}");
                assert!(
                    covered_consts.contains(name.as_str()),
                    "capability `{name}` in `caps.rs` is missing from linux_header_abi.rs"
                );
            }
        }
    }
}

#[test]
fn matches_host_linux_kvm_headers_when_present() {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        println!(
            "KVM_UAPI_LINUX_HEADER_PROBE_SKIPPED: reason=non-x86_64-linux-host target_os={} \
             target_arch={}",
            env::consts::OS,
            env::consts::ARCH
        );
        return;
    }
    let header = Path::new("/usr/include/linux/kvm.h");
    if !header.is_file() {
        println!(
            "KVM_UAPI_LINUX_HEADER_PROBE_SKIPPED: reason=missing-header path={}",
            header.display()
        );
        return;
    }

    let compiler = ["CC", "HOST_CC"]
        .into_iter()
        .filter_map(|k| env::var(k).ok())
        .chain(["cc", "clang", "gcc"].into_iter().map(String::from))
        .find(|bin| Command::new(bin).arg("--version").output().is_ok());
    let Some(cc) = compiler else {
        println!("KVM_UAPI_LINUX_HEADER_PROBE_SKIPPED: reason=no-host-c-compiler");
        return;
    };

    let mut c_src = String::from(
        "#include <linux/kvm.h>\n#include <stddef.h>\n#include <stdio.h>\n#ifndef \
         PAGE_SIZE\n#define PAGE_SIZE 4096UL\n#endif\nint main(void) {\n",
    );

    for (_, name, ..) in all_ioctls() {
        c_src.push_str(&format!(
            "    printf(\"ioctl:{name}=%lu\\n\", (unsigned long)({name}));\n"
        ));
    }
    for s in all_structs() {
        c_src.push_str(&format!(
            "    printf(\"size:{}=%zu\\nalign:{}=%zu\\n\", sizeof({}), _Alignof({}));\n",
            s.name, s.name, s.c_type, s.c_type
        ));
    }
    for (label, c_ty, c_field, ..) in all_field_offsets() {
        c_src.push_str(&format!(
            "    printf(\"offset:{label}=%zu\\n\", offsetof({c_ty}, {c_field}));\n"
        ));
    }
    for (name, _) in all_uapi_constants() {
        c_src.push_str(&format!(
            "    printf(\"const:{name}=%llu\\n\", (unsigned long long)({name}));\n"
        ));
    }
    c_src.push_str(
        "    printf(\"const:KVM_COALESCED_MMIO_MAX=%llu\\n\", (unsigned long \
         long)(KVM_COALESCED_MMIO_MAX));\nreturn 0;\n}\n",
    );

    let tmp = TempDirGuard::new();
    let src_path = tmp.path().join("probe.c");
    let bin_path = tmp.path().join("probe");
    fs::write(&src_path, c_src).expect("write C probe source");

    let compile = Command::new(&cc)
        .args(["-std=gnu11", "-Wall", "-Wextra", "-Werror"])
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("invoke host C compiler for kvm-uapi header probe");
    assert!(
        compile.status.success(),
        "failed to compile <linux/kvm.h> probe with {cc}:\nstdout: {}\nstderr: {}",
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

    for (_, name, rust_val, _) in all_ioctls() {
        let key = format!("ioctl:{name}");
        assert_eq!(
            observed.get(&key).copied(),
            Some(rust_val as u64),
            "Linux header mismatch for {key}"
        );
    }
    for s in all_structs() {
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
    for (label, _, _, rust_off, _) in all_field_offsets() {
        let key = format!("offset:{label}");
        assert_eq!(
            observed.get(&key).copied(),
            Some(rust_off as u64),
            "Linux header mismatch for {key}"
        );
    }
    for (name, rust_val) in all_uapi_constants() {
        let key = format!("const:{name}");
        assert_eq!(
            observed.get(&key).copied(),
            Some(rust_val),
            "Linux header mismatch for {key}"
        );
    }
    assert_eq!(
        observed.get("const:KVM_COALESCED_MMIO_MAX").copied(),
        Some(KVM_COALESCED_MMIO_MAX as u64),
        "Linux header mismatch for KVM_COALESCED_MMIO_MAX"
    );
}
